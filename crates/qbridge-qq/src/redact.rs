//! 日志只截断过长的 Base64 载荷。

use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::Value;
use std::{borrow::Cow, fmt};

const BASE64_PREVIEW: usize = 128;

pub fn value(value: &Value) -> LogBody<'_> {
    LogBody(value, false)
}

pub fn map(map: &serde_json::Map<String, Value>) -> LogMap<'_> {
    LogMap(map)
}

pub struct LogBody<'a>(&'a Value, bool);

pub struct LogMap<'a>(&'a serde_json::Map<String, Value>);

impl fmt::Display for LogBody<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let json = serde_json::to_string(self).map_err(|_| fmt::Error)?;
        formatter.write_str(&json)
    }
}

impl fmt::Display for LogMap<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let json = serde_json::to_string(self).map_err(|_| fmt::Error)?;
        formatter.write_str(&json)
    }
}

impl Serialize for LogMap<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in self.0 {
            let base64 = ["file_data", "fileData", "base64"]
                .iter()
                .any(|field| key.eq_ignore_ascii_case(field));
            map.serialize_entry(key, &LogBody(value, base64))?;
        }
        map.end()
    }
}

impl Serialize for LogBody<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Object(object) => LogMap(object).serialize(serializer),
            Value::Array(array) => {
                serializer.collect_seq(array.iter().map(|value| LogBody(value, self.1)))
            }
            Value::String(value) if self.1 => {
                if let Some(b64_len) = base64_field_len(value) {
                    serializer.serialize_str(&preview(value, b64_len))
                } else {
                    serializer.serialize_str(&shorten_text(value))
                }
            }
            Value::String(value) => serializer.serialize_str(&shorten_text(value)),
            value => value.serialize(serializer),
        }
    }
}

pub fn text(value: &str) -> String {
    shorten_text(value).into_owned()
}

pub fn text_cow(value: &str) -> Cow<'_, str> {
    shorten_text(value)
}

#[derive(Clone, Copy)]
enum QuoteKind {
    None,
    Double,
    EscapedDouble,
    Single,
}

impl QuoteKind {
    fn is_closed(self, rest: &str) -> bool {
        match self {
            Self::None => {
                rest.is_empty()
                    || rest.starts_with("\\\"")
                    || rest.as_bytes().first().is_some_and(|&byte| {
                        byte.is_ascii_whitespace()
                            || matches!(
                                byte,
                                b']' | b',' | b'"' | b'\'' | b')' | b'>' | b'`' | b'}' | b'\x1b'
                            )
                    })
            }
            Self::Double => rest.starts_with('"'),
            Self::EscapedDouble => rest.starts_with("\\\""),
            Self::Single => rest.starts_with('\''),
        }
    }
}

fn base64_field_len(value: &str) -> Option<usize> {
    if value.len() <= BASE64_PREVIEW {
        return None;
    }
    let mut b64_len = 0;
    for byte in value.bytes() {
        if is_base64(byte) {
            b64_len += 1;
        } else if !matches!(byte, b'\r' | b'\n') {
            return None;
        }
    }
    (b64_len > BASE64_PREVIEW).then_some(b64_len)
}

