//! Finds the parts of a message as byte ranges, so that every section is
//! returned exactly as it was received.

use std::ops::Range;

const MAX_DEPTH: usize = 30;

#[derive(Debug, Clone, PartialEq)]
pub struct ContentType {
    pub main: String,
    pub sub: String,
    pub params: Vec<(String, String)>,
}

#[derive(Debug)]
pub struct Part {
    pub header: Range<usize>,
    pub body: Range<usize>,
    pub kind: ContentType,
    /// Parts of a multipart.
    pub children: Vec<Part>,
    /// The message inside a message/rfc822 part.
    pub message: Option<Box<Part>>,
}

impl Part {
    pub fn is_multipart(&self) -> bool {
        !self.children.is_empty()
    }

    /// Follows IMAP part numbers such as `2.1`.
    pub fn find(&self, numbers: &[u32]) -> Option<&Part> {
        let mut part = self;
        // Whether `part` is a whole message, whose body is part 1 unless it is a multipart.
        let mut whole = true;
        for &number in numbers {
            if let (false, Some(message)) = (whole, &part.message) {
                part = message;
                whole = true;
            }
            if part.is_multipart() {
                part = part.children.get(number.checked_sub(1)? as usize)?;
            } else if !whole || number != 1 {
                return None;
            }
            whole = false;
        }
        Some(part)
    }
}

/// Offset just after the empty line that ends the header, or the end of the data.
pub fn header_end(data: &[u8]) -> usize {
    let mut start = 0;
    while let Some(length) = data[start..].iter().position(|&b| b == b'\n') {
        let end = start + length + 1;
        if matches!(&data[start..end], b"\n" | b"\r\n") {
            return end;
        }
        start = end;
    }
    data.len()
}

pub fn parse(raw: &[u8]) -> Part {
    parse_part(raw, 0..raw.len(), false, 0)
}

fn parse_part(raw: &[u8], range: Range<usize>, in_digest: bool, depth: usize) -> Part {
    let split = range.start + header_end(&raw[range.clone()]);
    let (header, body) = (range.start..split, split..range.end);
    let fields = &raw[header.clone()];
    let kind = match field(fields, "content-type") {
        Some(value) => content_type(&value),
        None if in_digest => ContentType::new("message", "rfc822"),
        None => ContentType::new("text", "plain"),
    };
    let mut part = Part {
        header,
        body,
        kind,
        children: Vec::new(),
        message: None,
    };
    if depth >= MAX_DEPTH {
        part.kind = ContentType::new("application", "octet-stream");
    } else if part.kind.main == "multipart" {
        if let Some(boundary) = part.kind.param("boundary") {
            let digest = part.kind.sub == "digest";
            part.children = split_multipart(raw, part.body.clone(), boundary)
                .into_iter()
                .map(|range| parse_part(raw, range, digest, depth + 1))
                .collect();
        }
        if part.children.is_empty() {
            part.kind = ContentType::new("text", "plain");
        }
    } else if part.kind.main == "message" && part.kind.sub == "rfc822" {
        let encoding = field(fields, "content-transfer-encoding").unwrap_or_default();
        if matches!(
            encoding.to_ascii_lowercase().as_str(),
            "" | "7bit" | "8bit" | "binary"
        ) {
            let inner = parse_part(raw, part.body.clone(), false, depth + 1);
            part.message = Some(Box::new(inner));
        } else {
            part.kind = ContentType::new("application", "octet-stream");
        }
    }
    part
}

fn split_multipart(raw: &[u8], body: Range<usize>, boundary: &str) -> Vec<Range<usize>> {
    let mut parts = Vec::new();
    let mut open: Option<usize> = None;
    let mut at = body.start;
    while at < body.end {
        let line_end = raw[at..body.end]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(body.end, |i| at + i + 1);
        let line = raw[at..line_end].trim_ascii_end();
        let rest = line
            .strip_prefix(b"--")
            .and_then(|l| l.strip_prefix(boundary.as_bytes()));
        if let Some(rest @ (b"" | b"--")) = rest {
            if let Some(start) = open.take() {
                // The line break before a boundary belongs to the boundary.
                let mut end = at;
                if end > start && raw[end - 1] == b'\n' {
                    end -= 1;
                    if end > start && raw[end - 1] == b'\r' {
                        end -= 1;
                    }
                }
                parts.push(start..end);
            }
            if rest == b"--" {
                return parts;
            }
            open = Some(line_end);
        }
        at = line_end;
    }
    // Truncated messages often lack the closing boundary.
    parts.extend(
        open.filter(|&start| start < body.end)
            .map(|start| start..body.end),
    );
    parts
}

/// The header fields as (name, complete raw text including line breaks).
pub fn fields(header: &[u8]) -> Vec<(&[u8], &[u8])> {
    let mut out: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    let mut at = 0;
    while at < header.len() {
        let end = header[at..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(header.len(), |i| at + i + 1);
        let line = &header[at..end];
        if line.trim_ascii().is_empty() && !line.starts_with(b" ") && !line.starts_with(b"\t") {
            break;
        }
        if matches!(line[0], b' ' | b'\t') {
            if let Some((_, text)) = out.last_mut() {
                text.end = end;
            }
        } else if let Some(colon) = line.iter().position(|&b| b == b':') {
            out.push((at..at + line[..colon].trim_ascii_end().len(), at..end));
        }
        at = end;
    }
    out.into_iter()
        .map(|(name, text)| (&header[name], &header[text]))
        .collect()
}

/// The first field with this name, unfolded, still in its raw encoding.
pub fn field_bytes(header: &[u8], name: &str) -> Option<Vec<u8>> {
    let (_, text) = fields(header)
        .into_iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name.as_bytes()))?;
    let value = &text[text.iter().position(|&b| b == b':')? + 1..];
    let value: Vec<u8> = value
        .iter()
        .copied()
        .filter(|b| !matches!(b, b'\r' | b'\n' | 0))
        .collect();
    Some(value.trim_ascii().to_vec())
}

