//! CQ 码的转义、解析和编码。
//!
//! 规则见 OB11 文档 message/string.md：文本中转义 `&`、`[`、`]`，
//! 参数值中另外转义 `,`。

use serde_json::{Map, Value};

fn escape_into(text: &str, escape_comma: bool, output: &mut String) {
    let bytes = text.as_bytes();
    let mut last = 0;
    for (index, &byte) in bytes.iter().enumerate() {
        let replacement = match byte {
            b'&' => "&amp;",
            b'[' => "&#91;",
            b']' => "&#93;",
            b',' if escape_comma => "&#44;",
            _ => continue,
        };
        if last < index {
            output.push_str(&text[last..index]);
        }
        output.push_str(replacement);
        last = index + 1;
    }
    if last < text.len() {
        output.push_str(&text[last..]);
    }
}

fn unescape(text: &str, unescape_comma: bool) -> String {
    if !text.as_bytes().contains(&b'&') {
        return text.to_owned();
    }
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('&') {
        output.push_str(&rest[..pos]);
        let after = &rest[pos..];
        if let Some(tail) = after.strip_prefix("&amp;") {
            output.push('&');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&#91;") {
            output.push('[');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&#93;") {
            output.push(']');
            rest = tail;
        } else if unescape_comma && let Some(tail) = after.strip_prefix("&#44;") {
            output.push(',');
            rest = tail;
        } else {
            output.push('&');
            rest = &after[1..];
        }
    }
    output.push_str(rest);
    output
}

/// 转义普通文本。
pub fn escape_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    escape_into(text, false, &mut output);
    output
}

/// 转义 CQ 码参数值。
pub fn escape_param(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    escape_into(value, true, &mut output);
    output
}

/// 反转义普通文本。
pub fn unescape_text(text: &str) -> String {
    unescape(text, false)
}

/// 反转义 CQ 码参数值。
pub fn unescape_param(value: &str) -> String {
    unescape(value, true)
}

/// 段类型名只允许字母、数字、`_` 和 `-`。
pub(crate) fn valid_kind(kind: &str) -> bool {
    !kind.is_empty()
        && kind
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// 参数名不能为空，也不能包含 CQ 码的控制字符。
pub(crate) fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && !key
            .chars()
            .any(|c| matches!(c, '[' | ']' | ',' | '=' | '&'))
}

/// 把 CQ 字符串拆成 `(类型, 参数)` 列表。文本段的类型为 `text`。
///
/// 格式不合法的 `[CQ:...]` 按字面文本保留。
pub(crate) fn parse(input: &str) -> Vec<(String, Map<String, Value>)> {
    let mut parts = Vec::new();
    let mut rest = input;
    while let Some(start) = rest.find("[CQ:") {
        let candidate = &rest[start + 4..];
        let Some(end) = candidate.find(['[', ']']) else {
            break;
        };
        if candidate.as_bytes()[end] == b'[' {
            push_text(&mut parts, &rest[..start + 4 + end]);
            rest = &candidate[end..];
            continue;
        }
        let inner = &candidate[..end];
        let mut fields = inner.split(',');
        let kind = fields.next().unwrap_or_default();
        let mut data = Map::new();
        let valid = valid_kind(kind)
            && fields.all(|field| match field.split_once('=') {
                Some((key, value)) if valid_key(key) => {
                    data.insert(key.to_owned(), Value::String(unescape_param(value)));
                    true
                }
                _ => false,
            });
        if valid {
            push_text(&mut parts, &rest[..start]);
            parts.push((kind.to_owned(), data));
            rest = &candidate[end + 1..];
        } else {
            push_text(&mut parts, &rest[..start + 4 + end + 1]);
            rest = &candidate[end + 1..];
        }
    }
    push_text(&mut parts, rest);
    parts
}

fn push_text(parts: &mut Vec<(String, Map<String, Value>)>, raw: &str) {
    if raw.is_empty() {
        return;
    }
    let text = unescape_text(raw);
    if let Some((kind, data)) = parts.last_mut()
        && kind == "text"
        && let Some(Value::String(previous)) = data.get_mut("text")
    {
        previous.push_str(&text);
        return;
    }
    let mut data = Map::new();
    data.insert("text".into(), Value::String(text));
    parts.push(("text".into(), data));
}

/// 编码一个非文本段。非字符串的参数值按 JSON 文本编码。
pub(crate) fn encode(kind: &str, data: &Map<String, Value>) -> String {
    let mut output = format!("[CQ:{kind}");
    for (key, value) in data {
        output.push(',');
        output.push_str(key);
        output.push('=');
        match value {
            Value::String(text) => escape_into(text, true, &mut output),
            other => {
                let text = other.to_string();
                escape_into(&text, true, &mut output);
            }
        }
    }
    output.push(']');
    output
}
