//! QQ 事件 → OB11 事件。
//!
//! 事件内容无效时，调用方可以跳过该事件。数据库访问失败时，调用方需要重试，
//! 不能将尚未保存的事件标记为已处理。

use super::notices::{
    translate_c2c_message_notice, translate_friend, translate_group_join_request,
    translate_group_member, translate_group_message_notice, translate_group_robot,
    translate_interaction,
};
use crate::{
    bridge::{Bridge, face},
    store::{
        Error as StoreError, IdentityKind, InboundBody, MessageTransaction, passive_window,
        profile::{GroupProfileUpdate, PrivateProfileUpdate},
    },
};
use chrono::DateTime;
use qbridge_ob11::{
    AtTarget, Event, EventKind, Media, Message, Segment,
    event::{GroupSubType, MessageEvent, MessageScene, PrivateSubType, Role, Sender},
};
use qbridge_qq::{
    Dispatch, Envelope, GroupOpenId, MemberOpenId, Peer, UserOpenId,
    dispatch::{Attachment, Author, C2cMessage, GroupMessage},
};
use serde_json::{Map, Value};

use std::{ops::ControlFlow, sync::Arc};

pub(crate) type Prepared = ControlFlow<super::commands::CommandReply, Option<Event>>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum EventError {
    #[error("{0}")]
    Invalid(String),
    #[error("cannot cache QQ event: {0}")]
    Storage(#[from] StoreError),
}

impl EventError {
    pub(crate) fn is_skippable(&self) -> bool {
        match self {
            Self::Invalid(_) => true,
            Self::Storage(error) => error.is_skippable_event(),
        }
    }

    pub(crate) fn is_transient(&self) -> bool {
        matches!(self, Self::Storage(error) if error.is_transient())
    }
}

impl From<String> for EventError {
    fn from(reason: String) -> Self {
        Self::Invalid(reason)
    }
}

impl From<&str> for EventError {
    fn from(reason: &str) -> Self {
        Self::Invalid(reason.to_owned())
    }
}

pub async fn translate(bridge: &Bridge, envelope: Envelope) -> Option<Event> {
    translate_with_outbox(bridge, envelope, None).await
}

pub(crate) async fn translate_with_outbox(
    bridge: &Bridge,
    envelope: Envelope,
    outbox: Option<&crate::store::Outbox>,
) -> Option<Event> {
    match prepare(bridge, Arc::new(envelope), outbox).await {
        Ok(ControlFlow::Continue(event)) => event,
        Ok(ControlFlow::Break(reply)) => {
            reply.send(bridge).await;
            None
        }
        Err(reason) => {
            tracing::warn!(%reason, "QQ event translation failed");
            None
        }
    }
}

/// 完成本地处理，命中内置指令时交给事件源安排被动回复。
pub(crate) async fn prepare(
    bridge: &Bridge,
    envelope: Arc<Envelope>,
    outbox: Option<&crate::store::Outbox>,
) -> Result<Prepared, EventError> {
    let mut validated_message = None;
    let command = match &envelope.dispatch {
        Dispatch::C2cMessage(message) => {
            let validated = ValidatedInbound::parse(&envelope.dispatch)?;
            let Peer::User(user) = &validated.peer else {
                unreachable!()
            };
            observe_private_message(bridge, message, user.clone(), validated.time).await?;
            let outcome = super::commands::prepare_c2c(bridge, message, user).await?;
            validated_message = Some(validated);
            outcome
        }
        Dispatch::GroupAtMessage(message) | Dispatch::GroupMessage(message) => {
            let validated = ValidatedInbound::parse(&envelope.dispatch)?;
            let (Peer::Group(group), Some(member)) = (&validated.peer, &validated.member) else {
                unreachable!()
            };
            observe_group_message(
                bridge,
                message,
                group.clone(),
                member.clone(),
                validated.time,
            )
            .await?;
            let outcome = super::commands::prepare_group(bridge, message, group, member).await?;
            validated_message = Some(validated);
            outcome
        }
        _ => super::commands::CommandOutcome::NotMatched,
    };
    Ok(match command {
        super::commands::CommandOutcome::Reply(reply) => ControlFlow::Break(reply),
        super::commands::CommandOutcome::Duplicate => {
            tracing::debug!("duplicate identity command event ignored");
            ControlFlow::Continue(None)
        }
        super::commands::CommandOutcome::NotMatched => {
            let event = match validated_message {
                Some(validated) => translate_message(bridge, envelope, validated, outbox).await?,
                None => translate_event(bridge, envelope, outbox).await?,
            };
            ControlFlow::Continue(event)
        }
    })
}

async fn translate_event(
    bridge: &Bridge,
    envelope: Arc<Envelope>,
    outbox: Option<&crate::store::Outbox>,
) -> Result<Option<Event>, EventError> {
    let event_id = &envelope.id;
    match &envelope.dispatch {
        Dispatch::C2cMessage(_) | Dispatch::GroupAtMessage(_) | Dispatch::GroupMessage(_) => {
            let validated = ValidatedInbound::parse(&envelope.dispatch)?;
            translate_message(bridge, envelope, validated, outbox).await
        }
        Dispatch::FriendAdd(event) => {
            translate_friend(
                bridge,
                event_id.as_deref(),
                event,
                "FRIEND_ADD",
                "friend_add",
            )
            .await
        }
        Dispatch::FriendDel(event) => {
            translate_friend(
                bridge,
                event_id.as_deref(),
                event,
                "FRIEND_DEL",
                "friend_decrease",
            )
            .await
        }
        Dispatch::GroupAddRobot(event) => {
            translate_group_robot(
                bridge,
                event_id.as_deref(),
                event,
                "GROUP_ADD_ROBOT",
                "group_increase",
                "invite",
            )
            .await
        }
        Dispatch::GroupDelRobot(event) => {
            translate_group_robot(
                bridge,
                event_id.as_deref(),
                event,
                "GROUP_DEL_ROBOT",
                "group_decrease",
                "kick_me",
            )
            .await
        }
        Dispatch::GroupMsgReceive(event) => {
            translate_group_message_notice(
                bridge,
                event_id.as_deref(),
                event,
                "GROUP_MSG_RECEIVE",
                "group_receive",
            )
            .await
        }
        Dispatch::GroupMsgReject(event) => {
            translate_group_message_notice(
                bridge,
                event_id.as_deref(),
                event,
                "GROUP_MSG_REJECT",
                "group_reject",
            )
            .await
        }
        Dispatch::GroupMemberAdd(event) => {
            translate_group_member(bridge, event_id.as_deref(), event, "GROUP_MEMBER_ADD", true)
                .await
        }
        Dispatch::GroupMemberRemove(event) => {
            translate_group_member(
                bridge,
                event_id.as_deref(),
                event,
                "GROUP_MEMBER_REMOVE",
                false,
            )
            .await
        }
        Dispatch::GroupJoinRequest(event) => {
            translate_group_join_request(bridge, event_id.as_deref(), event).await
        }
        Dispatch::C2cMsgReceive(event) => {
            translate_c2c_message_notice(
                bridge,
                event_id.as_deref(),
                event,
                "C2C_MSG_RECEIVE",
                "c2c_msg_receive",
            )
            .await
        }
        Dispatch::C2cMsgReject(event) => {
            translate_c2c_message_notice(
                bridge,
                event_id.as_deref(),
                event,
                "C2C_MSG_REJECT",
                "c2c_msg_reject",
            )
            .await
        }
        Dispatch::Interaction(event) => {
            translate_interaction(bridge, event_id.as_deref(), event).await
        }
        Dispatch::Unknown { t, d } => {
            if t == "READY"
                && let Some(user) = d.get("user")
            {
                if let Some(nickname) = user
                    .get("username")
                    .and_then(Value::as_str)
                    .filter(|nickname| !nickname.is_empty())
                {
                    bridge.state.set_nickname(nickname).await;
                }
                if let Some(id) = user
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                {
                    bridge.state.set_bot_id(id).await;
                }
            }
            Ok(None)
        }
    }
}

pub(super) struct ValidatedInbound {
    pub peer: Peer,
    pub member: Option<MemberOpenId>,
    pub time: i64,
}

impl ValidatedInbound {
    pub(super) fn parse(dispatch: &Dispatch) -> Result<Self, EventError> {
        match dispatch {
            Dispatch::C2cMessage(message) => {
                let time = message_time(&message.id, &message.timestamp)?;
                let openid = message
                    .author
                    .user_openid()
                    .ok_or("C2C message author has no user_openid")?;
                let user = UserOpenId::new(openid).map_err(|_| "invalid C2C sender OpenID")?;
                Ok(Self {
                    peer: Peer::User(user),
                    member: None,
                    time,
                })
            }
            Dispatch::GroupAtMessage(message) | Dispatch::GroupMessage(message) => {
                let time = message_time(&message.id, &message.timestamp)?;
                let group = GroupOpenId::new(message.group_openid.as_str())
                    .map_err(|_| "invalid group OpenID")?;
                let openid = message
                    .author
                    .member_openid()
                    .ok_or("group message author has no member_openid")?;
                let member =
                    MemberOpenId::new(openid).map_err(|_| "invalid group sender OpenID")?;
                Ok(Self {
                    peer: Peer::Group(group),
                    member: Some(member),
                    time,
                })
            }
            _ => Err(EventError::Invalid(
                "unsupported QQ message dispatch".into(),
            )),
        }
    }
}

async fn translate_message(
    bridge: &Bridge,
    envelope: Arc<Envelope>,
    validated: ValidatedInbound,
    outbox: Option<&crate::store::Outbox>,
) -> Result<Option<Event>, EventError> {
    if envelope.raw_message.is_none() {
        return Err(EventError::Invalid("QQ message omitted raw payload".into()));
    }
    validate_attachments(&envelope.dispatch)?;
    let bot_mention_id = match &envelope.dispatch {
        Dispatch::GroupAtMessage(_) | Dispatch::GroupMessage(_) => bridge.state.bot_id().await,
        _ => None,
    };
    let options = InboundRenderOptions::new(bridge);
    let outbox = outbox.cloned();
    let event = bridge
        .store
        .with_message_transaction(true, bridge.store.now(), move |messages| {
            let raw = envelope
                .raw_message
                .as_ref()
                .ok_or(StoreError::InvalidContent)?;
            let event_id = envelope.id.as_deref();
            let RenderedInbound {
                peer,
                member,
                official_id,
                event_type,
                reference,
                mut event,
                ..
            } = render_inbound(
                &options,
                0,
                &envelope.dispatch,
                validated,
                event_id,
                bot_mention_id.as_deref(),
                messages,
            )?;
            let EventKind::Message(message) = &mut event.kind else {
                unreachable!()
            };
            let expires = event
                .time
                .saturating_add(options.inbound_ttl_secs.max(passive_window(&peer)));
            let segments = message.message.to_value();
            let id = messages.save_inbound(
                &peer,
                &official_id,
                event.time,
                expires,
                InboundBody {
                    data: raw,
                    event_type,
                    event_id,
                    member: member.as_ref(),
                    bot_mention_id: bot_mention_id.as_deref(),
                    segments: &segments,
                },
                reference.as_deref(),
            )?;
            let Some(id) = id else {
                return Ok(None);
            };
            message.message_id = id;
            if let Some(outbox) = &outbox {
                messages.enqueue_delivery(outbox, id, &event)?;
            }
            Ok(Some(event))
        })
        .await?;
    if event.is_none() {
        tracing::debug!("duplicate QQ message was ignored");
    }
    Ok(event)
}

fn validate_attachments(dispatch: &Dispatch) -> Result<(), EventError> {
    let attachments = match dispatch {
        Dispatch::C2cMessage(message) => &message.attachments,
        Dispatch::GroupAtMessage(message) | Dispatch::GroupMessage(message) => &message.attachments,
        _ => {
            return Err(EventError::Invalid(
                "unsupported QQ message dispatch".into(),
            ));
        }
    };
    for attachment in attachments {
        if attachment.url.as_deref().is_none_or(str::is_empty) {
            return Err(EventError::Invalid("QQ attachment omitted its URL".into()));
        }
    }
    Ok(())
}

pub(super) struct InboundRenderOptions {
    pub self_id: i64,
    prepend_self_mention_on_group_at: bool,
    inbound_ttl_secs: i64,
}

impl InboundRenderOptions {
    pub(super) fn new(bridge: &Bridge) -> Self {
        Self {
            self_id: bridge.self_id,
            prepend_self_mention_on_group_at: bridge.prepend_self_mention_on_group_at,
            inbound_ttl_secs: bridge.cache.inbound_ttl_secs,
        }
    }
}

pub(super) struct RenderedInbound {
    pub peer: Peer,
    pub member: Option<MemberOpenId>,
    pub official_id: String,
    event_type: &'static str,
    reference: Option<String>,
    pub event: Event,
    /// 与个人提及段一一对应，用于合并转发时查找原成员资料。
    pub mention_openids: Vec<Option<String>>,
}

pub(super) fn render_inbound(
    options: &InboundRenderOptions,
    message_id: i32,
    dispatch: &Dispatch,
    validated: ValidatedInbound,
    event_id: Option<&str>,
    bot_mention_id: Option<&str>,
    messages: &MessageTransaction<'_>,
) -> Result<RenderedInbound, StoreError> {
    let self_id = options.self_id;
    let at_event = matches!(dispatch, Dispatch::GroupAtMessage(_));
    let ValidatedInbound { peer, member, time } = validated;
    let (event_type, author, scene, official_id, body, data) = match dispatch {
        Dispatch::C2cMessage(message) => (
            "C2C_MESSAGE_CREATE",
            &message.author,
            &message.message_scene,
            &message.id,
            (&message.content, &message.attachments, None),
            serde_json::to_value(message)?,
        ),
        Dispatch::GroupAtMessage(message) | Dispatch::GroupMessage(message) => {
            let event_type = if at_event {
                "GROUP_AT_MESSAGE_CREATE"
            } else {
                "GROUP_MESSAGE_CREATE"
            };
            let mut data = serde_json::to_value(message)?;
            if let Some(mentions) = data.get_mut("mentions").and_then(Value::as_array_mut) {
                for mention in mentions.iter_mut().filter_map(Value::as_object_mut) {
                    mention.remove("is_you");
                }
            }
            (
                event_type,
                &message.author,
                &message.message_scene,
                &message.id,
                (
                    &message.content,
                    &message.attachments,
                    Some(message.mentions.as_slice()),
                ),
                data,
            )
        }
        _ => return Err(StoreError::InvalidContent),
    };
    let mut segments = Vec::new();
    let mut mention_openids = Vec::new();
    let (content, attachments, mentions) = body;
    let content = content.as_str();
    let content = if let Some(reference) = scene_index(scene, "ref_msg_idx=") {
        if let Some(id) = messages.reply_id(&peer, reference, official_id)? {
            segments.push(Segment::Reply(id));
        } else if let Some(snapshot) = quoted_snapshot(&data, reference) {
            let id = messages.save_snapshot(
                &peer,
                reference,
                options.inbound_ttl_secs,
                &snapshot.to_value(),
            )?;
            segments.push(Segment::Reply(id));
        }
        // QQ 在引用消息的正文前额外加了一个半角空格。
        content.strip_prefix(' ').unwrap_or(content)
    } else {
        content
    };
    let to_me = if let Some(mentions) = mentions {
        if at_event && options.prepend_self_mention_on_group_at {
            segments.push(Segment::At(AtTarget::User(self_id)));
            segments.push(Segment::Text(" ".into()));
            let openid = mentions
                .iter()
                .filter(|mention| is_you(mention))
                .find_map(Author::mention_openid)
                .or(bot_mention_id);
            mention_openids.push(openid.map(str::to_owned));
        }
        let mentions_bot = append_group_content(
            &mut segments,
            content,
            mentions,
            self_id,
            bot_mention_id,
            messages,
            &mut mention_openids,
        )?;
        at_event || mentions_bot
    } else {
        face::append_content(&mut segments, content);
        true
    };
    append_attachments(&mut segments, attachments).map_err(|_| StoreError::InvalidContent)?;

    let user_openid = member
        .as_ref()
        .map_or_else(|| peer.openid(), MemberOpenId::as_str);
    let user_id = messages.number(IdentityKind::User, user_openid)?;
    let scene_type = match &peer {
        Peer::User(_) => MessageScene::Private {
            sub_type: PrivateSubType::Friend,
        },
        Peer::Group(group) => MessageScene::Group {
            group_id: messages.number(IdentityKind::Group, group.as_str())?,
            sub_type: GroupSubType::Normal,
            anonymous: None,
        },
    };
    let sender = Sender {
        user_id,
        nickname: author.display_nickname().map(str::to_owned),
        card: member
            .as_ref()
            .and_then(|_| author.group_card())
            .map(str::to_owned),
        role: member.as_ref().and_then(|_| role(author)),
    };
    let mut message = MessageEvent::new(scene_type, message_id, user_id, Message(segments), sender);
    message.extra.insert("to_me".into(), Value::Bool(to_me));
    message.extra.insert(
        "qq".into(),
        Value::Object(message_extra(
            event_type,
            event_id,
            official_id,
            author,
            scene,
            data,
        )),
    );
    Ok(RenderedInbound {
        peer,
        member,
        official_id: official_id.clone(),
        event_type,
        reference: scene_index(scene, "msg_idx=").map(str::to_owned),
        mention_openids,
        event: Event {
            time,
            self_id,
            kind: EventKind::Message(message),
        },
    })
}

fn append_group_content(
    segments: &mut Vec<Segment>,
    mut rest: &str,
    mentions: &[Author],
    self_id: i64,
    bot_id: Option<&str>,
    messages: &MessageTransaction<'_>,
    mention_openids: &mut Vec<Option<String>>,
) -> Result<bool, StoreError> {
    let mut to_me = false;
    while !rest.is_empty() {
        let Some((index, tag)) = next_group_mention(rest) else {
            face::append_content(segments, rest);
            break;
        };
        face::append_content(segments, &rest[..index]);
        match tag {
            GroupMention::All(len) => {
                segments.push(Segment::At(AtTarget::All));
                rest = &rest[index + len..];
            }
            GroupMention::User { id, len } => {
                let user_id = if bot_id == Some(id)
                    || mentions
                        .iter()
                        .any(|mention| is_you(mention) && mention.mention_openid() == Some(id))
                {
                    to_me = true;
                    Some(self_id)
                } else if qbridge_qq::MemberOpenId::new(id).is_ok() {
                    Some(messages.number(IdentityKind::User, id)?)
                } else {
                    None
                };
                if let Some(user_id) = user_id {
                    segments.push(Segment::At(AtTarget::User(user_id)));
                    mention_openids.push(Some(id.to_owned()));
                } else {
                    face::append_content(segments, &rest[index..index + len]);
                }
                rest = &rest[index + len..];
            }
        }
    }

    Ok(to_me)
}

pub(super) enum GroupMention<'a> {
    All(usize),
    User { id: &'a str, len: usize },
}

pub(super) fn next_group_mention(text: &str) -> Option<(usize, GroupMention<'_>)> {
    let mut offset = 0;
    while offset < text.len() {
        let slice = &text[offset..];
        let rel = slice.find('<')?;
        let start = offset + rel;
        let candidate = &text[start..];
        if let Some(rest) = candidate.strip_prefix("<qqbot-at-everyone")
            && let Some(end) = rest.find('>')
            && rest[..end].trim() == "/"
        {
            return Some((
                start,
                GroupMention::All("<qqbot-at-everyone".len() + end + 1),
            ));
        }
        if let Some(rest) = candidate.strip_prefix("<qqbot-at-user")
            && let Some(end) = rest.find('>')
            && let Some(id) = extract_tag_id(&rest[..end])
            && qbridge_qq::MemberOpenId::new(id).is_ok()
        {
            return Some((
                start,
                GroupMention::User {
                    id,
                    len: "<qqbot-at-user".len() + end + 1,
                },
            ));
        }
        if let Some(rest) = candidate.strip_prefix("<@!")
            && let Some(end) = rest.find('>')
        {
            let id = &rest[..end];
            if !id.is_empty() && !id.contains('<') && !id.chars().any(char::is_whitespace) {
                let len = "<@!".len() + end + 1;
                if id.eq_ignore_ascii_case("all") || id.eq_ignore_ascii_case("everyone") {
                    return Some((start, GroupMention::All(len)));
                }
                return Some((start, GroupMention::User { id, len }));
            }
        }
        if let Some(rest) = candidate.strip_prefix("<@")
            && !rest.starts_with('!')
            && let Some(end) = rest.find('>')
        {
            let id = &rest[..end];
            if !id.is_empty() && !id.contains('<') && !id.chars().any(char::is_whitespace) {
                let len = "<@".len() + end + 1;
                if id.eq_ignore_ascii_case("all") || id.eq_ignore_ascii_case("everyone") {
                    return Some((start, GroupMention::All(len)));
                }
                if qbridge_qq::MemberOpenId::new(id).is_ok() {
                    return Some((start, GroupMention::User { id, len }));
                }
            }
        }
        offset = start + 1;
    }
    None
}

fn extract_tag_id(attrs: &str) -> Option<&str> {
    for quote in ['"', '\''] {
        let marker = format!("id={quote}");
        if let Some(pos) = attrs.find(&marker) {
            let rest = &attrs[pos + marker.len()..];
            if let Some(end) = rest.find(quote) {
                let id = &rest[..end];
                if !id.is_empty() {
                    return Some(id);
                }
            }
        }
    }
    None
}

fn append_attachments(
    segments: &mut Vec<Segment>,
    attachments: &[Attachment],
) -> Result<(), &'static str> {
    for attachment in attachments {
        let url = attachment
            .url
            .as_deref()
            .filter(|url| !url.is_empty())
            .ok_or("QQ attachment omitted its URL")?;
        let url = if let Some(rest) = url.strip_prefix("//") {
            format!("https://{rest}")
        } else {
            url.to_owned()
        };
        let mime = attachment
            .content_type
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let raw = serde_json::to_value(attachment).unwrap_or(Value::Null);
        let segment = if mime.starts_with("image/")
            || mime.starts_with("audio/")
            || mime.starts_with("video/")
        {
            let mut extra = Map::new();
            extra.insert("qq_attachment".into(), raw);
            let media = Media {
                file: url.clone(),
                url: Some(url),
                extra,
            };
            if mime.starts_with("image/") {
                Segment::Image(media)
            } else if mime.starts_with("audio/") {
                Segment::Record(media)
            } else {
                Segment::Video(media)
            }
        } else {
            let mut data = Map::new();
            data.insert("file".into(), Value::String(url.clone()));
            data.insert("url".into(), Value::String(url));
            data.insert("qq_attachment".into(), raw);
            Segment::Other {
                kind: "qq_attachment".into(),
                data,
            }
        };
        segments.push(segment);
    }
    Ok(())
}

