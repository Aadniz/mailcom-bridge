//! A small SMTP server that hands outgoing mail to mail.com.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::{sleep, timeout};
use tracing::{debug, info, warn};

use crate::api::{ApiError, SendError};
use crate::bridge::Bridge;
use crate::compose::compose;
use crate::imap::plain_login;

/// Larger than what mail.com accepts, whose own refusal says more.
pub const MAX_MESSAGE: usize = 100 * 1024 * 1024;
const MAX_LINE: u64 = 16 * 1024;
const MAX_RECIPIENTS: usize = 100;
const MAX_CONNECTIONS: usize = 16;
const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub async fn serve(listener: TcpListener, bridge: Arc<Bridge>) -> io::Result<()> {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let slot = slots.clone().acquire_owned().await.expect("never closed");
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                warn!("accepting a connection: {e}");
                sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let bridge = bridge.clone();
        tokio::spawn(async move {
            let session = Session {
                stream: BufReader::new(stream),
                bridge,
                logged_in: false,
                failed_logins: 0,
                sender: None,
                recipients: Vec::new(),
            };
            if let Err(e) = session.run().await {
                debug!("SMTP connection ended: {e:#}");
            }
            drop(slot);
        });
    }
}

struct Session {
    stream: BufReader<TcpStream>,
    bridge: Arc<Bridge>,
    logged_in: bool,
    failed_logins: u32,
    sender: Option<String>,
    recipients: Vec<String>,
}

impl Session {
    async fn run(mut self) -> Result<()> {
        self.reply("220 localhost mail.com bridge ready").await?;
        while let Some(line) = self.read_line().await? {
            let (verb, rest) = line.split_once(' ').unwrap_or((&line, ""));
            let rest = rest.trim();
            let answer = match verb.to_ascii_uppercase().as_str() {
                "EHLO" => {
                    self.forget_mail();
                    format!(
                        "250-localhost\r\n250-SIZE {MAX_MESSAGE}\r\n250-8BITMIME\r\n250 AUTH PLAIN"
                    )
                }
                "HELO" => {
                    self.forget_mail();
                    "250 localhost".into()
                }
                "NOOP" => "250 OK".into(),
                "RSET" => {
                    self.forget_mail();
                    "250 OK".into()
                }
                "QUIT" => {
                    self.reply("221 Goodbye").await?;
                    return Ok(());
                }
                "AUTH" if self.logged_in => "503 Already logged in".into(),
                "AUTH" => self.log_in(rest).await?,
                "MAIL" | "RCPT" | "DATA" if !self.logged_in => "530 Log in first".into(),
                "MAIL" => self.set_sender(rest),
                "RCPT" => self.add_recipient(rest),
                "DATA" if self.recipients.is_empty() => "503 No recipients yet".into(),
                "DATA" => {
                    self.reply("354 Send the mail, then a line with only a dot")
                        .await?;
                    let answer = match self.read_mail().await? {
                        Some(raw) => self.send(&raw).await,
                        None => "552 The mail is too large".into(),
                    };
                    self.forget_mail();
                    answer
                }
                _ => "502 Command not supported".into(),
            };
            self.reply(&answer).await?;
            if self.failed_logins >= 3 {
                return Ok(());
            }
        }
        Ok(())
    }

    fn forget_mail(&mut self) {
        self.sender = None;
        self.recipients.clear();
    }

    async fn reply(&mut self, text: &str) -> Result<()> {
        let text = format!("{text}\r\n");
        Ok(self.stream.write_all(text.as_bytes()).await?)
    }

    async fn read_line(&mut self) -> Result<Option<String>> {
        let mut line = Vec::new();
        let mut limited = (&mut self.stream).take(MAX_LINE);
        timeout(IDLE_TIMEOUT, limited.read_until(b'\n', &mut line)).await??;
        if line.is_empty() {
            return Ok(None);
        }
        if !line.ends_with(b"\n") {
            bail!("cut off or overlong command");
        }
        Ok(Some(String::from_utf8_lossy(&line).trim_end().to_owned()))
    }

    async fn log_in(&mut self, rest: &str) -> Result<String> {
        let (mechanism, response) = rest.split_once(' ').unwrap_or((rest, ""));
        if !mechanism.eq_ignore_ascii_case("PLAIN") {
            return Ok("504 Only PLAIN is supported".into());
        }
        let response = if response.is_empty() {
            self.reply("334 ").await?;
            let Some(line) = self.read_line().await? else {
                bail!("closed while logging in");
            };
            line
        } else {
            response.to_owned()
        };
        let login = STANDARD.decode(response.trim()).ok();
        let Some((username, password)) = login.as_deref().and_then(plain_login) else {
            return Ok("501 Invalid or cancelled login".into());
        };
        if self.bridge.log_in(&username, &password) {
            self.logged_in = true;
            return Ok("235 Logged in".into());
        }
        self.failed_logins += 1;
        info!("a mail client used a wrong address or bridge password for sending");
        sleep(Duration::from_secs(1)).await;
        Ok("535 Wrong address or bridge password".into())
    }

