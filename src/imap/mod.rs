//! An IMAP4rev1 server for the local store.

mod change;
mod fetch;
pub mod mime;
mod names;
mod search;

use std::collections::HashSet;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use imap_codec::CommandCodec;
use imap_codec::decode::{CommandDecodeError, Decoder};
use imap_codec::imap_types::auth::AuthMechanism;
use imap_codec::imap_types::command::{Command, CommandBody};
use imap_codec::imap_types::core::LiteralMode;
use imap_codec::imap_types::fetch::MessageDataItemName;
use imap_codec::imap_types::mailbox::{ListMailbox, Mailbox};
use imap_codec::imap_types::search::SearchKey;
use imap_codec::imap_types::sequence::SequenceSet;
use imap_codec::imap_types::status::StatusDataItemName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::{Instant, sleep, timeout};
use tracing::{debug, info, warn};

use crate::bridge::{Bridge, Connected};
use crate::store::StoredMail;
use names::NamedFolder;

const CAPABILITIES: &str =
    "IMAP4rev1 SASL-IR AUTH=PLAIN CHILDREN ID IDLE MOVE NAMESPACE SPECIAL-USE UIDPLUS UNSELECT";
const NOT_POSSIBLE: &str =
    "NO [CANNOT] This bridge cannot do that; please use the mail.com website";
const ONLY_DRAFTS: &str = "NO [CANNOT] mail.com can only store drafts, not mail from elsewhere";
const MAX_COMMAND: usize = 64 * 1024;
const MAX_LITERAL: u32 = 8 * 1024;
/// Limit for a mail that is being uploaded.
const MAX_UPLOAD: usize = crate::smtp::MAX_MESSAGE;
const MAX_CONNECTIONS: usize = 64;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(60);
const IDLE_TIMEOUT: Duration = Duration::from_secs(35 * 60);
/// How many mails to collect before showing the first ones in an empty folder.
const FIRST_ANNOUNCEMENT: usize = 25;
/// Collects bursts of changes, such as during a download.
const NOTIFY_DELAY: Duration = Duration::from_millis(500);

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
            let _ = stream.set_nodelay(true);
            if let Err(e) = Session::new(stream, bridge).run().await {
                debug!("connection ended: {e:#}");
            }
            drop(slot);
        });
    }
}

struct Selected {
    key: i64,
    /// mail.com's type of the folder.
    kind: String,
    writable: bool,
    /// What the client believes the folder contains, in sequence order.
    mails: Vec<StoredMail>,
    /// The highest UID that the client has been told about, and when.
    announced: u32,
    announced_at: Instant,
}

impl Selected {
    fn is_drafts(&self) -> bool {
        self.kind == "DRAFTS"
    }
}

struct Session {
    stream: TcpStream,
    bridge: Arc<Bridge>,
    input: Vec<u8>,
    out: Vec<u8>,
    logged_in: bool,
    connected: Option<Connected>,
    failed_logins: u32,
    selected: Option<Selected>,
}

enum Next {
    Continue,
    Close,
}

impl Session {
    fn new(stream: TcpStream, bridge: Arc<Bridge>) -> Self {
        Self {
            stream,
            bridge,
            input: Vec::new(),
            out: Vec::new(),
            logged_in: false,
            connected: None,
            failed_logins: 0,
            selected: None,
        }
    }

