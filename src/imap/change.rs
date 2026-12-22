//! STORE, MOVE and APPEND. They wait for mail.com, so that OK means that it is done there.

use anyhow::Result;
use imap_codec::imap_types::flag::{Flag, StoreResponse, StoreType};
use imap_codec::imap_types::mailbox::Mailbox;
use imap_codec::imap_types::sequence::SequenceSet;
use tokio::time::sleep;

use super::mime::header_end;
use super::{ONLY_DRAFTS, Session, fetch, largest, search};
use crate::changes::BATCH;
use crate::compose::{compose, ids};
use crate::smtp::one_line;
use crate::store::Flags;
use crate::sync::about;

/// The flags that mail.com can store, and the one that moves mail to the trash.
pub const CHANGEABLE: &str = "\\Seen \\Flagged \\Deleted";
pub const CHANGEABLE_IN_TRASH: &str = "\\Seen \\Flagged";
const OPENED_READ_ONLY: &str = "NO [CANNOT] The folder was opened as read-only";
const NOT_CONNECTED: &str = "NO [UNAVAILABLE] Not connected to mail.com yet";

impl Session {
    pub(super) async fn store(
        &mut self,
        set: &SequenceSet,
        kind: StoreType,
        response: StoreResponse,
        flags: &[Flag<'_>],
        uid: bool,
    ) -> Result<String> {
        let folder = self.selected.as_ref().expect("checked by the caller");
        if !folder.writable {
            return Ok(OPENED_READ_ONLY.into());
        }
        let delete = flags.contains(&Flag::Deleted) && kind != StoreType::Remove;
        if delete && folder.kind == "TRASH" {
            return Ok("NO [CANNOT] This bridge never deletes mail for good; \
                       please empty the trash on the mail.com website"
                .into());
        }
        let (seen, star) = (flags.contains(&Flag::Seen), flags.contains(&Flag::Flagged));
        // Other flags are ignored, as announced by PERMANENTFLAGS.
        let (read, flagged) = match kind {
            StoreType::Replace if delete => (None, None),
            StoreType::Replace => (Some(seen), Some(star)),
            StoreType::Add => (seen.then_some(true), star.then_some(true)),
            StoreType::Remove => (seen.then_some(false), star.then_some(false)),
        };
        let wanted = |old: Flags| Flags {
            read: read.unwrap_or(old.read),
            flagged: flagged.unwrap_or(old.flagged),
            ..old
        };
        let chosen = self.chosen(set, uid);
        let mails = &self.selected.as_ref().expect("checked above").mails;
        let changing: Vec<usize> = chosen
            .iter()
            .copied()
            .filter(|&i| wanted(mails[i].flags) != mails[i].flags)
            .collect();
        let key = self.selected.as_ref().expect("checked above").key;
        let Some(syncer) = self.bridge.syncer() else {
            return Ok(NOT_CONNECTED.into());
        };

        let mut problem = None;
        for (n, batch) in changing.chunks(BATCH).enumerate() {
            if n > 0 {
                self.keep_waiting().await?;
            }
            let folder = self.selected.as_mut().expect("checked above");
            let uids: Vec<u32> = batch.iter().map(|&i| folder.mails[i].uid).collect();
            if let Err(e) = syncer.set_flags(key, &uids, read, flagged).await {
                problem = Some(refused(&e));
                break;
            }
            for &i in batch {
                folder.mails[i].flags = wanted(folder.mails[i].flags);
            }
        }
        if delete && problem.is_none() {
            problem = self.move_to_trash(key, &chosen).await?;
        }
        let deleted = delete && problem.is_none();
        if response == StoreResponse::Answer || problem.is_some() {
            for i in chosen {
                let folder = self.selected.as_ref().expect("checked above");
                let mail = &folder.mails[i];
                let mut flags = fetch::flag_list(mail, folder.is_drafts());
                if deleted {
                    flags = flags.replacen('(', "(\\Deleted ", 1).replace(" )", ")");
                }
                let id = if uid {
                    format!("UID {} ", mail.uid)
                } else {
                    String::new()
                };
                self.line(&format!("* {} FETCH ({id}FLAGS {flags})", i + 1));
            }
        }
        Ok(problem.unwrap_or_else(|| "OK STORE completed".into()))
    }

    /// What becomes of mails that a client marks as deleted. They stay in its view of
    /// the folder until it asks for them to be expunged. Returns what went wrong.
    async fn move_to_trash(&mut self, from: i64, chosen: &[usize]) -> Result<Option<String>> {
        let folders = self.bridge.store.folders()?;
        let trash = folders.into_iter().find(|f| f.kind == "TRASH");
        let (Some(trash), Some(syncer)) = (trash, self.bridge.syncer()) else {
            return Ok(Some(NOT_CONNECTED.into()));
        };
        let mails = &self.selected.as_ref().expect("a folder is selected").mails;
        let uids: Vec<u32> = chosen.iter().map(|&i| mails[i].uid).collect();
        for (n, batch) in uids.chunks(BATCH).enumerate() {
            if n > 0 {
                self.keep_waiting().await?;
            }
            match syncer.move_mails(from, &trash, batch).await {
                Ok(moved) if moved.refused == 0 => {}
                Ok(moved) => return Ok(Some(not_moved(moved.refused))),
                Err(e) => return Ok(Some(refused(&e))),
            }
        }
        Ok(None)
    }

    /// Saves a draft on mail.com. For sent mail, finds the copy that mail.com keeps.
    pub(super) async fn append(&mut self, mailbox: &Mailbox<'_>, raw: &[u8]) -> Result<String> {
        let Some(folder) = self.folder(mailbox)? else {
            return Ok("NO [TRYCREATE] There is no such folder".into());
        };
        let folder = folder.folder;
        let Some(syncer) = self.bridge.syncer() else {
            return Ok(NOT_CONNECTED.into());
        };
        let saved = match folder.kind.as_str() {
            "DRAFTS" => match compose(raw, self.bridge.account(), None) {
                Ok(draft) => syncer.save_draft(&folder, draft).await.map(Some),
                Err(e) => return Ok(format!("NO [CANNOT] {}", one_line(&e.to_string()))),
            },
            "SENT" => match ids(&raw[..header_end(raw)], "message-id").first() {
                Some(id) => syncer.sent_copy(&folder, id).await,
                None => Ok(None),
            },
            _ => return Ok(ONLY_DRAFTS.into()),
        };
        Ok(match saved {
            Ok(Some(uid)) => {
                self.update()?;
                format!("OK [APPENDUID {} {uid}] Saved", folder.uid_validity)
            }
            Ok(None) => "NO [CANNOT] mail.com keeps copies of sent mail itself, \
                         but there is none of this mail yet"
                .into(),
            Err(e) => refused(&e),
        })
    }

    pub(super) async fn move_mails(
        &mut self,
        set: &SequenceSet,
        mailbox: &Mailbox<'_>,
        uid: bool,
    ) -> Result<String> {
        let folder = self.selected.as_ref().expect("checked by the caller");
        if !folder.writable {
            return Ok(OPENED_READ_ONLY.into());
        }
        let key = folder.key;
        let Some(target) = self.folder(mailbox)? else {
            return Ok("NO [TRYCREATE] There is no such folder".into());
        };
        let target = target.folder;
        if target.key == key || target.kind == "OUTBOX" {
            return Ok("NO [CANNOT] Mail cannot be moved there".into());
        }
        let Some(syncer) = self.bridge.syncer() else {
            return Ok(NOT_CONNECTED.into());
        };
        let mails = &self.selected.as_ref().expect("checked above").mails;
        let uids: Vec<u32> = self
            .chosen(set, uid)
            .into_iter()
            .map(|i| mails[i].uid)
            .collect();

        let mut moved = Vec::new();
        let mut problem = None;
        for (n, batch) in uids.chunks(BATCH).enumerate() {
            if n > 0 {
                self.keep_waiting().await?;
            }
            match syncer.move_mails(key, &target, batch).await {
                Ok(done) => {
                    moved.extend(done.uids);
                    if done.refused > 0 {
                        problem = Some(not_moved(done.refused));
                        break;
                    }
                }
                Err(e) => {
                    problem = Some(refused(&e));
                    break;
                }
            }
        }
        if !moved.is_empty() {
            let (old, new): (Vec<u32>, Vec<u32>) = moved.iter().copied().unzip();
            self.line(&format!(
                "* OK [COPYUID {} {} {}] Moved",
                target.uid_validity,
                uid_set(&old),
                uid_set(&new)
            ));
            let mut folder = self.selected.take().expect("checked above");
            for i in (0..folder.mails.len()).rev() {
                if old.binary_search(&folder.mails[i].uid).is_ok() {
                    folder.mails.remove(i);
                    self.line(&format!("* {} EXPUNGE", i + 1));
                }
            }
            self.selected = Some(folder);
        }
        Ok(problem.unwrap_or_else(|| "OK MOVE completed".into()))
    }

    /// Positions of the mails in a set, in ascending order.
    fn chosen(&self, set: &SequenceSet, uid: bool) -> Vec<usize> {
        let mails = &self.selected.as_ref().expect("a folder is selected").mails;
        let largest = largest(mails, uid);
        (0..mails.len())
            .filter(|&i| {
                let number = if uid { mails[i].uid } else { i as u32 + 1 };
                search::in_set(set, number, largest)
            })
            .collect()
    }

    /// Between two requests: pauses, and shows the client that it is not stuck.
    async fn keep_waiting(&mut self) -> Result<()> {
        self.line("* OK Still working on it");
        self.flush().await?;
        sleep(about(self.bridge.options.pause)).await;
        Ok(())
    }
}

fn not_moved(count: usize) -> String {
    format!("NO [UNAVAILABLE] mail.com refused to move {count} of the mails")
}

fn refused(error: &anyhow::Error) -> String {
    tracing::warn!("changing mails: {error:#}");
    let reason = one_line(&format!("{error:#}"));
    format!("NO [UNAVAILABLE] Not changed: {reason}")
}

/// Writes ascending UIDs as `1:3,7`.
fn uid_set(uids: &[u32]) -> String {
    uids.chunk_by(|a, b| a + 1 == *b)
        .map(|run| match run {
            [one] => one.to_string(),
            _ => format!("{}:{}", run[0], run[run.len() - 1]),
        })
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::uid_set;

    #[test]
    fn writes_uid_sets() {
        assert_eq!(uid_set(&[1, 2, 3, 7, 9, 10]), "1:3,7,9:10");
        assert_eq!(uid_set(&[5]), "5");
    }
}
