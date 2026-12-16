//! OB11 消息：类型化的消息段，以及与 CQ 字符串、段数组两种格式的互转。

mod cq;

pub use cq::{escape_param, escape_text, unescape_param, unescape_text};

use crate::lenient::{parse_int, scalar_text};
use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::{Map, Value};
use std::fmt::Write as _;

/// 消息格式错误，例如段参数类型不对。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct MessageError(pub String);

fn invalid(message: impl Into<String>) -> MessageError {
    MessageError(message.into())
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Message(pub Vec<Segment>);

#[derive(Debug, Clone, PartialEq)]
pub enum Segment {
    Text(String),
    Face {
        id: String,
        raw: Option<Map<String, Value>>,
    },
    Image(Media),
    Record(Media),
    Video(Media),
    File(Media),
    At(AtTarget),
    Reply(i32),
    Node(Node),
    /// 标准之外或本层不解释的段，例如 `markdown`、`keyboard`。
    Other {
        kind: String,
        data: Map<String, Value>,
    },
}

/// 图片、语音、视频共用的参数。`extra` 保存 `type`、`cache` 等其余参数。
#[derive(Debug, Clone, PartialEq)]
pub struct Media {
    pub file: String,
    pub url: Option<String>,
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtTarget {
    User(i64),
    All,
}

/// 合并转发节点。
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    /// 引用一条已有消息。
    Reference(i32),
    /// 自定义节点。作者字段兼容 `user_id`/`uin` 与 `nickname`/`name` 两种写法。
    Custom {
        user_id: Option<String>,
        nickname: Option<String>,
        content: Message,
        extra: Map<String, Value>,
    },
}

impl Message {
    pub fn text(text: impl Into<String>) -> Self {
        Self(vec![Segment::Text(text.into())])
    }

    /// 解析 OB11 消息参数：CQ 字符串、段数组或单个段对象。
    ///
    /// `auto_escape` 为真时，字符串整体作为纯文本，不解析 CQ 码。
    pub fn from_value(value: Value, auto_escape: bool) -> Result<Self, MessageError> {
        match value {
            Value::String(text) if auto_escape => Ok(Self::text(text)),
            Value::String(text) => Self::from_cq(&text),
            Value::Array(items) => items
                .into_iter()
                .map(Segment::from_json)
                .collect::<Result<_, _>>()
                .map(Self),
            Value::Object(_) => Segment::from_json(value).map(|segment| Self(vec![segment])),
            _ => Err(invalid(
                "message must be a string, a segment, or a segment array",
            )),
        }
    }

    pub fn from_cq(input: &str) -> Result<Self, MessageError> {
        cq::parse(input)
            .into_iter()
            .map(|raw| match raw {
                cq::RawSegment::Text(text) => Ok(Segment::Text(text)),
                cq::RawSegment::Code { kind, mut data } => {
                    if kind == "face"
                        && let Some(Value::String(raw)) = data.remove("raw")
                    {
                        match serde_json::from_str::<Map<String, Value>>(&raw) {
                            Ok(raw) => {
                                data.insert("raw".into(), Value::Object(raw));
                            }
                            Err(error) => tracing::warn!(
                                line = error.line(),
                                column = error.column(),
                                "invalid CQ face raw JSON object"
                            ),
                        }
                    }
                    Segment::from_parts(&kind, data)
                }
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }

    /// 段数组格式。
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("messages serialize to JSON")
    }

    /// CQ 字符串格式。
    pub fn to_cq(&self) -> String {
        let mut output = String::new();
        for segment in &self.0 {
            segment.write_cq(&mut output);
        }
        output
    }
}

impl Serialize for Message {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl Serialize for Segment {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("type", self.kind())?;
        map.serialize_entry("data", &SegmentData(self))?;
        map.end()
    }
}

struct SegmentData<'a>(&'a Segment);

struct DisplayStr<T>(T);

impl<T: std::fmt::Display> Serialize for DisplayStr<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

impl Serialize for SegmentData<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Segment::Text(text) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("text", text)?;
                map.end()
            }
            Segment::Face { id, raw } => {
                let mut map = serializer.serialize_map(Some(if raw.is_some() { 2 } else { 1 }))?;
                map.serialize_entry("id", id)?;
                if let Some(raw) = raw {
                    map.serialize_entry("raw", raw)?;
                }
                map.end()
            }
            Segment::Image(media)
            | Segment::Record(media)
            | Segment::Video(media)
            | Segment::File(media) => media.serialize_data(serializer),
            Segment::At(target) => {
                let mut map = serializer.serialize_map(Some(1))?;
                match target {
                    AtTarget::User(id) => map.serialize_entry("qq", &DisplayStr(id))?,
                    AtTarget::All => map.serialize_entry("qq", "all")?,
                }
                map.end()
            }
            Segment::Reply(id) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("id", &DisplayStr(id))?;
                map.end()
            }
            Segment::Node(node) => node.serialize_data(serializer),
            Segment::Other { data, .. } => data.serialize(serializer),
        }
    }
}