    async fn run(&mut self) -> Result<()> {
        self.line(&format!(
            "* OK [CAPABILITY {CAPABILITIES}] mail.com bridge ready"
        ));
        self.flush().await?;
        // How much input must have arrived before parsing makes sense again.
        let mut needed = 1;
        loop {
            while self.input.len() < needed {
                if !self.read().await? {
                    return Ok(());
                }
            }
            needed = self.input.len() + 1;
            if let Some((tag, rest)) = self.simple_command() {
                self.simple(&tag, &rest)?;
                self.flush().await?;
                needed = 1;
                continue;
            }
            let input = std::mem::take(&mut self.input);
            match CommandCodec::default().decode(&input) {
                Ok((rest, command)) => {
                    self.input = rest.to_vec();
                    needed = 1;
                    let next = self.command(command).await?;
                    self.flush().await?;
                    if matches!(next, Next::Close) {
                        self.stream.shutdown().await?;
                        return Ok(());
                    }
                }
                Err(CommandDecodeError::Incomplete) => {
                    let upload = self.logged_in && is_append(&input);
                    if input.len() > if upload { 2 * MAX_UPLOAD } else { MAX_COMMAND } {
                        self.line("* BYE Command too long");
                        return self.flush().await;
                    }
                    self.input = input;
                }
                Err(CommandDecodeError::LiteralFound { tag, length, mode }) => {
                    if mode == LiteralMode::NonSync {
                        // We never offer these, and the data would look like commands.
                        self.line("* BYE Non-synchronizing literals are not supported");
                        return self.flush().await;
                    }
                    let upload = self.logged_in && is_append(&input);
                    let (literal, command) = if upload {
                        (MAX_UPLOAD, MAX_UPLOAD)
                    } else {
                        (MAX_LITERAL as usize, MAX_COMMAND)
                    };
                    if length as usize > literal || input.len() > command {
                        self.line(&format!("{} NO [TOOBIG] Not accepted", tag.as_ref()));
                        needed = 1;
                    } else {
                        self.line("+ Go ahead");
                        needed = input.len() + length as usize;
                        self.input = input;
                    }
                    self.flush().await?;
                }
                Err(CommandDecodeError::Failed) => {
                    let Some(end) = input.iter().position(|&b| b == b'\n') else {
                        if input.len() > MAX_COMMAND {
                            return Ok(());
                        }
                        self.input = input;
                        continue;
                    };
                    self.input = input[end + 1..].to_vec();
                    needed = 1;
                    self.line(&format!(
                        "{} BAD Unknown or invalid command",
                        tag_of(&input)
                    ));
                    self.flush().await?;
                }
            }
        }
    }

    async fn read(&mut self) -> Result<bool> {
        let limit = if self.logged_in {
            IDLE_TIMEOUT
        } else {
            LOGIN_TIMEOUT
        };
        let mut chunk = [0; 16 * 1024];
        let Ok(read) = timeout(limit, self.stream.read(&mut chunk)).await else {
            self.line("* BYE Idle for too long");
            self.flush().await?;
            return Ok(false);
        };
        let read = read?;
        self.input.extend_from_slice(&chunk[..read]);
        Ok(read > 0)
    }

