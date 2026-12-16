//! 发送流程：plan → resolve → deliver → record。

mod group_code;
mod stream;
mod upload;

pub(super) use upload::{file_info, parse_file_uri};

use crate::{
    bridge::{
        Bridge, QuickMessage, face, forward, group, markdown,
        media::{host_for_log, markdown_image},
        message_cache::{self, SendOpenIds},
        plan::{
            self, Body, MediaKind, MediaPlan, MediaSource, Plan, StreamState, TextFormat, TextPart,
        },
    },
    error::{ActionError, NotFoundKind, UnsupportedKind},
    store::IdentityKind,
};
use group_code::GroupAction;
use qbridge_ob11::{AtTarget, Message, Segment, Target, action::SendMsg};
use qbridge_qq::{Keyboard, Markdown, Peer, UserOpenId};
use serde_json::{Value, json};

const MAX_PASSIVE_FALLBACK_ATTEMPTS: usize = 3;

pub async fn send(bridge: &Bridge, request: SendMsg, now: i64) -> Result<Value, ActionError> {
    send_bound(bridge, request, now, None).await
}

pub(crate) fn should_mention_sender(reply: &Message) -> bool {
    !face::has_face(reply) || has_body(reply)
}

fn has_body(message: &Message) -> bool {
    message.0.iter().any(|segment| match segment {
        Segment::Text(text) => !text.is_empty(),
        Segment::Face { raw, .. } => face::fallback_text(raw.as_ref()).is_some(),
        Segment::Reply(_) => false,
        Segment::Other { kind, .. } => !matches!(
            kind.as_str(),
            "active" | "wakeup" | "keyboard" | "stream" | "member" | "set_group"
        ),
        _ => true,
    })
}

pub(super) async fn send_bound(
    bridge: &Bridge,
    request: SendMsg,
    now: i64,
    binding: Option<&QuickMessage>,
) -> Result<Value, ActionError> {
    let started = std::time::Instant::now();
    let (action_data, mut message) = extract_actions(request.message);
    let dropped_faces = face::replace_for_send(&mut message);
    let actions_only = message.0.is_empty() && !action_data.is_empty();
    if dropped_faces != 0 && !actions_only && !has_body(&message) {
        return Err(ActionError::Unsupported(UnsupportedKind::Segment));
    }
    for segment in &message.0 {
        if let Segment::Reply(id) = segment
            && bridge.store.messages().is_snapshot(*id).await?
        {
            return Err(crate::store::Error::QuoteReferenceUnavailable.into());
        }
    }
    if !bridge.group_member_mentions
        && matches!(request.target, Target::Group(_))
        && message
            .0
            .iter()
            .any(|segment| matches!(segment, Segment::At(AtTarget::User(_))))
    {
        return Err(ActionError::Unsupported(
            UnsupportedKind::GroupMemberMentionsDisabled,
        ));
    }
    let peer = match binding {
        Some(binding) => binding.peer.clone(),
        None => resolve_peer(bridge, request.target).await?,
    };
    let mut group_actions = Vec::with_capacity(action_data.len());
    for data in &action_data {
        group_actions.push(group_code::prepare(bridge, request.target, data, now, binding).await?);
    }
    let (message_id, dropped_faces) = if message.0.is_empty() {
        for action in group_actions {
            action.execute(bridge).await?;
        }
        (0, dropped_faces)
    } else {
        let plan = plan::plan(request.target, &message, &request.extra)?;
        let forward = matches!(plan.body, Body::Forward { .. });
        let openids = message_cache::outbound_openids(
            bridge,
            request.target,
            &peer,
            &message,
            forward,
            binding,
        )
        .await?;
        let (resolved, dropped_in_forward) =
            resolve(bridge, peer, plan, &openids, now, &mut message).await?;
        let mut segments = message.to_value();
        message_cache::encode_outbound(&mut segments, bridge.self_id, &openids)?;
        let message_id = deliver(bridge, resolved, segments, group_actions, now, started).await?;
        (message_id, dropped_faces + dropped_in_forward)
    };
    if dropped_faces != 0 {
        tracing::warn!(dropped_faces, "dropped face segments with no fallback text");
    }
    Ok(json!({ "message_id": message_id }))
}

