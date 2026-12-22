//! The whole bridge: fake mail.com, syncing, store and IMAP server.
mod common;

use std::time::Duration;

use axum::http::StatusCode;
use common::bridge::{
    Imap, TempDir, options, run_bridge, run_bridge_with, run_servers, setup, setup_with,
};
use common::{FakeMail, PASSWORD, USER, mail, start};
use mailcom_bridge::sync::Options;
use serde_json::json;
use tokio::time::timeout;

#[tokio::test]
async fn reads_mail_like_a_client() {
    let s = setup(vec![
        mail("a", 86_400_000, true),
        mail("b", 2 * 86_400_000, false),
    ])
    .await;
    let mut c = Imap::logged_in(&s).await;
    c.wait_for(
        "STATUS INBOX (MESSAGES UNSEEN UIDNEXT)",
        "(MESSAGES 2 UNSEEN 1 UIDNEXT 3)",
    )
    .await;

    let list = c.run("LIST \"\" \"*\"").await;
    assert!(
        list.contains("* LIST (\\HasNoChildren) \"/\" \"INBOX\""),
        "{list}"
    );
    assert!(
        list.contains("(\\HasNoChildren \\Sent) \"/\" \"Sent\""),
        "{list}"
    );

    let select = c.run("SELECT inbox").await;
    for part in [
        "* 2 EXISTS",
        "[PERMANENTFLAGS (\\Seen \\Flagged \\Deleted)]",
        "[UIDVALIDITY ",
        "OK [READ-WRITE]",
    ] {
        assert!(select.contains(part), "{select}");
    }
    let all = c.run("UID SEARCH ALL").await;
    assert!(all.starts_with("* SEARCH 1 2\r\n"), "{all}");
    let found = c.run("SEARCH SUBJECT \"mail B\" UNSEEN").await;
    let seq = found
        .trim_start_matches("* SEARCH ")
        .split("\r\n")
        .next()
        .unwrap()
        .to_owned();
    let fetch = c
        .run(&format!(
            "FETCH {seq} (UID FLAGS INTERNALDATE RFC822.SIZE BODY[])"
        ))
        .await;
    let raw = String::from_utf8(mail("b", 0, false).raw).unwrap();
    assert!(fetch.contains(&format!("FLAGS () INTERNALDATE \" 3-Jan-1970 00:00:00 +0000\" RFC822.SIZE {0} BODY[] {{{0}}}\r\n{raw})", raw.len())), "{fetch}");

    let part = c.run(&format!("FETCH {seq} BODY.PEEK[TEXT]<5.2>")).await;
    assert!(part.contains("BODY[TEXT]<5> {2}\r\nof)"), "{part}");
    let fields = c
        .run(&format!(
            "FETCH {seq} BODY.PEEK[HEADER.FIELDS (SUBJECT X-NONE)]"
        ))
        .await;
    assert!(
        fields.contains("(SUBJECT X-NONE)] {19}\r\nSubject: Mail b\r\n\r\n)"),
        "{fields}"
    );
    let seen = c.run("UID FETCH 1:* (FLAGS)").await;
    assert_eq!(
        seen.matches("\\Seen").count(),
        1,
        "reading did not set a flag: {seen}"
    );
    assert!(
        c.run("SEARCH OR BODY \"of a\" LARGER 99999")
            .await
            .starts_with("* SEARCH ")
    );
    assert!(
        c.run("SEARCH SINCE 3-Jan-1970 SEEN")
            .await
            .starts_with("* SEARCH\r\n")
    );
    assert!(
        c.run("FETCH 1 (ENVELOPE BODYSTRUCTURE)")
            .await
            .contains("\"TEXT\" \"PLAIN\"")
    );
}

