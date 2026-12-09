//! C2C 流式消息状态机与缓存更新。

use super::{GroupAction, Resolved, ResolvedBody, record, update_record};
use crate::{
    bridge::{Bridge, StreamProgress, plan::StreamState},
    error::{ActionError, UnsupportedKind},
};
use qbridge_qq::{Peer, StreamRequest};
use serde_json::{Value, json};

pub(super) async fn deliver(
    bridge: &Bridge,
    resolved: Resolved,
    group_actions: Vec<GroupAction>,
    now: i64,
) -> Result<i32, ActionError> {
    let ResolvedBody::Stream { state, text } = resolved.body else {
        unreachable!("stream delivery requires a stream body");
    };
    let peer = &resolved.peer;
    let Peer::User(user) = peer else {
        return Err(ActionError::Unsupported(
            UnsupportedKind::MessageCombination,
        ));
    };
    let user_lock = bridge.streams.lock_user(user).await;
    let _stream_guard = user_lock.lock().await;
    let (stream_msg_id, index, msg_id, msg_seq, content_raw, local_id) = match state {
        StreamState::Start => {
            if resolved.active {
                return Err(ActionError::BadParam(
                    "stream start requires a passive msg_id".into(),
                ));
            }
            let context = bridge
                .store
                .messages()
                .reserve_reply(peer, resolved.reply_inbound, now)
                .await?;
            (
                None,
                0,
                Some(context.official_id.clone()),
                Some(context.sequence),
                text,
                None,
            )
        }
        StreamState::Mid | StreamState::Finish => {
            let progress = bridge
                .streams
                .get_valid(user, now, bridge.cache.stream_ttl_secs)
                .await
                .ok_or_else(|| {
                    ActionError::BadParam("stream mid/finish without a started stream".into())
                })?;
            let content = format!("{}{}", progress.text, text);
            (
                Some(progress.id),
                progress.index + 1,
                progress.msg_id,
                progress.msg_seq,
                content,
                Some(progress.local_id),
            )
        }
    };
    let base_stream_id = stream_msg_id.clone();
    let request = StreamRequest {
        input_mode: (state == StreamState::Start).then(|| "replace".into()),
        input_state: if state == StreamState::Finish { 10 } else { 1 },
        index,
        content_type: "text".into(),
        content_raw: content_raw.clone(),
        stream_msg_id,
        msg_id,
        msg_seq,
    };
    for action in group_actions {
        action.execute(bridge).await?;
    }
    let sent = bridge.qq.send_stream(user, &request).await?;
    let resolved_stream_id = if !sent.id.is_empty() {
        sent.id.clone()
    } else if let Some(existing) = base_stream_id.clone() {
        existing
    } else {
        return Err(ActionError::SendOutcomeUnknown);
    };
    let stream_message = stream_cache_message(&content_raw);
    let (local_id, cached) = match local_id {
        Some(local_id) => {
            let cached = update_record(bridge, local_id, &sent, &stream_message, now).await;
            (local_id, cached)
        }
        None => (
            record(bridge, peer, &sent, &stream_message, now).await?,
            Ok(()),
        ),
    };
    if state == StreamState::Finish {
        bridge.streams.remove(user).await;
    } else {
        bridge
            .streams
            .set(
                user,
                StreamProgress {
                    id: base_stream_id.unwrap_or(resolved_stream_id),
                    index,
                    msg_id: request.msg_id,
                    msg_seq: request.msg_seq,
                    text: content_raw,
                    local_id,
                    updated_at: now,
                },
            )
            .await;
    }
    cached.map(|()| local_id)
}

fn stream_cache_message(text: &str) -> Value {
    if text.is_empty() {
        json!([])
    } else {
        json!([{"type":"text", "data":{"text":text}}])
    }
}
