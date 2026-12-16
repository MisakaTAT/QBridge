//! 消息持久化使用 OpenID，回读时统一生成 OneBot 事件。

use super::{Bridge, QuickMessage, events};
use crate::{
    error::{ActionError, NotFoundKind},
    store::{CachedContent, CachedMessage, Error as StoreError, IdentityKind, MessageTransaction},
};
use qbridge_ob11::{
    AtTarget, Event, EventKind, Message, Node, Segment, Target,
    event::{GroupSubType, MessageEvent, MessageScene, PrivateSubType, Sender},
};
use qbridge_qq::{Dispatch, Peer};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const SELF_AT: &str = "self";

pub(super) type SendOpenIds = HashMap<(IdentityKind, i64), String>;

pub(super) fn send_openid(
    openids: &SendOpenIds,
    kind: IdentityKind,
    id: i64,
) -> Result<&str, ActionError> {
    openids
        .get(&(kind, id))
        .map(String::as_str)
        .ok_or(ActionError::NotFound(NotFoundKind::UnknownTarget))
}

pub(super) async fn outbound_openids(
    bridge: &Bridge,
    target: Target,
    peer: &Peer,
    message: &Message,
    forward: bool,
    binding: Option<&QuickMessage>,
) -> Result<SendOpenIds, ActionError> {
    let mut keys = HashSet::new();
    collect_outbound_keys(message, false, bridge.self_id, &mut keys)?;
    let target = match target {
        Target::Private(id) => (IdentityKind::User, id),
        Target::Group(id) => (IdentityKind::Group, id),
    };
    keys.remove(&target);
    let sender = binding.and_then(|binding| {
        let key = (IdentityKind::User, binding.user_id);
        binding
            .member
            .as_ref()
            .filter(|_| keys.remove(&key))
            .map(|member| (key, member))
    });
    let mut openids = if keys.is_empty() {
        SendOpenIds::new()
    } else {
        let expected = keys.len();
        let openids = bridge.store.identities().message_openids(keys).await?;
        if !forward && openids.len() < expected {
            return Err(ActionError::NotFound(NotFoundKind::UnknownTarget));
        }
        openids
    };
    openids.insert(target, peer.openid().to_owned());
    if let Some((key, member)) = sender {
        openids.insert(key, member.as_str().to_owned());
    }
    Ok(openids)
}

