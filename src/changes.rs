//! Changes made in a mail client. Each one is carried out on mail.com first, and
//! in the local store only once mail.com has accepted it.

use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use anyhow::{Result, bail};

use crate::store::StoredFolder;
use crate::sync::Syncer;

/// How many mails to change with one request.
pub const BATCH: usize = 50;

/// What became of mails that were to be moved.
pub struct Moved {
    /// Old and new UIDs.
    pub uids: Vec<(u32, u32)>,
    /// How many mails mail.com refused to move.
    pub refused: usize,
}

impl Syncer {
    /// Marks up to [`BATCH`] mails as read or unread, or adds or removes their stars.
    pub async fn set_flags(
        &self,
        folder: i64,
        uids: &[u32],
        read: Option<bool>,
        flagged: Option<bool>,
    ) -> Result<()> {
        let _turn = self.turn.lock().await;
        let ids = self.store.remote_ids(folder, uids)?;
        if ids.is_empty() {
            return Ok(());
        }
        let result = self.client.set_flags(&ids, read, flagged).await;
        // Even after an error, mail.com may have made the change.
        self.wrote(&[folder]);
        let refused = result?;
        let done = without(ids, &refused);
        self.store.set_flags(folder, &done, read, flagged)?;
        self.changed();
        if !refused.is_empty() {
            bail!("mail.com refused this for {} mails", refused.len());
        }
        Ok(())
    }

    /// Moves up to [`BATCH`] mails.
    pub async fn move_mails(&self, from: i64, to: &StoredFolder, uids: &[u32]) -> Result<Moved> {
        let _turn = self.turn.lock().await;
        let ids = self.store.remote_ids(from, uids)?;
        if ids.is_empty() {
            return Ok(Moved {
                uids: Vec::new(),
                refused: 0,
            });
        }
        let result = self.client.move_mails(&ids, &to.remote_id, &to.kind).await;
        self.wrote(&[from, to.key]);
        let refused = result?;
        let uids = self
            .store
            .move_mails(from, to.key, &without(ids, &refused))?;
        self.changed();
        Ok(Moved {
            uids,
            refused: refused.len(),
        })
    }

    pub(crate) fn wrote(&self, folders: &[i64]) {
        self.writes.fetch_add(1, Ordering::Relaxed);
        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        written.extend(folders);
    }
}

fn without(mut ids: Vec<String>, refused: &[String]) -> Vec<String> {
    ids.retain(|id| !refused.contains(id));
    ids
}