#[tokio::test]
async fn refuses_what_would_destroy_or_cannot_be_done() {
    let s = setup(vec![mail("a", 1, false)]).await;
    {
        let mut r = s.remote.lock().unwrap();
        r.folders.push(("t".into(), "Trash".into(), "TRASH".into()));
        r.mails.insert("t".into(), vec![mail("b", 1, false)]);
    }
    let mut c = Imap::logged_in(&s).await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 1").await;
    c.wait_for("STATUS Trash (MESSAGES)", "MESSAGES 1").await;
    let select = c.run("SELECT Trash").await;
    assert!(select.contains("(\\Seen \\Flagged)]"), "{select}");
    for command in [
        "UID STORE 1 +FLAGS.SILENT (\\Deleted)",
        "STORE 1 FLAGS (\\Seen \\Deleted)",
    ] {
        let answer = c.run(command).await;
        assert!(answer.contains(" NO [CANNOT]"), "{command}: {answer}");
    }
    c.run("SELECT INBOX").await;
    for command in [
        "COPY 1 Sent",
        "UID MOVE 1 INBOX",
        "CREATE New",
        "DELETE Sent",
        "RENAME Sent Old",
        "APPEND Drafts (\\Seen) {999999999}",
    ] {
        let answer = c.run(command).await;
        let refused = answer.contains(" NO [CANNOT]") || answer.contains(" NO [TOOBIG]");
        assert!(refused, "{command}: {answer}");
    }
    for command in ["EXPUNGE", "UID EXPUNGE 1:*", "NOOP"] {
        let answer = c.run(command).await;
        assert!(answer.contains(" OK "), "{command}: {answer}");
        assert!(!answer.contains("* 1 EXPUNGE"), "{answer}");
    }
    c.run("EXAMINE INBOX").await;
    for command in ["STORE 1 +FLAGS (\\Seen)", "MOVE 1 Sent"] {
        let answer = c.run(command).await;
        assert!(answer.contains(" NO [CANNOT]"), "{command}: {answer}");
    }
    let remote = s.remote.lock().unwrap();
    assert!(remote.updates.is_empty());
    assert!(
        remote.scopes.iter().all(|s| s == "mail_mailbox_r"),
        "reading never asks for write access"
    );
    assert_eq!((remote.mails["f1"].len(), remote.mails["t"].len()), (1, 1));
}

#[tokio::test]
async fn changes_flags_on_mail_com() {
    let mails = (1..=4).map(|i| mail(&format!("m{i}"), i, i == 4)).collect();
    let s = setup_with(
        mails,
        Options {
            full_scan: Duration::from_secs(3600),
            ..options()
        },
    )
    .await;
    let mut c = Imap::logged_in(&s).await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 4").await;
    c.run("SELECT INBOX").await;
    // Mails are numbered in the order of their download, newest first.
    let mut other = Imap::logged_in(&s).await;
    other.run("SELECT INBOX").await;
    other.send("i IDLE\r\n").await;
    other.until("+ Waiting for changes\r\n").await;

    let answer = c.run("UID STORE 1:2 +FLAGS (\\Seen \\Answered)").await;
    assert!(
        answer.contains("* 1 FETCH (UID 1 FLAGS (\\Seen))"),
        "{answer}"
    );
    assert!(
        answer.contains("* 2 FETCH (UID 2 FLAGS (\\Seen))"),
        "{answer}"
    );
    other.until("* 2 FETCH (UID 2 FLAGS (\\Seen))\r\n").await;
    let answer = c.run("STORE 2 +FLAGS.SILENT (\\Flagged)").await;
    assert!(answer.starts_with('t'), "silent: {answer}");
    other.until("(\\Seen \\Flagged))\r\n").await;
    c.run("STORE 2 FLAGS (\\Flagged)").await;
    c.run("STORE 1 -FLAGS (\\Seen)").await;
    c.run("STORE 1 -FLAGS (\\Seen)").await;
    {
        let r = s.remote.lock().unwrap();
        let expected = [
            // The first one had been read already.
            json!({"read": true, "mailURIs": ["/Mail/m3"]}),
            json!({"flagged": true, "mailURIs": ["/Mail/m3"]}),
            json!({"read": false, "flagged": true, "mailURIs": ["/Mail/m3"]}),
            json!({"read": false, "mailURIs": ["/Mail/m4"]}),
        ];
        assert_eq!(r.updates, expected, "one request per real change");
    }

    // Our own changes must not lead to more listing, nor be undone by it.
    let listed = s.remote.lock().unwrap().list_requests;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(s.remote.lock().unwrap().list_requests, listed);
    let flags = c.run("FETCH 1:4 (FLAGS)").await;
    assert_eq!(flags.matches("FLAGS ()").count(), 3, "{flags}");
    assert_eq!(flags.matches("FLAGS (\\Flagged)").count(), 1, "{flags}");

    s.remote.lock().unwrap().fail_next_updates = vec![StatusCode::BAD_GATEWAY];
    let answer = c.run("STORE 1 +FLAGS (\\Seen)").await;
    assert!(answer.contains(" NO [UNAVAILABLE]"), "{answer}");
    assert!(answer.contains("* 1 FETCH (FLAGS ())"), "{answer}");
    s.remote.lock().unwrap().refuse_next_tokens = 1;
    let answer = c.run("STORE 1 +FLAGS (\\Seen)").await;
    assert!(
        answer.contains(" OK "),
        "a new token is requested: {answer}"
    );
}