impl Segment {
    fn from_json(value: Value) -> Result<Self, MessageError> {
        let Value::Object(mut object) = value else {
            return Err(invalid("message segment must be an object"));
        };
        let kind = match object.remove("type") {
            Some(Value::String(kind)) => kind,
            _ => return Err(invalid("message segment requires a string type")),
        };
        let data = match object.remove("data") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(data)) => data,
            Some(_) => return Err(invalid("message segment data must be an object")),
        };
        if !cq::valid_kind(&kind) {
            return Err(invalid("invalid message segment type"));
        }
        if !data.keys().all(|key| cq::valid_key(key)) {
            return Err(invalid("invalid message segment parameter name"));
        }
        Self::from_parts(&kind, data)
    }

    fn from_parts(kind: &str, mut data: Map<String, Value>) -> Result<Self, MessageError> {
        let segment = match kind {
            "text" => match data.remove("text") {
                Some(Value::String(text)) => Self::Text(text),
                _ => return Err(invalid("text segment requires string text")),
            },
            "face" => Self::Face {
                id: data
                    .get("id")
                    .and_then(scalar_text)
                    .ok_or_else(|| invalid("face segment requires id"))?,
                raw: match data.remove("raw") {
                    Some(Value::Object(raw)) => Some(raw),
                    _ => None,
                },
            },
            "image" => Self::Image(Media::from_data(data)?),
            "record" => Self::Record(Media::from_data(data)?),
            "video" => Self::Video(Media::from_data(data)?),
            "file" => Self::File(Media::from_data(data)?),
            "at" => Self::At(match data.remove("qq") {
                Some(Value::String(text)) if text == "all" => AtTarget::All,
                Some(value) => AtTarget::User(parse_int(value).map_err(|error| {
                    invalid(format!("at segment qq must be all or an integer: {error}"))
                })?),
                None => return Err(invalid("at segment requires qq")),
            }),
            "reply" => Self::Reply(int32(data.remove("id"), "reply segment id")?),
            "node" => Self::Node(Node::from_data(data)?),
            _ => Self::Other {
                kind: kind.to_owned(),
                data,
            },
        };
        Ok(segment)
    }

    fn kind(&self) -> &str {
        match self {
            Self::Text(_) => "text",
            Self::Face { .. } => "face",
            Self::Image(_) => "image",
            Self::Record(_) => "record",
            Self::Video(_) => "video",
            Self::File(_) => "file",
            Self::At(_) => "at",
            Self::Reply(_) => "reply",
            Self::Node(_) => "node",
            Self::Other { kind, .. } => kind,
        }
    }

    fn write_cq(&self, output: &mut String) {
        match self {
            Self::Text(text) => cq::escape_into(text, false, output),
            Self::Face { id, raw } => {
                output.push_str("[CQ:face");
                cq::write_param_str(output, "id", id);
                if let Some(raw) = raw {
                    let text = serde_json::to_string(raw).expect("face raw serializes to JSON");
                    cq::write_param_str(output, "raw", &text);
                }
                output.push(']');
            }
            Self::Image(media) => media.write_cq("image", output),
            Self::Record(media) => media.write_cq("record", output),
            Self::Video(media) => media.write_cq("video", output),
            Self::File(media) => media.write_cq("file", output),
            Self::At(AtTarget::User(id)) => {
                let _ = write!(output, "[CQ:at,qq={id}]");
            }
            Self::At(AtTarget::All) => output.push_str("[CQ:at,qq=all]"),
            Self::Reply(id) => {
                let _ = write!(output, "[CQ:reply,id={id}]");
            }
            Self::Node(node) => node.write_cq(output),
            Self::Other { kind, data } => cq::encode_into(output, kind, &[], Some(data)),
        }
    }
}