fn extract_actions(message: Message) -> (Vec<serde_json::Map<String, Value>>, Message) {
    let mut actions = Vec::new();
    let mut kept = Vec::new();
    for segment in message.0 {
        match segment {
            Segment::Other { kind, data } if kind == "set_group" => {
                actions.push(data);
            }
            Segment::Other { kind, .. } if kind == "member" => {}
            segment => kept.push(segment),
        }
    }
    (actions, Message(kept))
}

struct Resolved {
    peer: Peer,
    body: ResolvedBody,
    reference: Option<String>,
    /// 指向入站消息时复用该条的被动上下文；否则使用最新入站消息。
    reply_inbound: Option<i32>,
    active: bool,
    wakeup: bool,
}

enum ResolvedBody {
    Text(String),
    Media {
        media: MediaPlan,
        text: String,
        has_caption: bool,
    },
    Markdown {
        markdown: Markdown,
        keyboard: Option<Keyboard>,
    },
    Card(qbridge_qq::Card),
    Ark(qbridge_qq::Ark),
    InputNotify {
        input_type: u8,
        input_second: u16,
    },
    Stream {
        state: StreamState,
        text: String,
    },
}

async fn resolve_peer(bridge: &Bridge, target: Target) -> Result<Peer, ActionError> {
    match target {
        Target::Private(id) => {
            let openid = bridge
                .store
                .identities()
                .openid(IdentityKind::User, id)
                .await?
                .ok_or(ActionError::NotFound(NotFoundKind::UnknownTarget))?;
            UserOpenId::new(openid)
                .map(Peer::User)
                .map_err(|_| ActionError::NotFound(NotFoundKind::UnknownTarget))
        }
        Target::Group(id) => group::group_openid(bridge, id).await.map(Peer::Group),
    }
}

async fn resolve(
    bridge: &Bridge,
    peer: Peer,
    plan: Plan,
    openids: &SendOpenIds,
    now: i64,
    message: &mut Message,
) -> Result<(Resolved, usize), ActionError> {
    let mut reference = None;
    let mut reply_inbound = None;
    if let Some(reply) = plan.reply {
        let quote = bridge.store.messages().quote(&peer, reply, now).await?;
        if quote.inbound {
            reply_inbound = Some(reply);
            if quote.reference.is_none() {
                tracing::warn!(
                    message_id = reply,
                    "QQ inbound message has no msg_idx; replying without a native quote"
                );
            }
        }
        reference = quote.reference;
    }

    let mut dropped_faces = 0;
    let body = match plan.body {
        Body::Text { parts, format } => {
            let content = resolve_text(bridge, &parts, format, openids).await?;
            match format {
                TextFormat::Plain => ResolvedBody::Text(content),
                TextFormat::Markdown => ResolvedBody::Markdown {
                    markdown: Markdown::Content { content },
                    keyboard: None,
                },
            }
        }
        Body::Media { media, text } => ResolvedBody::Media {
            media,
            has_caption: !text.is_empty(),
            text: resolve_text(bridge, &text, TextFormat::Plain, openids).await?,
        },
        Body::Markdown { markdown, keyboard } => ResolvedBody::Markdown {
            markdown: match markdown {
                Markdown::Content { content } => Markdown::Content {
                    content: markdown::resolve_images(bridge, content).await?,
                },
                template => template,
            },
            keyboard: match keyboard {
                Some(keyboard) => Some(resolve_keyboard(keyboard, openids)?),
                None => None,
            },
        },
        Body::Card(card) => ResolvedBody::Card(qbridge_qq::Card {
            kind: "tuwen".into(),
            content: qbridge_qq::CardContent {
                title: card.title,
                description: card.description,
                pic_url: card.pic_url,
                url: card.url,
            },
        }),
        Body::Ark(ark) => ResolvedBody::Ark(ark),
        Body::InputNotify {
            input_type,
            input_second,
        } => ResolvedBody::InputNotify {
            input_type,
            input_second,
        },
        Body::Stream { state, text } => ResolvedBody::Stream {
            state,
            text: resolve_text(bridge, &text, TextFormat::Plain, openids).await?,
        },
        Body::Forward { .. } => {
            let (content, dropped) =
                forward::render_for_send(bridge, &peer, message, openids, now).await?;
            dropped_faces = dropped;
            ResolvedBody::Markdown {
                markdown: Markdown::Content { content },
                keyboard: None,
            }
        }
    };

    Ok((
        Resolved {
            peer,
            body,
            reference,
            reply_inbound,
            active: plan.active,
            wakeup: plan.wakeup,
        },
        dropped_faces,
    ))
}

