//! Sending mail and saving drafts.

use std::sync::PoisonError;
use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use tokio::time::sleep;
use tracing::{info, warn};

use crate::api::{ApiError, Mail, Original, SendError};
use crate::compose::Composed;
use crate::store::StoredFolder;
use crate::sync::Syncer;

/// Differences between the clocks of this computer and mail.com that do not matter.
const CLOCK_TOLERANCE: Duration = Duration::from_secs(2 * 60);
/// How many sent mails to remember, in case the client wants to store copies.
const REMEMBERED: usize = 20;

/// A mail that has been sent.
pub struct Sent {
    message_id: String,
    subject: String,
    /// Milliseconds since the Unix epoch.
    at: i64,
}

impl Syncer {
    /// Sends a mail once. There is no second attempt, whatever goes wrong.
    pub async fn send_mail(&self, composed: Composed) -> Result<(), SendError> {
        let Composed {
            mut mail,
            message_id,
            answers,
            forwards,
        } = composed;
        mail.original = Original {
            reply: self.original(answers).await,
            forward: self.original(forwards).await,
        };
        let at = Utc::now().timestamp_millis();
        let result = self.client.send_mail(&mail).await;
        if let Err(e @ SendError::Unclear(_)) = &result {
            warn!("{e}");
        }
        // Also when it is unclear, because the copy would show that it was sent.
        if let Some(message_id) = message_id
            && !matches!(result, Err(SendError::NotSent(_)))
        {
            let mut sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
            let subject = mail.mail_header.subject;
            sent.push(Sent {
                message_id,
                subject,
                at,
            });
            let excess = sent.len().saturating_sub(REMEMBERED);
            sent.drain(..excess);
        }
        result?;
        info!("mail.com accepted a mail");
        let Original { reply, forward } = mail.original;
        for (id, replied) in [(reply, true), (forward, false)] {
            if let Some(id) = id {
                if let Err(e) = self.store.mark_used(&id, replied, !replied) {
                    warn!("marking an answered mail: {e:#}");
                }
                self.changed();
            }
        }
        Ok(())
    }

    /// mail.com's id for the mail with this Message-ID.
    async fn original(&self, message_id: Option<String>) -> Option<String> {
        let message_id = message_id?;
        let store = self.store.clone();
        let search = tokio::task::spawn_blocking(move || store.find_message(&message_id));
        match search.await {
            Ok(Ok(id)) => id,
            Ok(Err(e)) => {
                warn!("looking for the original of a reply: {e:#}");
                None
            }
            Err(_) => None,
        }
    }

    /// Saves a draft on mail.com and returns the UID of what became of it.
    pub async fn save_draft(&self, drafts: &StoredFolder, composed: Composed) -> Result<u32> {
        let _turn = self.turn.lock().await;
        let id = self.client.create_draft(&composed.mail).await?;
        self.wrote(&[drafts.key]);
        let mail = Mail {
            id,
            internal_date: Utc::now().timestamp_millis(),
            // Known once it is downloaded.
            size: 0,
            read: true,
            flagged: false,
            replied: false,
            forwarded: false,
            subject: composed.mail.mail_header.subject,
        };
        self.keep(drafts, &mail).await
    }

    /// Finds mail.com's own copy of a mail that was just sent, and returns its UID.
    pub async fn sent_copy(&self, folder: &StoredFolder, message_id: &str) -> Result<Option<u32>> {
        let known = {
            let sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
            let sent = sent.iter().rev().find(|s| s.message_id == message_id);
            sent.map(|s| (s.subject.clone(), s.at))
        };
        let Some((subject, at)) = known else {
            return Ok(None);
        };
        let same = |a: &str, b: &str| a.split_whitespace().eq(b.split_whitespace());
        let earliest = at - CLOCK_TOLERANCE.as_millis() as i64;
        for attempt in 1..=3 {
            sleep(self.options.sent_wait * attempt).await;
            let _turn = self.turn.lock().await;
            let page = self.client.mails(&folder.remote_id, 0, 20).await?;
            let copy = page
                .mails
                .into_iter()
                .find(|m| same(&m.subject, &subject) && m.internal_date >= earliest);
            let Some(copy) = copy else {
                continue;
            };
            self.wrote(&[folder.key]);
            return self.keep(folder, &copy).await.map(Some);
        }
        Ok(None)
    }

    /// Stores a mail that is new on mail.com and returns its UID.
    async fn keep(&self, folder: &StoredFolder, mail: &Mail) -> Result<u32> {
        self.store
            .update_mails(folder.key, std::slice::from_ref(mail))?;
        self.download(&mail.id).await?;
        let uid = self.store.uid(folder.key, &mail.id)?;
        uid.ok_or_else(|| ApiError::Unexpected("a saved mail is gone again".into()).into())
    }
}