#[tokio::test]
async fn moves_mail_on_mail_com() {
    let mails = (1..=5).map(|i| mail(&format!("m{i}"), i, true)).collect();
    let s = setup_with(
        mails,
        Options {
            full_scan: Duration::from_secs(3600),
            ..options()
        },
    )
    .await;
    {
        let mut r = s.remote.lock().unwrap();
        for (id, name, kind) in [
            ("t", "Trash", "TRASH"),
            ("s", "Spam", "SPAM"),
            ("o", "Outbox", "OUTBOX"),
        ] {
            r.folders.push((id.into(), name.into(), kind.into()));
        }
    }
    let mut c = Imap::logged_in(&s).await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 5").await;
    let list = c.run("LIST \"\" \"*\"").await;
    assert!(list.contains("\\Trash"), "{list}");
    c.run("SELECT INBOX").await;
    let downloads = s.remote.lock().unwrap().raw_downloads.len();

    let answer = c.run("UID MOVE 2:3,5 Trash").await;
    let uids = answer.find("[COPYUID ").unwrap();
    assert!(answer[uids..].contains(" 2:3,5 1:3] Moved"), "{answer}");
    let gone: Vec<_> = answer.lines().filter(|l| l.ends_with("EXPUNGE")).collect();
    assert_eq!(gone, ["* 5 EXPUNGE", "* 3 EXPUNGE", "* 2 EXPUNGE"]);
    assert!(uids < answer.find("EXPUNGE").unwrap(), "{answer}");
    assert!(
        c.run("UID SEARCH ALL")
            .await
            .starts_with("* SEARCH 1 4\r\n")
    );
    c.wait_for("STATUS Trash (MESSAGES UIDNEXT)", "(MESSAGES 3 UIDNEXT 4)")
        .await;

    // Back again: never the old UID.
    c.run("SELECT Trash").await;
    let answer = c.run("MOVE 1 INBOX").await;
    assert!(answer.contains(" 1 6] Moved"), "{answer}");
    c.run("MOVE 1 Spam").await;
    for (command, code) in [
        ("MOVE 1 Outbox", "[CANNOT]"),
        ("MOVE 1 Nowhere", "[TRYCREATE]"),
    ] {
        let answer = c.run(command).await;
        assert!(answer.contains(&format!(" NO {code}")), "{answer}");
    }

    let listed = s.remote.lock().unwrap().list_requests;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let r = s.remote.lock().unwrap();
    assert_eq!(r.list_requests, listed, "no listing after our own changes");
    assert_eq!(
        r.raw_downloads.len(),
        downloads,
        "nothing is downloaded again"
    );
    assert_eq!(
        (r.mails["f1"].len(), r.mails["t"].len(), r.mails["s"].len()),
        (3, 1, 1)
    );
    assert_eq!(
        r.updates[0],
        json!({"folderURI": "../Folder/t", "folderType": "TRASH",
            "mailURIs": ["/Mail/m4", "/Mail/m3", "/Mail/m1"]})
    );
    assert_eq!(r.updates[2]["folderType"], "SPAM");
    assert!(r.updates[2].get("folderURI").is_none());
}