fn resolve_keyboard(
    mut keyboard: Keyboard,
    openids: &SendOpenIds,
) -> Result<Keyboard, ActionError> {
    let Some(content) = keyboard.content.as_mut() else {
        return Ok(keyboard);
    };
    for row in &mut content.rows {
        for button in &mut row.buttons {
            let Some(Value::Object(permission)) = button.action.permission.as_mut() else {
                continue;
            };
            let Some(ids) = permission.get_mut("specify_user_ids") else {
                continue;
            };
            if ids.is_null() {
                continue;
            }
            let Value::Array(items) = ids else {
                return Err(ActionError::BadParam(
                    "keyboard permission specify_user_ids must be an array".into(),
                ));
            };
            for item in items.iter_mut() {
                if let Some(id) = message_cache::keyboard_user_number(item)? {
                    *item = Value::String(
                        message_cache::send_openid(openids, IdentityKind::User, id)?.to_owned(),
                    );
                }
            }
        }
    }
    Ok(keyboard)
}

async fn resolve_text(
    bridge: &Bridge,
    parts: &[TextPart],
    format: TextFormat,
    openids: &SendOpenIds,
) -> Result<String, ActionError> {
    let mut uploaded_images = markdown_image::RemoteImages::default();
    let mut body = markdown::Body::default();
    let mut pending_text = String::new();
    let append_literal = |body: &mut markdown::Body, value: &str| match format {
        TextFormat::Plain => body.start_inline().push_str(value),
        TextFormat::Markdown => body.push_text(value),
    };
    for (index, part) in parts.iter().enumerate() {
        match part {
            TextPart::Text(value) if matches!(format, TextFormat::Markdown) => {
                pending_text.push_str(value);
                if !matches!(parts.get(index + 1), Some(TextPart::Text(_))) {
                    body.push_text(&pending_text);
                    pending_text.clear();
                }
            }
            TextPart::Text(value) => body.start_inline().push_str(value),
            TextPart::AtAll => body.start_inline().push_str("<qqbot-at-everyone />"),
            TextPart::Image { source, file_name } => {
                match markdown_image::resolve(bridge, &mut uploaded_images, source, file_name).await
                {
                    Ok(rendered) => body.start_image().push_str(&rendered),
                    Err(error) => {
                        let url = match source {
                            MediaSource::Url(url) => url,
                            _ => return Err(error),
                        };
                        markdown_image::log_replacement(error, "image_segment", url)?;
                        markdown_image::push_placeholder(body.start_image());
                    }
                }
            }
            TextPart::Avatar(id) => {
                let openid = message_cache::send_openid(openids, IdentityKind::User, *id)?;
                append_literal(&mut body, &bridge.qq.avatar_url(openid));
            }
            TextPart::GroupInfo { group_id, field } => {
                let openid = message_cache::send_openid(openids, IdentityKind::Group, *group_id)?;
                let group = qbridge_qq::GroupOpenId::new(openid)
                    .map_err(|_| ActionError::NotFound(NotFoundKind::UnknownTarget))?;
                let info = bridge.qq.group_info(&group).await?;
                let value = match field.as_str() {
                    "group_name" => info.group_name,
                    "group_brief" => info.group_finger_memo.unwrap_or_default(),
                    "member_count" => info.group_member_num.unwrap_or(0).to_string(),
                    "json" => serde_json::to_string(&info).unwrap_or_default(),
                    _ => {
                        return Err(ActionError::BadParam(
                            "group_info field must be group_name, group_brief, member_count or json"
                                .into(),
                        ));
                    }
                };
                append_literal(&mut body, &value);
            }
            TextPart::At(id) => {
                let member = message_cache::send_openid(openids, IdentityKind::User, *id)?;
                let text = body.start_inline();
                text.push_str("<qqbot-at-user id=\"");
                text.push_str(member);
                text.push_str("\" />");
            }
        }
    }
    Ok(body.into_content())
}

