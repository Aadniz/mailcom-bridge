//! Builds the answers to FETCH.

use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::DateTime;
use imap_codec::imap_types::core::AString;
use imap_codec::imap_types::fetch::{
    Macro, MacroOrMessageDataItemNames, MessageDataItemName as Item, Part as PartNumbers, Section,
};
use mail_parser::{Address, MessageParser};

use super::mime::{self, Part};
use crate::store::{Store, StoredMail};

pub fn item_list(names: MacroOrMessageDataItemNames, uid: bool) -> Vec<Item> {
    let mut items = match names {
        MacroOrMessageDataItemNames::MessageDataItemNames(items) => items,
        MacroOrMessageDataItemNames::Macro(name) => {
            let mut items = vec![Item::Flags, Item::InternalDate, Item::Rfc822Size];
            if matches!(name, Macro::All | Macro::Full) {
                items.push(Item::Envelope);
            }
            if matches!(name, Macro::Full) {
                items.push(Item::Body);
            }
            items
        }
    };
    if uid && !items.contains(&Item::Uid) {
        items.insert(0, Item::Uid);
    }
    items
}

pub fn flag_list(mail: &StoredMail, draft: bool) -> String {
    let flags = mail.flags;
    let names = [
        (flags.read, "\\Seen"),
        (flags.replied, "\\Answered"),
        (flags.flagged, "\\Flagged"),
        (draft, "\\Draft"),
        (flags.forwarded, "$Forwarded"),
    ];
    let set: Vec<_> = names
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, name)| *name)
        .collect();
    format!("({})", set.join(" "))
}

/// Loads as little of a message as the requested items need.
struct Source<'a> {
    store: &'a Store,
    mail: &'a StoredMail,
    header: Option<Vec<u8>>,
    full: Option<(Vec<u8>, Part)>,
}

impl Source<'_> {
    fn full(&mut self) -> Result<&(Vec<u8>, Part)> {
        if self.full.is_none() {
            let raw = self.store.read_raw(&self.mail.raw)?;
            let part = mime::parse(&raw);
            self.full = Some((raw, part));
        }
        Ok(self.full.as_ref().expect("just set"))
    }

    fn header(&mut self) -> Result<&[u8]> {
        if let Some((raw, part)) = &self.full {
            return Ok(&raw[part.header.clone()]);
        }
        if self.header.is_none() {
            self.header = Some(self.store.read_header(&self.mail.raw)?);
        }
        Ok(self.header.as_deref().expect("just set"))
    }
}

/// Appends `* <seq> FETCH (...)` for one message.
pub fn write_mail(
    out: &mut Vec<u8>,
    store: &Store,
    mail: &StoredMail,
    seq: usize,
    draft: bool,
    items: &[Item],
) -> Result<()> {
    let mut source = Source {
        store,
        mail,
        header: None,
        full: None,
    };
    let mut answer = format!("* {seq} FETCH (").into_bytes();
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            answer.push(b' ');
        }
        write_item(&mut answer, &mut source, draft, item)?;
    }
    answer.extend_from_slice(b")\r\n");
    out.append(&mut answer);
    Ok(())
}

fn write_item(out: &mut Vec<u8>, source: &mut Source, draft: bool, item: &Item) -> Result<()> {
    let mail = source.mail;
    match item {
        Item::Uid => out.extend(format!("UID {}", mail.uid).bytes()),
        Item::Flags => out.extend(format!("FLAGS {}", flag_list(mail, draft)).bytes()),
        Item::Rfc822Size => out.extend(format!("RFC822.SIZE {}", mail.size).bytes()),
        Item::InternalDate => {
            let date = DateTime::from_timestamp_millis(mail.internal_date).unwrap_or_default();
            out.extend(format!("INTERNALDATE \"{}\"", date.format("%e-%b-%Y %T +0000")).bytes());
        }
        Item::Envelope => {
            out.extend_from_slice(b"ENVELOPE ");
            envelope(out, source.header()?);
        }
        Item::Body | Item::BodyStructure => {
            let extended = matches!(item, Item::BodyStructure);
            out.extend_from_slice(if extended {
                b"BODYSTRUCTURE "
            } else {
                b"BODY "
            });
            let (raw, part) = source.full()?;
            structure(out, raw, part, extended);
        }
        Item::Rfc822 => {
            out.extend_from_slice(b"RFC822 ");
            literal(out, &source.full()?.0);
        }
        Item::Rfc822Header => {
            out.extend_from_slice(b"RFC822.HEADER ");
            literal(out, source.header()?);
        }
        Item::Rfc822Text => {
            out.extend_from_slice(b"RFC822.TEXT ");
            let (raw, part) = source.full()?;
            literal(out, &raw[part.body.clone()]);
        }
        // Without PEEK this would also mark the message as read, but the bridge is read-only.
        Item::BodyExt {
            section, partial, ..
        } => {
            out.extend_from_slice(b"BODY[");
            section_name(out, section.as_ref());
            out.push(b']');
            let data = section_data(source, section.as_ref())?;
            if let Some((start, length)) = partial {
                out.extend(format!("<{start}> ").bytes());
                let data = data.unwrap_or_default();
                let start = data.len().min(*start as usize);
                let end = data.len().min(start.saturating_add(length.get() as usize));
                literal(out, &data[start..end]);
            } else {
                out.push(b' ');
                match data {
                    Some(data) => literal(out, &data),
                    None => out.extend_from_slice(b"NIL"),
                }
            }
        }
    }
    Ok(())
}

