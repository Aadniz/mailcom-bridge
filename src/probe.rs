//! Tests with the real mail.com that the user can run. They say what they do, and
//! change nothing but the mails that are meant for it.

use std::io::{IsTerminal, Write};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::time::sleep;

use crate::api::{Client, Folder, Mail};
use crate::compose::compose;

/// How long mail.com gets to show a change in its lists.
pub const PAUSE: Duration = Duration::from_secs(3);

pub fn show_folders(folders: &[Folder]) {
    println!("{:>8} {:>8}  Folder", "Mails", "Unread");
    for f in folders {
        println!(
            "{:>8} {:>8}  {} [{}]",
            f.total,
            f.unread,
            f.path.join("/"),
            f.kind
        );
    }
}

/// Checks that downloading a mail works and does not mark it as read.
pub async fn reading(client: &Client, unread: bool) -> Result<()> {
    let folders = client.folders().await?;
    show_folders(&folders);
    let inbox = folders
        .iter()
        .find(|f| f.kind == "INBOX")
        .context("there is no inbox")?;
    let page = client.mails(&inbox.id, 0, 50).await?;
    println!(
        "\nListing: ok, {} of {} mails read from the list",
        page.mails.len(),
        page.total
    );

    match page.mails.iter().find(|m| m.read) {
        Some(mail) => check_download(client, inbox, mail).await?,
        None => println!("No read mail among the newest 50, skipping that check"),
    }
    if unread {
        let candidates: Vec<_> = page.mails.iter().filter(|m| !m.read).take(9).collect();
        match pick(&candidates)? {
            Some(mail) => check_download(client, inbox, mail).await?,
            None => println!("Unread check skipped"),
        }
    }
    Ok(())
}

/// The only folder whose mail the test of changes touches.
const TEST_FOLDER: &str = "Some test";

/// Changes one mail in the test folder in every way the bridge can, checks each
/// result in mail.com's own list, and puts everything back.
pub async fn changing(client: &Client, pause: Duration) -> Result<()> {
    let folders = client.folders().await?;
    let folder = folders
        .iter()
        .find(|f| f.path == [TEST_FOLDER])
        .with_context(|| {
            format!("make a folder named {TEST_FOLDER} on mail.com and put a test mail in it")
        })?;
    let trash = folders
        .iter()
        .find(|f| f.kind == "TRASH")
        .context("there is no trash folder")?;
    let find = async |folder: &Folder, id: &str| -> Result<Option<Mail>> {
        sleep(pause).await;
        let page = client.mails(&folder.id, 0, 100).await?;
        Ok(page.mails.into_iter().find(|m| m.id == id))
    };
    let page = client.mails(&folder.id, 0, 100).await?;
    let mail = page
        .mails
        .into_iter()
        .next()
        .with_context(|| format!("the folder {TEST_FOLDER} is empty"))?;
    let ids = [mail.id.clone()];
    println!(
        "Testing with the newest of {} mails in {TEST_FOLDER}",
        page.total
    );
    let mut failed = false;
    let mut report = |name: &str, ok: bool| {
        println!("  {name}: {}", if ok { "ok" } else { "FAILED" });
        failed |= !ok;
    };

    for read in [!mail.read, mail.read] {
        client.set_flags(&ids, Some(read), None).await?;
        let now = find(folder, &mail.id).await?;
        let name = if read {
            "mark as read"
        } else {
            "mark as unread"
        };
        report(
            name,
            now.is_some_and(|m| m.read == read && m.flagged == mail.flagged),
        );
    }
    for flagged in [!mail.flagged, mail.flagged] {
        client.set_flags(&ids, None, Some(flagged)).await?;
        let now = find(folder, &mail.id).await?;
        let name = if flagged {
            "add a star"
        } else {
            "remove the star"
        };
        report(
            name,
            now.is_some_and(|m| m.flagged == flagged && m.read == mail.read),
        );
    }
    client.move_mails(&ids, &trash.id, &trash.kind).await?;
    let gone = find(folder, &mail.id).await?.is_none();
    report("move to trash: it left the folder", gone);
    let there = find(trash, &mail.id).await?;
    report("move to trash: it kept its id", there.is_some());
    if let Some(there) = there {
        let same = there.internal_date == mail.internal_date;
        report("move to trash: it kept its date", same);
        client.move_mails(&ids, &folder.id, &folder.kind).await?;
        let back = find(folder, &mail.id).await?;
        report("move back", back.is_some());
    } else {
        println!("  The test mail is still in the trash; please move it back yourself.");
    }
    if failed {
        bail!("not everything worked as expected");
    }
    println!("All changes work, and the test mail is as it was.");
    Ok(())
}

/// The smallest picture there is.
const PICTURE: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