async fn deliver(
    bridge: &Bridge,
    resolved: Resolved,
    mut cached_segments: Value,
    group_actions: Vec<GroupAction>,
    now: i64,
    started: std::time::Instant,
) -> Result<i32, ActionError> {
    let current_now = || now.saturating_add(started.elapsed().as_secs() as i64);
    if matches!(resolved.body, ResolvedBody::Stream { .. }) {
        return stream::deliver(bridge, resolved, group_actions, current_now()).await;
    }
    let cache_message = !matches!(&resolved.body, ResolvedBody::InputNotify { .. });
    let (base_outgoing, used_materials) = build_outgoing(
        bridge,
        &resolved.peer,
        resolved.body,
        resolved.wakeup,
        &mut cached_segments,
    )
    .await?;
    let passive = if resolved.active {
        None
    } else {
        reserve_passive_context(
            bridge,
            &resolved.peer,
            resolved.reply_inbound,
            current_now(),
        )
        .await?
    };
    for action in group_actions {
        action.execute(bridge).await?;
    }
    let sent = send_with_passive_fallback(
        bridge,
        &resolved.peer,
        resolved.active,
        resolved.reference.as_deref(),
        passive,
        base_outgoing,
        &current_now,
    )
    .await?;
    bridge.media.mark_materials_used(used_materials).await;
    if !cache_message {
        return Ok(0);
    }
    if sent.id.is_empty() {
        return Err(ActionError::SendOutcomeUnknown);
    }
    record(
        bridge,
        &resolved.peer,
        &sent,
        &cached_segments,
        current_now(),
    )
    .await
}

async fn build_outgoing(
    bridge: &Bridge,
    peer: &Peer,
    body: ResolvedBody,
    wakeup: bool,
    cached_segments: &mut Value,
) -> Result<(qbridge_qq::OutgoingMessage, Vec<String>), ActionError> {
    let mut used_materials = Vec::new();
    let mut outgoing = match body {
        ResolvedBody::Text(text) => qbridge_qq::OutgoingMessage::text(text),
        ResolvedBody::Media {
            media,
            mut text,
            has_caption,
        } => match upload::upload(bridge, peer, &media).await {
            Ok(file_info) => {
                // QQ 会在富媒体图片与配文之间自动换行
                if media.kind == MediaKind::Image && text.starts_with('\n') {
                    text.remove(0);
                }
                tracing::debug!(msg_type = 7, has_caption, "selected rich media message");
                qbridge_qq::OutgoingMessage::media(file_info, (!text.is_empty()).then_some(text))
            }
            Err(error @ ActionError::ImageTooLarge { bytes, limit_bytes }) => {
                let host = match &media.source {
                    MediaSource::Url(url) => host_for_log(url),
                    _ => String::new(),
                };
                let scene = match peer {
                    Peer::Group(_) => "group",
                    Peer::User(_) => "private",
                };
                if !has_caption {
                    tracing::error!(
                        scene,
                        host,
                        bytes,
                        limit_bytes,
                        "oversized rich image cannot be sent"
                    );
                    return Err(error);
                }
                tracing::warn!(
                    scene,
                    host,
                    bytes,
                    limit_bytes,
                    "oversized rich image replaced with text"
                );
                let placeholder = format!("{}\n", markdown_image::TOO_LARGE);
                if let Some(image) = cached_segments
                    .as_array_mut()
                    .and_then(|parts| parts.iter_mut().find(|part| part["type"] == "image"))
                {
                    *image = json!({"type":"text", "data":{"text":placeholder}});
                }
                qbridge_qq::OutgoingMessage::text(placeholder + &text)
            }
            Err(error) => return Err(error),
        },
        ResolvedBody::Markdown { markdown, keyboard } => {
            if let Markdown::Content { content } = &markdown {
                used_materials = markdown::material_urls(content);
            }
            tracing::debug!(msg_type = 2, "selected Markdown message");
            qbridge_qq::OutgoingMessage::markdown(markdown, keyboard)
        }
        ResolvedBody::Card(card) => qbridge_qq::OutgoingMessage::card(card),
        ResolvedBody::Ark(ark) => qbridge_qq::OutgoingMessage::ark(ark),
        ResolvedBody::InputNotify {
            input_type,
            input_second,
        } => qbridge_qq::OutgoingMessage::input_notify(input_type, input_second),
        ResolvedBody::Stream { .. } => unreachable!("stream is delivered above"),
    };
    if wakeup {
        outgoing = outgoing.wakeup();
    }
    Ok((outgoing, used_materials))
}

