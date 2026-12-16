//! 发送计划：把 OB11 消息段分类并校验组合规则。纯函数，不做 IO。

use crate::error::{ActionError, UnsupportedKind};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use qbridge_ob11::{AtTarget, Media, Message, Node, Segment, Target};
use qbridge_qq::{Ark, ArkKv, Keyboard, KeyboardContent, Markdown, MarkdownParam};
use serde_json::{Map, Value};
use std::path::PathBuf;
use url::Url;

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub body: Body,
    pub reply: Option<i32>,
    pub active: bool,
    pub wakeup: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    Text {
        parts: Vec<TextPart>,
        format: TextFormat,
    },
    Media {
        media: MediaPlan,
        text: Vec<TextPart>,
    },
    Markdown {
        markdown: Markdown,
        keyboard: Option<Keyboard>,
    },
    Forward {
        nodes: Vec<Node>,
    },
    Card(CardPlan),
    Ark(Ark),
    InputNotify {
        input_type: u8,
        input_second: u16,
    },
    Stream {
        state: StreamState,
        text: Vec<TextPart>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    Start,
    Mid,
    Finish,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardPlan {
    pub title: String,
    pub description: String,
    pub pic_url: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextPart {
    Text(String),
    At(i64),
    AtAll,
    Image {
        source: MediaSource,
        file_name: String,
    },
    Avatar(i64),
    GroupInfo {
        group_id: i64,
        field: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextFormat {
    Plain,
    Markdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPlan {
    pub kind: MediaKind,
    pub source: MediaSource,
    pub file_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
    Record,
    File,
}

impl MediaKind {
    pub fn file_type(self) -> u8 {
        match self {
            Self::Image => 1,
            Self::Video => 2,
            Self::Record => 3,
            Self::File => 4,
        }
    }

    fn default_name(self) -> &'static str {
        match self {
            Self::Image => "image.png",
            Self::Video => "video.mp4",
            Self::Record => "record.silk",
            Self::File => "file.bin",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaSource {
    Url(String),
    Bytes(Bytes),
    File(PathBuf),
}

/// 校验并分类一条消息。`target` 只用于判断 `at` 是否允许。
pub fn plan(
    target: Target,
    message: &Message,
    extra: &Map<String, Value>,
) -> Result<Plan, ActionError> {
    let mut builder = PlanBuilder {
        active: flag(extra, "active")?.unwrap_or(false),
        ..PlanBuilder::default()
    };
    for segment in &message.0 {
        builder.push_segment(target, segment)?;
    }
    builder.finish(target)
}

#[derive(Default)]
struct PlanBuilder {
    active: bool,
    active_segment: bool,
    text: Vec<TextPart>,
    media: Option<MediaPlan>,
    has_images: bool,
    markdown: Option<Markdown>,
    keyboard: Option<Keyboard>,
    reply: Option<i32>,
    nodes: Vec<Node>,
    card: Option<CardPlan>,
    ark: Option<Ark>,
    input_notify: Option<(u8, u16)>,
    stream: Option<StreamState>,
    wakeup: bool,
}

impl PlanBuilder {
    fn push_segment(&mut self, target: Target, segment: &Segment) -> Result<(), ActionError> {
        match segment {
            Segment::Text(value) => {
                if !value.is_empty() {
                    self.text.push(TextPart::Text(value.clone()));
                }
            }
            Segment::At(AtTarget::All) => {
                require_group(target)?;
                self.text.push(TextPart::AtAll);
            }
            Segment::At(AtTarget::User(id)) => {
                require_group(target)?;
                self.text.push(TextPart::At(*id));
            }
            Segment::Image(value) => {
                let image = direct_media(MediaKind::Image, value)?;
                self.has_images = true;
                self.text.push(TextPart::Image {
                    source: image.source,
                    file_name: image.file_name,
                });
            }
            Segment::Video(value) => {
                set_once(&mut self.media, || direct_media(MediaKind::Video, value))?;
            }
            Segment::Record(value) => {
                set_once(&mut self.media, || direct_media(MediaKind::Record, value))?;
            }
            Segment::File(value) => {
                set_once(&mut self.media, || direct_media(MediaKind::File, value))?;
            }
            Segment::Reply(id) => {
                if self.reply.is_some() {
                    return Err(ActionError::BadParam(
                        "only one reply segment is allowed".into(),
                    ));
                }
                self.reply = Some(*id);
            }
            Segment::Face { .. } => {
                return Err(ActionError::Unsupported(UnsupportedKind::Segment));
            }
            Segment::Node(node) => self.nodes.push(node.clone()),
            Segment::Other { kind, data } => self.push_other(target, kind, data)?,
        }
        Ok(())
    }

    fn push_other(
        &mut self,
        target: Target,
        kind: &str,
        data: &Map<String, Value>,
    ) -> Result<(), ActionError> {
        match kind {
            "markdown" => set_once(&mut self.markdown, || parse_markdown(data))?,
            "card" => set_once(&mut self.card, || parse_card(data))?,
            "ark" => set_once(&mut self.ark, || parse_ark(data))?,
            "input_notify" => set_once(&mut self.input_notify, || parse_input_notify(data))?,
            "stream" => set_once(&mut self.stream, || parse_stream(target, data))?,
            "keyboard" => set_once(&mut self.keyboard, || parse_keyboard(data))?,
            "avatar" => {
                self.text
                    .push(TextPart::Avatar(integer_field(data, "user_id")?));
            }
            "group_info" => {
                require_group(target)?;
                self.text.push(TextPart::GroupInfo {
                    group_id: integer_field(data, "group_id")?,
                    field: data
                        .get("field")
                        .and_then(Value::as_str)
                        .unwrap_or("group_name")
                        .to_owned(),
                });
            }
            "active" => {
                if self.active_segment {
                    return Err(ActionError::Unsupported(
                        UnsupportedKind::MessageCombination,
                    ));
                }
                self.active_segment = true;
                self.active = true;
            }
            "wakeup" => {
                if self.wakeup {
                    return Err(ActionError::Unsupported(
                        UnsupportedKind::MessageCombination,
                    ));
                }
                validate_private_user(target, data, "userid", "wakeup")?;
                self.wakeup = true;
            }
            _ => return Err(ActionError::Unsupported(UnsupportedKind::Segment)),
        }
        Ok(())
    }

    fn finish(mut self, target: Target) -> Result<Plan, ActionError> {
        let standalone = [
            self.markdown.is_some(),
            self.card.is_some(),
            self.ark.is_some(),
            self.input_notify.is_some(),
            !self.nodes.is_empty(),
        ]
        .into_iter()
        .filter(|present| *present)
        .count();
        // 独立正文不能与文字混排。富媒体和流式消息可以带文字，但不能互相混用。
        let body_count =
            standalone + usize::from(self.media.is_some()) + usize::from(self.stream.is_some());
        let private_only = self.stream.is_some() || self.input_notify.is_some() || self.wakeup;
        if body_count > 1
            || (standalone > 0 && !self.text.is_empty())
            || (self.keyboard.is_some() && self.markdown.is_none())
            || (matches!(target, Target::Group(_)) && private_only)
            || (self.reply.is_some() && (self.active || self.wakeup || self.stream.is_some()))
            || (self.stream.is_some() && self.has_images)
        {
            return Err(ActionError::Unsupported(
                UnsupportedKind::MessageCombination,
            ));
        }
        let body = if !self.nodes.is_empty() {
            Body::Forward { nodes: self.nodes }
        } else if let Some(state) = self.stream {
            if self.text.is_empty() {
                return Err(ActionError::BadParam("stream message requires text".into()));
            }
            Body::Stream {
                state,
                text: self.text,
            }
        } else if let Some(card) = self.card {
            Body::Card(card)
        } else if let Some(ark) = self.ark {
            Body::Ark(ark)
        } else if let Some((input_type, input_second)) = self.input_notify {
            Body::InputNotify {
                input_type,
                input_second,
            }
        } else if let Some(markdown) = self.markdown {
            Body::Markdown {
                markdown,
                keyboard: self.keyboard,
            }
        } else if let Some(media) = self.media {
            if self.has_images
                || self
                    .text
                    .iter()
                    .any(|part| matches!(part, TextPart::At(_) | TextPart::AtAll))
            {
                return Err(ActionError::Unsupported(
                    UnsupportedKind::MessageCombination,
                ));
            }
            Body::Media {
                media,
                text: self.text,
            }
        } else if matches!(self.text.first(), Some(TextPart::Image { .. }))
            && self.text.iter().skip(1).all(|part| {
                !matches!(
                    part,
                    TextPart::Image { .. } | TextPart::At(_) | TextPart::AtAll
                )
            })
        {
            let TextPart::Image { source, file_name } = self.text.remove(0) else {
                unreachable!()
            };
            Body::Media {
                media: MediaPlan {
                    kind: MediaKind::Image,
                    source,
                    file_name,
                },
                text: self.text,
            }
        } else {
            if self.text.is_empty() {
                return Err(ActionError::BadParam(
                    "message must contain text, media, markdown or a forward node".into(),
                ));
            }
            let format = if self.has_images
                || self.text.iter().any(|part| matches!(part, TextPart::At(_)))
            {
                TextFormat::Markdown
            } else {
                TextFormat::Plain
            };
            Body::Text {
                parts: self.text,
                format,
            }
        };
        Ok(Plan {
            body,
            reply: self.reply,
            active: self.active || self.wakeup,
            wakeup: self.wakeup,
        })
    }
}

fn require_group(target: Target) -> Result<(), ActionError> {
    if !matches!(target, Target::Group(_)) {
        return Err(ActionError::Unsupported(UnsupportedKind::Segment));
    }
    Ok(())
}

fn parse_stream(target: Target, data: &Map<String, Value>) -> Result<StreamState, ActionError> {
    let state = match data.get("type").and_then(Value::as_str) {
        Some("start") => StreamState::Start,
        Some("mid") => StreamState::Mid,
        Some("finish") => StreamState::Finish,
        _ => {
            return Err(ActionError::BadParam(
                "stream type must be start, mid or finish".into(),
            ));
        }
    };
    validate_private_user(target, data, "qq", "stream")?;
    Ok(state)
}

fn validate_private_user(
    target: Target,
    data: &Map<String, Value>,
    field: &str,
    segment: &str,
) -> Result<(), ActionError> {
    if let Some(user) = data.get(field) {
        let user = match user {
            Value::Number(number) => number.as_i64(),
            Value::String(text) => text.parse().ok(),
            _ => None,
        }
        .ok_or_else(|| ActionError::BadParam(format!("{segment} {field} must be an integer")))?;
        if !matches!(target, Target::Private(id) if id == user) {
            return Err(ActionError::BadParam(format!(
                "{segment} {field} must match the private target"
            )));
        }
    }
    Ok(())
}

fn set_once<T>(
    slot: &mut Option<T>,
    parse: impl FnOnce() -> Result<T, ActionError>,
) -> Result<(), ActionError> {
    if slot.is_some() {
        return Err(ActionError::Unsupported(
            UnsupportedKind::MessageCombination,
        ));
    }
    *slot = Some(parse()?);
    Ok(())
}

fn direct_media(kind: MediaKind, media: &Media) -> Result<MediaPlan, ActionError> {
    // 忽略 OB11 下载控制字段（cache/proxy/timeout）。
    if let Some(value) = media.extra.get("type")
        && !value.is_null()
        && value.as_str().is_none_or(|value| !value.is_empty())
    {
        return Err(ActionError::Unsupported(UnsupportedKind::SegmentOption));
    }
    if flag(&media.extra, "magic")?.unwrap_or(false) {
        return Err(ActionError::Unsupported(UnsupportedKind::SegmentOption));
    }
    let (source, mut file_name) = media_source(kind, media)?;
    if let Some(name) = media.extra.get("name").and_then(Value::as_str)
        && !name.trim().is_empty()
    {
        file_name = name.to_owned();
    }
    Ok(MediaPlan {
        kind,
        source,
        file_name,
    })
}

fn media_source(kind: MediaKind, media: &Media) -> Result<(MediaSource, String), ActionError> {
    if let Some(encoded) = media.file.strip_prefix("base64://") {
        let bytes = STANDARD
            .decode(encoded)
            .map_err(|error| ActionError::BadParam(format!("invalid media base64: {error}")))?;
        if bytes.is_empty() || bytes.len() > qbridge_qq::limits::DIRECT_MEDIA_MAX_BYTES {
            return Err(ActionError::BadParam(
                "direct media must contain 1 byte to 5 MiB".into(),
            ));
        }
        let file_name = if kind == MediaKind::Image {
            super::media::detect_image_file_name(&bytes).unwrap_or(kind.default_name())
        } else {
            kind.default_name()
        };
        return Ok((MediaSource::Bytes(bytes.into()), file_name.into()));
    }
    if media.file.starts_with("file://") {
        let path = super::send::parse_file_uri(&media.file)?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(kind.default_name())
            .to_owned();
        return Ok((MediaSource::File(path), name));
    }
    let (url, original) = match (Url::parse(&media.file), kind, media.url.as_deref()) {
        (Err(url::ParseError::RelativeUrlWithoutBase), MediaKind::Image, Some(remote)) => {
            let url = Url::parse(remote)
                .map_err(|error| ActionError::BadParam(format!("invalid image URL: {error}")))?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err(ActionError::BadParam("image URL must use HTTP(S)".into()));
            }
            (url, remote)
        }
        (parsed, _, _) => (
            parsed.map_err(|error| ActionError::BadParam(format!("invalid media URL: {error}")))?,
            media.file.as_str(),
        ),
    };
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(ActionError::BadParam(
            "media URL must not contain credentials or a fragment".into(),
        ));
    }
    match url.scheme() {
        "http" | "https" if url.host_str().is_some() => Ok((
            MediaSource::Url(if kind == MediaKind::Image {
                original.to_owned()
            } else {
                url.to_string()
            }),
            kind.default_name().into(),
        )),
        _ => Err(ActionError::BadParam(
            "media file must be an HTTP(S) URL, file URI or base64 URI".into(),
        )),
    }
}

fn integer_field(data: &Map<String, Value>, key: &str) -> Result<i64, ActionError> {
    match data.get(key) {
        Some(Value::Number(number)) => number
            .as_i64()
            .ok_or_else(|| ActionError::BadParam(format!("{key} must be an integer"))),
        Some(Value::String(text)) => text
            .parse()
            .map_err(|error| ActionError::BadParam(format!("{key} must be an integer: {error}"))),
        _ => Err(ActionError::BadParam(format!("{key} is required"))),
    }
}

fn parse_ark(data: &Map<String, Value>) -> Result<Ark, ActionError> {
    let owned: Map<String, Value>;
    let source = match data.get("ark") {
        Some(Value::Object(object)) => object,
        Some(Value::String(text)) => {
            owned = serde_json::from_str::<Map<String, Value>>(text)
                .map_err(|error| ActionError::BadParam(format!("ark JSON is invalid: {error}")))?;
            &owned
        }
        Some(_) => return Err(ActionError::BadParam("ark must be an object".into())),
        None => data,
    };
    let template_id = integer_field(source, "template_id")?;
    if template_id <= 0 {
        return Err(ActionError::BadParam(
            "ark template_id must be positive".into(),
        ));
    }
    let kv: Vec<ArkKv> = match source.get("kv") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => serde_json::from_value(Value::Array(items.clone()))
            .map_err(|error| ActionError::BadParam(format!("invalid ark kv entries: {error}")))?,
        Some(Value::String(text)) => serde_json::from_str(text)
            .map_err(|error| ActionError::BadParam(format!("invalid ark kv JSON: {error}")))?,
        Some(_) => return Err(ActionError::BadParam("ark kv must be an array".into())),
    };
    for entry in &kv {
        if entry.key.trim().is_empty() {
            return Err(ActionError::BadParam("ark kv key cannot be empty".into()));
        }
    }
    let mut extra = source.clone();
    extra.remove("template_id");
    extra.remove("kv");
    Ok(Ark {
        template_id,
        kv,
        extra,
    })
}

fn parse_card(data: &Map<String, Value>) -> Result<CardPlan, ActionError> {
    let string = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let pic_url = string("pic")
        .or_else(|| string("pic_url"))
        .ok_or_else(|| ActionError::BadParam("card requires pic".into()))?;
    let url = string("url").ok_or_else(|| ActionError::BadParam("card requires url".into()))?;
    Ok(CardPlan {
        title: string("title").unwrap_or_default(),
        description: string("desc")
            .or_else(|| string("description"))
            .unwrap_or_default(),
        pic_url,
        url,
    })
}

fn parse_input_notify(data: &Map<String, Value>) -> Result<(u8, u16), ActionError> {
    let parse = |key: &str, default: u64| -> Result<u64, ActionError> {
        match data.get(key) {
            None => Ok(default),
            Some(Value::Number(number)) => number.as_u64().ok_or_else(|| {
                ActionError::BadParam(format!("input_notify {key} must be a positive integer"))
            }),
            Some(Value::String(text)) => text
                .parse()
                .map_err(|error| ActionError::BadParam(format!("input_notify {key}: {error}"))),
            Some(_) => Err(ActionError::BadParam(format!(
                "input_notify {key} must be a positive integer"
            ))),
        }
    };
    let input_type = parse("type", 1)?;
    let input_second = parse("second", 60)?;
    Ok((
        u8::try_from(input_type).map_err(|error| {
            ActionError::BadParam(format!("input_notify type is out of range: {error}"))
        })?,
        u16::try_from(input_second).map_err(|error| {
            ActionError::BadParam(format!("input_notify second is out of range: {error}"))
        })?,
    ))
}

fn parse_markdown(data: &Map<String, Value>) -> Result<Markdown, ActionError> {
    if let Some(template) = data.get("custom_template_id") {
        if data.contains_key("content") {
            return Err(ActionError::BadParam(
                "markdown cannot combine content and custom_template_id".into(),
            ));
        }
        let template = template
            .as_str()
            .filter(|template| !template.trim().is_empty())
            .ok_or_else(|| {
                ActionError::BadParam(
                    "markdown.custom_template_id must be a nonempty string".into(),
                )
            })?;
        let params = data
            .get("params")
            .cloned()
            .ok_or_else(|| ActionError::BadParam("markdown template requires params".into()))?;
        let params: Vec<MarkdownParam> = serde_json::from_value(params).map_err(|error| {
            ActionError::BadParam(format!("markdown.params must be an array: {error}"))
        })?;
        if params.is_empty() {
            return Err(ActionError::BadParam(
                "markdown template requires at least one param".into(),
            ));
        }
        return Ok(Markdown::Template {
            custom_template_id: template.to_owned(),
            params,
        });
    }
    let content = data.get("content").ok_or_else(|| {
        ActionError::BadParam("markdown requires content or custom_template_id".into())
    })?;
    let content = match content {
        Value::String(content) => content.clone(),
        Value::Object(object) => object
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ActionError::BadParam("markdown.content object requires a content string".into())
            })?
            .to_owned(),
        _ => {
            return Err(ActionError::BadParam(
                "markdown.content must be a string".into(),
            ));
        }
    };
    if content.trim().is_empty() {
        return Err(ActionError::BadParam("markdown content is empty".into()));
    }
    Ok(Markdown::Content { content })
}

fn parse_keyboard(data: &Map<String, Value>) -> Result<Keyboard, ActionError> {
    let keyboard: Keyboard = serde_json::from_value(Value::Object(data.clone()))
        .map_err(|error| ActionError::BadParam(format!("invalid keyboard segment: {error}")))?;
    match (&keyboard.id, &keyboard.content) {
        (Some(id), None) => {
            if id.trim().is_empty() {
                return Err(ActionError::BadParam(
                    "keyboard.id must be a nonempty string".into(),
                ));
            }
            Ok(Keyboard {
                id: Some(id.clone()),
                content: None,
            })
        }
        (None, Some(content)) => {
            validate_keyboard(content)?;
            Ok(keyboard)
        }
        _ => Err(ActionError::BadParam(
            "keyboard requires exactly one of id or content".into(),
        )),
    }
}

fn validate_keyboard(content: &KeyboardContent) -> Result<(), ActionError> {
    if content.rows.is_empty() || content.rows.len() > 5 {
        return Err(ActionError::BadParam(
            "keyboard must contain 1 to 5 rows".into(),
        ));
    }
    for row in &content.rows {
        if row.buttons.is_empty() || row.buttons.len() > 5 {
            return Err(ActionError::BadParam(
                "keyboard rows must contain 1 to 5 buttons".into(),
            ));
        }
    }
    Ok(())
}

/// 解析可选布尔扩展参数。数字 0/1 与字符串形式也接受。
pub fn flag(extra: &Map<String, Value>, key: &str) -> Result<Option<bool>, ActionError> {
    match extra.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(0) => Ok(Some(false)),
            Some(1) => Ok(Some(true)),
            _ => Err(ActionError::BadParam(format!("{key} must be a boolean"))),
        },
        Some(Value::String(value)) if value == "true" || value == "1" => Ok(Some(true)),
        Some(Value::String(value)) if value == "false" || value == "0" => Ok(Some(false)),
        Some(_) => Err(ActionError::BadParam(format!("{key} must be a boolean"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn duplicate_single_slot_segments_fail_before_parsing_second_payload() {
        let mut first = Map::new();
        first.insert("content".into(), json!("hi"));
        let bad_second = Map::new(); // missing required `content`
        let msg = Message(vec![
            Segment::Other {
                kind: "markdown".into(),
                data: first,
            },
            Segment::Other {
                kind: "markdown".into(),
                data: bad_second,
            },
        ]);
        assert!(matches!(
            plan(Target::Private(1), &msg, &Map::new()),
            Err(ActionError::Unsupported(
                UnsupportedKind::MessageCombination
            ))
        ));

        let mut mismatch = Map::new();
        mismatch.insert("userid".into(), json!(99));
        let msg = Message(vec![
            Segment::Other {
                kind: "wakeup".into(),
                data: mismatch,
            },
            Segment::Text("hi".into()),
        ]);
        assert!(matches!(
            plan(Target::Private(1), &msg, &Map::new()),
            Err(ActionError::BadParam(reason)) if reason.contains("wakeup userid")
        ));
    }
}
