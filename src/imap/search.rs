//! Evaluates SEARCH on the local copies.

use anyhow::Result;
use chrono::{DateTime, NaiveDate};
use imap_codec::imap_types::search::SearchKey;
use imap_codec::imap_types::sequence::{SeqOrUid, Sequence, SequenceSet};
use mail_parser::{Address, HeaderValue, Message, MessageParser, PartType};

use super::mime;
use crate::store::{Store, StoredMail};

/// Whether `number` is in the set, with `*` standing for `largest`.
pub fn in_set(set: &SequenceSet, number: u32, largest: u32) -> bool {
    let value = |v: &SeqOrUid| match v {
        SeqOrUid::Value(n) => n.get(),
        SeqOrUid::Asterisk => largest,
    };
    set.0.as_ref().iter().any(|s| match s {
        Sequence::Single(v) => value(v) == number,
        Sequence::Range(a, b) => {
            let (a, b) = (value(a), value(b));
            (a.min(b)..=a.max(b)).contains(&number)
        }
    })
}

pub struct Candidate<'a> {
    pub store: &'a Store,
    pub mail: &'a StoredMail,
    pub seq: u32,
    pub largest_seq: u32,
    pub largest_uid: u32,
    pub draft: bool,
}

impl Candidate<'_> {
    pub fn matches(&self, key: &SearchKey) -> Result<bool> {
        let flags = self.mail.flags;
        Ok(match key {
            SearchKey::And(keys) => {
                for key in keys.as_ref() {
                    if !self.matches(key)? {
                        return Ok(false);
                    }
                }
                true
            }
            SearchKey::Or(a, b) => self.matches(a)? || self.matches(b)?,
            SearchKey::Not(key) => !self.matches(key)?,
            SearchKey::All | SearchKey::Old | SearchKey::Undeleted => true,
            SearchKey::Deleted | SearchKey::New | SearchKey::Recent => false,
            SearchKey::SequenceSet(set) => in_set(set, self.seq, self.largest_seq),
            SearchKey::Uid(set) => in_set(set, self.mail.uid, self.largest_uid),
            SearchKey::Seen => flags.read,
            SearchKey::Unseen => !flags.read,
            SearchKey::Answered => flags.replied,
            SearchKey::Unanswered => !flags.replied,
            SearchKey::Flagged => flags.flagged,
            SearchKey::Unflagged => !flags.flagged,
            SearchKey::Draft => self.draft,
            SearchKey::Undraft => !self.draft,
            SearchKey::Keyword(k) => {
                k.as_ref().eq_ignore_ascii_case("$Forwarded") && flags.forwarded
            }
            SearchKey::Unkeyword(k) => {
                !(k.as_ref().eq_ignore_ascii_case("$Forwarded") && flags.forwarded)
            }
            SearchKey::Larger(n) => self.mail.size > *n,
            SearchKey::Smaller(n) => self.mail.size < *n,
            SearchKey::Before(date) => self.received() < *date.as_ref(),
            SearchKey::On(date) => self.received() == *date.as_ref(),
            SearchKey::Since(date) => self.received() >= *date.as_ref(),
            SearchKey::SentBefore(date) => self.sent()?.is_some_and(|d| d < *date.as_ref()),
            SearchKey::SentOn(date) => self.sent()?.is_some_and(|d| d == *date.as_ref()),
            SearchKey::SentSince(date) => self.sent()?.is_some_and(|d| d >= *date.as_ref()),
            SearchKey::Subject(text) => self.header_has("subject", text.as_ref())?,
            SearchKey::From(text) => self.header_has("from", text.as_ref())?,
            SearchKey::To(text) => self.header_has("to", text.as_ref())?,
            SearchKey::Cc(text) => self.header_has("cc", text.as_ref())?,
            SearchKey::Bcc(text) => self.header_has("bcc", text.as_ref())?,
            SearchKey::Header(name, text) => {
                self.header_has(&String::from_utf8_lossy(name.as_ref()), text.as_ref())?
            }
            SearchKey::Body(text) => self.text_has(text.as_ref(), false)?,
            SearchKey::Text(text) => self.text_has(text.as_ref(), true)?,
        })
    }

    fn received(&self) -> NaiveDate {
        DateTime::from_timestamp_millis(self.mail.internal_date)
            .unwrap_or_default()
            .date_naive()
    }

    fn sent(&self) -> Result<Option<NaiveDate>> {
        let header = self.store.read_header(&self.mail.raw)?;
        let date = MessageParser::default()
            .parse_headers(&header)
            .and_then(|m| {
                // Without its time zone, as RFC 3501 asks for.
                let d = m.date()?;
                NaiveDate::from_ymd_opt(d.year.into(), d.month.into(), d.day.into())
            });
        Ok(date)
    }

    fn header_has(&self, name: &str, text: &[u8]) -> Result<bool> {
        let header = self.store.read_header(&self.mail.raw)?;
        if mime::field_bytes(&header, name).is_none() {
            return Ok(false);
        }
        let parsed = MessageParser::default().parse_headers(&header);
        Ok(parsed.is_some_and(|m| header_matches(&m, Some(name), &lower(text))))
    }

    fn text_has(&self, text: &[u8], with_header: bool) -> Result<bool> {
        let raw = self.store.read_raw(&self.mail.raw)?;
        let parsed = MessageParser::default().parse(&raw);
        Ok(parsed.is_some_and(|m| message_matches(&m, &lower(text), with_header)))
    }
}

fn lower(text: &[u8]) -> String {
    String::from_utf8_lossy(text).to_lowercase()
}

fn message_matches(message: &Message, text: &str, with_header: bool) -> bool {
    (with_header && header_matches(message, None, text))
        || message.parts.iter().any(|part| match &part.body {
            PartType::Text(body) | PartType::Html(body) => body.to_lowercase().contains(text),
            PartType::Message(inner) => message_matches(inner, text, true),
            _ => false,
        })
}

/// Looks in the decoded header fields, in all of them if no name is given.
fn header_matches(message: &Message, name: Option<&str>, text: &str) -> bool {
    message
        .headers()
        .iter()
        .filter(|h| name.is_none_or(|n| h.name().eq_ignore_ascii_case(n)))
        .any(|h| value_text(h.value()).to_lowercase().contains(text))
        // Fields that have no decoded text, such as dates.
        || message
            .headers_raw()
            .filter(|(n, _)| name.is_none_or(|name| n.eq_ignore_ascii_case(name)))
            .any(|(_, value)| value.to_lowercase().contains(text))
}

fn value_text(value: &HeaderValue) -> String {
    match value {
        HeaderValue::Text(text) => text.to_string(),
        HeaderValue::TextList(list) => list.join(" "),
        HeaderValue::Address(list) => address_text(list),
        _ => String::new(),
    }
}

fn address_text(list: &Address) -> String {
    let texts = list.iter().map(|a| {
        format!(
            "{} <{}>",
            a.name().unwrap_or_default(),
            a.address().unwrap_or_default()
        )
    });
    texts.collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_with_and_without_star() {
        let set = |s: &str| SequenceSet::try_from(s).unwrap();
        assert!(in_set(&set("1,3:5"), 4, 9) && !in_set(&set("1,3:5"), 2, 9));
        assert!(in_set(&set("*"), 9, 9) && !in_set(&set("*"), 8, 9));
        assert!(
            in_set(&set("20:*"), 9, 9),
            "a range past the end includes the last one"
        );
        assert!(in_set(&set("7:*"), 8, 9) && !in_set(&set("7:*"), 6, 9));
    }
}
