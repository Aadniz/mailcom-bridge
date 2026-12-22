//! Keeps the local store up to date with mail.com, gently.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::Utc;
use tokio::sync::{Notify, watch};
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

use crate::api::{ApiError, Client, Folder};
use crate::outgoing::Sent;
use crate::store::Store;

#[derive(Clone, Debug)]
pub struct Options {
    /// Roughly how often to look for changes while a mail client is connected.
    /// For comparison: an open mail.com tab sends a request every minute.
    pub poll: Duration,
    /// How often to list the newest mails of every folder, for changes that counts do
    /// not show: a star, or one mail arriving while another one leaves.
    pub recent_scan: Duration,
    /// How often to list every folder completely, for such changes to older mails.
    pub full_scan: Duration,
    /// Roughly how long to pause before each list page and each download.
    pub pause: Duration,
    pub page_size: usize,
    /// First waiting time after an error; doubles up to an hour.
    pub backoff: Duration,
    /// How long mail clients are kept waiting for the first folder list. Must be
    /// shorter than the time after which they give up (100 seconds in Thunderbird).
    pub folder_wait: Duration,
    /// How long after logging in a mail client is kept waiting for a folder list that
    /// is being refreshed, before it gets the one from last time.
    pub refresh_wait: Duration,
    /// While more mail is on its way, tell clients about it only this often.
    pub announce: Duration,
    /// How long to wait before looking for mail.com's copy of a sent mail. Doubled
    /// and tripled for a second and third look.
    pub sent_wait: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(2 * 60),
            recent_scan: Duration::from_secs(24 * 60 * 60),
            full_scan: Duration::from_secs(7 * 24 * 60 * 60),
            pause: Duration::from_millis(1500),
            page_size: 100,
            backoff: Duration::from_secs(10),
            folder_wait: Duration::from_secs(60),
            refresh_wait: Duration::from_secs(10),
            announce: Duration::from_secs(10 * 60),
            sent_wait: Duration::from_secs(2),
        }
    }
}

/// Spreads requests out instead of sending them at a fixed beat.
pub fn about(duration: Duration) -> Duration {
    duration.mul_f64(rand::random_range(0.7..1.3))
}

/// Number of mails, and how many of them are unread.
type Counts = (u64, u64);