const GREETING: &str = "Gr\u{fc}\u{df}e \u{6771}\u{4eac}";

/// Saves a draft and sends a mail to `recipient`, and compares what mail.com made
/// of them with what they should be.
pub async fn sending(
    client: &Client,
    account: &str,
    recipient: &str,
    pause: Duration,
) -> Result<()> {
    let folders = client.folders().await?;
    let draft = save_draft(client, account, recipient, &folders, pause).await;
    let sent = send_mail(client, account, recipient, &folders, pause).await;
    let mut failed = false;
    for (what, result) in [("the draft", draft), ("the mail", sent)] {
        match result {
            Ok(fine) => failed |= !fine,
            Err(e) => {
                println!("PROBLEM with {what}: {e:#}");
                failed = true;
            }
        }
    }
    if failed {
        bail!("not everything worked as expected");
    }
    println!("Sending works. Please check the mail at {recipient} too, also its spam folder.");
    Ok(())
}

fn folder<'a>(folders: &'a [Folder], kind: &str) -> Result<&'a Folder> {
    let found = folders.iter().find(|f| f.kind == kind);
    found.with_context(|| format!("there is no folder of the type {kind}"))
}

/// Returns whether all checks went well.
async fn save_draft(
    client: &Client,
    account: &str,
    recipient: &str,
    folders: &[Folder],
    pause: Duration,
) -> Result<bool> {
    let mut failed = false;
    let mut report = |name: &str, ok: bool| {
        println!("  {name}: {}", if ok { "ok" } else { "FAILED" });
        failed |= !ok;
    };

    println!("Saving a draft in plain text");
    let long = "A long line that must not be broken. ".repeat(6);
    let text = format!("{GREETING}\r\n\r\n{long}\r\n> quoted\r\n");
    let raw = format!(
        "From: {account}\r\nTo: {recipient}\r\nSubject: Draft from mailcom-bridge\r\n\
         Content-Type: text/plain; charset=UTF-8\r\n\r\n{text}"
    );
    let draft = compose(raw.as_bytes(), account, None)?.mail;
    let id = client.create_draft(&draft).await?;
    sleep(pause).await;
    let listed = client.mails(&folder(folders, "DRAFTS")?.id, 0, 20).await?;
    let listed = listed.mails.iter().find(|m| m.id == id);
    report("it is in the drafts folder", listed.is_some());
    report("it counts as read", listed.is_some_and(|m| m.read));
    let copy = client.raw_mail(&id).await?;
    println!("  mail.com made this of it: {}", structure(&copy));
    let copy = compose(&copy, account, None)?.mail;
    let words = |text: Option<&str>| -> Vec<String> {
        let words = text.unwrap_or_default().split_whitespace();
        words.map(str::to_owned).collect()
    };
    let lines = |text: Option<&str>| text.unwrap_or_default().trim_end().lines().count();
    let (before, after) = (
        draft.plaintext_body.as_deref(),
        copy.plaintext_body.as_deref(),
    );
    let same = words(before) == words(after) && lines(before) == lines(after);
    report("the text is the same", same);
    if !same {
        println!("    it reads {after:?}");
    }
    let (before, after) = (&draft.mail_header, &copy.mail_header);
    report("the subject is the same", before.subject == after.subject);
    report("the recipient is the same", before.to == after.to);
    let trash = folder(folders, "TRASH")?;
    client
        .move_mails(&[id], &trash.id, &trash.kind)
        .await
        .context("the test draft is still in the drafts folder")?;
    println!("  The draft is in the trash now.");
    Ok(!failed)
}