/// mail.com reports success for the whole request even if it refuses single mails.
#[tokio::test]
async fn notices_mails_that_mail_com_refuses_to_change() {
    let mails = (1..=4).map(|i| mail(&format!("m{i}"), i, false)).collect();
    let s = setup_with(
        mails,
        Options {
            full_scan: Duration::from_secs(3600),
            ..options()
        },
    )
    .await;
    let mut c = Imap::logged_in(&s).await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 4").await;
    c.run("SELECT INBOX").await;
    // The second one, as the newest is first.
    s.remote.lock().unwrap().unchangeable.insert("m3".into());

    let answer = c.run("STORE 1:* +FLAGS (\\Flagged)").await;
    assert!(answer.contains(" NO [UNAVAILABLE]"), "{answer}");
    c.run("NOOP").await;
    let flags = c.run("FETCH 1:* (FLAGS)").await;
    assert_eq!(flags.matches("FLAGS (\\Flagged)").count(), 3, "{flags}");
    assert!(flags.contains("* 2 FETCH (FLAGS ())"), "{flags}");

    let answer = c.run("MOVE 1:* Sent").await;
    assert!(answer.contains(" NO [UNAVAILABLE]"), "{answer}");
    assert!(answer.contains(" 1,3:4 1:3] Moved"), "{answer}");
    assert_eq!(answer.matches(" EXPUNGE").count(), 3, "{answer}");
    let left = c.run("UID SEARCH ALL").await;
    assert!(left.starts_with("* SEARCH 2\r\n"), "{left}");
    let r = s.remote.lock().unwrap();
    assert_eq!((r.mails["f1"].len(), r.mails["f2"].len()), (1, 3));
}

