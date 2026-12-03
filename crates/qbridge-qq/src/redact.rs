//! 日志只截断过长的 Base64 载荷。

use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::Value;
use std::{borrow::Cow, fmt};

const BASE64_PREVIEW: usize = 128;

pub fn value(value: &Value) -> LogBody<'_> {
    LogBody(value, false)
}

pub struct LogBody<'a>(&'a Value, bool);

impl fmt::Display for LogBody<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let json = serde_json::to_string(self).map_err(|_| fmt::Error)?;
        formatter.write_str(&json)
    }
}

impl Serialize for LogBody<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Object(object) => {
                let mut map = serializer.serialize_map(Some(object.len()))?;
                for (key, value) in object {
                    let base64 = ["file_data", "fileData", "base64"]
                        .iter()
                        .any(|field| key.eq_ignore_ascii_case(field));
                    map.serialize_entry(key, &LogBody(value, base64))?;
                }
                map.end()
            }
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
    for token in value.split_inclusive(|character: char| {
        character.is_whitespace() || matches!(character, '"' | '\'' | '`' | '(' | '[' | '<')
    }) {
        if let Some(prefix_len) = base64_prefix_len(token) {
            let payload = &token[prefix_len..];
            let len = payload.bytes().take_while(|&byte| is_base64(byte)).count();
            if len > BASE64_PREVIEW {
                let start = offset + prefix_len;
                output.push_str(&value[copied..start]);
                output.push_str(&preview(&payload[..len]));
                copied = start + len;
            }
        }
        offset += token.len();
    }
    if copied == 0 {
        return Cow::Borrowed(value);
    }
    output.push_str(&value[copied..]);
    Cow::Owned(output)
}

fn base64_prefix_len(token: &str) -> Option<usize> {
    const SCHEME: &str = "base64://";
    if token.get(..SCHEME.len())?.eq_ignore_ascii_case(SCHEME) {
        return Some(SCHEME.len());
    }
    if !token.get(..5)?.eq_ignore_ascii_case("data:") {
        return None;
    }
    let (prefix, _) = token.split_once(',')?;
    let (_, encoding) = prefix.rsplit_once(';')?;
    encoding
        .eq_ignore_ascii_case("base64")
        .then_some(prefix.len() + 1)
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