fn collect_outbound_keys(
    message: &Message,
    in_node: bool,
    self_id: i64,
    keys: &mut HashSet<(IdentityKind, i64)>,
) -> Result<(), ActionError> {
    for segment in &message.0 {
        match segment {
            Segment::At(AtTarget::User(id)) => {
                if !(in_node && *id == self_id) {
                    keys.insert((IdentityKind::User, *id));
                }
            }
            Segment::Node(Node::Custom { content, .. }) => {
                collect_outbound_keys(content, true, self_id, keys)?;
            }
            Segment::Other { kind, data } => match kind.as_str() {
                "avatar" => {
                    if let Some(value) = data.get("user_id")
                        && let Some(id) = NumberField::User.input_number(value)?
                    {
                        keys.insert((IdentityKind::User, id));
                    }
                }
                "group_info" => {
                    if let Some(value) = data.get("group_id")
                        && let Some(id) = NumberField::Group.input_number(value)?
                    {
                        keys.insert((IdentityKind::Group, id));
                    }
                }
                "wakeup" => {
                    if let Some(value) = data.get("userid")
                        && let Some(id) = NumberField::User.input_number(value)?
                    {
                        keys.insert((IdentityKind::User, id));
                    }
                }
                "keyboard" => {
                    if let Some(rows) = data
                        .get("content")
                        .and_then(|content| content.get("rows"))
                        .and_then(Value::as_array)
                    {
                        for row in rows {
                            let Some(buttons) = row.get("buttons").and_then(Value::as_array) else {
                                continue;
                            };
                            for button in buttons {
                                if let Some(ids) = button
                                    .pointer("/action/permission/specify_user_ids")
                                    .and_then(Value::as_array)
                                {
                                    for id in ids {
                                        if let Some(id) = keyboard_user_number(id)? {
                                            keys.insert((IdentityKind::User, id));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn encode_outbound(
    segments: &mut Value,
    self_id: i64,
    openids: &SendOpenIds,
) -> Result<(), ActionError> {
    visit_number_fields(segments, false, &mut |field, value| {
        if let Some(id) = field.input_number(value)? {
            if field.is_node_at() && id == self_id {
                *value = json!(SELF_AT);
                return Ok(());
            }
            let openid = match send_openid(openids, field.kind(), id) {
                Err(ActionError::NotFound(NotFoundKind::UnknownTarget)) if field.is_node_at() => {
                    return Ok(());
                }
                result => result?,
            };
            *value = json!({"openid": openid, "as_string": value.is_string()});
        }
        Ok::<(), ActionError>(())
    })
}

#[derive(Clone, Copy)]
enum NumberField {
    At { in_node: bool },
    User,
    Group,
    KeyboardUser,
}

impl NumberField {
    fn kind(self) -> IdentityKind {
        match self {
            Self::At { .. } | Self::User | Self::KeyboardUser => IdentityKind::User,
            Self::Group => IdentityKind::Group,
        }
    }

    fn is_node_at(self) -> bool {
        matches!(self, Self::At { in_node: true })
    }

    fn input_number(self, value: &Value) -> Result<Option<i64>, ActionError> {
        if matches!(self, Self::KeyboardUser) {
            return keyboard_user_number(value);
        }
        value
            .as_i64()
            .or_else(|| value.as_str()?.parse().ok())
            .map(Some)
            .ok_or_else(|| ActionError::BadParam("message identity must be an integer".into()))
    }
}

pub(super) fn keyboard_user_number(value: &Value) -> Result<Option<i64>, ActionError> {
    let id = match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) if text.is_empty() => {
            return Err(ActionError::BadParam(
                "keyboard permission specify_user_ids cannot contain empty strings".into(),
            ));
        }
        Value::String(text) if text.bytes().all(|byte| byte.is_ascii_digit()) => text.parse().ok(),
        Value::String(_) => return Ok(None),
        _ => {
            return Err(ActionError::BadParam(
                "keyboard permission specify_user_ids must contain integers or OpenIDs".into(),
            ));
        }
    };
    id.filter(|id| *id > 0).map(Some).ok_or_else(|| {
        ActionError::BadParam(
            "keyboard permission specify_user_ids must contain positive integers or OpenIDs".into(),
        )
    })
}

fn visit_number_fields<E>(
    message: &mut Value,
    in_node: bool,
    visit: &mut impl FnMut(NumberField, &mut Value) -> Result<(), E>,
) -> Result<(), E> {
    let Some(segments) = message.as_array_mut() else {
        return Ok(());
    };
    for segment in segments {
        let (field, path) = match segment.get("type").and_then(Value::as_str) {
            Some("at") => (NumberField::At { in_node }, "/data/qq"),
            Some("avatar") => (NumberField::User, "/data/user_id"),
            Some("group_info") => (NumberField::Group, "/data/group_id"),
            Some("wakeup") => (NumberField::User, "/data/userid"),
            Some("node") => {
                if let Some(content) = segment.pointer_mut("/data/content") {
                    visit_number_fields(content, true, visit)?;
                }
                continue;
            }
            Some("keyboard") => {
                let Some(rows) = segment
                    .pointer_mut("/data/content/rows")
                    .and_then(Value::as_array_mut)
                else {
                    continue;
                };
                for row in rows {
                    let Some(buttons) = row.get_mut("buttons").and_then(Value::as_array_mut) else {
                        continue;
                    };
                    for button in buttons {
                        if let Some(ids) = button
                            .pointer_mut("/action/permission/specify_user_ids")
                            .and_then(Value::as_array_mut)
                        {
                            for id in ids {
                                visit(NumberField::KeyboardUser, id)?;
                            }
                        }
                    }
                }
                continue;
            }
            _ => continue,
        };
        if let Some(value) = segment.pointer_mut(path)
            && (path != "/data/qq" || value.as_str() != Some("all"))
        {
            visit(field, value)?;
        }
    }
    Ok(())
}

pub(super) struct CachedEvent {
    pub peer: Peer,
    pub event: Event,
    pub mention_openids: Vec<Option<String>>,
}

pub(super) async fn read(bridge: &Bridge, id: i32, now: i64) -> Result<CachedEvent, ActionError> {
    let nickname = bridge.state.nickname().await;
    let bot_id = bridge.state.bot_id().await;
    let options = events::InboundRenderOptions::new(bridge);
    bridge
        .store
        .with_message_transaction(false, now, move |messages| {
            messages
                .message(id)?
                .map(|cached| render_cached(cached, id, &options, nickname, bot_id, messages))
                .transpose()
        })
        .await?
        .ok_or(ActionError::NotFound(NotFoundKind::MessageNotCached))
}

fn render_cached(
    cached: CachedMessage,
    id: i32,
    options: &events::InboundRenderOptions,
    nickname: String,
    bot_id: Option<String>,
    messages: &MessageTransaction<'_>,
) -> Result<CachedEvent, StoreError> {
    let self_id = options.self_id;
    let CachedMessage {
        peer,
        official_id,
        created,
        reference,
        content,
    } = cached;
    let (mut segments, user_id, nickname, qq) = match content {
        CachedContent::Inbound {
            data,
            event_type,
            event_id,
            member,
            bot_mention_id,
        } => {
            let dispatch = Dispatch::parse(&event_type, data);
            let validated = events::ValidatedInbound::parse(&dispatch)
                .map_err(|_| StoreError::InvalidContent)?;
            let rendered = events::render_inbound(
                options,
                id,
                &dispatch,
                validated,
                event_id.as_deref(),
                bot_mention_id.as_deref(),
                messages,
            )?;
            if rendered.peer != peer
                || rendered.member != member
                || Some(rendered.official_id.as_str()) != official_id.as_deref()
            {
                return Err(StoreError::InvalidContent);
            }
            return Ok(CachedEvent {
                peer,
                event: rendered.event,
                mention_openids: rendered.mention_openids,
            });
        }
        CachedContent::Outbound(segments) => {
            let official_id = official_id.ok_or(StoreError::InvalidContent)?;
            let mut qq = json!({"message_id": official_id, "local_cache": true});
            if let Some(reference) = reference {
                qq["ext_info"] = json!({"ref_idx": reference});
            }
            (segments, self_id, Some(nickname), qq)
        }
        CachedContent::Snapshot(segments) => (segments, 0, None, json!({"local_cache": true})),
    };

    if !segments.is_array() {
        return Err(StoreError::InvalidContent);
    }
    let mut mention_openids = Vec::new();
    visit_number_fields(&mut segments, false, &mut |field, value| {
        if matches!(field, NumberField::KeyboardUser) && value.is_string() {
            return Ok(());
        }
        if field.is_node_at() {
            if value.as_str() == Some(SELF_AT) {
                *value = json!(self_id.to_string());
                mention_openids.push(bot_id.clone());
                return Ok(());
            }
            if qbridge_ob11::lenient::int(&*value).is_ok() {
                mention_openids.push(None);
                return Ok(());
            }
        }
        let openid = value
            .get("openid")
            .and_then(Value::as_str)
            .ok_or(StoreError::InvalidContent)?;
        let as_string = value
            .get("as_string")
            .and_then(Value::as_bool)
            .ok_or(StoreError::InvalidContent)?;
        let id = messages.number(field.kind(), openid)?;
        if matches!(field, NumberField::At { .. }) {
            mention_openids.push(Some(openid.to_owned()));
        }
        *value = if as_string {
            Value::String(id.to_string())
        } else {
            Value::from(id)
        };
        Ok::<(), StoreError>(())
    })?;
    let message = Message::from_value(segments, false).map_err(|_| StoreError::InvalidContent)?;
    let scene = match &peer {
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
        nickname,
        card: None,
        role: None,
    };
    let mut event = MessageEvent::new(scene, id, user_id, message, sender);
    event.extra.insert("qq".into(), qq);
    Ok(CachedEvent {
        peer,
        mention_openids,
        event: Event {
            time: created,
            self_id,
            kind: EventKind::Message(event),
        },
    })
}