/// Returns whether all checks went well.
async fn send_mail(
    client: &Client,
    account: &str,
    recipient: &str,
    folders: &[Folder],
    pause: Duration,
) -> Result<bool> {
    let mut failed = false;
    let mut report = |name: &str, ok: bool| {
        println!("  {name}: {}", if ok { "ok" } else { "FAILED" });
        failed |= !ok;
    };

    println!("Sending a mail with a picture and two files");
    let mark = format!("Test {:08x}", rand::random::<u32>());
    let bytes: Vec<u8> = (0..=255).collect();
    let raw = format!(
        "From: {account}\r\nTo: {recipient}\r\nSubject: {mark} from mailcom-bridge\r\n\
         Content-Type: multipart/mixed; boundary=m\r\n\r\n\
         --m\r\nContent-Type: multipart/related; boundary=r\r\n\r\n\
         --r\r\nContent-Type: text/html; charset=UTF-8\r\n\r\n\
         <html><body><p>This is a <b>test</b> of mailcom-bridge: {GREETING}</p>\
         <p><img src=\"cid:dot@bridge\" width=\"40\" height=\"40\"></p></body></html>\r\n\
         --r\r\nContent-Type: image/png\r\nContent-ID: <dot@bridge>\r\n\
         Content-Disposition: inline; filename=dot.png\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{PICTURE}\r\n--r--\r\n\
         --m\r\nContent-Type: text/plain; charset=UTF-8\r\n\
         Content-Disposition: attachment; filename*=UTF-8''gr%C3%BC%C3%9Fe.txt\r\n\r\n\
         one\r\ntwo\r\n\r\n\
         --m\r\nContent-Type: application/octet-stream\r\n\
         Content-Disposition: attachment; filename=bytes.bin\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{}\r\n--m--\r\n",
        STANDARD.encode(&bytes)
    );
    let mail = compose(raw.as_bytes(), account, Some(&[recipient.to_owned()]))?.mail;
    client.send_mail(&mail).await?;
    println!("  mail.com accepted it.");
    let mut copy = None;
    for attempt in 1..=3 {
        sleep(pause * attempt).await;
        let page = client.mails(&folder(folders, "SENT")?.id, 0, 20).await?;
        copy = page.mails.into_iter().find(|m| m.subject.contains(&mark));
        if copy.is_some() {
            break;
        }
    }
    report("a copy is in the sent folder", copy.is_some());
    if let Some(copy) = copy {
        let raw = client.raw_mail(&copy.id).await?;
        println!("  mail.com made this of it: {}", structure(&raw));
        let copy = compose(&raw, account, None)?.mail;
        let html = copy.html_body.as_deref().unwrap_or_default();
        let complete = html.contains("<b>test</b>") && html.contains(GREETING);
        report("the text", complete);
        if !complete {
            println!("    it reads {html:?}");
        }
        for file in &mail.attachments {
            let name = &file.filename;
            let same = copy.attachments.iter().find(|c| c.filename == *name);
            report(
                &format!("the contents of {name}"),
                same.is_some_and(|c| c.base64data == file.base64data),
            );
            if file.inline {
                let id = same.and_then(|c| c.content_id.as_deref());
                let shown = id.is_some_and(|id| html.contains(&format!("cid:{id}")));
                report("the picture belongs to the text", shown);
            }
        }
    }
    Ok(!failed)
}

/// The types of the parts of a mail, such as `multipart/mixed(text/html image/png)`.
fn structure(raw: &[u8]) -> String {
    fn describe(part: &crate::imap::mime::Part) -> String {
        let kind = format!("{}/{}", part.kind.main, part.kind.sub);
        if part.children.is_empty() {
            return kind;
        }
        let children: Vec<_> = part.children.iter().map(describe).collect();
        format!("{kind}({})", children.join(" "))
    }
    describe(&crate::imap::mime::parse(raw))
}

fn pick<'a>(mails: &[&'a Mail]) -> Result<Option<&'a Mail>> {
    if mails.is_empty() || !std::io::stdin().is_terminal() {
        return Ok(None);
    }
    println!("\nUnread mails:");
    for (i, mail) in mails.iter().enumerate() {
        let subject: String = mail
            .subject
            .chars()
            .filter(|c| !c.is_control())
            .take(70)
            .collect();
        println!("  {}. {subject}", i + 1);
    }
    print!("Number of a mail that may become read if this goes wrong (Enter to skip): ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line
        .trim()
        .parse::<usize>()
        .ok()
        .and_then(|n| mails.get(n.checked_sub(1)?).copied()))
}

async fn check_download(client: &Client, inbox: &Folder, mail: &Mail) -> Result<()> {
    let state = if mail.read { "read" } else { "unread" };
    let raw = client.raw_mail(&mail.id).await?;
    let has_headers = starts_with_header(&raw);
    println!(
        "Download of a {state} mail: ok, {} bytes (list says {}), headers {}",
        raw.len(),
        mail.size,
        if has_headers {
            "look right"
        } else {
            "NOT RECOGNISED"
        }
    );
    sleep(PAUSE).await;
    let after = client.mails(&inbox.id, 0, 50).await?;
    let after = after.mails.iter().find(|m| m.id == mail.id);
    match after {
        Some(after) if after.read == mail.read => println!("  It is still {state}: ok"),
        Some(_) => println!("  PROBLEM: downloading changed it from {state}"),
        None => println!("  PROBLEM: the mail or its id is gone from the list"),
    }
    Ok(())
}

/// The first line of a message should be a header field such as `Received: ...`.
fn starts_with_header(raw: &[u8]) -> bool {
    let line = raw.split(|&b| b == b'\n').next().unwrap_or_default();
    line.iter()
        .position(|&b| b == b':')
        .is_some_and(|i| i > 0 && line[..i].iter().all(|b| b.is_ascii_graphic()))
}