fn section_name(out: &mut Vec<u8>, section: Option<&Section>) {
    let Some(section) = section else { return };
    let (part, name, fields) = match section {
        Section::Part(part) => (Some(part), "", None),
        Section::Header(part) => (part.as_ref(), "HEADER", None),
        Section::HeaderFields(part, fields) => (part.as_ref(), "HEADER.FIELDS", Some(fields)),
        Section::HeaderFieldsNot(part, fields) => {
            (part.as_ref(), "HEADER.FIELDS.NOT", Some(fields))
        }
        Section::Text(part) => (part.as_ref(), "TEXT", None),
        Section::Mime(part) => (Some(part), "MIME", None),
    };
    let mut text: Vec<String> = part
        .iter()
        .flat_map(|p| numbers(p))
        .map(|n| n.to_string())
        .collect();
    if !name.is_empty() {
        text.push(name.into());
    }
    out.extend(text.join(".").bytes());
    if let Some(fields) = fields {
        out.extend_from_slice(b" (");
        for (i, field) in fields.as_ref().iter().enumerate() {
            if i > 0 {
                out.push(b' ');
            }
            field_name(out, field);
        }
        out.push(b')');
    }
}

fn field_name(out: &mut Vec<u8>, name: &AString) {
    let name = name.as_ref();
    if !name.is_empty()
        && name
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(b))
    {
        out.extend_from_slice(name);
    } else {
        string(out, name);
    }
}

fn numbers(part: &PartNumbers) -> Vec<u32> {
    part.0.as_ref().iter().map(|n| n.get()).collect()
}

/// The bytes of a section, or `None` if the message has no such part.
fn section_data(source: &mut Source, section: Option<&Section>) -> Result<Option<Vec<u8>>> {
    // Clients ask for the main header of every message, so avoid reading the rest.
    let header = |header: &[u8], section: &Section| match section {
        Section::HeaderFields(_, names) => pick_fields(header, names.as_ref(), true),
        Section::HeaderFieldsNot(_, names) => pick_fields(header, names.as_ref(), false),
        _ => header.to_vec(),
    };
    if let Some(
        s @ (Section::Header(None)
        | Section::HeaderFields(None, _)
        | Section::HeaderFieldsNot(None, _)),
    ) = section
    {
        return Ok(Some(header(source.header()?, s)));
    }
    let (raw, root) = source.full()?;
    let find = |part: &PartNumbers| root.find(&numbers(part));
    let bytes = |range: &std::ops::Range<usize>| raw[range.clone()].to_vec();
    Ok(match section {
        None => Some(raw.clone()),
        Some(Section::Part(part)) => find(part).map(|p| bytes(&p.body)),
        Some(Section::Mime(part)) => find(part).map(|p| bytes(&p.header)),
        Some(Section::Text(None)) => Some(bytes(&root.body)),
        Some(Section::Text(Some(part))) => find(part)
            .and_then(|p| p.message.as_ref())
            .map(|m| bytes(&m.body)),
        Some(
            s @ (Section::Header(part)
            | Section::HeaderFields(part, _)
            | Section::HeaderFieldsNot(part, _)),
        ) => part
            .as_ref()
            .and_then(find)
            .and_then(|p| p.message.as_ref())
            .map(|m| header(&raw[m.header.clone()], s)),
    })
}

fn pick_fields(header: &[u8], names: &[AString], wanted: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, text) in mime::fields(header) {
        if names.iter().any(|n| n.as_ref().eq_ignore_ascii_case(name)) == wanted {
            out.extend_from_slice(text);
        }
    }
    out.extend_from_slice(b"\r\n");
    out
}