fn role(author: &Author) -> Option<Role> {
    match author.member_role.as_deref() {
        Some("owner") => Some(Role::Owner),
        Some("admin") => Some(Role::Admin),
        Some("member") => Some(Role::Member),
        _ => None,
    }
}

fn message_extra(
    event_type: &str,
    event_id: Option<&str>,
    official_id: &str,
    author: &Author,
    scene: &Option<Value>,
    data: Value,
) -> Map<String, Value> {
    let mut qq = Map::new();
    qq.insert("event_type".into(), Value::String(event_type.into()));
    if let Some(event_id) = event_id {
        qq.insert("event_id".into(), Value::String(event_id.into()));
    }
    qq.insert("message_id".into(), Value::String(official_id.into()));
    qq.insert(
        "author".into(),
        serde_json::to_value(author).unwrap_or(Value::Null),
    );
    if let Some(scene) = scene {
        qq.insert("message_scene".into(), scene.clone());
    }
    qq.insert("data".into(), data);
    qq
}

fn scene_index<'a>(scene: &'a Option<Value>, prefix: &str) -> Option<&'a str> {
    scene
        .as_ref()?
        .get("ext")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find_map(|entry| entry.strip_prefix(prefix).filter(|value| !value.is_empty()))
}

fn quoted_snapshot(data: &Value, reference: &str) -> Option<Message> {
    for element in data.get("msg_elements")?.as_array()? {
        if element.get("msg_idx").and_then(Value::as_str) != Some(reference) {
            continue;
        }
        let mut segments = Vec::new();
        if let Some(attachments) = element.get("attachments").and_then(Value::as_array) {
            for attachment in attachments {
                let Some(content_type) = attachment.get("content_type").and_then(Value::as_str)
                else {
                    continue;
                };
                // TODO: 还原引用快照中的非图片附件。
                if !content_type.starts_with("image/") {
                    continue;
                }
                let Some(url) = attachment
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|url| !url.is_empty())
                else {
                    continue;
                };
                segments.push(Segment::Image(Media {
                    file: url.to_owned(),
                    url: Some(url.to_owned()),
                    extra: Map::new(),
                }));
            }
        }
        if let Some(content) = element.get("content").and_then(Value::as_str) {
            face::append_content(&mut segments, content);
        }
        if !segments.is_empty() {
            return Some(Message(segments));
        }
    }
    None
}

