//! Turns a mail written in a mail client into what mail.com's website would send.
//!
//! mail.com does not take a finished message but its texts and files, and builds
//! the message from them. Everything that would get lost on the way without the
//! writer noticing is refused instead.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use mail_parser::decoders::base64::base64_decode;
use mail_parser::decoders::html::text_to_html;
use mail_parser::decoders::quoted_printable::quoted_printable_decode;
use mail_parser::{Address, Encoding, Message, MessageParser, MessagePart, MimeHeaders, PartType};

use crate::api::{Attachment, Outgoing, OutgoingHeader};
use crate::imap::mime;

/// Why a mail cannot be sent or saved, in words for its writer.
#[derive(Debug, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct Unsuitable(String);

type Result<T> = std::result::Result<T, Unsuitable>;

fn unsuitable<T>(reason: impl Into<String>) -> Result<T> {
    Err(Unsuitable(reason.into()))
}

#[derive(Debug)]
pub struct Composed {
    pub mail: Outgoing,
    /// The mail client's own id for this mail; mail.com gives it another one.
    pub message_id: Option<String>,
    /// Message-IDs of the mails that this one answers or forwards.
    pub answers: Option<String>,
    pub forwards: Option<String>,
}

/// Converts a mail that `account` is sending to `recipients`, or a draft if there
/// are none given.
pub fn compose(raw: &[u8], account: &str, recipients: Option<&[String]>) -> Result<Composed> {
    let Some(message) = MessageParser::default().parse(raw) else {
        return unsuitable("This is not a readable mail");
    };
    let from = addresses(message.from())?;
    let [(_, sender)] = from.as_slice() else {
        return unsuitable("The mail needs exactly one sender");
    };
    if !sender.eq_ignore_ascii_case(account) {
        return unsuitable(format!("mail.com only sends mail from {account}"));
    }
    let to = addresses(message.to())?;
    let cc = addresses(message.cc())?;
    let bcc = match recipients {
        None => addresses(message.bcc())?,
        Some(recipients) => {
            let recipients = recipients
                .iter()
                .map(|a| ascii_domain(a))
                .collect::<Result<Vec<_>>>()?;
            let named = |a: &str| to.iter().chain(&cc).any(|(_, b)| b.eq_ignore_ascii_case(a));
            let wanted = |a: &str| recipients.iter().any(|b| b.eq_ignore_ascii_case(a));
            // mail.com sends to everyone in the header, so it must not name others.
            if let Some((_, other)) = to.iter().chain(&cc).find(|(_, a)| !wanted(a)) {
                return unsuitable(format!(
                    "{other} is in To or Cc but should not get the mail, which mail.com cannot do"
                ));
            }
            let hidden = recipients.iter().filter(|a| !named(a));
            hidden.map(|a| (String::new(), a.clone())).collect()
        }
    };
    let reply_to = addresses(message.reply_to())?;
    if reply_to.len() > 1 {
        return unsuitable("mail.com allows only one Reply-To address");
    }

    let mut content = Content {
        raw,
        message: &message,
        body: None,
        attachments: Vec::new(),
    };
    content.collect(0)?;
    let (html_body, plaintext_body) = match content.body {
        Some(Body::Html(html)) => (Some(html), None),
        Some(Body::Text(text)) => (None, Some(text)),
        None => (None, Some(String::new())),
    };
    let header = &raw[..mime::header_end(raw)];
    let formatted = |list: Vec<_>| -> Vec<String> { list.iter().map(format_address).collect() };
    let from = format_address(&from[0]);
    Ok(Composed {
        message_id: ids(header, "message-id").into_iter().next(),
        answers: ids(header, "in-reply-to").into_iter().next(),
        forwards: match ids(header, "x-forwarded-message-id").as_slice() {
            [one] => Some(one.clone()),
            _ => None,
        },
        mail: Outgoing {
            mail_header: OutgoingHeader {
                message_type: "MAIL",
                to: formatted(to),
                cc: formatted(cc),
                bcc: formatted(bcc),
                subject: subject(&message),
                reply_to: formatted(reply_to).pop(),
                priority: priority(header),
                disposition_notification_to: mime::field(header, "disposition-notification-to")
                    .map(|_| vec![from.clone()]),
                from,
            },
            html_body,
            plaintext_body,
            attachments: content.attachments,
            ..Default::default()
        },
    })
}