    fn set_sender(&mut self, rest: &str) -> String {
        let Some(sender) = path(rest, "FROM:") else {
            return "501 Expected FROM:<address>".into();
        };
        let account = self.bridge.account();
        if !sender.eq_ignore_ascii_case(account) {
            return format!("553 mail.com only sends mail from {account}");
        }
        self.forget_mail();
        self.sender = Some(sender);
        "250 OK".into()
    }

    fn add_recipient(&mut self, rest: &str) -> String {
        if self.sender.is_none() {
            return "503 No sender yet".into();
        }
        match path(rest, "TO:").filter(|a| !a.is_empty()) {
            None => "501 Expected TO:<address>".into(),
            Some(_) if self.recipients.len() >= MAX_RECIPIENTS => "452 Too many recipients".into(),
            Some(address) => {
                self.recipients.push(address);
                "250 OK".into()
            }
        }
    }

    /// Reads up to the final dot. Returns `None` if the mail is too large.
    async fn read_mail(&mut self) -> Result<Option<Vec<u8>>> {
        let mut mail = Vec::new();
        let mut line = Vec::new();
        let (mut too_large, mut line_start) = (false, true);
        loop {
            line.clear();
            let mut limited = (&mut self.stream).take(64 * 1024);
            timeout(IDLE_TIMEOUT, limited.read_until(b'\n', &mut line)).await??;
            if line.is_empty() {
                bail!("closed in the middle of a mail");
            }
            // Only a dot between two complete line ends counts, never "\n.\n".
            if line_start && line == b".\r\n" {
                return Ok((!too_large).then_some(mail));
            }
            let text = match line.strip_prefix(b".") {
                Some(rest) if line_start => rest,
                _ => &line[..],
            };
            too_large |= mail.len() + text.len() > MAX_MESSAGE;
            if !too_large {
                mail.extend_from_slice(text);
            }
            line_start = line.ends_with(b"\r\n");
        }
    }

    async fn send(&self, raw: &[u8]) -> String {
        let composed = match compose(raw, self.bridge.account(), Some(&self.recipients)) {
            Ok(composed) => composed,
            Err(e) => return format!("554 {}", one_line(&e.to_string())),
        };
        let Some(syncer) = self.bridge.syncer() else {
            return "451 Not connected to mail.com yet".into();
        };
        match syncer.send_mail(composed).await {
            Ok(()) => "250 Sent through mail.com".into(),
            // A temporary error may make a client try again by itself, so it is only
            // given when the mail was certainly not sent.
            Err(SendError::NotSent(e)) => {
                let temporary = matches!(
                    e,
                    ApiError::Network(_)
                        | ApiError::RateLimited(_)
                        | ApiError::LoginThrottled
                        | ApiError::SessionExpired
                );
                let code = if temporary { 451 } else { 554 };
                format!("{code} {}", one_line(&SendError::NotSent(e).to_string()))
            }
            Err(e) => format!("554 {}", one_line(&e.to_string())),
        }
    }
}

/// The address in `FROM:<address> SIZE=123`.
fn path(text: &str, keyword: &str) -> Option<String> {
    let start = text.get(..keyword.len())?;
    let rest = text[keyword.len()..].trim_start().strip_prefix('<')?;
    let (address, _) = rest.split_once('>')?;
    start
        .eq_ignore_ascii_case(keyword)
        .then(|| address.trim().to_owned())
}

/// Text that fits into one line of an SMTP or IMAP answer.
pub fn one_line(text: &str) -> String {
    let fits = |c: &char| c.is_ascii() && !c.is_ascii_control();
    text.chars().filter(fits).take(400).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_addresses() {
        let some = |s: &str| Some(s.to_owned());
        assert_eq!(path("FROM:<a@b.c> SIZE=5", "FROM:"), some("a@b.c"));
        assert_eq!(path("to: <a@b.c>", "TO:"), some("a@b.c"));
        assert_eq!(path("FROM:<>", "FROM:"), some(""));
        for bad in [
            "",
            "TO",
            "TO:a@b.c",
            "TO:<a@b.c",
            "FROM:<a@b.c>",
            "T\u{f6}:<a>",
        ] {
            assert_eq!(path(bad, "TO:"), None, "{bad}");
        }
    }
}