fn normalize_unix_timestamp(value: i64) -> i64 {
    if value >= 100_000_000_000 {
        value / 1000
    } else {
        value
    }
}

async fn observe_private_message(
    bridge: &Bridge,
    message: &C2cMessage,
    user: UserOpenId,
    time: i64,
) -> Result<(), EventError> {
    let author = &message.author;
    let update = PrivateProfileUpdate {
        nickname: author.display_nickname().map(str::to_owned),
        avatar_url: author.avatar.clone(),
        union_openid: author.union_openid.clone(),
        is_bot: author.bot,
        allow_proactive_msg: None,
    };
    bridge
        .store
        .profiles()
        .observe_private(user, update, bridge.cache.profile_ttl_secs, time)
        .await
        .map_err(EventError::from)
}

async fn observe_group_message(
    bridge: &Bridge,
    message: &GroupMessage,
    group: GroupOpenId,
    member: MemberOpenId,
    time: i64,
) -> Result<(), EventError> {
    let author = &message.author;
    let mut updates = Vec::new();
    if !message.mentions.is_empty() {
        let bot_id = bridge.state.bot_id().await;
        for mention in &message.mentions {
            let Some(openid) = mention.mention_openid() else {
                continue;
            };
            if is_you(mention)
                || bot_id.as_deref() == Some(openid)
                || openid.eq_ignore_ascii_case("all")
                || openid.eq_ignore_ascii_case("everyone")
                || mention
                    .extra
                    .get("scope")
                    .and_then(Value::as_str)
                    .is_some_and(|scope| scope.eq_ignore_ascii_case("all"))
            {
                continue;
            }
            let update = group_profile(mention, None);
            if update.has_fields()
                && let Ok(mentioned) = MemberOpenId::new(openid)
            {
                updates.push((mentioned, update));
            }
        }
    }
    updates.push((member, group_profile(author, Some(time))));
    bridge
        .store
        .profiles()
        .observe_group(group, updates, bridge.cache.profile_ttl_secs, time)
        .await
        .map_err(EventError::from)
}

