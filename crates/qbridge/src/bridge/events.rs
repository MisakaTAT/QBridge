//! QQ 事件 → OB11 事件。
//!
//! 消息事件会写入本地缓存；转换失败只跳过该事件并记录 WARN。

use super::notices::{
    translate_c2c_message_notice, translate_friend, translate_group_join_request,
    translate_group_member, translate_group_message_notice, translate_group_robot,
    translate_interaction,
};
use crate::{
    bridge::Bridge,
    store::{
        Error as StoreError, IdentityKind, InboundBody, MessageNumber, passive_window,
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

use std::ops::ControlFlow;

pub async fn translate(bridge: &Bridge, envelope: Envelope) -> Option<Event> {
    match prepare(bridge, envelope).await {
        ControlFlow::Continue(event) => event,
        ControlFlow::Break(reply) => {
            reply.send(bridge).await;
            None
        }
    }
}

/// 完成本地处理，命中内置指令时交给事件源安排被动回复。
pub(crate) async fn prepare(
    bridge: &Bridge,
    envelope: Envelope,
) -> ControlFlow<super::commands::CommandReply, Option<Event>> {
    let command = match &envelope.dispatch {
        Dispatch::C2cMessage(message) => {
            async {
                observe_private_message(bridge, message).await?;
                super::commands::prepare_c2c(bridge, message).await
            }
            .await
        }
        Dispatch::GroupAtMessage(message) | Dispatch::GroupMessage(message) => {
            async {
                observe_group_message(bridge, message).await?;
                super::commands::prepare_group(bridge, message).await
            }
            .await
        }
        _ => Ok(None),
    };
    match command {
        Ok(Some(reply)) => ControlFlow::Break(reply),
        Ok(None) => ControlFlow::Continue(translate_event(bridge, envelope).await),
        Err(reason) => {
            tracing::warn!(reason, "QQ event was skipped");
            ControlFlow::Continue(None)
        }
    }
}

async fn translate_event(bridge: &Bridge, envelope: Envelope) -> Option<Event> {
    let Envelope {
        id: event_id,
        dispatch,
        raw_message,
    } = envelope;
    let result = match dispatch {
        message @ (Dispatch::C2cMessage(_)
        | Dispatch::GroupAtMessage(_)
        | Dispatch::GroupMessage(_)) => {
            translate_message(bridge, event_id.as_deref(), message, raw_message.as_ref()).await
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
            return None;
        }
    };
    match result {
        Ok(Some(event)) => Some(event),
        Ok(None) => None,
        Err(reason) => {
            tracing::warn!(reason, "QQ event was skipped");
            None
        }
    }
}

async fn translate_message(
    bridge: &Bridge,
    event_id: Option<&str>,
    dispatch: Dispatch,
    raw: Option<&Value>,
) -> Result<Option<Event>, String> {
    let raw = raw.ok_or("QQ message omitted its raw event body")?;
    let bot_mention_id = match &dispatch {
        Dispatch::GroupAtMessage(_) | Dispatch::GroupMessage(_) => bridge.state.bot_id().await,
        _ => None,
    };
    let render_bot = bot_mention_id.clone();
    let render_event_id = event_id.map(str::to_owned);
    let self_id = bridge.self_id;
    let RenderedInbound {
        peer,
        member,
        official_id,
        event_type,
        reference,
        mut event,
    } = bridge
        .store
        .with_message_numbers(true, move |number| {
            render_inbound(
                self_id,
                0,
                &dispatch,
                render_event_id.as_deref(),
                render_bot.as_deref(),
                number,
            )
        })
        .await
        .map_err(|error| format!("cannot render the QQ message: {error}"))?;

    let EventKind::Message(message) = &mut event.kind else {
        unreachable!()
    };
    let expires = event
        .time
        .saturating_add(bridge.cache.inbound_ttl_secs.max(passive_window(&peer)));
    let segments = message.message.to_value();
    let id = bridge
        .store
        .save_inbound(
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
        )
        .await
        .map_err(|error| format!("cannot cache the QQ message: {error}"))?;
    let Some(id) = id else {
        tracing::debug!("duplicate QQ message was ignored");
        return Ok(None);
    };
    message.message_id = id;
    Ok(Some(event))
}

pub(super) struct RenderedInbound {
    pub peer: Peer,
    pub member: Option<MemberOpenId>,
    pub official_id: String,
    event_type: &'static str,
    reference: Option<String>,
    pub event: Event,
}

pub(super) fn render_inbound(
    self_id: i64,
    message_id: i32,
    dispatch: &Dispatch,
    event_id: Option<&str>,
    bot_mention_id: Option<&str>,
    number: &MessageNumber<'_>,
) -> Result<RenderedInbound, StoreError> {
    let (peer, member, event_type, author, scene, official_id, time, message, to_me, data) =
        match dispatch {
            Dispatch::C2cMessage(message) => {
                let user = message
                    .author
                    .user_openid()
                    .ok_or(StoreError::InvalidContent)
                    .and_then(|openid| {
                        UserOpenId::new(openid).map_err(|_| StoreError::InvalidContent)
                    })?;
                (
                    Peer::User(user),
                    None,
                    "C2C_MESSAGE_CREATE",
                    &message.author,
                    &message.message_scene,
                    &message.id,
                    &message.timestamp,
                    build_message(&message.content, &message.attachments)
                        .map_err(|_| StoreError::InvalidContent)?,
                    true,
                    serde_json::to_value(message)?,
                )
            }
            Dispatch::GroupAtMessage(message) | Dispatch::GroupMessage(message) => {
                let group = GroupOpenId::new(message.group_openid.as_str())
                    .map_err(|_| StoreError::InvalidContent)?;
                let member = message
                    .author
                    .member_openid()
                    .ok_or(StoreError::InvalidContent)
                    .and_then(|openid| {
                        MemberOpenId::new(openid).map_err(|_| StoreError::InvalidContent)
                    })?;
                let at_event = matches!(dispatch, Dispatch::GroupAtMessage(_));
                let event_type = if at_event {
                    "GROUP_AT_MESSAGE_CREATE"
                } else {
                    "GROUP_MESSAGE_CREATE"
                };
                let (parsed, to_me) =
                    build_group_message(message, at_event, bot_mention_id, number)?;
                let mut data = serde_json::to_value(message)?;
                if let Some(mentions) = data.get_mut("mentions").and_then(Value::as_array_mut) {
                    for mention in mentions.iter_mut().filter_map(Value::as_object_mut) {
                        mention.remove("is_you");
                    }
                }
                (
                    Peer::Group(group),
                    Some(member),
                    event_type,
                    &message.author,
                    &message.message_scene,
                    &message.id,
                    &message.timestamp,
                    parsed,
                    to_me,
                    data,
                )
            }
            _ => return Err(StoreError::InvalidContent),
        };
    let time = message_time(official_id, time).map_err(|_| StoreError::InvalidContent)?;
    let user_openid = member
        .as_ref()
        .map_or_else(|| peer.openid(), MemberOpenId::as_str);
    let user_id = number(IdentityKind::User, user_openid)?;
    let scene_type = match &peer {
        Peer::User(_) => MessageScene::Private {
            sub_type: PrivateSubType::Friend,
        },
        Peer::Group(group) => MessageScene::Group {
            group_id: number(IdentityKind::Group, group.as_str())?,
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
    let mut message = MessageEvent::new(scene_type, message_id, user_id, message, sender);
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
        reference: scene_reference(scene),
        event: Event {
            time,
            self_id,
            kind: EventKind::Message(message),
        },
    })
}

fn build_group_message(
    message: &GroupMessage,
    is_at_event: bool,
    bot_id: Option<&str>,
    number: &MessageNumber<'_>,
) -> Result<(Message, bool), StoreError> {
    let mut segments = Vec::new();
    let mut to_me = is_at_event;
    let mut trim_leading_space = is_at_event;
    let mut rest = message.content.as_str();

    while !rest.is_empty() {
        let Some((index, tag)) = next_group_mention(rest) else {
            push_text_segment(&mut segments, rest, &mut trim_leading_space);
            break;
        };
        if index > 0 {
            push_text_segment(&mut segments, &rest[..index], &mut trim_leading_space);
        }
        match tag {
            GroupMention::All(len) => {
                trim_leading_space = false;
                segments.push(Segment::At(AtTarget::All));
                rest = &rest[index + len..];
            }
            GroupMention::User { id, len } => {
                if bot_id == Some(id)
                    || message
                        .mentions
                        .iter()
                        .any(|mention| is_you(mention) && mention.mention_openid() == Some(id))
                {
                    to_me = true;
                    trim_leading_space = true;
                } else if qbridge_qq::MemberOpenId::new(id).is_ok() {
                    let user_id = number(IdentityKind::User, id)?;
                    trim_leading_space = false;
                    segments.push(Segment::At(AtTarget::User(user_id)));
                } else {
                    push_text_segment(
                        &mut segments,
                        &rest[index..index + len],
                        &mut trim_leading_space,
                    );
                }
                rest = &rest[index + len..];
            }
        }
    }

    append_attachments(&mut segments, &message.attachments)
        .map_err(|_| StoreError::InvalidContent)?;
    Ok((Message(segments), to_me))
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

fn push_text_segment(segments: &mut Vec<Segment>, text: &str, trim_leading_space: &mut bool) {
    let text = if *trim_leading_space {
        let trimmed = text.trim_start();
        if !trimmed.is_empty() {
            *trim_leading_space = false;
        }
        trimmed
    } else {
        text
    };
    if text.is_empty() {
        return;
    }
    if let Some(Segment::Text(existing)) = segments.last_mut() {
        existing.push_str(text);
    } else {
        segments.push(Segment::Text(text.to_owned()));
    }
}

fn build_message(content: &str, attachments: &[Attachment]) -> Result<Message, &'static str> {
    let mut segments = Vec::new();
    if !content.is_empty() {
        segments.push(Segment::Text(content.to_owned()));
    }
    append_attachments(&mut segments, attachments)?;
    Ok(Message(segments))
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
        let mut extra = Map::new();
        extra.insert("qq_attachment".into(), raw);
        let media = Media {
            file: url.clone(),
            url: Some(url.clone()),
            extra,
        };
        if mime.starts_with("image/") {
            segments.push(Segment::Image(media));
        } else if mime.starts_with("audio/") {
            segments.push(Segment::Record(media));
        } else if mime.starts_with("video/") {
            segments.push(Segment::Video(media));
        } else {
            let mut data = Map::new();
            data.insert("file".into(), Value::String(url.clone()));
            data.insert("url".into(), Value::String(url));
            data.insert(
                "qq_attachment".into(),
                serde_json::to_value(attachment).unwrap_or(Value::Null),
            );
            segments.push(Segment::Other {
                kind: "qq_attachment".into(),
                data,
            });
        }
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

fn scene_reference(scene: &Option<Value>) -> Option<String> {
    scene
        .as_ref()?
        .get("ext")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find_map(|entry| entry.strip_prefix("msg_idx="))
        .filter(|reference| !reference.is_empty())
        .map(str::to_owned)
}

fn normalize_unix_timestamp(value: i64) -> i64 {
    if value >= 100_000_000_000 {
        value / 1000
    } else {
        value
    }
}

async fn observe_private_message(bridge: &Bridge, message: &C2cMessage) -> Result<(), String> {
    let time = message_time(&message.id, &message.timestamp)?;
    let author = &message.author;
    let user = UserOpenId::new(
        author
            .user_openid()
            .ok_or("C2C message author has no user_openid")?,
    )
    .map_err(|_| "invalid C2C sender OpenID")?;
    let update = PrivateProfileUpdate {
        nickname: author.display_nickname().map(str::to_owned),
        avatar_url: author.avatar.clone(),
        union_openid: author.union_openid.clone(),
        is_bot: author.bot,
        allow_proactive_msg: None,
    };
    bridge
        .store
        .observe_private(user, update, bridge.cache.profile_ttl_secs, time)
        .await
        .map_err(|error| format!("cannot cache the C2C sender: {error}"))
}

async fn observe_group_message(bridge: &Bridge, message: &GroupMessage) -> Result<(), String> {
    let time = message_time(&message.id, &message.timestamp)?;
    let group =
        GroupOpenId::new(message.group_openid.as_str()).map_err(|_| "invalid group OpenID")?;
    let author = &message.author;
    let member = MemberOpenId::new(
        author
            .member_openid()
            .ok_or("group message author has no member_openid")?,
    )
    .map_err(|_| "invalid group sender OpenID")?;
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
        .observe_group(group, updates, bridge.cache.profile_ttl_secs, time)
        .await
        .map_err(|error| format!("cannot cache the group profiles: {error}"))
}

fn is_you(mention: &Author) -> bool {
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