/// A list that was requested before a change must not undo it afterwards.
#[tokio::test]
async fn an_outdated_listing_does_not_undo_a_change() {
    let mails = (1..=6).map(|i| mail(&format!("m{i}"), i, false)).collect();
    let s = setup_with(
        mails,
        Options {
            page_size: 100,
            full_scan: Duration::from_secs(3600),
            ..options()
        },
    )
    .await;
    let mut c = Imap::logged_in(&s).await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 6").await;
    c.run("SELECT INBOX").await;
    let listed = {
        let mut r = s.remote.lock().unwrap();
        r.list_delay = Duration::from_millis(400);
        r.mails.get_mut("f1").unwrap().push(mail("new", 99, false));
        r.list_requests
    };
    while s.remote.lock().unwrap().list_requests == listed {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    c.run("UID STORE 1 +FLAGS.SILENT (\\Seen \\Flagged)").await;
    c.run("UID MOVE 2 Sent").await;
    // Watch closely: the next listing would soon hide that something went wrong.
    let mut unseen = Vec::new();
    for _ in 0..80 {
        let status = c.run("STATUS INBOX (UNSEEN)").await;
        let count = status.split_once("UNSEEN ").unwrap().1;
        unseen.push(count.split(')').next().unwrap().parse::<u32>().unwrap());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    unseen.dedup();
    assert!(unseen.iter().all(|&n| n <= 5), "changes undone: {unseen:?}");
    c.wait_for("STATUS INBOX (MESSAGES UIDNEXT)", "(MESSAGES 6 UIDNEXT 8)")
        .await;
    c.run("NOOP").await;
    let flags = c.run("UID FETCH 1:2 (FLAGS)").await;
    assert_eq!(flags.matches(" FETCH (").count(), 1, "{flags}");
    assert!(flags.contains("(\\Seen \\Flagged)"), "{flags}");
    c.wait_for("STATUS Sent (MESSAGES UIDNEXT)", "(MESSAGES 1 UIDNEXT 2)")
        .await;
}

#[tokio::test]
async fn changes_many_mails_in_batches() {
    let mails = (1..=120)
        .map(|i| mail(&format!("m{i}"), i, false))
        .collect();
    let s = setup_with(
        mails,
        Options {
            page_size: 100,
            full_scan: Duration::from_secs(3600),
            ..options()
        },
    )
    .await;
    let mut c = Imap::logged_in(&s).await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 120").await;
    c.run("SELECT INBOX").await;
    let answer = c.run("STORE 1:* +FLAGS.SILENT (\\Seen)").await;
    assert_eq!(answer.matches("* OK Still working").count(), 2, "{answer}");
    s.remote.lock().unwrap().fail_next_updates = vec![StatusCode::INTERNAL_SERVER_ERROR; 1];
    let answer = c.run("MOVE 1:* Sent").await;
    assert!(answer.contains(" NO [UNAVAILABLE]"), "{answer}");
    assert!(!answer.contains("EXPUNGE"), "{answer}");
    let answer = c.run("MOVE 1:* Sent").await;
    assert_eq!(answer.matches(" EXPUNGE").count(), 120);
    assert!(answer.contains(" 1:120 1:120] Moved"), "{answer}");
    let r = s.remote.lock().unwrap();
    assert_eq!(r.updates.len(), 6);
    assert_eq!((r.mails["f1"].len(), r.mails["f2"].len()), (0, 120));
}

#[tokio::test]
async fn login_variants() {
    use base64::Engine;
    let s = setup(vec![]).await;
    let plain =
        |p: &str| base64::engine::general_purpose::STANDARD.encode(format!("\0{USER}\0{p}"));
    let mut c = Imap::connect(s.address).await;
    assert!(c.run("SELECT INBOX").await.contains(" NO "));
    assert!(c.run("NAMESPACE").await.contains(" NO "));
    assert!(c.run("FROBNICATE").await.contains("t3 BAD"));
    let wrong = c.run(&format!("LOGIN {USER} \"{PASSWORD}\"")).await;
    assert!(
        !wrong.contains(" OK "),
        "the mail.com password must not work: {wrong}"
    );
    assert_eq!(
        s.remote.lock().unwrap().logins,
        0,
        "nothing happens before a correct login"
    );
    assert!(
        c.run(&format!("AUTHENTICATE PLAIN {}", plain("x")))
            .await
            .contains("AUTHENTICATIONFAILED")
    );

    assert!(
        c.run(&format!("AUTHENTICATE PLAIN {}", plain(&s.password)))
            .await
            .contains(" OK ")
    );
    assert!(c.run("ID (\"name\" \"x\")").await.contains("* ID ("));
    assert!(c.run("NAMESPACE").await.contains("((\"\" \"/\")) NIL NIL"));

    let mut c = Imap::connect(s.address).await;
    c.send("a AUTHENTICATE PLAIN\r\n").await;
    c.until("+ \r\n").await;
    c.send(&format!("{}\r\n", plain(&s.password))).await;
    assert!(c.until("\r\n").await.starts_with("a OK"));

    let mut c = Imap::connect(s.address).await;
    c.send(&format!("a LOGIN {{{}}}\r\n", USER.len())).await;
    c.until("+ Go ahead\r\n").await;
    c.send(&format!("{USER} {{{}}}\r\n", s.password.len()))
        .await;
    c.until("+ Go ahead\r\n").await;
    c.send(&format!("{}\r\nb NOOP\r\n", s.password)).await;
    assert!(c.until("\r\n").await.starts_with("a OK"));
    assert!(c.until("\r\n").await.starts_with("b OK"));
    assert!(c.run("LOGOUT").await.contains("* BYE"));
}

#[tokio::test]
async fn idle_reports_new_changed_and_removed_mail() {
    let s = setup((1..=5).map(|i| mail(&format!("m{i}"), i, false)).collect()).await;
    let mut c = Imap::logged_in(&s).await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 5").await;
    c.run("SELECT INBOX").await;
    c.send("i IDLE\r\n").await;
    c.until("+ Waiting for changes\r\n").await;

    s.remote
        .lock()
        .unwrap()
        .mails
        .get_mut("f1")
        .unwrap()
        .push(mail("new", 99, false));
    c.until("* 6 EXISTS\r\n").await;
    // A star changes no counts, so only the complete listing can notice it.
    s.remote.lock().unwrap().mails.get_mut("f1").unwrap()[0].flagged = true;
    assert!(
        c.until("FLAGS (\\Flagged))\r\n")
            .await
            .contains(" FETCH (UID ")
    );
    s.remote
        .lock()
        .unwrap()
        .mails
        .get_mut("f1")
        .unwrap()
        .remove(1);
    c.until(" EXPUNGE\r\n").await;
    c.send("DONE\r\n").await;
    c.until("i OK").await;
    c.until("\r\n").await;
    assert!(c.run("UID SEARCH ALL").await.matches(' ').count() >= 5);
}

#[tokio::test]
async fn moved_mail_is_not_downloaded_again() {
    let s = setup(vec![mail("a", 1, true), mail("b", 2, true)]).await;
    let mut c = Imap::logged_in(&s).await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 2").await;
    {
        let mut remote = s.remote.lock().unwrap();
        let moved = remote.mails.get_mut("f1").unwrap().remove(0);
        remote.mails.insert("f2".into(), vec![moved]);
    }
    c.wait_for("STATUS Sent (MESSAGES)", "MESSAGES 1").await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 1").await;
    assert_eq!(s.remote.lock().unwrap().raw_downloads.len(), 2);
}

#[tokio::test]
async fn a_restart_keeps_uids_and_downloads_nothing_twice() {
    let s = setup((1..=5).map(|i| mail(&format!("m{i}"), i, true)).collect()).await;
    let mut c = Imap::logged_in(&s).await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 5").await;
    let query = "UID FETCH 1:* (BODY.PEEK[HEADER.FIELDS (MESSAGE-ID)])";
    c.run("SELECT INBOX").await;
    let before = c.run(query).await;

    let (address, password) = run_bridge(&s.dir, s.endpoints.clone()).await;
    let mut c = Imap::connect(address).await;
    c.run(&format!("LOGIN {USER} {password}")).await;
    assert!(
        c.run("SELECT INBOX").await.contains("* 5 EXISTS"),
        "there before any syncing"
    );
    let mails = |answer: &str| answer.rsplit_once(")\r\nt").unwrap().0.to_owned();
    assert_eq!(mails(&c.run(query).await), mails(&before));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(s.remote.lock().unwrap().raw_downloads.len(), 5);
}

#[tokio::test]
async fn recovers_from_errors_while_downloading() {
    let s = setup((1..=6).map(|i| mail(&format!("m{i}"), i, true)).collect()).await;
    s.remote.lock().unwrap().fail_next_raw = vec![
        StatusCode::BAD_GATEWAY,
        StatusCode::NOT_FOUND,
        StatusCode::FORBIDDEN,
        StatusCode::SERVICE_UNAVAILABLE,
    ];
    let mut c = Imap::logged_in(&s).await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 6").await;
}

/// Checking for changes must stay cheap, however large the folder is.
#[tokio::test]
async fn asks_mail_com_for_as_little_as_possible() {
    let options = Options {
        full_scan: Duration::from_secs(3600),
        ..options()
    };
    let s = setup_with(
        (1..=40).map(|i| mail(&format!("m{i}"), i, true)).collect(),
        options,
    )
    .await;
    let requests = || {
        let r = s.remote.lock().unwrap();
        (r.folder_requests, r.list_requests, r.raw_downloads.len())
    };
    let mut c = Imap::logged_in(&s).await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 40)").await;
    assert_eq!(
        requests().1,
        21,
        "20 pages of the inbox and 1 of the empty folder, once"
    );

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(requests().1, 21, "nothing is listed while nothing changes");

    s.remote
        .lock()
        .unwrap()
        .mails
        .get_mut("f1")
        .unwrap()
        .push(mail("new", 99, false));
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 41)").await;
    s.remote
        .lock()
        .unwrap()
        .mails
        .get_mut("f1")
        .unwrap()
        .retain(|m| m.id != "m40");
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 40)").await;
    assert_eq!(
        (requests().1, requests().2),
        (23, 41),
        "one page each for a new and a deleted mail"
    );

    drop(c);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let before = requests();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        requests(),
        before,
        "silent while no mail client is connected"
    );

    let (address, password) = run_bridge_with(
        &s.dir,
        s.endpoints.clone(),
        Options {
            full_scan: Duration::from_secs(3600),
            ..self::options()
        },
    )
    .await;
    let mut c = Imap::connect(address).await;
    c.run(&format!("LOGIN {USER} {password}")).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        (requests().1, requests().2),
        (24, 41),
        "a restart only looks at the newest mails"
    );
}