pub(super) fn is_you(mention: &Author) -> bool {
    mention.extra.get("is_you").and_then(Value::as_bool) == Some(true)
}

fn group_profile(author: &Author, last_sent_time: Option<i64>) -> GroupProfileUpdate {
    GroupProfileUpdate {
        nickname: author.display_nickname().map(str::to_owned),
        card: author.group_card().map(str::to_owned),
        role: author.member_role.clone(),
        last_sent_time,
        avatar_url: author.avatar.clone(),
        union_openid: author.union_openid.clone(),
        is_bot: author.bot,
        ..GroupProfileUpdate::default()
    }
}

fn message_time(id: &str, timestamp: &str) -> Result<i64, String> {
    if id.is_empty() {
        return Err("QQ message event omitted its official message id".into());
    }
    parse_time(Some(timestamp))
}

pub(super) fn parse_time(timestamp: Option<&str>) -> Result<i64, String> {
    let timestamp = timestamp
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or("QQ event omitted its timestamp")?;
    if let Ok(seconds) = timestamp.parse::<i64>() {
        return Ok(normalize_unix_timestamp(seconds));
    }
    DateTime::parse_from_rfc3339(timestamp)
        .map(|time| time.timestamp())
        .map_err(|error| format!("QQ event timestamp is invalid: {error}"))
}

pub(super) fn parse_time_value(timestamp: Option<&Value>) -> Result<i64, String> {
    match timestamp {
        Some(Value::String(text)) => parse_time(Some(text)),
        Some(Value::Number(number)) => number
            .as_i64()
            .map(normalize_unix_timestamp)
            .ok_or_else(|| "QQ event timestamp is invalid".into()),
        Some(_) => Err("QQ event timestamp is invalid".into()),
        None => Err("QQ event omitted its timestamp".into()),
    }
}