    async fn read_line(&mut self) -> Result<Option<String>> {
        loop {
            if let Some(end) = self.input.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.input.drain(..=end).collect();
                return Ok(Some(String::from_utf8_lossy(&line).trim().to_owned()));
            }
            if self.input.len() > MAX_COMMAND || !self.read().await? {
                return Ok(None);
            }
        }
    }

    fn line(&mut self, text: &str) {
        self.out.extend_from_slice(text.as_bytes());
        self.out.extend_from_slice(b"\r\n");
    }

    async fn flush(&mut self) -> Result<()> {
        self.stream.write_all(&self.out).await?;
        self.out.clear();
        Ok(())
    }

    /// Takes a complete ID, NAMESPACE or UID EXPUNGE command, which the parser does
    /// not know.
    fn simple_command(&mut self) -> Option<(String, String)> {
        let end = self.input.iter().position(|&b| b == b'\n')?;
        let mut words = self.input[..end].split(|b| b.is_ascii_whitespace()).skip(1);
        let mut word = words.next()?.to_ascii_uppercase();
        if word == b"UID" {
            word = words.next()?.to_ascii_uppercase();
            if word != b"EXPUNGE" {
                return None;
            }
        } else if !matches!(word.as_slice(), b"ID" | b"NAMESPACE") {
            return None;
        }
        let line: Vec<u8> = self.input.drain(..=end).collect();
        Some((tag_of(&line), String::from_utf8_lossy(&word).into_owned()))
    }

    fn simple(&mut self, tag: &str, word: &str) -> Result<()> {
        match word {
            "ID" => {
                self.line("* ID (\"name\" \"mailcom-bridge\")");
                self.line(&format!("{tag} OK ID completed"));
            }
            "EXPUNGE" if self.selected.is_some() => {
                self.update()?;
                self.line(&format!("{tag} OK EXPUNGE completed"));
            }
            "EXPUNGE" => self.line(&format!("{tag} BAD Select a folder first")),
            _ if self.logged_in => {
                self.line("* NAMESPACE ((\"\" \"/\")) NIL NIL");
                self.line(&format!("{tag} OK NAMESPACE completed"));
            }
            _ => self.line(&format!("{tag} NO Log in first")),
        }
        Ok(())
    }

    async fn command(&mut self, command: Command<'_>) -> Result<Next> {
        let tag = command.tag.as_ref().to_owned();
        let answer = match command.body {
            CommandBody::Capability => {
                self.line(&format!("* CAPABILITY {CAPABILITIES}"));
                "OK CAPABILITY completed".into()
            }
            CommandBody::Logout => {
                self.line("* BYE Goodbye");
                self.line(&format!("{tag} OK LOGOUT completed"));
                return Ok(Next::Close);
            }
            CommandBody::Noop => {
                self.update()?;
                "OK NOOP completed".into()
            }
            CommandBody::Login { .. } | CommandBody::Authenticate { .. } if self.logged_in => {
                "BAD Already logged in".into()
            }
            CommandBody::Login { username, password } => {
                let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
                let password = text(password.declassify().as_ref());
                self.log_in(&text(username.as_ref()), &password).await
            }
            CommandBody::Authenticate {
                mechanism: AuthMechanism::Plain,
                initial_response,
            } => {
                let data = match initial_response {
                    Some(data) => Some(data.declassify().to_vec()),
                    None => {
                        self.line("+ ");
                        self.flush().await?;
                        let Some(line) = self.read_line().await? else {
                            return Ok(Next::Close);
                        };
                        STANDARD.decode(line).ok()
                    }
                };
                match data.as_deref().and_then(plain_login) {
                    Some((username, password)) => self.log_in(&username, &password).await,
                    None => "BAD Invalid or cancelled login".into(),
                }
            }
            CommandBody::Authenticate { .. } => "NO Only PLAIN is supported".into(),
            _ if !self.logged_in => "NO Log in first".into(),
            body => match self.mail_command(body).await {
                Ok(answer) => answer,
                Err(e) if e.is::<io::Error>() && !e.to_string().contains("stored mail") => {
                    return Err(e);
                }
                Err(e) => {
                    warn!("answering an IMAP command: {e:#}");
                    "NO Internal error, see the log of the bridge".into()
                }
            },
        };
        self.line(&format!("{tag} {answer}"));
        Ok(if self.failed_logins >= 5 {
            Next::Close
        } else {
            Next::Continue
        })
    }

    async fn log_in(&mut self, username: &str, password: &str) -> String {
        if self.bridge.log_in(username, password) {
            self.logged_in = true;
            self.connected = Some(self.bridge.connect());
            debug!("a mail client logged in");
            return format!("OK [CAPABILITY {CAPABILITIES}] Logged in");
        }
        self.failed_logins += 1;
        info!("a mail client used a wrong address or bridge password");
        sleep(Duration::from_secs(1)).await;
        "NO [AUTHENTICATIONFAILED] Wrong address or bridge password".into()
    }

    /// Commands that need a login. Returns the final answer without its tag.
    async fn mail_command(&mut self, body: CommandBody<'_>) -> Result<String> {
        let about_folders = matches!(
            body,
            CommandBody::Select { .. }
                | CommandBody::Examine { .. }
                | CommandBody::List { .. }
                | CommandBody::Lsub { .. }
                | CommandBody::Status { .. }
                | CommandBody::Subscribe { .. }
                | CommandBody::Append { .. }
        );
        if about_folders && !self.bridge.folders_known().await? {
            return Ok("NO [UNAVAILABLE] Still waiting for the folder list from mail.com".into());
        }
        if let (CommandBody::List { .. }, Some(client)) = (&body, &self.connected) {
            self.bridge.folders_refreshed(client).await;
        }
        Ok(match body {
            CommandBody::Select { ref mailbox } | CommandBody::Examine { ref mailbox } => {
                self.selected = None;
                let writable = matches!(body, CommandBody::Select { .. });
                match self.folder(mailbox)? {
                    Some(folder) => self.select(folder, writable)?,
                    None => "NO [NONEXISTENT] There is no such folder".into(),
                }
            }
            CommandBody::List {
                reference,
                mailbox_wildcard,
            } => self.list("LIST", &reference, &mailbox_wildcard)?,
            CommandBody::Lsub {
                reference,
                mailbox_wildcard,
            } => self.list("LSUB", &reference, &mailbox_wildcard)?,
            CommandBody::Status {
                mailbox,
                item_names,
            } => match self.folder(&mailbox)? {
                Some(folder) => self.status(&folder, &item_names)?,
                None => "NO [NONEXISTENT] There is no such folder".into(),
            },
            // Every folder counts as subscribed.
            CommandBody::Subscribe { mailbox } => match self.folder(&mailbox)? {
                Some(_) => "OK Subscribed".into(),
                None => "NO [NONEXISTENT] There is no such folder".into(),
            },
            CommandBody::Unsubscribe { .. }
            | CommandBody::Create { .. }
            | CommandBody::Delete { .. }
            | CommandBody::Rename { .. } => NOT_POSSIBLE.into(),
            CommandBody::Append {
                mailbox, message, ..
            } => self.append(&mailbox, message.as_ref()).await?,
            CommandBody::Enable { .. } => "OK Nothing to enable".into(),
            CommandBody::Idle => return self.idle().await,
            body => {
                if self.selected.is_none() {
                    return Ok("BAD Select a folder first".into());
                }
                self.folder_command(body).await?
            }
        })
    }

    /// Commands that work on the selected folder.
    async fn folder_command(&mut self, body: CommandBody<'_>) -> Result<String> {
        Ok(match body {
            CommandBody::Check => {
                self.update()?;
                "OK CHECK completed".into()
            }
            CommandBody::Close | CommandBody::Unselect => {
                self.selected = None;
                "OK Folder closed".into()
            }
            CommandBody::Fetch {
                sequence_set,
                macro_or_item_names,
                uid,
            } => {
                let items = fetch::item_list(macro_or_item_names, uid);
                self.fetch(&sequence_set, &items, uid).await?
            }
            CommandBody::Search {
                charset,
                criteria,
                uid,
            } => {
                let known = charset.is_none_or(|c| {
                    ["utf-8", "us-ascii"]
                        .iter()
                        .any(|k| c.as_ref().eq_ignore_ascii_case(k))
                });
                if known {
                    self.search(&criteria, uid).await?
                } else {
                    "NO [BADCHARSET (UTF-8 US-ASCII)] Unsupported charset".into()
                }
            }
            CommandBody::Store {
                sequence_set,
                kind,
                response,
                flags,
                uid,
            } => {
                self.store(&sequence_set, kind, response, &flags, uid)
                    .await?
            }
            CommandBody::Move {
                sequence_set,
                mailbox,
                uid,
            } => self.move_mails(&sequence_set, &mailbox, uid).await?,
            CommandBody::Copy { .. } => {
                "NO [CANNOT] mail.com can only move mail, not copy it".into()
            }
            // Deleted mails have been moved to the trash already.
            CommandBody::Expunge => {
                self.update()?;
                "OK EXPUNGE completed".into()
            }
            _ => "BAD Command not supported".into(),
        })
    }

    fn folders(&self) -> Result<Vec<NamedFolder>> {
        Ok(names::name_folders(self.bridge.store.folders()?))
    }

    fn folder(&self, mailbox: &Mailbox) -> Result<Option<NamedFolder>> {
        let name = mailbox_name(mailbox);
        Ok(self.folders()?.into_iter().find(|f| f.name == name))
    }

    fn select(&mut self, folder: NamedFolder, writable: bool) -> Result<String> {
        let folder = folder.folder;
        let mails = self.bridge.store.mails(folder.key)?;
        self.line("* FLAGS (\\Seen \\Answered \\Flagged \\Draft $Forwarded)");
        self.line(&format!("* {} EXISTS", mails.len()));
        self.line("* 0 RECENT");
        if let Some(i) = mails.iter().position(|m| !m.flags.read) {
            self.line(&format!("* OK [UNSEEN {}] First unread mail", i + 1));
        }
        let changeable = match folder.kind.as_str() {
            _ if !writable => "",
            "TRASH" => change::CHANGEABLE_IN_TRASH,
            _ => change::CHANGEABLE,
        };
        self.line(&format!(
            "* OK [PERMANENTFLAGS ({changeable})] Flags that can be changed"
        ));
        self.line(&format!(
            "* OK [UIDVALIDITY {}] UIDs are stable",
            folder.uid_validity
        ));
        // Read separately from the mails, so make sure that it is not behind them.
        let next = folder.uid_next.max(mails.last().map_or(1, |m| m.uid + 1));
        self.line(&format!("* OK [UIDNEXT {next}] Next UID"));
        self.selected = Some(Selected {
            key: folder.key,
            kind: folder.kind,
            writable,
            announced: largest(&mails, true),
            announced_at: Instant::now(),
            mails,
        });
        Ok(if writable {
            "OK [READ-WRITE] Folder opened".into()
        } else {
            "OK [READ-ONLY] Folder opened".into()
        })
    }

    fn list(&mut self, word: &str, reference: &Mailbox, pattern: &ListMailbox) -> Result<String> {
        let pattern = match pattern {
            ListMailbox::Token(p) => String::from_utf8_lossy(p.as_ref()).into_owned(),
            ListMailbox::String(p) => String::from_utf8_lossy(p.as_ref()).into_owned(),
        };
        if pattern.is_empty() {
            self.line(&format!("* {word} (\\Noselect) \"/\" \"\""));
        } else {
            let pattern = mailbox_name(reference) + &pattern;
            for f in self
                .folders()?
                .iter()
                .filter(|f| names::matches(&pattern, &f.name))
            {
                let mut line = format!("* {word} ({}) \"/\" ", f.attributes.join(" ")).into_bytes();
                fetch::string(&mut line, f.name.as_bytes());
                self.out.append(&mut line);
                self.out.extend_from_slice(b"\r\n");
            }
        }
        Ok(format!("OK {word} completed"))
    }

    fn status(&mut self, folder: &NamedFolder, items: &[StatusDataItemName]) -> Result<String> {
        let mails = self.bridge.store.mails(folder.folder.key)?;
        let mut values = Vec::new();
        for item in items {
            values.push(match item {
                StatusDataItemName::Messages => format!("MESSAGES {}", mails.len()),
                StatusDataItemName::Recent => "RECENT 0".into(),
                StatusDataItemName::Unseen => {
                    format!("UNSEEN {}", mails.iter().filter(|m| !m.flags.read).count())
                }
                StatusDataItemName::UidNext => {
                    let next = mails.last().map_or(1, |m| m.uid + 1);
                    format!("UIDNEXT {}", next.max(folder.folder.uid_next))
                }
                StatusDataItemName::UidValidity => {
                    format!("UIDVALIDITY {}", folder.folder.uid_validity)
                }
                _ => return Ok("BAD Unsupported STATUS item".into()),
            });
        }
        let mut line = b"* STATUS ".to_vec();
        fetch::string(&mut line, folder.name.as_bytes());
        line.extend(format!(" ({})\r\n", values.join(" ")).bytes());
        self.out.append(&mut line);
        Ok("OK STATUS completed".into())
    }

    async fn fetch(
        &mut self,
        set: &SequenceSet,
        items: &[MessageDataItemName<'_>],
        uid: bool,
    ) -> Result<String> {
        let folder = self.selected.take().expect("checked by the caller");
        let result = self.fetch_from(&folder, set, items, uid).await;
        self.selected = Some(folder);
        result
    }

    async fn fetch_from(
        &mut self,
        folder: &Selected,
        set: &SequenceSet,
        items: &[MessageDataItemName<'_>],
        uid: bool,
    ) -> Result<String> {
        let largest = largest(&folder.mails, uid);
        let mut unreadable = 0;
        for (i, mail) in folder.mails.iter().enumerate() {
            let number = if uid { mail.uid } else { i as u32 + 1 };
            if !search::in_set(set, number, largest) {
                continue;
            }
            let store = &self.bridge.store;
            if let Err(e) =
                fetch::write_mail(&mut self.out, store, mail, i + 1, folder.is_drafts(), items)
            {
                warn!("reading a mail: {e:#}");
                unreadable += 1;
            }
            if self.out.len() > 128 * 1024 {
                self.flush().await?;
            }
        }
        Ok(match unreadable {
            0 => "OK FETCH completed".into(),
            n => format!("NO {n} mails could not be read, see the log of the bridge"),
        })
    }

    async fn search(&mut self, key: &SearchKey<'_>, uid: bool) -> Result<String> {
        let folder = self.selected.as_ref().expect("checked by the caller");
        let mut found = String::from("* SEARCH");
        for (i, mail) in folder.mails.iter().enumerate() {
            let candidate = search::Candidate {
                store: &self.bridge.store,
                mail,
                seq: i as u32 + 1,
                largest_seq: largest(&folder.mails, false),
                largest_uid: largest(&folder.mails, true),
                draft: folder.is_drafts(),
            };
            if candidate.matches(key)? {
                found += &format!(" {}", if uid { mail.uid } else { candidate.seq });
            }
            // Searching texts can take a while, so let other connections run too.
            tokio::task::yield_now().await;
        }
        self.line(&found);
        Ok("OK SEARCH completed".into())
    }

    async fn idle(&mut self) -> Result<String> {
        let mut changes = self.bridge.changes();
        self.update()?;
        self.line("+ Waiting for changes");
        self.flush().await?;
        loop {
            tokio::select! {
                changed = changes.changed() => {
                    changed?;
                    sleep(NOTIFY_DELAY).await;
                    changes.mark_unchanged();
                    self.update()?;
                    self.flush().await?;
                }
                line = self.read_line() => {
                    return Ok(match line? {
                        Some(line) if line.eq_ignore_ascii_case("DONE") => "OK IDLE completed".into(),
                        Some(_) => "BAD Expected DONE".into(),
                        None => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
                    });
                }
            }
        }
    }

    /// Whether to wait with announcing new mail because more is being downloaded.
    /// Clients fetch and report every announcement separately, so a large first
    /// download would otherwise show up as an endless series of tiny ones.
    fn hold_back(&self, folder: &Selected, added: usize) -> Result<bool> {
        let first = folder.announced == 0 && added >= FIRST_ANNOUNCEMENT;
        let waited = folder.announced_at.elapsed() >= self.bridge.options.announce;
        Ok(!first && !waited && self.bridge.store.missing_in(folder.key)? > 0)
    }

    /// Tells the client what has changed in the selected folder.
    fn update(&mut self) -> Result<()> {
        let Some(mut folder) = self.selected.take() else {
            return Ok(());
        };
        let mut new = self.bridge.store.mails(folder.key)?;
        let added = new.iter().filter(|m| m.uid > folder.announced).count();
        if added > 0 && self.hold_back(&folder, added)? {
            new.retain(|m| m.uid <= folder.announced);
        } else if added > 0 {
            folder.announced = largest(&new, true);
            folder.announced_at = Instant::now();
        }
        let current: HashSet<u32> = new.iter().map(|m| m.uid).collect();
        for i in (0..folder.mails.len()).rev() {
            if !current.contains(&folder.mails[i].uid) {
                folder.mails.remove(i);
                self.line(&format!("* {} EXPUNGE", i + 1));
            }
        }
        // New mails always have higher UIDs, so the others keep their positions.
        if new.len() > folder.mails.len() {
            self.line(&format!("* {} EXISTS", new.len()));
        }
        for (i, (old, new)) in folder.mails.iter().zip(&new).enumerate() {
            if old.flags != new.flags {
                let flags = fetch::flag_list(new, folder.is_drafts());
                self.line(&format!(
                    "* {} FETCH (UID {} FLAGS {flags})",
                    i + 1,
                    new.uid
                ));
            }
        }
        folder.mails = new;
        self.selected = Some(folder);
        Ok(())
    }
}

fn largest(mails: &[StoredMail], uid: bool) -> u32 {
    if uid {
        mails.last().map_or(0, |m| m.uid)
    } else {
        mails.len() as u32
    }
}

fn mailbox_name(mailbox: &Mailbox) -> String {
    match mailbox {
        Mailbox::Inbox => "INBOX".into(),
        Mailbox::Other(name) => {
            let name = String::from_utf8_lossy(name.as_ref()).into_owned();
            match name.get(..6) {
                Some(start) if start.eq_ignore_ascii_case("inbox/") => {
                    format!("INBOX/{}", &name[6..])
                }
                _ => name,
            }
        }
    }
}

/// `authorization NUL username NUL password`
pub(crate) fn plain_login(data: &[u8]) -> Option<(String, String)> {
    let text = std::str::from_utf8(data).ok()?;
    let mut fields = text.split('\0').skip(1);
    let login = (fields.next()?.to_owned(), fields.next()?.to_owned());
    fields.next().is_none().then_some(login)
}

fn is_append(input: &[u8]) -> bool {
    input
        .split(|b| b.is_ascii_whitespace())
        .nth(1)
        .is_some_and(|word| word.eq_ignore_ascii_case(b"APPEND"))
}

fn tag_of(line: &[u8]) -> String {
    let word = line
        .split(|b| b.is_ascii_whitespace())
        .next()
        .unwrap_or_default();
    let usable = !word.is_empty() && word.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'.');
    if usable {
        String::from_utf8_lossy(word).into_owned()
    } else {
        "*".into()
    }
}