/// One unread mail replaced by another leaves the counts as they were.
#[tokio::test]
async fn notices_a_swapped_mail_without_a_full_listing() {
    let options = Options {
        recent_scan: Duration::from_millis(200),
        full_scan: Duration::from_secs(3600),
        ..options()
    };
    let mails = (1..=20).map(|i| mail(&format!("m{i}"), i, false)).collect();
    let s = setup_with(mails, options).await;
    let mut c = Imap::logged_in(&s).await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 20)").await;
    {
        let mut r = s.remote.lock().unwrap();
        let inbox = r.mails.get_mut("f1").unwrap();
        inbox.retain(|m| m.id != "m19");
        inbox.push(mail("new", 99, false));
        r.list_requests = 0;
    }
    c.wait_for("STATUS INBOX (UIDNEXT)", "UIDNEXT 22)").await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 20)").await;
    let requests = s.remote.lock().unwrap().list_requests;
    assert!(requests <= 5, "{requests} of 11 pages were listed");
}

#[tokio::test]
async fn announces_a_large_download_in_few_steps() {
    let options = Options {
        pause: Duration::from_millis(5),
        page_size: 100,
        full_scan: Duration::from_secs(3600),
        announce: Duration::from_secs(60),
        ..options()
    };
    let s = setup_with(
        (1..=90).map(|i| mail(&format!("m{i}"), i, true)).collect(),
        options,
    )
    .await;
    let mut c = Imap::logged_in(&s).await;
    c.run("SELECT INBOX").await;
    c.send("i IDLE\r\n").await;
    let text = c.until("* 90 EXISTS\r\n").await;
    assert!(text.matches(" EXISTS").count() <= 2, "{text}");

    // A single new mail shows up right away.
    s.remote
        .lock()
        .unwrap()
        .mails
        .get_mut("f1")
        .unwrap()
        .push(mail("new", 99, false));
    c.until("* 91 EXISTS\r\n").await;
}