/// The subject as mail.com's lists show it.
pub fn subject(message: &Message) -> String {
    printable(message.subject().unwrap_or_default())
}

enum Body {
    Text(String),
    Html(String),
}

struct Content<'a> {
    raw: &'a [u8],
    message: &'a Message<'a>,
    body: Option<Body>,
    attachments: Vec<Attachment>,
}

impl Content<'_> {
    fn collect(&mut self, id: usize) -> Result<()> {
        let message = self.message;
        let Some(part) = message.parts.get(id) else {
            return unsuitable("This is not a readable mail");
        };
        let (main, sub) = kind(part);
        match (main.as_str(), sub.as_str()) {
            ("multipart", "signed" | "encrypted")
            | ("application", "pkcs7-mime" | "x-pkcs7-mime") => {
                return unsuitable(
                    "mail.com would break the signature or encryption of this mail; \
                     turn both off to send or save it",
                );
            }
            ("multipart", "report") => {
                return unsuitable("Read receipts and other reports cannot go through mail.com");
            }
            _ => {}
        }
        match &part.body {
            PartType::Multipart(children) if sub == "alternative" => {
                // The website sends only the HTML of a mail that has both.
                let before = self.body.take();
                let mut best = None;
                for &child in children {
                    self.collect(child as usize)?;
                    match (&best, self.body.take()) {
                        (_, Some(html @ Body::Html(_))) => best = Some(html),
                        (None, text) => best = text,
                        _ => {}
                    }
                }
                self.body = before;
                if let Some(best) = best {
                    self.add(best);
                }
            }
            PartType::Multipart(children) => {
                for &child in children {
                    self.collect(child as usize)?;
                }
            }
            PartType::Text(text) if is_body(part) && sub == "plain" => {
                let text = unix_lines(text);
                let param = |name| {
                    let kind = part.content_type()?;
                    Some(kind.attribute(name)?.to_ascii_lowercase())
                };
                self.add(Body::Text(
                    if param("format").as_deref() == Some("flowed") {
                        unflow(&text, param("delsp").as_deref() == Some("yes"))
                    } else {
                        text
                    },
                ));
            }
            PartType::Html(html) if is_body(part) => self.add(Body::Html(unix_lines(html))),
            _ => self.attach(part, main, sub)?,
        }
        Ok(())
    }

    fn add(&mut self, new: Body) {
        self.body = Some(match (self.body.take(), new) {
            (None, new) => new,
            (Some(Body::Text(a)), Body::Text(b)) => Body::Text(a + "\n" + &b),
            (Some(Body::Html(a)), Body::Html(b)) => Body::Html(a + &b),
            (Some(Body::Html(a)), Body::Text(b)) => Body::Html(a + &text_to_html(&b)),
            (Some(Body::Text(a)), Body::Html(b)) => Body::Html(text_to_html(&a) + &b),
        });
    }

    fn attach(&mut self, part: &MessagePart, main: String, sub: String) -> Result<()> {
        let body = self
            .raw
            .get(part.offset_body as usize..part.offset_end as usize)
            .unwrap_or_default();
        // The exact bytes of the file, whatever its character set.
        let data = match part.encoding {
            _ if part.is_encoding_problem => None,
            Encoding::None => Some(body.to_vec()),
            Encoding::Base64 => base64_decode(body),
            Encoding::QuotedPrintable => quoted_printable_decode(body),
        };
        let filename = part.attachment_name().map(printable);
        let filename = filename.filter(|n| !n.is_empty()).unwrap_or_else(|| {
            let number = self.attachments.len() + 1;
            match (&part.body, sub.as_str()) {
                (PartType::Message(_), _) => format!("message-{number}.eml"),
                (_, "calendar") => format!("invitation-{number}.ics"),
                _ => format!("attachment-{number}"),
            }
        });
        let Some(data) = data else {
            return unsuitable(format!("The attachment {filename} is damaged"));
        };
        let is_attachment = part
            .content_disposition()
            .is_some_and(|d| d.ctype().eq_ignore_ascii_case("attachment"));
        let content_id = part.content_id().map(str::to_owned);
        self.attachments.push(Attachment {
            base64data: STANDARD.encode(data),
            filename,
            content_type: format!("{main}/{sub}"),
            inline: content_id.is_some() && !is_attachment,
            content_id,
        });
        Ok(())
    }
}