async fn send_with_passive_fallback(
    bridge: &Bridge,
    peer: &Peer,
    active: bool,
    reference: Option<&str>,
    passive: Option<crate::store::ReplyContext>,
    base_outgoing: qbridge_qq::OutgoingMessage,
    current_now: &impl Fn() -> i64,
) -> Result<qbridge_qq::SentMessage, ActionError> {
    if active {
        let mut outgoing = base_outgoing;
        if let Some(reference) = reference {
            outgoing = outgoing.referencing(reference.to_owned());
        }
        return Ok(bridge.qq.send_message(peer, &outgoing).await?);
    }
    let Some(mut context) = passive else {
        tracing::warn!("no passive reply context available; falling back to active message");
        return Ok(bridge.qq.send_message(peer, &base_outgoing).await?);
    };
    let mut attempts = 0usize;
    loop {
        attempts += 1;
        let mut outgoing = base_outgoing
            .clone()
            .passive(context.official_id.clone(), context.sequence);
        if let Some(reference) = reference {
            outgoing = outgoing.referencing(reference.to_owned());
        }
        match bridge.qq.send_message(peer, &outgoing).await {
            Ok(sent) => return Ok(sent),
            Err(error) if error.is_passive_reply_rejected() => {
                bridge
                    .store
                    .messages()
                    .mark_reply_exhausted(context.message_id, peer)
                    .await?;
                let code = error.code();
                if attempts < MAX_PASSIVE_FALLBACK_ATTEMPTS
                    && let Some(next_context) =
                        reserve_passive_context(bridge, peer, None, current_now()).await?
                {
                    tracing::warn!(
                        code = ?code,
                        "QQ rejected passive reply; switching to next cached message"
                    );
                    context = next_context;
                    continue;
                }
                tracing::warn!(
                    code = ?code,
                    "QQ rejected passive reply; falling back to active message"
                );
                return Ok(bridge.qq.send_message(peer, &base_outgoing).await?);
            }
            Err(error) => return Err(ActionError::from(error)),
        }
    }
}

async fn reserve_passive_context(
    bridge: &Bridge,
    peer: &Peer,
    reply_inbound: Option<i32>,
    now: i64,
) -> Result<Option<crate::store::ReplyContext>, ActionError> {
    if let Some(reply_id) = reply_inbound {
        match bridge
            .store
            .messages()
            .reserve_reply(peer, Some(reply_id), now)
            .await
        {
            Ok(context) => return Ok(Some(context)),
            Err(
                crate::store::ReplyError::Unavailable | crate::store::ReplyError::LimitExceeded,
            ) => {}
            Err(error) => return Err(ActionError::from(error)),
        }
    }
    match bridge.store.messages().reserve_reply(peer, None, now).await {
        Ok(context) => Ok(Some(context)),
        Err(crate::store::ReplyError::Unavailable | crate::store::ReplyError::LimitExceeded) => {
            Ok(None)
        }
        Err(error) => Err(ActionError::from(error)),
    }
}

pub(super) async fn record(
    bridge: &Bridge,
    peer: &Peer,
    sent: &qbridge_qq::SentMessage,
    segments: &Value,
    now: i64,
) -> Result<i32, ActionError> {
    let reference = sent
        .ext_info
        .as_ref()
        .and_then(|ext| ext.ref_idx.as_deref());
    match bridge
        .store
        .messages()
        .save_outbound(
            peer,
            &sent.id,
            now,
            now.saturating_add(bridge.cache.sent_ttl_secs),
            segments,
            reference,
        )
        .await
    {
        Ok(id) => Ok(id),
        Err(error) => {
            tracing::warn!(
                reason = %error,
                "QQ accepted a message but caching it locally failed"
            );
            Err(ActionError::SendOutcomeUnknown)
        }
    }
}

pub(super) async fn update_record(
    bridge: &Bridge,
    local_id: i32,
    sent: &qbridge_qq::SentMessage,
    segments: &Value,
    now: i64,
) -> Result<(), ActionError> {
    let reference = sent
        .ext_info
        .as_ref()
        .and_then(|ext| ext.ref_idx.as_deref());
    if let Err(error) = bridge
        .store
        .messages()
        .update_outbound(
            local_id,
            now,
            now.saturating_add(bridge.cache.sent_ttl_secs),
            segments,
            reference,
        )
        .await
    {
        tracing::warn!(
            message_id = local_id,
            reason = %error,
            "QQ accepted a stream chunk but updating the local cache failed"
        );
        return Err(ActionError::SendOutcomeUnknown);
    }
    Ok(())
}
