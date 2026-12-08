//! QQ 正文里的表情标签与发送时的文本回退。

use base64::{Engine, engine::general_purpose::STANDARD};
use qbridge_ob11::{Message, Segment};
use serde_json::{Map, Number, Value};

const PREFIX: &str = "<faceType=";

pub(super) fn append_content(segments: &mut Vec<Segment>, content: &str) {
    let mut start = 0;
    for (offset, _) in content.match_indices(PREFIX) {
        let fields = &content[offset + PREFIX.len()..];
        let Some(end) = fields.find(['<', '>']) else {
            break;
        };
        if fields.as_bytes()[end] != b'>' {
            continue;
        }
        let Some((face_type, id, ext)) = parse_fields(&fields[..end]) else {
            continue;
        };
        let end = offset + PREFIX.len() + end + 1;
        push_text(segments, &content[start..offset]);
        push_face(segments, face_type, id, ext, &content[offset..end]);
        start = end;
    }
    push_text(segments, &content[start..]);
}

fn parse_fields(fields: &str) -> Option<(&str, &str, &str)> {
    let (face_type, rest) = fields.split_once(",faceId=\"")?;
    let (id, ext) = rest.split_once("\",ext=\"")?;
    let ext = ext.strip_suffix('"')?;
    if face_type.is_empty()
        || !face_type.bytes().all(|byte| byte.is_ascii_digit())
        || !id.bytes().all(|byte| byte.is_ascii_digit())
        || ext.is_empty()
        || !ext
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
    {
        return None;
    }
    Some((face_type, id, ext))
}

fn push_face(segments: &mut Vec<Segment>, face_type: &str, id: &str, ext: &str, tag: &str) {
    let face_type = face_type.trim_start_matches('0');
    if face_type == "6" {
        return;
    }
    let text = decode_text(ext);
    if text.is_none() {
        tracing::warn!("QQ face extension did not yield a nonempty text string");
    }
    let index = id.trim_start_matches('0');
    if index.is_empty() {
        push_text(segments, text.as_deref().unwrap_or(tag));
        return;
    }
    let raw = Map::from_iter([
        ("faceIndex".into(), Value::Number(face_number(index))),
        (
            "faceText".into(),
            Value::String(text.map_or_else(String::new, |text| format!("/{text}"))),
        ),
        ("faceType".into(), Value::Number(face_number(face_type))),
    ]);
    segments.push(Segment::Face {
        id: id.to_owned(),
        raw: Some(raw),
    });
}

fn face_number(digits: &str) -> Number {
    if digits.is_empty() {
        return Number::from(0);
    }
    digits.parse().expect("validated decimal digits")
}

fn decode_text(ext: &str) -> Option<String> {
    let bytes = STANDARD.decode(ext).ok()?;
    let mut value = serde_json::from_slice::<Map<String, Value>>(&bytes).ok()?;
    match value.remove("text") {
        Some(Value::String(text)) if !text.is_empty() => Some(text),
        _ => None,
    }
}

pub(super) fn fallback_text(raw: Option<&Map<String, Value>>) -> Option<&str> {
    raw?.get("faceText")?
        .as_str()
        .filter(|text| !text.is_empty())
}

pub(super) fn has_face(message: &Message) -> bool {
    message
        .0
        .iter()
        .any(|segment| matches!(segment, Segment::Face { .. }))
}

pub(super) fn replace_for_send(message: &mut Message) -> usize {
    if !has_face(message) {
        return 0;
    }
    let original = std::mem::take(&mut message.0);
    let mut dropped = 0;
    for segment in original {
        match segment {
            Segment::Face { raw, .. } => match fallback_text(raw.as_ref()) {
                Some(text) => push_text(&mut message.0, text),
                None => dropped += 1,
            },
            Segment::Text(text) => push_text(&mut message.0, text),
            other => message.0.push(other),
        }
    }
    dropped
}

fn push_text(segments: &mut Vec<Segment>, text: impl AsRef<str> + Into<String>) {
    if text.as_ref().is_empty() {
        return;
    }
    if let Some(Segment::Text(previous)) = segments.last_mut() {
        previous.push_str(text.as_ref());
    } else {
        segments.push(Segment::Text(text.into()));
    }
}