fn shorten_text(value: &str) -> Cow<'_, str> {
    if value.len() <= BASE64_PREVIEW || !(value.contains(':') || value.contains('=')) {
        return Cow::Borrowed(value);
    }

    let mut output = String::new();
    let mut offset = 0;
    let mut copied = 0;
    while offset < value.len() {
        let rest = &value[offset..];
        if let Some(ansi_len) = ansi_csi_len(rest) {
            offset += ansi_len;
            continue;
        }
        if let Some(prefix_len) = base64_prefix_len(rest) {
            let payload = &rest[prefix_len..];
            let (raw_len, b64_len) = scan_base64_payload(payload, QuoteKind::None);
            if b64_len > BASE64_PREVIEW {
                let start = offset + prefix_len;
                output.push_str(&value[copied..start]);
                output.push_str(&preview(&payload[..raw_len], b64_len));
                copied = start + raw_len;
                offset = copied;
                continue;
            }
            offset += prefix_len + raw_len;
            continue;
        }
        if let Some((prefix_len, quote)) = field_base64_prefix_len(rest) {
            let payload = &rest[prefix_len..];
            let (raw_len, b64_len) = scan_base64_payload(payload, quote);
            if b64_len > BASE64_PREVIEW && quote.is_closed(&payload[raw_len..]) {
                let start = offset + prefix_len;
                output.push_str(&value[copied..start]);
                output.push_str(&preview(&payload[..raw_len], b64_len));
                copied = start + raw_len;
                offset = copied;
                continue;
            }
            offset += prefix_len;
            continue;
        }
        let Some(next) = rest.find(is_token_delimiter) else {
            break;
        };
        if next > 0 {
            let ch = rest[next..].chars().next().unwrap();
            if ch == '\x1b' {
                offset += next;
            } else {
                offset += next + ch.len_utf8();
            }
        } else {
            let ch = rest.chars().next().unwrap();
            offset += ch.len_utf8();
        }
    }
    if copied == 0 {
        return Cow::Borrowed(value);
    }
    output.push_str(&value[copied..]);
    Cow::Owned(output)
}

fn is_token_delimiter(character: char) -> bool {
    character.is_whitespace()
        || matches!(
            character,
            '"' | '\'' | '`' | '(' | '[' | '{' | '<' | '=' | ',' | ':' | '\x1b'
        )
}

fn ansi_csi_len(value: &str) -> Option<usize> {
    let bytes = value.as_bytes();
    if bytes.get(..2) != Some(b"\x1b[") {
        return None;
    }
    let mut pos = 2;
    while let Some(&byte) = bytes.get(pos) {
        if (0x40..=0x7E).contains(&byte) {
            return Some(pos + 1);
        }
        if !(0x20..=0x3F).contains(&byte) {
            return None;
        }
        pos += 1;
    }
    None
}

fn skip_ansi(value: &str) -> usize {
    let mut pos = 0;
    while let Some(len) = ansi_csi_len(&value[pos..]) {
        pos += len;
    }
    pos
}

fn skip_spaces(value: &str) -> usize {
    value
        .bytes()
        .take_while(|&byte| matches!(byte, b' ' | b'\t'))
        .count()
}

fn skip_optional_quote(value: &str) -> usize {
    if value.starts_with("\\\"") {
        2
    } else if matches!(value.as_bytes().first(), Some(b'"' | b'\'')) {
        1
    } else {
        0
    }
}

fn match_open_quote(value: &str) -> (usize, QuoteKind) {
    if value.starts_with("\\\"") {
        (2, QuoteKind::EscapedDouble)
    } else if value.starts_with('"') {
        (1, QuoteKind::Double)
    } else if value.starts_with('\'') {
        (1, QuoteKind::Single)
    } else {
        (0, QuoteKind::None)
    }
}

fn field_base64_prefix_len(token: &str) -> Option<(usize, QuoteKind)> {
    let key_len = ["file_data", "fileData", "base64"]
        .iter()
        .find_map(|field| {
            token
                .get(..field.len())?
                .eq_ignore_ascii_case(field)
                .then_some(field.len())
        })?;
    let mut pos = key_len;
    pos += skip_optional_quote(&token[pos..]);
    pos += skip_spaces(&token[pos..]);
    pos += skip_ansi(&token[pos..]);
    let sep = *token.as_bytes().get(pos)?;
    if !matches!(sep, b':' | b'=') {
        return None;
    }
    pos += 1;
    pos += skip_ansi(&token[pos..]);
    pos += skip_spaces(&token[pos..]);
    let (quote_len, quote) = match_open_quote(&token[pos..]);
    pos += quote_len;
    Some((pos, quote))
}

