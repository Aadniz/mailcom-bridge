//! Runs the bridge against the fake mail.com, and small clients to talk to it.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use mailcom_bridge::api::Endpoints;
use mailcom_bridge::bridge::Bridge;
use mailcom_bridge::credentials::AuthFile;
use mailcom_bridge::store::Store;
use mailcom_bridge::sync::Options;
use mailcom_bridge::{imap, smtp};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use super::{FakeMail, PASSWORD, Shared, USER, start};

pub struct TempDir(pub PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Setup {
    pub remote: Shared,
    pub endpoints: Endpoints,
    pub dir: TempDir,
    pub address: SocketAddr,
    pub smtp: SocketAddr,
    pub password: String,
}

pub fn options() -> Options {
    Options {
        poll: Duration::from_millis(50),
        recent_scan: Duration::from_secs(3600),
        full_scan: Duration::from_millis(200),
        pause: Duration::ZERO,
        page_size: 2,
        backoff: Duration::from_millis(5),
        folder_wait: Duration::from_millis(600),
        refresh_wait: Duration::from_millis(600),
        announce: Duration::ZERO,
        sent_wait: Duration::from_millis(50),
    }
}

pub async fn run_bridge(dir: &TempDir, endpoints: Endpoints) -> (SocketAddr, String) {
    run_bridge_with(dir, endpoints, options()).await
}

pub async fn run_bridge_with(
    dir: &TempDir,
    endpoints: Endpoints,
    options: Options,
) -> (SocketAddr, String) {
    let (imap, _, password) = run_servers(dir, endpoints, options).await;
    (imap, password)
}

/// Returns the addresses for IMAP and SMTP, and the bridge password.
pub async fn run_servers(
    dir: &TempDir,
    endpoints: Endpoints,
    options: Options,
) -> (SocketAddr, SocketAddr, String) {
    let (auth, password) = AuthFile::create(USER, &PASSWORD.into()).unwrap();
    let store = Store::open(&dir.0).unwrap();
    let bridge = Arc::new(Bridge::new(auth, store, endpoints, options));
    let imap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let smtp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addresses = (
        imap_listener.local_addr().unwrap(),
        smtp_listener.local_addr().unwrap(),
    );
    tokio::spawn(imap::serve(imap_listener, bridge.clone()));
    tokio::spawn(smtp::serve(smtp_listener, bridge));
    (addresses.0, addresses.1, password)
}

pub async fn setup(inbox: Vec<FakeMail>) -> Setup {
    setup_with(inbox, options()).await
}

pub async fn setup_with(inbox: Vec<FakeMail>, options: Options) -> Setup {
    let (remote, endpoints) = start().await;
    remote.lock().unwrap().mails.insert("f1".into(), inbox);
    let name = format!("mcb-imap-{:x}", rand::random::<u64>());
    let dir = TempDir(std::env::temp_dir().join(name));
    let (address, smtp, password) = run_servers(&dir, endpoints.clone(), options).await;
    Setup {
        remote,
        endpoints,
        dir,
        address,
        smtp,
        password,
    }
}

pub struct Imap {
    pub stream: TcpStream,
    pub buffer: String,
    pub count: u32,
}

impl Imap {
    pub async fn connect(address: SocketAddr) -> Self {
        let stream = TcpStream::connect(address).await.unwrap();
        let mut imap = Self {
            stream,
            buffer: String::new(),
            count: 0,
        };
        assert!(imap.until("\r\n").await.starts_with("* OK"));
        imap
    }

    pub async fn logged_in(setup: &Setup) -> Self {
        let mut imap = Self::connect(setup.address).await;
        let answer = imap.run(&format!("LOGIN {USER} {}", setup.password)).await;
        assert!(answer.contains(" OK "), "{answer}");
        imap
    }

    pub async fn send(&mut self, text: &str) {
        self.stream.write_all(text.as_bytes()).await.unwrap();
    }

    /// Reads up to and including `end`.
    pub async fn until(&mut self, end: &str) -> String {
        let read = async {
            loop {
                if let Some(i) = self.buffer.find(end) {
                    let rest = self.buffer.split_off(i + end.len());
                    return std::mem::replace(&mut self.buffer, rest);
                }
                let mut chunk = [0; 4096];
                let n = self.stream.read(&mut chunk).await.unwrap();
                assert!(
                    n > 0,
                    "closed while waiting for {end:?}, got {:?}",
                    self.buffer
                );
                self.buffer += std::str::from_utf8(&chunk[..n]).unwrap();
            }
        };
        timeout(Duration::from_secs(10), read)
            .await
            .unwrap_or_else(|_| panic!("no {end:?}"))
    }

    /// Runs one command and returns everything up to its final line.
    pub async fn run(&mut self, command: &str) -> String {
        self.count += 1;
        let tag = format!("t{}", self.count);
        self.send(&format!("{tag} {command}\r\n")).await;
        let head = self.until(&format!("{tag} ")).await;
        head + &self.until("\r\n").await
    }

    /// Repeats a command until its answer contains `text`.
    pub async fn wait_for(&mut self, command: &str, text: &str) -> String {
        let mut answer = String::new();
        for _ in 0..200 {
            answer = self.run(command).await;
            if answer.contains(text) {
                return answer;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{command} never answered {text:?}, last: {answer}");
    }
}

pub struct Smtp(BufReader<TcpStream>);

impl Smtp {
    pub async fn connect(setup: &Setup) -> Self {
        let stream = TcpStream::connect(setup.smtp).await.unwrap();
        let mut smtp = Self(BufReader::new(stream));
        assert!(smtp.answer().await.starts_with("220 "));
        smtp
    }

    pub async fn logged_in(setup: &Setup) -> Self {
        let mut smtp = Self::connect(setup).await;
        smtp.run("EHLO test").await;
        let login = STANDARD.encode(format!("\0{USER}\0{}", setup.password));
        let answer = smtp.run(&format!("AUTH PLAIN {login}")).await;
        assert!(answer.starts_with("235 "), "{answer}");
        smtp
    }

    async fn answer(&mut self) -> String {
        let read = async {
            let mut answer = String::new();
            loop {
                let start = answer.len();
                self.0.read_line(&mut answer).await.unwrap();
                if answer.as_bytes().get(start + 3) != Some(&b'-') {
                    return answer;
                }
            }
        };
        timeout(Duration::from_secs(10), read).await.unwrap()
    }

    pub async fn run(&mut self, command: &str) -> String {
        let command = format!("{command}\r\n");
        self.0.write_all(command.as_bytes()).await.unwrap();
        self.answer().await
    }

    /// Sends a mail with "\n" line ends to the given addresses.
    pub async fn mail(&mut self, mail: &str, to: &[&str]) -> String {
        assert!(
            self.run(&format!("MAIL FROM:<{USER}>"))
                .await
                .starts_with("250")
        );
        for to in to {
            assert!(
                self.run(&format!("RCPT TO:<{to}>"))
                    .await
                    .starts_with("250")
            );
        }
        assert!(self.run("DATA").await.starts_with("354"));
        let mail = mail.replace('\n', "\r\n").replace("\r\n.", "\r\n..");
        self.run(&format!("{mail}\r\n.")).await
    }
}