#[derive(Debug, thiserror::Error)]
pub(crate) enum SyncError {
    #[error(transparent)]
    Api(#[from] ApiError),
    #[error("local store: {0:#}")]
    Store(#[from] anyhow::Error),
}

impl SyncError {
    /// Trying again cannot help until the user does something.
    fn is_final(&self) -> bool {
        matches!(self, Self::Api(e) if e.final_copy().is_some())
    }

    /// The problem is with one mail rather than with the connection.
    fn is_about_one_mail(&self) -> bool {
        match self {
            Self::Api(ApiError::Status { status, .. }) => (400..500).contains(status),
            Self::Api(ApiError::Unexpected(_)) => true,
            _ => false,
        }
    }
}

pub struct Syncer {
    pub client: Client,
    pub store: Arc<Store>,
    pub changes: watch::Sender<u64>,
    /// Number of mail clients that are logged in.
    pub clients: watch::Receiver<usize>,
    /// Whether the folder list is due to be asked for again.
    pub folders_due: watch::Sender<bool>,
    pub downloads: Notify,
    pub options: Options,
    /// Held during every request that lists or changes mails, until its result is
    /// stored, so that an old listing can never undo a newer change.
    pub turn: tokio::sync::Mutex<()>,
    /// Held during a download, so that no mail is downloaded twice at the same time.
    pub downloading: tokio::sync::Mutex<()>,
    /// How many changes have been sent to mail.com.
    pub writes: AtomicU64,
    /// Folders that we changed since the last look at the counts.
    pub written: Mutex<HashSet<i64>>,
    /// The last mails sent.
    pub sent: Mutex<Vec<Sent>>,
}

impl Syncer {
    /// Runs until the password or the two-factor code is rejected.
    pub async fn run(&self) {
        tokio::join!(self.scan_loop(), self.download_loop());
        error!("syncing has stopped; run `mailcom-bridge auth --replace` and restart");
    }

    pub fn changed(&self) {
        self.changes.send_modify(|n| *n += 1);
    }

    async fn scan_loop(&self) {
        let mut clients = self.clients.clone();
        let mut seen = HashMap::new();
        let mut failures = 0;
        loop {
            let wait = match self.scan(&mut seen).await {
                Ok(()) => {
                    failures = 0;
                    about(self.options.poll)
                }
                Err(e) => {
                    warn!("checking for new mail: {e}");
                    if e.is_final() {
                        return;
                    }
                    failures += 1;
                    self.wait(&e, failures).max(self.options.poll)
                }
            };
            sleep(wait).await;
            self.folders_due.send_replace(true);
            // Nobody is reading mail, so there is no reason to ask for any.
            if clients.wait_for(|&n| n > 0).await.is_err() {
                return;
            }
        }
    }

    /// Asks for the folder counts, and lists only the folders where they changed.
    /// `seen` has the counts at the last listing, and when that was.
    async fn scan(&self, seen: &mut HashMap<String, (Counts, i64)>) -> Result<(), SyncError> {
        let turn = self.turn.lock().await;
        let folders = self.client.folders().await?;
        if self.store.update_folders(&folders)? {
            self.changed();
        }
        let writes = self.writes.load(Ordering::Relaxed);
        let written =
            std::mem::take(&mut *self.written.lock().unwrap_or_else(PoisonError::into_inner));
        drop(turn);
        self.folders_due.send_replace(false);
        for folder in &folders {
            let key = self.store.folder_key(&folder.id)?;
            let counts = (folder.total, folder.unread);
            let now = Utc::now().timestamp_millis();
            let due = |last: i64, every: Duration| now - last >= every.as_millis() as i64;
            let full = due(self.store.listed_at(key)?, self.options.full_scan);
            let known = match seen.get_mut(&folder.id) {
                Some((then, at)) if !due(*at, self.options.recent_scan) => {
                    // Our own changes are already in the store and need no listing.
                    if written.contains(&key) && self.store.counts(key)? == counts {
                        *then = counts;
                    }
                    *then == counts
                }
                _ => false,
            };
            let empty = folder.total == 0 && self.store.counts(key)? == counts;
            if !full && (known || empty) {
                continue;
            }
            if self.scan_folder(folder, key, full, writes).await? {
                seen.insert(folder.id.clone(), (counts, now));
            }
        }
        Ok(())
    }

    /// Lists a folder, newest first. Unless `full`, stops as soon as everything
    /// adds up, which is usually after the first page. Returns false if it stopped
    /// because a change since the counts were taken means that nothing will add up.
    async fn scan_folder(
        &self,
        folder: &Folder,
        key: i64,
        full: bool,
        writes: u64,
    ) -> Result<bool, SyncError> {
        let mut listed = HashSet::new();
        let mut totals = HashSet::from([folder.total]);
        let (mut offset, mut oldest, mut sorted) = (0, i64::MAX, true);
        loop {
            sleep(about(self.options.pause)).await;
            let _turn = self.turn.lock().await;
            if !full && self.writes.load(Ordering::Relaxed) != writes {
                return Ok(false);
            }
            let page = self
                .client
                .mails(&folder.id, offset, self.options.page_size)
                .await?;
            totals.insert(page.total);
            offset += page.mails.len();
            for mail in &page.mails {
                sorted &= mail.internal_date <= oldest;
                oldest = mail.internal_date;
            }
            let done = page.mails.is_empty() || offset as u64 >= page.total;
            let changed = self.store.update_mails(key, &page.mails)?;
            listed.extend(page.mails.into_iter().map(|m| m.id));

            // Mail arriving or leaving meanwhile shifts the pages, so a mail is
            // only known to be gone if the total stayed the same. Before the end,
            // that can be said of mails newer than the oldest one listed so far.
            let steady = totals.len() == 1;
            let removed = if done && steady && listed.len() as u64 == page.total {
                self.store.remove_unlisted(key, &listed, i64::MIN)?
            } else if !done && steady && sorted {
                self.store.remove_unlisted(key, &listed, oldest)?
            } else {
                0
            };
            if changed + removed > 0 {
                debug!(
                    "{}: {changed} mails changed, {removed} are gone",
                    folder.kind
                );
                self.changed();
                self.downloads.notify_one();
            }
            if done {
                break;
            }
            if !full && self.store.counts(key)? == (page.total, folder.unread) {
                return Ok(true);
            }
        }
        self.store
            .set_listed_at(key, Utc::now().timestamp_millis())?;
        Ok(true)
    }

    async fn download_loop(&self) {
        let mut failures = 0;
        let mut done = 0;
        loop {
            match self.download_some(&mut done).await {
                Ok(0) => {
                    failures = 0;
                    self.downloads.notified().await;
                }
                Ok(_) => failures = 0,
                Err(e) => {
                    warn!("downloading mail: {e}");
                    if e.is_final() {
                        return;
                    }
                    failures += 1;
                    sleep(self.wait(&e, failures)).await;
                }
            }
        }
    }

    /// Downloads a listed mail, unless that has happened already.
    pub(crate) async fn download(&self, id: &str) -> Result<(), SyncError> {
        let _one_at_a_time = self.downloading.lock().await;
        if !self.store.is_downloaded(id)? {
            let raw = self.client.raw_mail(id).await?;
            self.store.save_raw(id, &raw)?;
            self.changed();
        }
        Ok(())
    }

    /// Downloads a few mails, one after the other, and returns how many it tried.
    /// Stops at the first error that is not about a single mail, or when nothing works.
    async fn download_some(&self, done: &mut usize) -> Result<usize, SyncError> {
        let (ids, left) = self.store.missing(20)?;
        if ids.is_empty() {
            return Ok(0);
        }
        if *done == 0 {
            info!("{left} mails to download");
        }
        let mut failed_in_a_row = 0;
        for id in &ids {
            sleep(about(self.options.pause)).await;
            match self.download(id).await {
                Ok(()) => {
                    failed_in_a_row = 0;
                    *done += 1;
                    if done.is_multiple_of(50) {
                        let left = self.store.missing(0)?.1;
                        info!("downloaded {done} of {} mails", *done + left);
                    }
                }
                Err(e) if e.is_about_one_mail() => {
                    self.store.note_failure(id)?;
                    failed_in_a_row += 1;
                    if failed_in_a_row >= 3 {
                        return Err(e);
                    }
                    warn!("skipping one mail for now: {e}");
                }
                Err(e) => return Err(e),
            }
        }
        if self.store.missing(0)?.1 == 0 {
            info!("all mails are downloaded");
            *done = 0;
        }
        Ok(ids.len())
    }

    fn wait(&self, error: &SyncError, failures: u32) -> Duration {
        let hour = Duration::from_secs(3600);
        let backoff = self
            .options
            .backoff
            .saturating_mul(1 << failures.min(12))
            .min(hour);
        match error {
            SyncError::Api(ApiError::RateLimited(Some(asked))) => backoff.max(*asked),
            _ => backoff,
        }
    }
}
