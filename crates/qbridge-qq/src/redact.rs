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
            Value::String(value)
                if self.1 && value.len() > BASE64_PREVIEW && value.bytes().all(is_base64) =>
            {
                serializer.serialize_str(&preview(value))
            }
            Value::String(value) => serializer.serialize_str(&shorten_text(value)),
            value => value.serialize(serializer),
        }
    }
}

pub fn text(value: &str) -> String {
    shorten_text(value).into_owned()
}

fn shorten_text(value: &str) -> Cow<'_, str> {
    if value.len() <= BASE64_PREVIEW || !(value.contains("://") || value.contains(';')) {
        return Cow::Borrowed(value);
    }

    let mut output = String::new();
    let mut offset = 0;
    let mut copied = 0;
    while offset < value.len() {
        let rest = &value[offset..];
        if let Some(prefix_len) = base64_prefix_len(rest) {
            let payload = &rest[prefix_len..];
            let len = payload.bytes().take_while(|&byte| is_base64(byte)).count();
            if len > BASE64_PREVIEW {
                let start = offset + prefix_len;
                output.push_str(&value[copied..start]);
                output.push_str(&preview(&payload[..len]));
                copied = start + len;
                offset = copied;
                continue;
            }
            offset += prefix_len + len;
            continue;
        }
        let Some(next) = rest.find(|character: char| {
            character.is_whitespace()
                || matches!(character, '"' | '\'' | '`' | '(' | '[' | '<' | '=' | ',')
        }) else {
            break;
        };
        let ch = rest[next..].chars().next().unwrap();
        offset += next + ch.len_utf8();
    }
    if copied == 0 {
        return Cow::Borrowed(value);
    }
    output.push_str(&value[copied..]);
    Cow::Owned(output)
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

fn is_base64(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'-' | b'_')
}

fn preview(payload: &str) -> String {
    format!(
        "{}… [Base64: {} characters]",
        &payload[..BASE64_PREVIEW],
        payload.len()
    )
}