fn base64_prefix_len(token: &str) -> Option<usize> {
    const SCHEME: &str = "base64://";
    const DATA_HEADER_MAX: usize = 128;
    if token.get(..SCHEME.len())?.eq_ignore_ascii_case(SCHEME) {
        return Some(SCHEME.len());
    }
    if !token.get(..5)?.eq_ignore_ascii_case("data:") {
        return None;
    }
    let limit = token.len().min(DATA_HEADER_MAX);
    let comma = token.as_bytes()[..limit]
        .iter()
        .position(|&byte| byte == b',')?;
    let prefix = &token[..comma];
    let (_, encoding) = prefix.rsplit_once(';')?;
    encoding.eq_ignore_ascii_case("base64").then_some(comma + 1)
}

fn take_base64(value: &str) -> usize {
    value.bytes().take_while(|&byte| is_base64(byte)).count()
}

fn skip_line_breaks(value: &str) -> usize {
    let bytes = value.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        if matches!(bytes[pos], b'\r' | b'\n') {
            pos += 1;
        } else if bytes
            .get(pos..pos + 2)
            .is_some_and(|pair| matches!(pair, b"\\r" | b"\\n"))
        {
            pos += 2;
        } else {
            break;
        }
    }
    pos
}

fn is_next_log_field(after: &str) -> bool {
    let spaces = skip_spaces(after);
    if spaces == 0 {
        return false;
    }
    let mut pos = spaces + skip_ansi(&after[spaces..]);
    let bytes = after.as_bytes();
    let Some(&first) = bytes.get(pos) else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    pos += 1;
    while let Some(&byte) = bytes.get(pos) {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.') {
            pos += 1;
        } else {
            break;
        }
    }
    pos += skip_ansi(&after[pos..]);
    bytes.get(pos) == Some(&b'=')
}

fn is_likely_base64_tail(chunk: &str) -> bool {
    chunk.ends_with('=') || chunk.len() >= 24
}

fn is_payload_end(chunk: &str, after: &str, quote: QuoteKind) -> bool {
    if !matches!(quote, QuoteKind::None) {
        return quote.is_closed(after);
    }
    if after.starts_with("\\\"")
        || after.as_bytes().first().is_some_and(|&byte| {
            matches!(
                byte,
                b']' | b',' | b'"' | b'\'' | b')' | b'>' | b'`' | b'}' | b'\x1b'
            )
        })
    {
        return true;
    }
    after
        .as_bytes()
        .first()
        .is_some_and(|&byte| matches!(byte, b' ' | b'\t'))
        && (is_next_log_field(after) || is_likely_base64_tail(chunk))
}

fn scan_base64_payload(payload: &str, quote: QuoteKind) -> (usize, usize) {
    let mut pos = take_base64(payload);
    let mut count = pos;
    while pos < payload.len() {
        let break_len = skip_line_breaks(&payload[pos..]);
        if break_len == 0 {
            break;
        }
        let next_start = pos + break_len;
        let next_len = take_base64(&payload[next_start..]);
        if next_len == 0 {
            break;
        }
        let chunk = &payload[next_start..next_start + next_len];
        let after = &payload[next_start + next_len..];
        let continues =
            after.is_empty() || skip_line_breaks(after) > 0 || is_payload_end(chunk, after, quote);
        if !continues {
            break;
        }
        pos = next_start + next_len;
        count += next_len;
    }
    if count > 0 {
        let trailing = skip_line_breaks(&payload[pos..]);
        if trailing > 0
            && !matches!(quote, QuoteKind::None)
            && quote.is_closed(&payload[pos + trailing..])
        {
            pos += trailing;
        }
    }
    (pos, count)
}

fn is_base64(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'-' | b'_')
}

fn preview(payload: &str, b64_len: usize) -> String {
    if payload.len() == b64_len {
        return format!(
            "{}… [Base64: {} characters]",
            &payload[..BASE64_PREVIEW],
            b64_len
        );
    }
    let mut head = String::with_capacity(BASE64_PREVIEW);
    let bytes = payload.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() && head.len() < BASE64_PREVIEW {
        let skipped = skip_line_breaks(&payload[pos..]);
        if skipped > 0 {
            pos += skipped;
            continue;
        }
        head.push(bytes[pos] as char);
        pos += 1;
    }
    format!("{head}… [Base64: {b64_len} characters]")
}