fn kind(part: &MessagePart) -> (String, String) {
    let default = match &part.body {
        PartType::Multipart(_) => ("multipart", "mixed"),
        PartType::Message(_) => ("message", "rfc822"),
        PartType::Text(_) => ("text", "plain"),
        PartType::Html(_) => ("text", "html"),
        PartType::Binary(_) | PartType::InlineBinary(_) => ("application", "octet-stream"),
    };
    match part.content_type() {
        Some(kind) => (
            kind.ctype().to_ascii_lowercase(),
            kind.subtype().unwrap_or(default.1).to_ascii_lowercase(),
        ),
        None => (default.0.into(), default.1.into()),
    }
}

/// Whether a text belongs into the mail rather than being a file.
fn is_body(part: &MessagePart) -> bool {
    part.attachment_name().is_none()
        && part
            .content_disposition()
            .is_none_or(|d| !d.ctype().eq_ignore_ascii_case("attachment"))
}

fn unix_lines(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn printable(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// Name (or nothing) and address.
type NamedAddress = (String, String);

fn addresses(field: Option<&Address>) -> Result<Vec<NamedAddress>> {
    let mut out = Vec::new();
    for address in field.into_iter().flat_map(Address::iter) {
        let Some(email) = address.address() else {
            let name = printable(address.name().unwrap_or("An entry"));
            return unsuitable(format!("{name} is not an email address"));
        };
        let name = printable(address.name().unwrap_or_default());
        out.push((name.trim().to_owned(), ascii_domain(email)?));
    }
    Ok(out)
}

/// Domains go to mail.com in their ASCII form.
fn ascii_domain(address: &str) -> Result<String> {
    let parts = address.rsplit_once('@').filter(|(local, _)| {
        !local.is_empty() && !local.contains(|c: char| c.is_control() || c.is_whitespace())
    });
    let domain = parts.and_then(|(_, domain)| url::Host::parse(domain).ok());
    match (parts, domain) {
        (Some((local, _)), Some(domain)) => Ok(format!("{local}@{domain}")),
        _ => unsuitable(format!("{} is not an email address", printable(address))),
    }
}

fn format_address((name, address): &NamedAddress) -> String {
    if name.is_empty() {
        address.clone()
    } else {
        let name = name.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{name}\" <{address}>")
    }
}

/// The Message-IDs in a header field, without their angle brackets.
pub fn ids(header: &[u8], name: &str) -> Vec<String> {
    let value = mime::field(header, name).unwrap_or_default();
    value
        .split('<')
        .skip(1)
        .filter_map(|s| Some(s.split_once('>')?.0.trim().to_owned()))
        .filter(|id| !id.is_empty())
        .collect()
}

/// The website knows only high, normal and low.
fn priority(header: &[u8]) -> Option<&'static str> {
    match mime::field(header, "x-priority")?.trim().chars().next()? {
        '1' | '2' => Some("1"),
        '4' | '5' => Some("5"),
        _ => None,
    }
}