/// Thunderbird asks right after logging in, and deletes folders that are not listed.
#[tokio::test]
async fn never_answers_with_an_unfinished_folder_list() {
    let s = setup(vec![]).await;
    s.remote.lock().unwrap().delay = Duration::from_millis(200);
    let mut c = Imap::logged_in(&s).await;
    let list = c.run("LIST \"\" \"*\"").await;
    assert_eq!(list.matches("* LIST").count(), 2, "{list}");

    let s = setup(vec![]).await;
    s.remote.lock().unwrap().delay = Duration::from_secs(30);
    let mut c = Imap::logged_in(&s).await;
    for command in ["LIST \"\" \"*\"", "LSUB \"\" \"*\"", "SELECT INBOX"] {
        let answer = c.run(command).await;
        assert!(answer.contains(" NO [UNAVAILABLE]"), "{command}: {answer}");
        assert!(!answer.contains("* "), "{answer}");
    }
}

/// Clients list folders only once, right after logging in.
#[tokio::test]
async fn lists_folders_made_while_no_client_was_connected() {
    let s = setup(vec![]).await;
    let mut c = Imap::logged_in(&s).await;
    let list = c.run("LIST \"\" \"*\"").await;
    assert_eq!(list.matches("* LIST").count(), 2, "{list}");
    drop(c);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let add = |id: &str, delay| {
        let mut r = s.remote.lock().unwrap();
        r.folders
            .push((id.into(), id.into(), "USER_DEFINED".into()));
        r.delay = delay;
    };
    add("later", Duration::from_millis(150));
    let mut c = Imap::logged_in(&s).await;
    let list = c.run("LIST \"\" \"*\"").await;
    assert_eq!(list.matches("* LIST").count(), 3, "{list}");
    drop(c);
    tokio::time::sleep(Duration::from_millis(600)).await;

    // When mail.com is too slow, the list from last time has to do.
    add("too late", Duration::from_secs(30));
    let mut c = Imap::logged_in(&s).await;
    let list = c.run("LIST \"\" \"*\"").await;
    assert_eq!(list.matches("* LIST").count(), 3, "{list}");
    assert!(list.contains(" OK "), "{list}");
}

/// A second opinion from a client that we did not write.
#[tokio::test]
async fn works_with_python_imaplib() {
    let nested = "From: x@example.org\r\nSubject: nested\r\nMIME-Version: 1.0\r\n\
        Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\n\
        Content-Type: text/plain\r\n\r\nfirst part\r\n--b\r\n\
        Content-Type: application/pdf; name=\"x.pdf\"\r\n\
        Content-Transfer-Encoding: base64\r\n\r\nQUFB\r\n--b--\r\n";
    let nested = FakeMail {
        id: "n".into(),
        date: 5,
        raw: nested.into(),
        ..Default::default()
    };
    let s = setup(vec![mail("a", 1, true), nested, mail("b", 9, false)]).await;
    let mut c = Imap::logged_in(&s).await;
    c.wait_for("STATUS INBOX (MESSAGES)", "MESSAGES 3").await;
    let output = tokio::process::Command::new("python3")
        .args([
            "-I",
            "tests/imaplib_check.py",
            USER,
            &s.address.port().to_string(),
        ])
        .env("MAILCOM_BRIDGE_PASS", &s.password)
        .kill_on_drop(true)
        .output();
    let output = timeout(Duration::from_secs(30), output)
        .await
        .expect("too slow")
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("part 1 matches"), "{text}");
}

