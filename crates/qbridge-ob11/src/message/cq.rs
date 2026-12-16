//! CQ 码的转义、解析和编码。
//!
//! 规则见 OB11 文档 message/string.md：文本中转义 `&`、`[`、`]`，
//! 参数值中另外转义 `,`。

use serde_json::{Map, Value};

pub(crate) fn escape_into(text: &str, escape_comma: bool, output: &mut String) {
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

pub(crate) enum RawSegment {
    Text(String),
    Code {
        kind: String,
        data: Map<String, Value>,
    },
}

/// 把 CQ 字符串拆成文本与 CQ 码片段列表。
///
/// 格式不合法的 `[CQ:...]` 按字面文本保留。
pub(crate) fn parse(input: &str) -> Vec<RawSegment> {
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
            parts.push(RawSegment::Code {
                kind: kind.to_owned(),
                data,
            });
            rest = &candidate[end + 1..];
        } else {
            push_text(&mut parts, &rest[..start + 4 + end + 1]);
            rest = &candidate[end + 1..];
        }
    }
    push_text(&mut parts, rest);
    parts
}

fn push_text(parts: &mut Vec<RawSegment>, raw: &str) {
    if raw.is_empty() {
        return;
    }
    let text = unescape_text(raw);
    if let Some(RawSegment::Text(previous)) = parts.last_mut() {
        previous.push_str(&text);
        return;
    }
    parts.push(RawSegment::Text(text));
}

pub(crate) fn write_param_str(output: &mut String, key: &str, value: &str) {
    output.push(',');
    output.push_str(key);
    output.push('=');
    escape_into(value, true, output);
}

pub(crate) fn write_param_value(output: &mut String, key: &str, value: &Value) {
    output.push(',');
    output.push_str(key);
    output.push('=');
    match value {
        Value::String(text) => escape_into(text, true, output),
        other => {
            let text = other.to_string();
            escape_into(&text, true, output);
        }
    }
}

/// 编码一个非文本段到 `output`。`fixed` 需按 key 字典序排列，与 `extra` 合并输出（同名以 `extra` 覆盖）。
pub(crate) fn encode_into(
    output: &mut String,
    kind: &str,
    fixed: &[(&str, &str)],
    extra: Option<&Map<String, Value>>,
) {
    output.push_str("[CQ:");
    output.push_str(kind);
    let mut fixed_iter = fixed.iter().peekable();
    if let Some(extra) = extra {
        let mut extra_iter = extra.iter().peekable();
        while let (Some(&&(fk, fv)), Some(&(ek, ev))) = (fixed_iter.peek(), extra_iter.peek()) {
            match fk.cmp(ek.as_str()) {
                std::cmp::Ordering::Less => {
                    write_param_str(output, fk, fv);
                    fixed_iter.next();
                }
                std::cmp::Ordering::Equal => {
                    write_param_value(output, ek, ev);
                    fixed_iter.next();
                    extra_iter.next();
                }
                std::cmp::Ordering::Greater => {
                    write_param_value(output, ek, ev);
                    extra_iter.next();
                }
            }
        }
        for &(fk, fv) in fixed_iter {
            write_param_str(output, fk, fv);
        }
        for (ek, ev) in extra_iter {
            write_param_value(output, ek, ev);
        }
    } else {
        for &(fk, fv) in fixed_iter {
            write_param_str(output, fk, fv);
        }
    }
    output.push(']');
}