/// Joins lines that a mail client broke only for transport (RFC 3676).
fn unflow(text: &str, delete_space: bool) -> String {
    let mut out = String::new();
    // Quote depth of the paragraph that the next line may continue.
    let mut open: Option<usize> = None;
    for line in text.split_terminator('\n') {
        let content = line.trim_start_matches('>');
        let depth = line.len() - content.len();
        let content = content.strip_prefix(' ').unwrap_or(content);
        let signature = content == "-- ";
        if open != Some(depth) || signature {
            if !out.is_empty() {
                out.push('\n');
            }
            if depth > 0 {
                out.push_str(&">".repeat(depth));
                out.push(' ');
            }
        }
        let flowed = content.ends_with(' ') && !signature;
        if flowed && delete_space {
            out.push_str(&content[..content.len() - 1]);
        } else {
            out.push_str(content);
        }
        open = flowed.then_some(depth);
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "me@example.com";

    fn send(raw: &str, to: &[&str]) -> Result<Composed> {
        let to: Vec<String> = to.iter().map(|s| s.to_string()).collect();
        compose(raw.replace('\n', "\r\n").as_bytes(), ME, Some(&to))
    }

    fn reason(raw: &str, to: &[&str]) -> String {
        send(raw, to).unwrap_err().to_string()
    }

    /// Everything that Thunderbird puts into a mail with a picture and files.
    const RICH: &str = "Message-ID: <own@example.com>
Date: Tue, 22 Dec 2026 10:00:00 +0000
From: =?UTF-8?Q?J=C3=B6rg_=22X=22?= <Me@Example.com>
To: Ann <ann@example.org>, bob@m\u{fc}nchen.example
Cc: \"Doe, Carl\" <carl@example.org>
Subject: =?UTF-8?Q?Gr=C3=BC=C3=9Fe?= from
 me
In-Reply-To: <first@example.org>
References: <zero@example.org> <first@example.org>
X-Priority: 2 (High)
Disposition-Notification-To: me@example.com
Content-Type: multipart/mixed; boundary=\"m\"

This is a multi-part message in MIME format.
--m
Content-Type: multipart/alternative; boundary=\"a\"

--a
Content-Type: text/plain; charset=UTF-8; format=flowed

Hello
--a
Content-Type: multipart/related; boundary=\"r\"

--r
Content-Type: text/html; charset=UTF-8
Content-Transfer-Encoding: quoted-printable

<p>Hell=C3=B6 <img src=3D\"cid:pic@x\"></p>
--r
Content-Type: image/png; name=\"p.png\"
Content-Disposition: inline; filename=\"p.png\"
Content-Id: <pic@x>
Content-Transfer-Encoding: base64

iVBORw0K
Ggo=
--r--

--a--

--m
Content-Type: text/csv; charset=ISO-8859-1; name=\"t.csv\"
Content-Disposition: attachment; filename*=UTF-8''%C3%BCber%20uns.csv
Content-Transfer-Encoding: quoted-printable

=FC;1
2;3
--m
Content-Type: message/rfc822; name=\"old.eml\"
Content-Disposition: attachment; filename=\"old.eml\"

Subject: old

old body
--m--
";

    #[test]
    fn converts_a_rich_mail() {
        let to = [
            "ann@example.org",
            "bob@m\u{fc}nchen.example",
            "carl@example.org",
            "hidden@example.org",
        ];
        let c = send(RICH, &to).unwrap();
        assert_eq!(c.message_id.as_deref(), Some("own@example.com"));
        assert_eq!(c.answers.as_deref(), Some("first@example.org"));
        assert_eq!(c.forwards, None);
        let h = &c.mail.mail_header;
        assert_eq!(h.from, "\"J\u{f6}rg \\\"X\\\"\" <Me@example.com>");
        assert_eq!(
            h.to,
            ["\"Ann\" <ann@example.org>", "bob@xn--mnchen-3ya.example"]
        );
        assert_eq!(h.cc, ["\"Doe, Carl\" <carl@example.org>"]);
        assert_eq!(h.bcc, ["hidden@example.org"]);
        assert_eq!(h.subject, "Gr\u{fc}\u{df}e from me");
        assert_eq!(h.priority, Some("1"));
        assert_eq!(
            h.disposition_notification_to,
            Some(vec![h.from.clone()]),
            "asks for a receipt"
        );
        let html = c.mail.html_body.as_deref().unwrap();
        assert_eq!(html.trim(), "<p>Hell\u{f6} <img src=\"cid:pic@x\"></p>");
        assert_eq!(c.mail.plaintext_body, None);

        let files = &c.mail.attachments;
        let data = |i: usize| STANDARD.decode(&files[i].base64data).unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(data(0), b"\x89PNG\r\n\x1a\n");
        assert_eq!(
            (files[0].content_id.as_deref(), files[0].inline),
            (Some("pic@x"), true)
        );
        assert_eq!(files[1].filename, "\u{fc}ber uns.csv");
        assert_eq!(files[1].content_type, "text/csv");
        assert_eq!(data(1), b"\xfc;1\r\n2;3", "keeps the bytes of the file");
        assert!(!files[1].inline && files[1].content_id.is_none());
        assert_eq!(files[2].content_type, "message/rfc822");
        assert_eq!(data(2), b"Subject: old\r\n\r\nold body");
    }

    #[test]
    fn plain_text_stays_plain() {
        let raw = "From: me@example.com\nTo: a@example.org\nSubject: x\n\
                   X-Forwarded-Message-Id: <f@example.org>\n\
                   Content-Type: text/plain; charset=UTF-8; format=flowed\n\n\
                   A long \nparagraph.\n\nNew one.\n";
        let c = send(raw, &["A@example.org"]).unwrap();
        assert_eq!(c.mail.html_body, None);
        assert_eq!(
            c.mail.plaintext_body.as_deref(),
            Some("A long paragraph.\n\nNew one.\n")
        );
        assert!(c.mail.mail_header.bcc.is_empty(), "case does not matter");
        assert_eq!(c.forwards.as_deref(), Some("f@example.org"));
        let json = serde_json::to_value(&c.mail).unwrap();
        assert_eq!(json["htmlBody"], serde_json::Value::Null);
        assert_eq!(json["mailHeader"]["messageType"], "MAIL");
        assert!(json.get("attachments").is_none());
        assert!(json["mailHeader"].get("priority").is_none());
    }

    #[test]
    fn refuses_what_would_get_lost() {
        let mail = |head: &str| format!("From: me@example.com\nTo: a@example.org\n{head}\n\nx\n");
        let to = &["a@example.org"];
        for kind in [
            "multipart/signed; boundary=b",
            "multipart/encrypted; boundary=b",
            "application/pkcs7-mime",
            "multipart/report; boundary=b",
        ] {
            let raw = format!(
                "From: me@example.com\nTo: a@example.org\nContent-Type: {kind}\n\n--b\n\nx\n--b--\n"
            );
            assert!(send(&raw, to).is_err(), "{kind}");
        }
        assert!(reason(&mail("Cc: b@example.org"), to).contains("b@example.org is in To or Cc"));
        assert!(reason("From: you@example.com\n\nx\n", to).contains("only sends mail from me@"));
        assert!(reason("Subject: x\n\nx\n", to).contains("exactly one sender"));
        assert!(send(&mail("Reply-To: a@example.org, b@example.org"), to).is_err());
        let broken = "Content-Type: application/pdf; name=a.pdf\n\
                      Content-Disposition: attachment\nContent-Transfer-Encoding: base64";
        let raw = format!("From: me@example.com\nTo: a@example.org\n{broken}\n\n!!!!\n");
        assert!(reason(&raw, to).contains("damaged"));
    }

    #[test]
    fn files_keep_their_last_line_break() {
        for (encoding, text) in [
            ("7bit", "a\nb\n"),
            ("quoted-printable", "a\nb\n"),
            ("base64", "YQ0KYg0K"),
        ] {
            let raw = format!(
                "From: me@example.com\nTo: a@example.org\nContent-Type: multipart/mixed; boundary=b\n\n\
                 --b\n\nText\n--b\nContent-Type: text/csv; name=x.csv\n\
                 Content-Transfer-Encoding: {encoding}\n\n{text}\n--b--\n"
            );
            let mail = send(&raw, &["a@example.org"]).unwrap().mail;
            let data = STANDARD.decode(&mail.attachments[0].base64data).unwrap();
            assert_eq!(data, b"a\r\nb\r\n", "{encoding}");
        }
    }

    #[test]
    fn a_draft_may_be_incomplete() {
        let c = compose(b"From: me@example.com\r\n\r\n", ME, None).unwrap();
        assert_eq!(c.mail.mail_header.subject, "");
        assert_eq!(c.mail.plaintext_body.as_deref(), Some(""));
        let with_bcc = b"From: me@example.com\r\nBcc: b@example.org\r\n\r\nx";
        let c = compose(with_bcc, ME, None).unwrap();
        assert_eq!(c.mail.mail_header.bcc, ["b@example.org"]);
    }

    #[test]
    fn joins_flowed_lines() {
        let text = "one \ntwo\n> quoted \n> more\n>> deeper \nnot joined\n -- stuffed\n-- \nMe \n";
        assert_eq!(
            unflow(text, false),
            "one two\n> quoted more\n>> deeper \nnot joined\n-- stuffed\n-- \nMe \n"
        );
        assert_eq!(unflow("\u{6771} \n\u{4eac}\n", true), "\u{6771}\u{4eac}\n");
        assert_eq!(unflow("a\n\n\nb\n", false), "a\n\n\nb\n");
    }
}