impl Media {
    fn from_data(mut data: Map<String, Value>) -> Result<Self, MessageError> {
        let file = match data.remove("file") {
            Some(Value::String(file)) if !file.is_empty() => file,
            _ => return Err(invalid("media segment requires a nonempty file")),
        };
        let url = match data.remove("url") {
            None | Some(Value::Null) => None,
            Some(Value::String(url)) => Some(url),
            Some(_) => return Err(invalid("media segment url must be a string")),
        };
        Ok(Self {
            file,
            url,
            extra: data,
        })
    }

    fn serialize_data<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        if !self.extra.contains_key("file") {
            map.serialize_entry("file", &self.file)?;
        }
        if let Some(url) = &self.url
            && !self.extra.contains_key("url")
        {
            map.serialize_entry("url", url)?;
        }
        for (key, value) in &self.extra {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }

    fn write_cq(&self, kind: &str, output: &mut String) {
        let mut fixed = [("file", self.file.as_str()), ("", "")];
        let count = if let Some(url) = &self.url {
            fixed[1] = ("url", url.as_str());
            2
        } else {
            1
        };
        cq::encode_into(output, kind, &fixed[..count], Some(&self.extra));
    }
}

impl Node {
    fn from_data(mut data: Map<String, Value>) -> Result<Self, MessageError> {
        let id = data.remove("id");
        let content = data.remove("content");
        match (id, content) {
            (Some(id), None) => Ok(Self::Reference(int32(Some(id), "node id")?)),
            (None, Some(content)) => {
                let content = Message::from_value(content, false)?;
                let user_id = author(&mut data, &["user_id", "uin"]);
                let nickname = author(&mut data, &["nickname", "name"]);
                Ok(Self::Custom {
                    user_id,
                    nickname,
                    content,
                    extra: data,
                })
            }
            _ => Err(invalid(
                "node segment requires exactly one of id or content",
            )),
        }
    }

    fn serialize_data<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Reference(id) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("id", &DisplayStr(id))?;
                map.end()
            }
            Self::Custom {
                user_id,
                nickname,
                content,
                extra,
            } => {
                let mut map = serializer.serialize_map(None)?;
                if let Some(user_id) = user_id
                    && !extra.contains_key("user_id")
                {
                    map.serialize_entry("user_id", user_id)?;
                }
                if let Some(nickname) = nickname
                    && !extra.contains_key("nickname")
                {
                    map.serialize_entry("nickname", nickname)?;
                }
                if !extra.contains_key("content") {
                    map.serialize_entry("content", content)?;
                }
                for (key, value) in extra {
                    map.serialize_entry(key, value)?;
                }
                map.end()
            }
        }
    }

    fn write_cq(&self, output: &mut String) {
        match self {
            Self::Reference(id) => {
                let _ = write!(output, "[CQ:node,id={id}]");
            }
            Self::Custom {
                user_id,
                nickname,
                content,
                extra,
            } => {
                let content_cq = content.to_cq();
                let mut fixed = [("content", content_cq.as_str()), ("", ""), ("", "")];
                let mut count = 1;
                if let Some(nickname) = nickname {
                    fixed[count] = ("nickname", nickname.as_str());
                    count += 1;
                }
                if let Some(user_id) = user_id {
                    fixed[count] = ("user_id", user_id.as_str());
                    count += 1;
                }
                cq::encode_into(output, "node", &fixed[..count], Some(extra));
            }
        }
    }
}

fn int32(value: Option<Value>, field: &str) -> Result<i32, MessageError> {
    let value = value.ok_or_else(|| invalid(format!("{field} must be an int32 integer")))?;
    let value = parse_int(value).map_err(|error| invalid(format!("{field}: {error}")))?;
    i32::try_from(value).map_err(|error| invalid(format!("{field}: {error}")))
}

/// 取第一个可用的作者字段，并移除所有别名。
fn author(data: &mut Map<String, Value>, keys: &[&str]) -> Option<String> {
    let mut found = None;
    for key in keys {
        if let Some(value) = data.remove(*key)
            && found.is_none()
        {
            found = scalar_text(&value);
        }
    }
    found
}
