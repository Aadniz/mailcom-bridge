//! Sending mail and saving drafts through the whole bridge.
mod common;

use std::time::Duration;

use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::bridge::{Imap, Setup, Smtp, options, setup_with};
use common::{USER, mail};
use mailcom_bridge::sync::Options;
use serde_json::json;

fn letter(id: &str, more: &str) -> String {
    format!(
        "Message-ID: <{id}@client.example>\nFrom: Me <{USER}>\nTo: Ann <ann@example.org>\n\
         Subject: Letter {id}\n{more}\nFirst line\n.hidden dot\n..two\nEnd"
    )
}

const ANN: &[&str] = &["ann@example.org"];

async fn append(c: &mut Imap, folder: &str, mail: &str) -> String {
    let mail = mail.replace('\n', "\r\n");
    c.send(&format!(
        "x APPEND {folder} (\\Seen) {{{}}}\r\n",
        mail.len()
    ))
    .await;
    c.until("+ Go ahead\r\n").await;
    c.send(&format!("{mail}\r\n")).await;
    let head = c.until("x ").await;
    head + &c.until("\r\n").await
}

async fn with_drafts() -> (Setup, Imap) {
    let options = Options {
        full_scan: Duration::from_secs(3600),
        ..options()
    };
    let s = setup_with(vec![mail("a", 1, true)], options).await;
    {
        let mut r = s.remote.lock().unwrap();
        for (id, name, kind) in [("d", "Drafts", "DRAFTS"), ("t", "Trash", "TRASH")] {
            r.folders.push((id.into(), name.into(), kind.into()));
        }
    }
    let mut c = Imap::logged_in(&s).await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 1").await;
    (s, c)
}

