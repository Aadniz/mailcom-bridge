//! Ties the account, the local store and syncing together.

use std::sync::{Arc, Mutex};

use anyhow::Result;
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, timeout, timeout_at};
use tracing::info;

use crate::api::{Client, Endpoints};
use crate::credentials::AuthFile;
use crate::store::Store;
use crate::sync::{Options, Syncer};

/// See [`Bridge::connect`].
pub struct Connected {
    clients: watch::Sender<usize>,
    since: Instant,
}

impl Drop for Connected {
    fn drop(&mut self) {
        self.clients.send_modify(|n| *n -= 1);
    }
}

pub struct Bridge {
    auth: AuthFile,
    endpoints: Endpoints,
    pub options: Options,
    pub store: Arc<Store>,
    changes: watch::Sender<u64>,
    clients: watch::Sender<usize>,
    folders_due: watch::Sender<bool>,
    syncer: Mutex<Option<Arc<Syncer>>>,
}

impl Bridge {
    pub fn new(auth: AuthFile, store: Store, endpoints: Endpoints, options: Options) -> Self {
        Self {
            auth,
            endpoints,
            options,
            store: Arc::new(store),
            changes: watch::Sender::new(0),
            clients: watch::Sender::new(0),
            folders_due: watch::Sender::new(true),
            syncer: Mutex::default(),
        }
    }

    /// The address whose mail this is.
    pub fn account(&self) -> &str {
        &self.auth.username
    }

    pub fn log_in(&self, username: &str, bridge_password: &str) -> bool {
        username.eq_ignore_ascii_case(&self.auth.username) && self.unlock(bridge_password)
    }

    /// Checks the bridge password. The first time it is right, syncing starts,
    /// because only then can the mail.com password be decrypted.
    pub fn unlock(&self, bridge_password: &str) -> bool {
        let Some(password) = self.auth.unlock(bridge_password) else {
            return false;
        };
        let mut current = self.syncer.lock().unwrap_or_else(|e| e.into_inner());
        if current.is_none() {
            info!("starting to sync");
            let client = Client::new(self.endpoints.clone(), self.auth.username.clone(), password);
            let syncer = Arc::new(Syncer {
                client,
                store: self.store.clone(),
                changes: self.changes.clone(),
                clients: self.clients.subscribe(),
                folders_due: self.folders_due.clone(),
                downloads: Notify::new(),
                options: self.options.clone(),
                turn: Default::default(),
                downloading: Default::default(),
                writes: Default::default(),
                written: Default::default(),
                sent: Default::default(),
            });
            *current = Some(syncer.clone());
            tokio::spawn(async move { syncer.run().await });
        }
        true
    }

    /// What talks to mail.com, once a client has logged in.
    pub fn syncer(&self) -> Option<Arc<Syncer>> {
        let current = self.syncer.lock().unwrap_or_else(|e| e.into_inner());
        current.clone()
    }

    /// Counts a mail client as connected for as long as the result is kept.
    pub fn connect(&self) -> Connected {
        self.clients.send_modify(|n| *n += 1);
        Connected {
            clients: self.clients.clone(),
            since: Instant::now(),
        }
    }

    /// Waits until the folders are known, which takes a moment on the first start.
    /// Clients delete their local folders when they are missing from a listing,
    /// so nothing may be said about folders before that.
    pub async fn folders_known(&self) -> Result<bool> {
        let mut changes = self.changes();
        let known = async {
            while self.store.folders()?.is_empty() {
                changes.changed().await?;
            }
            Ok(())
        };
        match timeout(self.options.folder_wait, known).await {
            Ok(result) => result.map(|()| true),
            Err(_) => Ok(false),
        }
    }

    /// Waits for the folder list if it is being refreshed, but not for long. Clients
    /// may ask for it only once, right after logging in, and nothing was refreshed
    /// while no client was connected.
    pub async fn folders_refreshed(&self, client: &Connected) {
        let deadline = client.since + self.options.refresh_wait;
        let mut due = self.folders_due.subscribe();
        let _ = timeout_at(deadline, due.wait_for(|due| !due)).await;
    }

    /// Changes whenever the store has.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
}