/// Roughly the size of a real mailbox. Run with `cargo test --release -- --ignored`.
#[tokio::test]
#[ignore = "takes several seconds, and far longer without --release"]
async fn handles_a_large_mailbox() {
    let s = setup(
        (0..4500)
            .map(|i| mail(&format!("m{i}"), i, i % 5 != 0))
            .collect(),
    )
    .await;
    let begin = std::time::Instant::now();
    let mut c = Imap::logged_in(&s).await;
    while !c
        .run("STATUS INBOX (MESSAGES)")
        .await
        .contains("MESSAGES 4500)")
    {
        assert!(
            begin.elapsed() < Duration::from_secs(50),
            "syncing is too slow"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!("synced after {:?}", begin.elapsed());
    for command in [
        "SELECT INBOX",
        "UID FETCH 1:* (UID RFC822.SIZE FLAGS BODY.PEEK[HEADER.FIELDS (From To Subject Date)])",
        "UID SEARCH BODY \"body of m4499\"",
    ] {
        let begin = std::time::Instant::now();
        let answer = c.run(command).await;
        println!(
            "{:?} for {} bytes: {command}",
            begin.elapsed(),
            answer.len()
        );
        assert!(answer.contains(" OK "));
    }
    assert_eq!(s.remote.lock().unwrap().raw_downloads.len(), 4500);
}

/// Runs the bridge against the fake server for trying out real mail clients:
/// `BRIDGE_SECONDS=60 cargo test --test imap manual -- --ignored --nocapture`
#[tokio::test]
#[ignore = "for manual use"]
async fn manual_server() {
    let number = |name: &str, or: u64| std::env::var(name).map_or(or, |v| v.parse().unwrap());
    let (remote, endpoints) = start().await;
    {
        let mut r = remote.lock().unwrap();
        r.delay = Duration::from_millis(number("BRIDGE_DELAY", 200));
        let more = [
            ("Drafts", "DRAFTS"),
            ("Trash", "TRASH"),
            ("Spam", "SPAM"),
            ("Projekt Ä", "USER_DEFINED"),
        ];
        let more = more.into_iter().enumerate();
        let more = more.map(|(i, (name, kind))| (format!("x{i}"), name.into(), kind.into()));
        let more: Vec<(String, String, String)> = more.collect();
        // Folders that turn up later, to see how clients notice them.
        let (remote, late) = (remote.clone(), number("BRIDGE_LATE_FOLDERS", 0));
        if late == 0 {
            r.folders.extend(more);
        } else {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(late)).await;
                remote.lock().unwrap().folders.extend(more);
            });
        }
        let (begin, step) = (1_700_000_000_000, 10_800_000);
        let inbox = (0..number("BRIDGE_MAILS", 300) as i64)
            .map(|i| mail(&format!("m{i}"), begin + i * step, i % 4 != 0));
        r.mails.insert("f1".into(), inbox.collect());
        r.mails.insert("f2".into(), vec![mail("s1", begin, true)]);
        for _ in 0..number("BRIDGE_SEND_FAILURES", 0) {
            r.fail_next_sends.push(Some(StatusCode::BAD_GATEWAY));
        }
    }
    let name = format!("mcb-manual-{:x}", rand::random::<u64>());
    let dir = TempDir(std::env::temp_dir().join(name));
    let options = Options {
        folder_wait: Duration::from_secs(number("BRIDGE_FOLDER_WAIT", 60)),
        announce: Duration::from_secs(number("BRIDGE_ANNOUNCE", 600)),
        poll: Duration::from_secs(number("BRIDGE_POLL", 300)),
        pause: Duration::from_millis(number("BRIDGE_PAUSE", 1500)),
        ..Options::default()
    };
    let (imap, smtp, password) = run_servers(&dir, endpoints, options).await;
    println!("READY {} {} {USER} {password}", imap.port(), smtp.port());
    tokio::time::sleep(Duration::from_secs(number("BRIDGE_SECONDS", 60))).await;
    let r = remote.lock().unwrap();
    println!(
        "downloads {}, listings {}",
        r.raw_downloads.len(),
        r.list_requests
    );
    for (what, bodies) in [
        ("change", &r.updates),
        ("sent", &r.sent),
        ("draft", &r.drafts),
    ] {
        for body in bodies {
            println!("{what} {body}");
        }
    }
    for (id, _, kind) in &r.folders {
        println!("{kind} has {}", r.mails.get(id).map_or(0, Vec::len));
    }
}