pub fn literal(out: &mut Vec<u8>, data: &[u8]) {
    out.extend(format!("{{{}}}\r\n", data.len()).bytes());
    out.extend_from_slice(data);
}

/// A quoted string, or a literal if the text cannot be quoted.
pub fn string(out: &mut Vec<u8>, text: &[u8]) {
    if text.iter().all(|b| matches!(b, b' '..=b'~')) {
        out.push(b'"');
        for &b in text {
            if matches!(b, b'"' | b'\\') {
                out.push(b'\\');
            }
            out.push(b);
        }
        out.push(b'"');
    } else {
        literal(out, text);
    }
}

fn nstring(out: &mut Vec<u8>, text: Option<&[u8]>) {
    match text {
        Some(text) => string(out, text),
        None => out.extend_from_slice(b"NIL"),
    }
}

fn envelope(out: &mut Vec<u8>, header: &[u8]) {
    let field = |name| mime::field_bytes(header, name);
    out.push(b'(');
    for name in ["date", "subject"] {
        nstring(out, field(name).as_deref());
        out.push(b' ');
    }
    let parsed = MessageParser::default().parse_headers(header);
    let parsed = parsed.as_ref();
    let from = parsed.and_then(|m| m.from());
    let lists = [
        from,
        parsed.and_then(|m| m.sender()).or(from),
        parsed.and_then(|m| m.reply_to()).or(from),
        parsed.and_then(|m| m.to()),
        parsed.and_then(|m| m.cc()),
        parsed.and_then(|m| m.bcc()),
    ];
    for list in lists {
        addresses(out, list);
        out.push(b' ');
    }
    nstring(out, field("in-reply-to").as_deref());
    out.push(b' ');
    nstring(out, field("message-id").as_deref());
    out.push(b')');
}

fn addresses(out: &mut Vec<u8>, list: Option<&Address>) {
    let list: Vec<_> = list
        .iter()
        .flat_map(|l| l.iter())
        .filter(|a| a.address().is_some())
        .collect();
    if list.is_empty() {
        return out.extend_from_slice(b"NIL");
    }
    out.push(b'(');
    for a in list {
        let address = a.address().unwrap_or_default();
        let (user, host) = address.rsplit_once('@').unwrap_or((address, ""));
        out.push(b'(');
        nstring(
            out,
            a.name().map(encoded_word).as_deref().map(str::as_bytes),
        );
        out.extend_from_slice(b" NIL ");
        string(out, user.as_bytes());
        out.push(b' ');
        string(out, host.as_bytes());
        out.push(b')');
    }
    out.push(b')');
}

/// Names arrive decoded, but an envelope needs non-ASCII text encoded (RFC 2047).
fn encoded_word(text: &str) -> String {
    if text.bytes().all(|b| matches!(b, b' '..=b'~')) {
        return text.to_owned();
    }
    let mut words = vec![String::new()];
    for c in text.chars().map(|c| if c.is_control() { ' ' } else { c }) {
        if words.last().is_some_and(|w| w.len() + c.len_utf8() > 42) {
            words.push(String::new());
        }
        words.last_mut().expect("never empty").push(c);
    }
    let words: Vec<_> = words
        .iter()
        .map(|w| format!("=?utf-8?B?{}?=", STANDARD.encode(w)))
        .collect();
    words.join(" ")
}

fn params(out: &mut Vec<u8>, params: &[(String, String)]) {
    if params.is_empty() {
        return out.extend_from_slice(b"NIL");
    }
    out.push(b'(');
    for (i, (name, value)) in params.iter().enumerate() {
        if i > 0 {
            out.push(b' ');
        }
        string(out, name.to_ascii_uppercase().as_bytes());
        out.push(b' ');
        string(out, value.as_bytes());
    }
    out.push(b')');
}