pub fn field(header: &[u8], name: &str) -> Option<String> {
    field_bytes(header, name).map(|v| String::from_utf8_lossy(&v).into_owned())
}

impl ContentType {
    fn new(main: &str, sub: &str) -> Self {
        Self {
            main: main.into(),
            sub: sub.into(),
            params: Vec::new(),
        }
    }

    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

fn content_type(value: &str) -> ContentType {
    let (kind, params) = value_and_params(value);
    match kind.split_once('/') {
        Some((main, sub)) if !main.trim().is_empty() && !sub.trim().is_empty() => ContentType {
            main: main.trim().to_ascii_lowercase(),
            sub: sub.trim().to_ascii_lowercase(),
            params,
        },
        _ => ContentType::new("text", "plain"),
    }
}

/// Splits `value; name=x; other="y z"`.
pub fn value_and_params(text: &str) -> (String, Vec<(String, String)>) {
    let mut pieces = vec![String::new()];
    let (mut quoted, mut escaped) = (false, false);
    for c in text.chars() {
        let piece = pieces.last_mut().expect("never empty");
        match c {
            _ if escaped => {
                piece.push(c);
                escaped = false;
            }
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ';' if !quoted => pieces.push(String::new()),
            _ => piece.push(c),
        }
    }
    let mut pieces = pieces.into_iter();
    let value = pieces.next().unwrap_or_default().trim().to_owned();
    let params = pieces
        .filter_map(|p| {
            let (name, value) = p.split_once('=')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect();
    (value, params)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const NESTED: &[u8] = b"From: a@example.org\r\nSubject: outer\r\n\
Content-Type: multipart/mixed;\r\n boundary=\"out er\"\r\n\r\npreamble\r\n\
--out er\r\nContent-Type: multipart/alternative; boundary=in\r\n\r\n\
--in\r\n\r\nplain\r\n--in\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<b>hi</b>\r\n--in--\r\n\
--out er\r\nContent-Type: message/rfc822\r\n\r\nSubject: inner\r\n\r\ninner body\r\n\
--out er\r\nContent-Type: application/pdf; name=\"a;b.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\nAAAA\r\n--out er--\r\nepilogue";

    fn body<'a>(raw: &'a [u8], numbers: &[u32]) -> Option<&'a str> {
        let part = parse(raw).find(numbers)?.body.clone();
        Some(std::str::from_utf8(&raw[part]).unwrap())
    }

    #[test]
    fn finds_parts_by_number() {
        assert_eq!(body(NESTED, &[1, 1]), Some("plain"));
        assert_eq!(body(NESTED, &[1, 2]), Some("<b>hi</b>"));
        assert_eq!(body(NESTED, &[2]), Some("Subject: inner\r\n\r\ninner body"));
        assert_eq!(body(NESTED, &[2, 1]), Some("inner body"));
        assert_eq!(body(NESTED, &[3]), Some("AAAA"));
        for missing in [&[4][..], &[1, 3], &[3, 1], &[2, 2], &[0], &[2, 1, 1]] {
            assert_eq!(body(NESTED, missing), None, "{missing:?}");
        }
        let root = parse(NESTED);
        assert_eq!(root.children[2].kind.param("name"), Some("a;b.pdf"));
    }

    #[test]
    fn simple_messages_have_one_part() {
        let raw = b"Subject: x\n\nline\n";
        assert_eq!(body(raw, &[1]), Some("line\n"));
        assert_eq!(body(raw, &[1, 1]), None);
        assert_eq!(body(raw, &[2]), None);
    }

    #[test]
    fn copes_with_broken_messages() {
        let truncated = b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n\r\ncut o";
        assert_eq!(body(truncated, &[1]), Some("cut o"));
        assert!(!parse(b"Content-Type: multipart/mixed\r\n\r\nno boundary").is_multipart());
        for raw in [
            &b""[..],
            b"\r\n",
            b"no header",
            b":\r\n\r\n",
            b" x\r\n\r\n",
            b"a:b",
        ] {
            parse(raw);
            fields(raw);
        }
        let mut bomb = Vec::new();
        for _ in 0..500 {
            bomb.extend_from_slice(b"Content-Type: message/rfc822\r\n\r\n");
        }
        parse(&bomb);
    }

    #[test]
    fn unfolds_fields() {
        let header = b"Subject: a\r\n\tb\r\nX-Y : z\r\nsubject: second\r\n\r\nNot: a field";
        assert_eq!(field(header, "SUBJECT").as_deref(), Some("a\tb"));
        assert_eq!(field(header, "x-y").as_deref(), Some("z"));
        assert_eq!(field(header, "not"), None);
        assert_eq!(fields(header).len(), 3);
    }
}
