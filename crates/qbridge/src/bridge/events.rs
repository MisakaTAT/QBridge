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
    store::{Conversation, IdentityKind, ProfileUpdate},
};
use chrono::DateTime;
use qbridge_ob11::{
    AtTarget, Event, EventKind, Media, Message, Segment,
    event::{GroupSubType, MessageEvent, MessageScene, PrivateSubType, Role, Sender},
};
use qbridge_qq::{
    Dispatch, Envelope,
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
        Dispatch::C2cMessage(message) => super::commands::prepare_c2c(bridge, message).await,
        Dispatch::GroupAtMessage(message) | Dispatch::GroupMessage(message) => {
            super::commands::prepare_group(bridge, message).await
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
    let event_id = envelope.id.clone();
    let result = match envelope.dispatch {
        Dispatch::C2cMessage(message) => translate_c2c(bridge, event_id.as_deref(), message).await,
        Dispatch::GroupAtMessage(message) => {
            translate_group(
                bridge,
                event_id.as_deref(),
                "GROUP_AT_MESSAGE_CREATE",
                message,
            )
            .await
        }
        Dispatch::GroupMessage(message) => {
            translate_group(bridge, event_id.as_deref(), "GROUP_MESSAGE_CREATE", message).await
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

async fn translate_c2c(
    bridge: &Bridge,
    event_id: Option<&str>,
    message: C2cMessage,
) -> Result<Option<Event>, String> {
    let time = parse_time(Some(&message.timestamp))?;
    let openid = message
        .author
        .user_openid()
        .ok_or("C2C message author has no user_openid")?;
    let user_id = bridge
        .store
        .identity(IdentityKind::User, openid)
        .await
        .map_err(|error| format!("cannot map the C2C sender: {error}"))?;
    let conversation = Conversation::Private(user_id);
    let content = build_message(&message.content, &message.attachments)?;
    let reference = scene_reference(&message.message_scene);
    let qq = message_extra(
        "C2C_MESSAGE_CREATE",
        event_id,
        &message.id,
        &message.author,
        &message.message_scene,
        serde_json::to_value(&message).unwrap_or(Value::Null),
    );
    let nickname = message.author.display_nickname().map(str::to_owned);
    if let Err(error) = bridge
        .store
        .save_profile(
            profile_update_from_author(user_id, &message.author, None),
            bridge.cache.profile_ttl_secs,
            time,
        )
        .await
    {
        tracing::warn!(reason = %error, "QQ sender profile was not cached");
    }
    save_message_event(
        bridge,
        conversation,
        time,
        user_id,
        content,
        Sender {
            user_id,
            nickname,
            card: None,
            role: None,
        },
        reference.as_deref(),
        qq,
        true,
        MessageScene::Private {
            sub_type: PrivateSubType::Friend,
        },
    )
    .await
}

async fn translate_group(
    bridge: &Bridge,
    event_id: Option<&str>,
    event_type: &'static str,
    message: GroupMessage,
) -> Result<Option<Event>, String> {
    let time = parse_time(Some(&message.timestamp))?;
    let group_openid = message.group_openid.as_str();
    let member_openid = message
        .author
        .member_openid()
        .ok_or("group message author has no member_openid")?;
    let group_id = bridge
        .store
        .identity(IdentityKind::Group, group_openid)
        .await
        .map_err(|error| format!("cannot map the group: {error}"))?;
    let user_id = bridge
        .store
        .identity(IdentityKind::Member, member_openid)
        .await
        .map_err(|error| format!("cannot map the group member: {error}"))?;
    let conversation = Conversation::Group(group_id);
    let is_at_event = event_type == "GROUP_AT_MESSAGE_CREATE";
    let (content, to_me) =
        build_group_message(bridge, &message.content, &message.attachments, is_at_event).await?;
    let reference = scene_reference(&message.message_scene);
    let qq = message_extra(
        event_type,
        event_id,
        &message.id,
        &message.author,
        &message.message_scene,
        serde_json::to_value(&message).unwrap_or(Value::Null),
    );
    let nickname = message.author.display_nickname().map(str::to_owned);
    let card = message.author.group_card().map(str::to_owned);
    cache_group_profiles(bridge, user_id, member_openid, &message, time).await;
    save_message_event(
        bridge,
        conversation,
        time,
        user_id,
        content,
        Sender {
            user_id,
            nickname,
            card,
            role: role(&message.author),
        },
        reference.as_deref(),
        qq,
        to_me,
        MessageScene::Group {
            group_id,
            sub_type: GroupSubType::Normal,
            anonymous: None,
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn save_message_event(
    bridge: &Bridge,
    conversation: Conversation,
    time: i64,
    user_id: i64,
    message: Message,
    sender: Sender,
    reference: Option<&str>,
    qq: Map<String, Value>,
    to_me: bool,
    scene: MessageScene,
) -> Result<Option<Event>, String> {
    let mut event = Event {
        time,
        self_id: bridge.self_id,
        kind: EventKind::Message(MessageEvent::new(scene, 0, user_id, message, sender)),
    };
    if let EventKind::Message(message) = &mut event.kind {
        message.extra.insert("to_me".into(), Value::Bool(to_me));
        message.extra.insert("qq".into(), Value::Object(qq));
    }
    let cache_ttl = bridge
        .cache
        .inbound_ttl_secs
        .max(conversation.passive_window());
    let expires = time.saturating_add(cache_ttl);
    let content = event.to_value(qbridge_ob11::MessageFormat::Array);
    let id = match bridge
        .store
        .save_inbound(
            conversation,
            &official_id(&content)?,
            time,
            expires,
            &content,
            reference,
        )
        .await
    {
        Ok(Some(id)) => id,
        Ok(None) => {
            tracing::debug!("duplicate QQ message was ignored");
            return Ok(None);
        }
        Err(error) => return Err(format!("cannot cache the QQ message: {error}")),
    };
    if let EventKind::Message(message) = &mut event.kind {
        message.message_id = id;
    }
    Ok(Some(event))
}

fn official_id(content: &Value) -> Result<String, &'static str> {
    content
        .get("qq")
        .and_then(|qq| qq.get("message_id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or("QQ message event omitted its official message id")
}

async fn build_group_message(
    bridge: &Bridge,
    content: &str,
    attachments: &[Attachment],
    is_at_event: bool,
) -> Result<(Message, bool), String> {
    let bot_id = bridge.state.bot_id().await;
    let mut segments = Vec::new();
    let mut to_me = is_at_event;
    let mut trim_leading_space = is_at_event;
    let mut rest = content;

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
                if bot_id.as_deref() == Some(id) {
                    to_me = true;
                    trim_leading_space = true;
                } else if qbridge_qq::MemberOpenId::new(id).is_ok() {
                    let user_id = bridge
                        .store
                        .identity(IdentityKind::Member, id)
                        .await
                        .map_err(|error| format!("cannot map a mentioned group member: {error}"))?;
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

    append_attachments(&mut segments, attachments)?;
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

fn non_empty_str(value: Option<&str>) -> Option<String> {
    value.filter(|value| !value.is_empty()).map(str::to_owned)
}

fn profile_update_from_author(
    entity_id: i64,
    author: &Author,
    fallback_member_openid: Option<&str>,
) -> ProfileUpdate {
    ProfileUpdate {
        entity_id,
        display_name: author.display_nickname().map(str::to_owned),
        card: author.group_card().map(str::to_owned),
        avatar_url: non_empty_str(author.avatar.as_deref()),
        qq_id: non_empty_str(author.id.as_deref()),
        member_openid: non_empty_str(author.member_openid.as_deref().or(fallback_member_openid)),
        union_openid: non_empty_str(author.union_openid.as_deref()),
        member_role: non_empty_str(author.member_role.as_deref()),
        is_bot: author.bot,
    }
}

async fn cache_group_profiles(
    bridge: &Bridge,
    author_id: i64,
    author_openid: &str,
    message: &GroupMessage,
    time: i64,
) {
    let mut profiles = Vec::with_capacity(1 + message.mentions.len());
    if !message.mentions.is_empty() {
        let bot_id = bridge.state.bot_id().await;
        let mut valid_mentions = Vec::new();
        for mention in &message.mentions {
            if mention.extra.get("is_you").and_then(Value::as_bool) == Some(true)
                || mention
                    .extra
                    .get("scope")
                    .and_then(Value::as_str)
                    .is_some_and(|scope| scope.eq_ignore_ascii_case("all"))
            {
                continue;
            }
            let Some(openid) = mention.mention_openid() else {
                continue;
            };
            if bot_id.as_deref() == Some(openid)
                || openid.eq_ignore_ascii_case("all")
                || openid.eq_ignore_ascii_case("everyone")
                || qbridge_qq::MemberOpenId::new(openid).is_err()
            {
                continue;
            }
            valid_mentions.push((openid.to_owned(), mention));
        }
        if !valid_mentions.is_empty() {
            let openids = valid_mentions
                .iter()
                .map(|(openid, _)| openid.clone())
                .collect::<Vec<_>>();
            match bridge
                .store
                .identity_batch(IdentityKind::Member, &openids)
                .await
            {
                Ok(ids) => {
                    for (openid, mention) in valid_mentions {
                        if let Some(&entity_id) = ids.get(&openid) {
                            profiles.push(profile_update_from_author(
                                entity_id,
                                mention,
                                Some(&openid),
                            ));
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(reason = %error, "QQ mentioned member profiles could not be mapped")
                }
            }
        }
    }
    profiles.push(profile_update_from_author(
        author_id,
        &message.author,
        Some(author_openid),
    ));
    if let Err(error) = bridge
        .store
        .save_profiles(&profiles, bridge.cache.profile_ttl_secs, time)
        .await
    {
        tracing::warn!(reason = %error, "QQ group member profiles were not cached");
    }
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