#[tokio::test]
async fn sends_an_answer_and_finds_its_copy() {
    let (s, mut c) = with_drafts().await;
    c.run("SELECT INBOX").await;
    s.remote.lock().unwrap().sent_delay = Duration::from_millis(80);
    let letter = letter("l1", "In-Reply-To: <a@example.org>\n");

    let mut smtp = Smtp::logged_in(&s).await;
    let answer = smtp
        .mail(&letter, &["ann@example.org", "hidden@example.org"])
        .await;
    assert!(answer.starts_with("250 "), "{answer}");
    let sent = s.remote.lock().unwrap().sent.clone();
    assert_eq!(
        sent,
        [json!({
            "mailHeader": {"messageType": "MAIL", "from": format!("\"Me\" <{USER}>"),
                "to": ["\"Ann\" <ann@example.org>"], "cc": [], "bcc": ["hidden@example.org"],
                "subject": "Letter l1"},
            "htmlBody": null,
            "plaintextBody": "First line\n.hidden dot\n..two\nEnd\n",
            "mailClientMeta": {"mail-drop": null},
            "transientMailProperties": {"reply": "a"},
        })]
    );
    let flags = c.run("NOOP").await;
    assert!(flags.contains("FLAGS (\\Seen \\Answered)"), "{flags}");

    // The client's own copy must not become a second one.
    let answer = append(&mut c, "Sent", &letter).await;
    assert!(answer.contains(" 1] Saved"), "{answer}");
    let again = append(&mut c, "Sent", &letter).await;
    assert!(again.contains(" 1] Saved"), "{again}");
    c.run("SELECT Sent").await;
    let copy = c.run("FETCH 1 (BODY.PEEK[HEADER.FIELDS (SUBJECT)])").await;
    assert!(copy.contains(&STANDARD.encode("Letter l1")), "{copy}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let status = c.run("STATUS Sent (MESSAGES)").await;
    assert!(status.contains("MESSAGES 1)"), "{status}");
    let r = s.remote.lock().unwrap();
    assert_eq!((r.sent.len(), r.mails["f2"].len()), (1, 1));
    assert_eq!(
        r.raw_downloads.iter().filter(|id| *id == "sent1").count(),
        1
    );
}

#[tokio::test]
async fn never_sends_twice_and_says_what_happened() {
    let (s, mut c) = with_drafts().await;
    let mut smtp = Smtp::logged_in(&s).await;
    let count = || s.remote.lock().unwrap().sent.len();
    let next = |what| s.remote.lock().unwrap().fail_next_sends = vec![what];

    // If any of these were tried a second time, it would succeed.
    for (status, answer) in [
        (StatusCode::BAD_GATEWAY, "554 It is unclear whether"),
        (StatusCode::GATEWAY_TIMEOUT, "554 It is unclear whether"),
        (StatusCode::BAD_REQUEST, "554 The mail was not sent"),
        (StatusCode::TOO_MANY_REQUESTS, "451 The mail was not sent"),
    ] {
        next(Some(status));
        let got = smtp.mail(&letter("l1", ""), ANN).await;
        assert!(got.starts_with(answer), "{status}: {got}");
        assert_eq!(count(), 0, "{status}");
    }
    next(Some(StatusCode::BAD_REQUEST));
    let got = smtp.mail(&letter("refused", ""), ANN).await;
    assert!(got.contains("Not today / bad <address>"), "{got}");

    next(None);
    let got = smtp.mail(&letter("l2", ""), ANN).await;
    assert!(got.starts_with("554 It is unclear whether"), "{got}");
    assert_eq!(count(), 1);
    let copy = append(&mut c, "Sent", &letter("l2", "")).await;
    assert!(copy.contains(" 1] Saved"), "it was sent after all: {copy}");
    let listed = s.remote.lock().unwrap().list_requests;
    let copy = append(&mut c, "Sent", &letter("refused", "")).await;
    assert!(copy.contains("NO [CANNOT]"), "this one was not: {copy}");
    let r = s.remote.lock().unwrap().list_requests;
    assert_eq!(r, listed, "no need to ask mail.com about that");

    // Being asked for a new token means that nothing has happened yet.
    s.remote.lock().unwrap().refuse_next_tokens = 1;
    let got = smtp.mail(&letter("l3", ""), ANN).await;
    assert!(got.starts_with("250 "), "{got}");
    assert_eq!(count(), 2);
}

#[tokio::test]
async fn guards_the_smtp_server() {
    let (s, _c) = with_drafts().await;
    let mut smtp = Smtp::connect(&s).await;
    let hello = smtp.run("EHLO test").await;
    assert!(
        hello.contains("AUTH PLAIN") && hello.contains("SIZE "),
        "{hello}"
    );
    let mail_from = format!("MAIL FROM:<{USER}>");
    for command in [mail_from.as_str(), "RCPT TO:<a@example.org>", "DATA"] {
        let answer = smtp.run(command).await;
        assert!(answer.starts_with("530 "), "{command}: {answer}");
    }
    let wrong = STANDARD.encode(format!("\0{USER}\0wrong"));
    assert!(
        smtp.run(&format!("AUTH PLAIN {wrong}"))
            .await
            .starts_with("535 ")
    );

    let mut smtp = Smtp::logged_in(&s).await;
    for (command, code) in [
        ("RCPT TO:<a@example.org>", "503 "),
        ("MAIL FROM:<other@example.com>", "553 "),
        ("MAIL FROM:<>", "553 "),
        ("DATA", "503 "),
        ("VRFY x", "502 "),
        ("NOOP", "250 "),
    ] {
        let answer = smtp.run(command).await;
        assert!(answer.starts_with(code), "{command}: {answer}");
    }
    let signed = letter("s", "Content-Type: multipart/signed; boundary=b\n");
    let answer = smtp.mail(&signed, ANN).await;
    assert!(
        answer.starts_with("554 mail.com would break the signature"),
        "{answer}"
    );
    let answer = smtp.mail(&letter("s", ""), &["other@example.org"]).await;
    assert!(
        answer.starts_with("554 ann@example.org is in To"),
        "{answer}"
    );
    // Only a dot between two complete line ends may end a mail. Otherwise a mail
    // could contain commands for sending another one.
    smtp.run(&mail_from).await;
    smtp.run("RCPT TO:<ann@example.org>").await;
    smtp.run("DATA").await;
    let hiding = format!("From: other@example.org\r\n\r\nx\n.\nRSET\r\n{mail_from}\r\n.");
    let answer = smtp.run(&hiding).await;
    assert!(answer.starts_with("554 mail.com only sends"), "{answer}");
    assert!(smtp.run("NOOP").await.starts_with("250 OK"));
    let answer = smtp.run("QUIT").await;
    assert!(answer.starts_with("221 "));
    assert!(s.remote.lock().unwrap().sent.is_empty());
}

#[tokio::test]
async fn saves_drafts_and_replaces_them() {
    let (s, mut c) = with_drafts().await;
    c.run("SELECT Drafts").await;
    let first = append(&mut c, "Drafts", &letter("v1", "Bcc: b@example.org\n")).await;
    assert!(first.contains("* 1 EXISTS"), "{first}");
    assert!(first.contains(" 1] Saved"), "{first}");
    let second = append(&mut c, "Drafts", &letter("v2", "")).await;
    assert!(second.contains(" 2] Saved"), "{second}");
    {
        let r = s.remote.lock().unwrap();
        assert_eq!(r.drafts.len(), 2);
        assert_eq!(r.drafts[0]["mailHeader"]["bcc"], json!(["b@example.org"]));
    }

    // How mail clients remove the previous version.
    let answer = c.run("UID STORE 1 +FLAGS (\\Seen \\Deleted)").await;
    assert!(
        answer.contains("FLAGS (\\Deleted \\Seen \\Draft)"),
        "{answer}"
    );
    assert!(!answer.contains("EXPUNGE"), "{answer}");
    let answer = c.run("EXPUNGE").await;
    assert!(answer.starts_with("* 1 EXPUNGE\r\n"), "{answer}");
    let left = c.run("UID FETCH 1:* (FLAGS)").await;
    assert!(
        left.starts_with("* 1 FETCH (UID 2 FLAGS (\\Seen \\Draft))"),
        "{left}"
    );

    for (folder, mail, code) in [
        (
            "INBOX",
            letter("v3", ""),
            "[CANNOT] mail.com can only store drafts",
        ),
        ("Nowhere", letter("v3", ""), "[TRYCREATE]"),
        ("Sent", letter("never-sent", ""), "[CANNOT]"),
        (
            "Drafts",
            letter("v3", "Content-Type: multipart/encrypted; boundary=b\n"),
            "[CANNOT]",
        ),
    ] {
        let answer = append(&mut c, folder, &mail).await;
        assert!(
            answer.contains(&format!(" NO {code}")),
            "{folder}: {answer}"
        );
    }
    let r = s.remote.lock().unwrap();
    assert_eq!((r.mails["d"].len(), r.mails["t"].len()), (1, 1));
    assert_eq!(r.drafts.len(), 2);
}

#[tokio::test]
async fn large_files_arrive_intact() {
    let (s, mut c) = with_drafts().await;
    let file: Vec<u8> = (0..6_000_000u32)
        .map(|i| (i.wrapping_mul(7919) >> 5) as u8)
        .collect();
    let encoded = STANDARD.encode(&file);
    let lines: Vec<&str> = encoded
        .as_bytes()
        .chunks(72)
        .map(|l| std::str::from_utf8(l).unwrap())
        .collect();
    let mail = letter("big", "Content-Type: multipart/mixed; boundary=b\n").replace(
        "First line",
        &format!(
            "--b\n\nText\n--b\nContent-Type: application/zip; name=\"a.zip\"\n\
             Content-Transfer-Encoding: base64\n\n{}\n--b--",
            lines.join("\n")
        ),
    );
    let mut smtp = Smtp::logged_in(&s).await;
    let answer = smtp.mail(&mail, ANN).await;
    assert!(answer.starts_with("250 "), "{answer}");
    let answer = append(&mut c, "Drafts", &mail).await;
    assert!(answer.contains(" 1] Saved"), "{answer}");
    let r = s.remote.lock().unwrap();
    for sent in [&r.sent[0], &r.drafts[0]] {
        assert_eq!(sent["plaintextBody"], "Text");
        assert_eq!(sent["attachments"][0]["filename"], "a.zip");
        let data = sent["attachments"][0]["base64data"].as_str().unwrap();
        assert!(STANDARD.decode(data).unwrap() == file);
    }
}