fn structure(out: &mut Vec<u8>, raw: &[u8], part: &Part, extended: bool) {
    let header = &raw[part.header.clone()];
    let field = |name| mime::field_bytes(header, name);
    let upper = |s: &str| s.to_ascii_uppercase().into_bytes();
    out.push(b'(');
    if part.is_multipart() {
        for child in &part.children {
            structure(out, raw, child, extended);
        }
        out.push(b' ');
        string(out, &upper(&part.kind.sub));
        if extended {
            out.push(b' ');
            params(out, &part.kind.params);
        }
    } else {
        string(out, &upper(&part.kind.main));
        out.push(b' ');
        string(out, &upper(&part.kind.sub));
        out.push(b' ');
        params(out, &part.kind.params);
        for name in ["content-id", "content-description"] {
            out.push(b' ');
            nstring(out, field(name).as_deref());
        }
        out.push(b' ');
        let encoding = field("content-transfer-encoding").filter(|e| !e.is_empty());
        string(
            out,
            &encoding
                .unwrap_or_else(|| b"7BIT".to_vec())
                .to_ascii_uppercase(),
        );
        let body = &raw[part.body.clone()];
        out.extend(format!(" {}", body.len()).bytes());
        if let Some(message) = &part.message {
            out.push(b' ');
            envelope(out, &raw[message.header.clone()]);
            out.push(b' ');
            structure(out, raw, message, extended);
        }
        if part.message.is_some() || part.kind.main == "text" {
            let lines = body.iter().filter(|&&b| b == b'\n').count();
            out.extend(format!(" {lines}").bytes());
        }
        if extended {
            out.push(b' ');
            nstring(out, field("content-md5").as_deref());
        }
    }
    if extended {
        out.push(b' ');
        match mime::field(header, "content-disposition") {
            Some(text) => {
                let (kind, values) = mime::value_and_params(&text);
                out.push(b'(');
                string(out, &upper(&kind));
                out.push(b' ');
                params(out, &values);
                out.push(b')');
            }
            None => out.extend_from_slice(b"NIL"),
        }
        out.extend_from_slice(b" NIL NIL"); // language, location
    }
    out.push(b')');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imap::mime::tests::NESTED;

    fn text(write: impl FnOnce(&mut Vec<u8>)) -> String {
        let mut out = Vec::new();
        write(&mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn strings_are_quoted_or_literal() {
        assert_eq!(text(|o| string(o, br#"a"b\c"#)), r#""a\"b\\c""#);
        assert_eq!(text(|o| string(o, "ü".as_bytes())), "{2}\r\nü");
    }

    #[test]
    fn builds_envelopes() {
        let header = "Date: Tue, 1 Dec 2026 10:00:00 +0000\r\nSubject: =?utf-8?Q?h=C3=AF?=\r\n\
            From: \"Doe, J\" <j@example.org>\r\nTo: =?utf-8?B?w7w=?= <u@example.org>, x@example.org\r\n\
            Message-ID: <1@example.org>\r\n\r\n";
        let from = r#"(("Doe, J" NIL "j" "example.org"))"#;
        let to = r#"(("=?utf-8?B?w7w=?=" NIL "u" "example.org")(NIL NIL "x" "example.org"))"#;
        assert_eq!(
            text(|o| envelope(o, header.as_bytes())),
            format!(
                "(\"Tue, 1 Dec 2026 10:00:00 +0000\" \"=?utf-8?Q?h=C3=AF?=\" {from} {from} {from} \
                 {to} NIL NIL NIL \"<1@example.org>\")"
            )
        );
        assert_eq!(
            text(|o| envelope(o, b"\r\n")),
            "(NIL NIL NIL NIL NIL NIL NIL NIL NIL NIL)"
        );
    }

    #[test]
    fn builds_structures() {
        let part = mime::parse(NESTED);
        assert_eq!(
            text(|o| structure(o, NESTED, &part, false)),
            "(((\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" 5 0)\
             (\"TEXT\" \"HTML\" (\"CHARSET\" \"utf-8\") NIL NIL \"7BIT\" 9 0) \"ALTERNATIVE\")\
             (\"MESSAGE\" \"RFC822\" NIL NIL NIL \"7BIT\" 28 \
             (NIL \"inner\" NIL NIL NIL NIL NIL NIL NIL NIL) \
             (\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" 10 0) 2)\
             (\"APPLICATION\" \"PDF\" (\"NAME\" \"a;b.pdf\") NIL NIL \"BASE64\" 4) \"MIXED\")"
        );
        let raw = b"Content-Type: text/plain\r\nContent-Disposition: attachment; filename=\"a b\"\r\n\r\nx";
        assert_eq!(
            text(|o| structure(o, raw, &mime::parse(raw), true)),
            "(\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" 1 0 NIL (\"ATTACHMENT\" (\"FILENAME\" \"a b\")) NIL NIL)"
        );
    }

    #[test]
    fn long_names_are_split_between_characters() {
        let word = encoded_word(&"あ".repeat(40));
        assert!(word.split(' ').all(|w| w.len() <= 75), "{word}");
    }
}
