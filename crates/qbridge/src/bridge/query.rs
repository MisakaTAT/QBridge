//! 本地查询与账号信息类动作。

use crate::{
    bridge::{Bridge, message_cache},
    error::{ActionError, NotFoundKind},
    store::{IdentityKind, profile::PrivateProfileUpdate},
};
use qbridge_ob11::{
    MessageFormat,
    action::{GetStrangerInfo, MessageRef},
};
use serde_json::{Value, json};

pub async fn get_msg(bridge: &Bridge, request: MessageRef, now: i64) -> Result<Value, ActionError> {
    let mut event = message_cache::read(bridge, request.message_id, now)
        .await?
        .event
        .to_value(MessageFormat::Array);
    if let Value::Object(object) = &mut event {
        object.insert("real_id".into(), Value::from(request.message_id));
        object.insert(
            "group".into(),
            Value::Bool(object.get("message_type").and_then(Value::as_str) == Some("group")),
        );
        if let Some(qq) = object.get_mut("qq").and_then(Value::as_object_mut) {
            qq.insert("local_cache".into(), Value::Bool(true));
        }
    }
    Ok(event)
}

pub async fn delete_msg(bridge: &Bridge, request: MessageRef) -> Result<Value, ActionError> {
    let target = bridge
        .store
        .messages()
        .recall_target(request.message_id)
        .await?;
    recall(bridge, request.message_id, target).await
}

pub(super) async fn recall(
    bridge: &Bridge,
    message_id: i32,
    target: crate::store::RecallTarget,
) -> Result<Value, ActionError> {
    if target.inbound && !matches!(target.peer, qbridge_qq::Peer::Group(_)) {
        return Err(ActionError::NotOwned);
    }
    match &target.peer {
        qbridge_qq::Peer::Group(group) => {
            bridge
                .qq
                .recall_group(group, &target.official_id, true)
                .await?;
        }
        qbridge_qq::Peer::User(_) => {
            bridge.qq.recall(&target.peer, &target.official_id).await?;
        }
    }
    if let Err(error) = bridge.store.messages().remove_recalled(message_id).await {
        tracing::warn!(
            message_id,
            reason = %error,
            "QQ recalled a message but local cache cleanup failed"
        );
    }
    Ok(Value::Null)
}

pub async fn get_image(bridge: &Bridge, file: &str, now: i64) -> Result<Value, ActionError> {
    let url = bridge
        .store
        .messages()
        .image_url(file, now)
        .await?
        .ok_or(ActionError::NotFound(NotFoundKind::MediaNotFound))?;
    Ok(json!({"file": url, "url": url, "local_cache": true}))
}

pub async fn login_info(bridge: &Bridge) -> Result<Value, ActionError> {
    if !bridge.state.has_profile()
        && let Err(error) = bridge.sync_bot_profile().await
    {
        tracing::debug!(reason = %error.log_detail(), "cannot fetch bot profile from /users/@me");
    }
    Ok(json!({
        "user_id": bridge.self_id,
        "nickname": bridge.state.nickname().await
    }))
}

pub async fn stranger_info(
    bridge: &Bridge,
    request: GetStrangerInfo,
    now: i64,
) -> Result<Value, ActionError> {
    let openid = bridge
        .store
        .identities()
        .openid(IdentityKind::User, request.user_id)
        .await?
        .ok_or(ActionError::NotFound(NotFoundKind::UnknownTarget))?;
    let user = qbridge_qq::UserOpenId::new(openid)
        .map_err(|_| ActionError::NotFound(NotFoundKind::UnknownTarget))?;
    let cached = if request.no_cache {
        None
    } else {
        bridge.store.profiles().private_nickname(&user, now).await?
    };
    let (user_id, nickname) = match cached {
        Some(profile) => profile,
        None => {
            let query = bridge
                .store
                .profiles()
                .start_profile_query(qbridge_qq::Peer::User(user.clone()))
                .await?;
            let info = bridge.qq.user_info(&user).await?;
            let update = PrivateProfileUpdate {
                nickname: info.display_name().map(str::to_owned),
                avatar_url: info.avatar,
                union_openid: info.union_openid,
                allow_proactive_msg: info.allow_proactive_msg,
                ..PrivateProfileUpdate::default()
            };
            bridge
                .store
                .profiles()
                .finish_private_query(query, update, bridge.cache.profile_ttl_secs)
                .await?
        }
    };
    Ok(json!({"user_id": user_id, "nickname": nickname, "sex": "unknown", "age": 0}))
}

pub fn status(bridge: &Bridge) -> Result<Value, ActionError> {
    let online = bridge.state.online();
    Ok(json!({
        "online": online,
        "good": online,
        "identity": bridge.store.identity_stats(),
    }))
}

pub fn version() -> Result<Value, ActionError> {
    Ok(json!({
        "app_name": "qbridge",
        "app_version": crate::VERSION,
        "protocol_version": "v11"
    }))
}

pub async fn clean_cache(bridge: &Bridge, now: i64) -> Result<Value, ActionError> {
    bridge.store.clean_expired(now).await?;
    bridge.clean_expired_streams(now).await;
    Ok(Value::Null)
}
