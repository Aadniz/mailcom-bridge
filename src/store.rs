//! Local copy of the mailbox: an SQLite index plus one file per message.
//!
//! IMAP clients rely on UIDs never changing, so a UID is given out once, when a
//! message has been downloaded, and is never reused. Message files are named by
//! their hash and are never deleted, which makes the store double as a backup.

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};

use crate::api::{Folder, Mail};

/// Give up on a message after this many failed downloads, until the next start.
const MAX_ATTEMPTS: u32 = 5;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS folders (
    key          INTEGER PRIMARY KEY,
    remote_id    TEXT NOT NULL UNIQUE,
    path         TEXT NOT NULL,
    kind         TEXT NOT NULL,
    uid_validity INTEGER NOT NULL,
    uid_next     INTEGER NOT NULL DEFAULT 1,
    gone         INTEGER NOT NULL DEFAULT 0,
    listed_at    INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS messages (
    folder        INTEGER NOT NULL REFERENCES folders(key),
    remote_id     TEXT NOT NULL,
    uid           INTEGER,
    internal_date INTEGER NOT NULL,
    size          INTEGER NOT NULL,
    read          INTEGER NOT NULL,
    flagged       INTEGER NOT NULL,
    replied       INTEGER NOT NULL,
    forwarded     INTEGER NOT NULL,
    raw           TEXT,
    attempts      INTEGER NOT NULL DEFAULT 0,
    gone          INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (folder, remote_id)
);
CREATE UNIQUE INDEX IF NOT EXISTS message_uid ON messages (folder, uid);
CREATE INDEX IF NOT EXISTS message_remote ON messages (remote_id);
CREATE INDEX IF NOT EXISTS message_missing ON messages (attempts, internal_date) WHERE raw IS NULL;
";

pub struct Store {
    db: Mutex<Connection>,
    raw_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoredFolder {
    pub key: i64,
    pub remote_id: String,
    pub path: Vec<String>,
    pub kind: String,
    pub uid_validity: u32,
    pub uid_next: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flags {
    pub read: bool,
    pub flagged: bool,
    pub replied: bool,
    pub forwarded: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoredMail {
    pub uid: u32,
    /// Milliseconds since the Unix epoch.
    pub internal_date: i64,
    pub size: u32,
    pub flags: Flags,
    /// Name of the message file.
    pub raw: String,
}

/// Where the mail of one account is kept.
pub fn default_dir(username: &str) -> Result<PathBuf> {
    let base = dirs::data_dir().ok_or_else(|| anyhow!("cannot find the data directory"))?;
    let name: String = username
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || "@._-+".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if name.trim_matches('.').is_empty() {
        bail!("unusable account name");
    }
    Ok(base.join("mailcom-bridge").join(name))
}

impl Store {
    pub fn open(dir: &Path) -> Result<Self> {
        let raw_dir = dir.join("raw");
        private_dir(&raw_dir)?;
        let path = dir.join("mail.db");
        // Create the file ourselves so that it is private from the start.
        fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&path)?;
        let db = Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch(SCHEMA)?;
        let has_listed_at =
            "SELECT count(*) FROM pragma_table_info('folders') WHERE name = 'listed_at'";
        if db.query_row(has_listed_at, [], |r| r.get::<_, i64>(0))? == 0 {
            db.execute_batch(
                "ALTER TABLE folders ADD COLUMN listed_at INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        db.execute("UPDATE messages SET attempts = 0 WHERE raw IS NULL", [])?;
        Ok(Self {
            db: Mutex::new(db),
            raw_dir,
        })
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        // A panic elsewhere cannot leave a transaction half done, so carry on.
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records the current folders. Folders missing from the list are hidden.
    pub fn update_folders(&self, folders: &[Folder]) -> Result<bool> {
        if !folders.iter().any(|f| f.kind == "INBOX") {
            bail!("the folder list has no inbox, ignoring it");
        }
        let mut db = self.db();
        let tx = db.transaction()?;
        let mut changed = 0;
        let old: Vec<String> = tx
            .prepare("SELECT remote_id FROM folders WHERE gone = 0")?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for id in old
            .iter()
            .filter(|id| !folders.iter().any(|f| f.id == **id))
        {
            changed += tx.execute("UPDATE folders SET gone = 1 WHERE remote_id = ?", [id])?;
        }
        for f in folders {
            let path = serde_json::to_string(&f.path)?;
            // Later than every earlier value, even if the database is rebuilt.
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            changed += tx.execute(
                "INSERT INTO folders (remote_id, path, kind, uid_validity)
                 VALUES (?1, ?2, ?3, max(?4, (SELECT ifnull(max(uid_validity), 0) + 1 FROM folders)))
                 ON CONFLICT (remote_id) DO UPDATE SET path = ?2, kind = ?3, gone = 0
                 WHERE path <> ?2 OR kind <> ?3 OR gone <> 0",
                params![f.id, path, f.kind, now as i64],
            )?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn folders(&self) -> Result<Vec<StoredFolder>> {
        let db = self.db();
        let mut query = db.prepare(
            "SELECT key, path, kind, uid_validity, uid_next, remote_id
             FROM folders WHERE gone = 0 ORDER BY key",
        )?;
        let rows = query.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get::<_, String>(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?;
        rows.map(|row| {
            let (key, path, kind, uid_validity, uid_next, remote_id) = row?;
            let path = serde_json::from_str(&path)?;
            Ok(StoredFolder {
                key,
                remote_id,
                path,
                kind,
                uid_validity,
                uid_next,
            })
        })
        .collect()
    }

    pub fn folder_key(&self, remote_id: &str) -> Result<i64> {
        let query = "SELECT key FROM folders WHERE remote_id = ?";
        Ok(self.db().query_row(query, [remote_id], |r| r.get(0))?)
    }

    /// When a folder was last listed completely, in milliseconds since the Unix epoch.
    pub fn listed_at(&self, folder: i64) -> Result<i64> {
        let query = "SELECT listed_at FROM folders WHERE key = ?";
        Ok(self.db().query_row(query, [folder], |r| r.get(0))?)
    }

    pub fn set_listed_at(&self, folder: i64, time: i64) -> Result<()> {
        let update = "UPDATE folders SET listed_at = ? WHERE key = ?";
        self.db().execute(update, params![time, folder])?;
        Ok(())
    }

    /// Adds or updates listed mails and returns how many were new or different.
    pub fn update_mails(&self, folder: i64, mails: &[Mail]) -> Result<usize> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let mut changed = 0;
        for m in mails {
            // A mail that was gone and is back must get a new UID.
            let rows = tx.execute(
                "INSERT INTO messages
                    (folder, remote_id, internal_date, size, read, flagged, replied, forwarded)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (folder, remote_id) DO UPDATE SET
                    read = ?5, flagged = ?6, replied = ?7, forwarded = ?8,
                    uid = CASE gone WHEN 0 THEN uid END, gone = 0
                 WHERE gone <> 0 OR (read, flagged, replied, forwarded) IS NOT (?5, ?6, ?7, ?8)",
                params![
                    folder,
                    m.id,
                    m.internal_date,
                    m.size as i64,
                    m.read,
                    m.flagged,
                    m.replied,
                    m.forwarded
                ],
            )?;
            if rows > 0 {
                changed += rows;
                // Moved mails may already have been downloaded from another folder.
                let known: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT raw, size FROM messages WHERE remote_id = ? AND raw IS NOT NULL LIMIT 1",
                        [&m.id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                if let Some((raw, size)) = known {
                    attach(&tx, &m.id, &raw, size)?;
                }
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Hides mails received after `newer_than` that a listing does not contain.
    pub fn remove_unlisted(
        &self,
        folder: i64,
        listed: &HashSet<String>,
        newer_than: i64,
    ) -> Result<usize> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let known: Vec<String> = tx
            .prepare(
                "SELECT remote_id FROM messages WHERE folder = ? AND gone = 0 AND internal_date > ?",
            )?
            .query_map([folder, newer_than], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let mut removed = 0;
        for id in known.iter().filter(|id| !listed.contains(*id)) {
            removed += tx.execute(
                "UPDATE messages SET gone = 1 WHERE folder = ? AND remote_id = ?",
                params![folder, id],
            )?;
        }
        tx.commit()?;
        Ok(removed)
    }

    /// mail.com's ids of the given mails, in the same order. Skips mails that are gone.
    pub fn remote_ids(&self, folder: i64, uids: &[u32]) -> Result<Vec<String>> {
        let db = self.db();
        let mut query = db.prepare_cached(
            "SELECT remote_id FROM messages WHERE folder = ? AND uid = ? AND gone = 0",
        )?;
        let mut ids = Vec::with_capacity(uids.len());
        for uid in uids {
            let id = query.query_row(params![folder, uid], |r| r.get(0));
            ids.extend(id.optional()?);
        }
        Ok(ids)
    }

    pub fn set_flags(
        &self,
        folder: i64,
        ids: &[String],
        read: Option<bool>,
        flagged: Option<bool>,
    ) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        for id in ids {
            tx.execute(
                "UPDATE messages SET read = ifnull(?3, read), flagged = ifnull(?4, flagged)
                 WHERE folder = ?1 AND remote_id = ?2",
                params![folder, id, read, flagged],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Moves mails to another folder and returns their old and new UIDs.
    pub fn move_mails(&self, from: i64, to: i64, ids: &[String]) -> Result<Vec<(u32, u32)>> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let mut moved = Vec::with_capacity(ids.len());
        for id in ids {
            let (old, raw, size): (u32, String, i64) = tx.query_row(
                "SELECT uid, raw, size FROM messages WHERE folder = ? AND remote_id = ?",
                params![from, id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            // A mail that has been in the target folder before gets a new UID there.
            tx.execute(
                "INSERT INTO messages
                    (folder, remote_id, internal_date, size, read, flagged, replied, forwarded)
                 SELECT ?1, remote_id, internal_date, size, read, flagged, replied, forwarded
                 FROM messages WHERE folder = ?2 AND remote_id = ?3
                 ON CONFLICT (folder, remote_id) DO UPDATE SET
                    read = excluded.read, flagged = excluded.flagged,
                    replied = excluded.replied, forwarded = excluded.forwarded,
                    uid = NULL, gone = 0",
                params![to, from, id],
            )?;
            tx.execute(
                "UPDATE messages SET gone = 1 WHERE folder = ? AND remote_id = ?",
                params![from, id],
            )?;
            attach(&tx, id, &raw, size)?;
            let new = tx.query_row(
                "SELECT uid FROM messages WHERE folder = ? AND remote_id = ?",
                params![to, id],
                |r| r.get(0),
            )?;
            moved.push((old, new));
        }
        tx.commit()?;
        Ok(moved)
    }

    /// mail.com's id of the newest mail with this Message-ID. Reads the header of
    /// every mail until it finds it, which takes well under a second.
    pub fn find_message(&self, message_id: &str) -> Result<Option<String>> {
        let mails: Vec<(String, String)> = self
            .db()
            .prepare(
                "SELECT remote_id, raw FROM messages WHERE raw IS NOT NULL AND gone = 0
                 ORDER BY internal_date DESC",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (id, raw) in mails {
            let header = self.read_header(&raw)?;
            let ids = crate::compose::ids(&header, "message-id");
            if ids.iter().any(|i| i == message_id) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// Marks a mail as answered or forwarded, in every folder that has it.
    pub fn mark_used(&self, remote_id: &str, replied: bool, forwarded: bool) -> Result<()> {
        self.db().execute(
            "UPDATE messages SET replied = replied OR ?2, forwarded = forwarded OR ?3
             WHERE remote_id = ?1",
            params![remote_id, replied, forwarded],
        )?;
        Ok(())
    }

    pub fn is_downloaded(&self, remote_id: &str) -> Result<bool> {
        let query =
            "SELECT count(*) FROM messages WHERE remote_id = ? AND raw IS NOT NULL AND gone = 0";
        let count: i64 = self.db().query_row(query, [remote_id], |r| r.get(0))?;
        Ok(count > 0)
    }

    /// UID of a mail, if it has been downloaded.
    pub fn uid(&self, folder: i64, remote_id: &str) -> Result<Option<u32>> {
        let query = "SELECT uid FROM messages WHERE folder = ? AND remote_id = ? AND gone = 0";
        let uid = self
            .db()
            .query_row(query, params![folder, remote_id], |r| r.get(0));
        Ok(uid.optional()?.flatten())
    }

    /// Total and unread mails known in a folder, downloaded or not.
    pub fn counts(&self, folder: i64) -> Result<(u64, u64)> {
        Ok(self.db().query_row(
            "SELECT count(*), ifnull(sum(read = 0), 0) FROM messages WHERE folder = ? AND gone = 0",
            [folder],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        )?)
    }

    /// Ids of mails still to be downloaded, newest first, and how many there are in all.
    pub fn missing(&self, limit: usize) -> Result<(Vec<String>, usize)> {
        let db = self.db();
        let filter = "FROM messages WHERE raw IS NULL AND gone = 0 AND attempts < ?";
        let left: i64 = db.query_row(
            &format!("SELECT count(DISTINCT remote_id) {filter}"),
            [MAX_ATTEMPTS],
            |r| r.get(0),
        )?;
        let ids = db
            .prepare(&format!(
                "SELECT remote_id {filter} GROUP BY remote_id
                 ORDER BY min(attempts), max(internal_date) DESC LIMIT ?"
            ))?
            .query_map(params![MAX_ATTEMPTS, limit as i64], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        Ok((ids, left as usize))
    }

    /// How many mails of a folder are still to be downloaded.
    pub fn missing_in(&self, folder: i64) -> Result<usize> {
        let query = "SELECT count(*) FROM messages
                     WHERE folder = ? AND raw IS NULL AND gone = 0 AND attempts < ?";
        let count: i64 = self
            .db()
            .query_row(query, params![folder, MAX_ATTEMPTS], |r| r.get(0))?;
        Ok(count as usize)
    }

    pub fn note_failure(&self, remote_id: &str) -> Result<()> {
        let update =
            "UPDATE messages SET attempts = attempts + 1 WHERE remote_id = ? AND raw IS NULL";
        self.db().execute(update, [remote_id])?;
        Ok(())
    }

    /// Stores a downloaded message, which makes it visible to IMAP clients.
    pub fn save_raw(&self, remote_id: &str, raw: &[u8]) -> Result<()> {
        let name = self.write_raw(raw)?;
        let mut db = self.db();
        let tx = db.transaction()?;
        attach(&tx, remote_id, &name, raw.len() as i64)?;
        tx.commit()?;
        Ok(())
    }

    fn write_raw(&self, raw: &[u8]) -> Result<String> {
        let name: String = Sha256::digest(raw)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let path = self.raw_path(&name)?;
        if path.exists() {
            return Ok(name);
        }
        private_dir(path.parent().expect("raw files are in a subdirectory"))?;
        let tmp = path.with_extension(format!("tmp{:x}", rand::random::<u64>()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        let written = file.write_all(raw).and_then(|()| file.sync_all());
        if let Err(e) = written.and_then(|()| fs::rename(&tmp, &path)) {
            let _ = fs::remove_file(&tmp);
            return Err(e).context("saving a mail");
        }
        Ok(name)
    }

    fn raw_path(&self, name: &str) -> Result<PathBuf> {
        if name.len() != 64 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("invalid message file name");
        }
        Ok(self.raw_dir.join(&name[..2]).join(format!("{name}.eml")))
    }

    /// Downloaded mails of a folder in UID order.
    pub fn mails(&self, folder: i64) -> Result<Vec<StoredMail>> {
        let db = self.db();
        let mut query = db.prepare_cached(
            "SELECT uid, internal_date, size, read, flagged, replied, forwarded, raw FROM messages
             WHERE folder = ? AND gone = 0 AND uid IS NOT NULL ORDER BY uid",
        )?;
        let rows = query.query_map([folder], |r| {
            Ok(StoredMail {
                uid: r.get(0)?,
                internal_date: r.get(1)?,
                size: r.get(2)?,
                flags: Flags {
                    read: r.get(3)?,
                    flagged: r.get(4)?,
                    replied: r.get(5)?,
                    forwarded: r.get(6)?,
                },
                raw: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn read_raw(&self, name: &str) -> Result<Vec<u8>> {
        fs::read(self.raw_path(name)?).context("reading a stored mail")
    }

    /// Reads just the header, up to and including the empty line that ends it.
    pub fn read_header(&self, name: &str) -> Result<Vec<u8>> {
        let mut file = fs::File::open(self.raw_path(name)?).context("reading a stored mail")?;
        let mut data = Vec::new();
        loop {
            let read = (&mut file).take(16 * 1024).read_to_end(&mut data)?;
            let end = crate::imap::mime::header_end(&data);
            if end < data.len() || read == 0 {
                data.truncate(end);
                return Ok(data);
            }
        }
    }
}

/// Links a message file to every listed copy of a mail and gives out their UIDs.
fn attach(tx: &Transaction, remote_id: &str, raw: &str, size: i64) -> Result<()> {
    let folders: Vec<i64> = tx
        .prepare_cached(
            "SELECT folder FROM messages WHERE remote_id = ? AND gone = 0 AND uid IS NULL",
        )?
        .query_map([remote_id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for folder in folders {
        tx.execute(
            "UPDATE messages SET raw = ?1, size = ?2,
                uid = (SELECT uid_next FROM folders WHERE key = ?3)
             WHERE folder = ?3 AND remote_id = ?4",
            params![raw, size, folder, remote_id],
        )?;
        tx.execute(
            "UPDATE folders SET uid_next = uid_next + 1 WHERE key = ?",
            [folder],
        )?;
    }
    Ok(())
}

fn private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("creating {}", path.display()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    pub struct TempDir(pub PathBuf);

    impl TempDir {
        pub fn new() -> Self {
            Self(std::env::temp_dir().join(format!("mcb-store-{:x}", rand::random::<u64>())))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub fn folder(id: &str, name: &str, kind: &str) -> Folder {
        Folder {
            id: id.into(),
            path: vec![name.into()],
            kind: kind.into(),
            total: 0,
            unread: 0,
        }
    }

    pub fn mail(id: &str, date: i64) -> Mail {
        Mail {
            id: id.into(),
            internal_date: date,
            size: 1,
            read: false,
            flagged: false,
            replied: false,
            forwarded: false,
            subject: String::new(),
        }
    }

    fn setup() -> (TempDir, Store, i64, i64) {
        let dir = TempDir::new();
        let store = Store::open(&dir.0).unwrap();
        store
            .update_folders(&[folder("i", "Inbox", "INBOX"), folder("t", "Trash", "TRASH")])
            .unwrap();
        let (inbox, trash) = (
            store.folder_key("i").unwrap(),
            store.folder_key("t").unwrap(),
        );
        (dir, store, inbox, trash)
    }

    fn uids(store: &Store, folder: i64) -> Vec<u32> {
        store.mails(folder).unwrap().iter().map(|m| m.uid).collect()
    }

    #[test]
    fn uids_survive_a_restart_and_are_never_reused() {
        let (dir, store, inbox, _) = setup();
        store
            .update_mails(inbox, &[mail("a", 1), mail("b", 2)])
            .unwrap();
        assert!(uids(&store, inbox).is_empty(), "invisible until downloaded");
        assert_eq!(
            store.missing(10).unwrap(),
            (vec!["b".into(), "a".into()], 2)
        );
        store.save_raw("b", b"B: 1\r\n\r\nb").unwrap();
        store.save_raw("a", b"A: 1\r\n\r\na").unwrap();
        assert_eq!(uids(&store, inbox), [1, 2]);

        store
            .remove_unlisted(inbox, &HashSet::from(["b".to_string()]), i64::MIN)
            .unwrap();
        assert_eq!(uids(&store, inbox), [1]);
        let validity = store.folders().unwrap()[0].uid_validity;
        drop(store);

        let store = Store::open(&dir.0).unwrap();
        store
            .update_mails(inbox, &[mail("a", 1), mail("c", 3)])
            .unwrap();
        store.save_raw("c", b"C: 1\r\n\r\nc").unwrap();
        assert_eq!(
            uids(&store, inbox),
            [1, 3, 4],
            "the returning mail got a new UID"
        );
        let after = &store.folders().unwrap()[0];
        assert_eq!((after.uid_validity, after.uid_next), (validity, 5));
        assert_eq!(
            store.missing(10).unwrap().1,
            0,
            "nothing is downloaded twice"
        );
    }

    #[test]
    fn moved_mails_reuse_the_download_and_the_file_stays() {
        let (_dir, store, inbox, trash) = setup();
        store.update_mails(inbox, &[mail("a", 1)]).unwrap();
        store.save_raw("a", b"A: 1\r\n\r\nbody").unwrap();
        let raw = store.mails(inbox).unwrap()[0].raw.clone();
        store
            .remove_unlisted(inbox, &HashSet::new(), i64::MIN)
            .unwrap();
        store.update_mails(trash, &[mail("a", 1)]).unwrap();
        assert_eq!(uids(&store, trash), [1]);
        assert_eq!(store.missing(10).unwrap().1, 0);
        store
            .remove_unlisted(trash, &HashSet::new(), i64::MIN)
            .unwrap();
        assert_eq!(store.read_raw(&raw).unwrap(), b"A: 1\r\n\r\nbody");
        assert_eq!(store.read_header(&raw).unwrap(), b"A: 1\r\n\r\n");
    }

    #[test]
    fn a_partial_listing_only_proves_newer_mails_gone() {
        let (_dir, store, inbox, _) = setup();
        store
            .update_mails(
                inbox,
                &[mail("a", 1), mail("b", 2), mail("c", 3), mail("d", 4)],
            )
            .unwrap();
        // The first page had only "d" and "b"; "b" and "a" have not been passed yet.
        let listed = HashSet::from(["d".to_string(), "b".to_string()]);
        assert_eq!(store.remove_unlisted(inbox, &listed, 2).unwrap(), 1);
        assert_eq!(store.counts(inbox).unwrap().0, 3);
    }

    #[test]
    fn opens_a_database_from_before_listed_at() {
        let (dir, store, inbox, _) = setup();
        store.update_mails(inbox, &[mail("a", 1)]).unwrap();
        store.save_raw("a", b"x").unwrap();
        store
            .db()
            .execute_batch("ALTER TABLE folders DROP COLUMN listed_at")
            .unwrap();
        drop(store);
        let store = Store::open(&dir.0).unwrap();
        assert_eq!(
            (store.listed_at(inbox).unwrap(), uids(&store, inbox)),
            (0, vec![1])
        );
        store.set_listed_at(inbox, 7).unwrap();
        drop(store);
        assert_eq!(Store::open(&dir.0).unwrap().listed_at(inbox).unwrap(), 7);
    }

    #[test]
    fn reports_only_real_changes() {
        let (_dir, store, inbox, _) = setup();
        let mut m = mail("a", 1);
        assert_eq!(
            store.update_mails(inbox, std::slice::from_ref(&m)).unwrap(),
            1
        );
        assert_eq!(
            store.update_mails(inbox, std::slice::from_ref(&m)).unwrap(),
            0
        );
        assert_eq!(store.counts(inbox).unwrap(), (1, 1));
        m.read = true;
        assert_eq!(store.update_mails(inbox, &[m]).unwrap(), 1);
        assert_eq!(store.counts(inbox).unwrap(), (1, 0));
    }

    #[test]
    fn folders_are_hidden_but_an_empty_answer_is_ignored() {
        let (_dir, store, _, _) = setup();
        assert!(store.update_folders(&[]).is_err());
        assert_eq!(store.folders().unwrap().len(), 2);
        assert!(
            store
                .update_folders(&[folder("i", "Inbox", "INBOX")])
                .unwrap()
        );
        assert!(
            !store
                .update_folders(&[folder("i", "Inbox", "INBOX")])
                .unwrap()
        );
        assert_eq!(store.folders().unwrap().len(), 1);
    }

    #[test]
    fn gives_up_on_a_mail_that_keeps_failing() {
        let (_dir, store, inbox, _) = setup();
        store
            .update_mails(inbox, &[mail("bad", 9), mail("ok", 1)])
            .unwrap();
        store.note_failure("bad").unwrap();
        assert_eq!(store.missing(1).unwrap().0, ["ok"], "others go first");
        (1..MAX_ATTEMPTS).for_each(|_| store.note_failure("bad").unwrap());
        assert_eq!(store.missing(9).unwrap(), (vec!["ok".into()], 1));
    }

    #[test]
    fn files_are_private_and_names_are_checked() {
        let (dir, store, inbox, _) = setup();
        store.update_mails(inbox, &[mail("a", 1)]).unwrap();
        store.save_raw("a", b"x").unwrap();
        let raw = store.mails(inbox).unwrap()[0].raw.clone();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&store.raw_path(&raw).unwrap()), 0o600);
        assert_eq!(mode(&dir.0.join("mail.db")), 0o600);
        assert_eq!(mode(&dir.0), 0o700);
        assert!(store.read_raw("../../etc/passwd").is_err());
    }
}
