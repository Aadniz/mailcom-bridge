//! Folder names the way IMAP wants them.

use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;

use crate::store::StoredFolder;

#[derive(Debug, Clone)]
pub struct NamedFolder {
    /// Full name with "/" between levels, in IMAP's modified UTF-7.
    pub name: String,
    pub attributes: Vec<&'static str>,
    pub folder: StoredFolder,
}

pub fn name_folders(folders: Vec<StoredFolder>) -> Vec<NamedFolder> {
    let inbox = folders
        .iter()
        .find(|f| f.kind == "INBOX")
        .map(|f| f.path.clone());
    let mut named: Vec<NamedFolder> = Vec::with_capacity(folders.len());
    for folder in folders {
        let below_inbox = inbox.as_ref().filter(|i| folder.path.starts_with(i));
        let mut levels: Vec<String> = Vec::new();
        if let Some(inbox) = below_inbox {
            levels.push("INBOX".into());
            levels.extend(folder.path[inbox.len()..].iter().map(|l| encode(l)));
        } else {
            levels.extend(folder.path.iter().map(|l| encode(l)));
            if levels[0].eq_ignore_ascii_case("inbox") {
                levels[0].push('_');
            }
        }
        let mut name = levels.join("/");
        while named.iter().any(|n| n.name == name) {
            name.push('_');
        }
        named.push(NamedFolder {
            name,
            attributes: Vec::new(),
            folder,
        });
    }
    let names: Vec<String> = named.iter().map(|n| n.name.clone()).collect();
    let mut used = Vec::new();
    for n in &mut named {
        let prefix = format!("{}/", n.name);
        let parent = names.iter().any(|other| other.starts_with(&prefix));
        n.attributes.push(if parent {
            "\\HasChildren"
        } else {
            "\\HasNoChildren"
        });
        let special = match n.folder.kind.as_str() {
            "SENT" => "\\Sent",
            "DRAFTS" => "\\Drafts",
            "TRASH" => "\\Trash",
            "SPAM" => "\\Junk",
            _ => continue,
        };
        if !used.contains(&special) {
            used.push(special);
            n.attributes.push(special);
        }
    }
    named
}

/// Modified UTF-7 (RFC 3501, section 5.1.3) for one level of a name.
fn encode(level: &str) -> String {
    let mut out = String::new();
    let mut pending: Vec<u8> = Vec::new();
    let flush = |pending: &mut Vec<u8>, out: &mut String| {
        if !pending.is_empty() {
            let text = STANDARD_NO_PAD.encode(&*pending).replace('/', ",");
            *out += &format!("&{text}-");
            pending.clear();
        }
    };
    for c in level.chars().map(|c| if c == '/' { '_' } else { c }) {
        if matches!(c, ' '..='~') {
            flush(&mut pending, &mut out);
            out.push(c);
            if c == '&' {
                out.push('-');
            }
        } else {
            let mut units = [0; 2];
            pending.extend(
                c.encode_utf16(&mut units)
                    .iter()
                    .flat_map(|u| u.to_be_bytes()),
            );
        }
    }
    flush(&mut pending, &mut out);
    if out.is_empty() { "_".into() } else { out }
}

/// Matches a LIST pattern, where `*` matches anything and `%` stops at "/".
pub fn matches(pattern: &str, name: &str) -> bool {
    // INBOX is the one name that ignores case.
    let pattern = match pattern.get(..5) {
        Some(p) if p.eq_ignore_ascii_case("inbox") => format!("INBOX{}", &pattern[5..]),
        _ => pattern.to_owned(),
    };
    // reachable[i]: the pattern so far can match the first i bytes of the name.
    let name = name.as_bytes();
    let mut reachable = vec![false; name.len() + 1];
    reachable[0] = true;
    for p in pattern.bytes() {
        let mut next = vec![false; name.len() + 1];
        for i in 0..=name.len() {
            next[i] = match p {
                b'*' => reachable[i] || (i > 0 && next[i - 1]),
                b'%' => reachable[i] || (i > 0 && next[i - 1] && name[i - 1] != b'/'),
                _ => i > 0 && reachable[i - 1] && name[i - 1] == p,
            };
        }
        reachable = next;
    }
    reachable[name.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(path: &[&str], kind: &str) -> StoredFolder {
        let path = path.iter().map(|s| s.to_string()).collect();
        StoredFolder {
            key: 0,
            remote_id: "x".into(),
            path,
            kind: kind.into(),
            uid_validity: 1,
            uid_next: 1,
        }
    }

    #[test]
    fn encodes_names() {
        assert_eq!(encode("Entwürfe"), "Entw&APw-rfe");
        assert_eq!(encode("台北"), "&U,BTFw-");
        assert_eq!(encode("A&B/C"), "A&-B_C");
        assert_eq!(encode("🎄"), "&2DzfhA-");
        assert_eq!(encode(""), "_");
    }

    #[test]
    fn names_special_and_nested_folders() {
        let named = name_folders(vec![
            folder(&["Posteingang"], "INBOX"),
            folder(&["Posteingang", "Work"], "USER_DEFINED"),
            folder(&["Inbox"], "USER_DEFINED"),
            folder(&["Spam"], "SPAM"),
            folder(&["a/b"], "USER_DEFINED"),
            folder(&["a_b"], "USER_DEFINED"),
        ]);
        let names: Vec<_> = named.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(
            names,
            ["INBOX", "INBOX/Work", "Inbox_", "Spam", "a_b", "a_b_"]
        );
        assert_eq!(named[0].attributes, ["\\HasChildren"]);
        assert_eq!(named[3].attributes, ["\\HasNoChildren", "\\Junk"]);
    }

    #[test]
    fn matches_patterns() {
        for (pattern, name, expected) in [
            ("*", "A/B", true),
            ("%", "A/B", false),
            ("%/%", "A/B", true),
            ("A/*", "A", false),
            ("inbox", "INBOX", true),
            ("InBox/%", "INBOX/x", true),
            ("sent", "Sent", false),
            ("", "A", false),
            ("*B%", "A/Bcd", true),
        ] {
            assert_eq!(matches(pattern, name), expected, "{pattern} {name}");
        }
    }
}
