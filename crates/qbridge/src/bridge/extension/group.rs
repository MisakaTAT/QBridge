//! 群管理、关系列表与入群审批策略扩展动作。

use super::{integer, optional_u32, user_ids};
use crate::{
    bridge::{
        Bridge,
        group::{group_openid, join_flag, member_openid},
    },
    error::{ActionError, NotFoundKind},
    store::IdentityKind,
};
use futures_util::{StreamExt, TryStreamExt, stream};
use serde_json::{Map, Value};

pub(super) async fn join_request_list(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let group_id = integer(&params, "group_id")?;
    let group = group_openid(bridge, group_id).await?;
    let mut page = bridge
        .qq
        .join_requests(
            &group,
            params.get("cursor").and_then(Value::as_str),
            optional_u32(&params, "limit")?,
        )
        .await?;
    let items = page
        .get_mut("list")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| qbridge_qq::Error::decode("join request response requires a list array"))?;
    for item in &mut *items {
        let openid = response_member_openid(item)?;
        let request_id = item
            .get("join_request_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| qbridge_qq::Error::decode("join request requires join_request_id"))?;
        let user_id = bridge
            .store
            .identities()
            .identity(IdentityKind::User, openid.as_str())
            .await?;
        item["flag"] = join_flag(group_id, user_id, request_id).into();
        item["group_id"] = group_id.into();
        item["user_id"] = user_id.into();
    }
    let requests = items.clone();
    page["join_requests"] = Value::Array(requests);
    Ok(page)
}

pub(super) async fn bot_state(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let group_id = integer(&params, "group_id")?;
    let group = group_openid(bridge, group_id).await?;
    let mut state = bridge.qq.bot_group_state(&group).await?;
    state["group_id"] = group_id.into();
    Ok(state)
}

pub(super) async fn member_blacklist(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let group_id = integer(&params, "group_id")?;
    let group = group_openid(bridge, group_id).await?;
    let mut page = bridge
        .qq
        .group_blacklist(
            &group,
            params.get("cursor").and_then(Value::as_str),
            optional_u32(&params, "limit")?,
        )
        .await?;
    let users = page
        .get_mut("users")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| qbridge_qq::Error::decode("blacklist response requires a users array"))?;
    for user in users {
        let openid = response_member_openid(user)?;
        user["user_id"] = bridge
            .store
            .identities()
            .identity(IdentityKind::User, openid.as_str())
            .await?
            .into();
    }
    Ok(page)
}

fn response_member_openid(item: &Value) -> Result<qbridge_qq::MemberOpenId, qbridge_qq::Error> {
    let id = item
        .get("member_openid")
        .and_then(Value::as_str)
        .ok_or_else(|| qbridge_qq::Error::decode("missing member_openid"))?;
    qbridge_qq::MemberOpenId::new(id).map_err(|error| qbridge_qq::Error::decode(error.to_string()))
}

pub(super) async fn set_member_blacklist(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let group_id = integer(&params, "group_id")?;
    let op = match params.get("op").and_then(Value::as_str) {
        Some("add") => qbridge_qq::BlacklistOp::Add,
        Some("del") => qbridge_qq::BlacklistOp::Delete,
        _ => return Err(ActionError::BadParam("op must be add or del".into())),
    };
    let ids = user_ids(&params)?;
    let group = group_openid(bridge, group_id).await?;
    let members = ids
        .into_iter()
        .map(|id| async move { member_openid(bridge, id).await })
        .collect::<Vec<_>>();
    let mut resolved = Vec::with_capacity(members.len());
    for member in members {
        resolved.push(member.await?);
    }
    Ok(bridge
        .qq
        .update_group_blacklist(&group, op, &resolved)
        .await?)
}

pub(super) async fn group_list(bridge: &Bridge) -> Result<Value, ActionError> {
    const CONCURRENT_QUERIES: usize = 4;
    let openids = bridge.store.identities().group_openids().await?;
    let groups = stream::iter(openids)
        .map(|group| async move {
            let info = match bridge.qq.group_info(&group).await {
                Ok(info) => info,
                Err(error) if error.is_group_unavailable() => return Ok(None),
                Err(error) => return Err(ActionError::from(error)),
            };
            let id = bridge
                .store
                .identities()
                .number(&qbridge_qq::Peer::Group(group))
                .await?;
            Ok(Some(serde_json::json!({
                "group_id": id,
                "group_name": info.group_name,
                "member_count": info.group_member_num.unwrap_or(0),
                "max_member_count": 0,
            })))
        })
        .buffered(CONCURRENT_QUERIES)
        .try_filter_map(|group| async { Ok(group) })
        .try_collect()
        .await?;
    Ok(Value::Array(groups))
}

pub(super) async fn friend_list(bridge: &Bridge, now: i64) -> Result<Value, ActionError> {
    let friends = bridge.store.profiles().private_friends(now).await?;
    Ok(Value::Array(
        friends
            .into_iter()
            .map(|(id, nickname)| {
                serde_json::json!({"user_id": id, "nickname": nickname, "remark": ""})
            })
            .collect(),
    ))
}

pub(super) async fn avatar(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let user_id = integer(&params, "user_id")?;
    let openid = bridge
        .store
        .identities()
        .openid(IdentityKind::User, user_id)
        .await?
        .ok_or(ActionError::NotFound(NotFoundKind::UnknownTarget))?;
    let url = bridge.qq.avatar_url(&openid);
    Ok(serde_json::json!({"user_id": user_id, "url": url, "message": url}))
}

pub(super) async fn share_link(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let callback = params.get("callback_data").and_then(Value::as_str);
    let url = bridge.qq.generate_share_link(callback).await?;
    Ok(serde_json::json!({"url": url, "callback_data": callback.unwrap_or_default()}))
}

pub(super) async fn group_ban(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let group_id = integer(&params, "group_id")?;
    let group = group_openid(bridge, group_id).await?;
    let mut response = bridge.qq.group_mute_setting(&group).await?;
    let members = response
        .get("members")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !members.is_empty() {
        let mut mapped = Vec::with_capacity(members.len());
        for mut member in members {
            if let Some(openid) = member
                .get("member_openid")
                .and_then(Value::as_str)
                .map(str::to_owned)
            {
                let user_id = bridge
                    .store
                    .identities()
                    .identity(IdentityKind::User, &openid)
                    .await?;
                if let Value::Object(object) = &mut member {
                    object.insert("user_id".into(), user_id.into());
                }
            }
            mapped.push(member);
        }
        response["members"] = Value::Array(mapped);
    }
    if let Value::Object(object) = &mut response {
        object.insert("group_id".into(), group_id.into());
    }
    Ok(response)
}

fn strategy_id(params: &Map<String, Value>) -> Result<&str, ActionError> {
    params
        .get("strategy_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ActionError::BadParam("strategy_id is required".into()))
}

async fn strategy_body(bridge: &Bridge, params: &Map<String, Value>) -> Result<Value, ActionError> {
    let mut body = params.clone();
    body.remove("strategy_id");
    let mut groups = Vec::new();
    if let Some(ids) = body.remove("group_ids") {
        let ids = ids
            .as_array()
            .ok_or_else(|| ActionError::BadParam("group_ids must be an array".into()))?;
        for id in ids {
            let id = id
                .as_i64()
                .ok_or_else(|| ActionError::BadParam("group_ids must contain integers".into()))?;
            groups.push(group_openid(bridge, id).await?);
        }
    }
    if let Some(action) = body.get_mut("group_action").and_then(Value::as_object_mut)
        && let Some(ids) = action.remove("group_ids")
    {
        let ids = ids.as_array().ok_or_else(|| {
            ActionError::BadParam("group_action.group_ids must be an array".into())
        })?;
        let mut openids = Vec::new();
        for id in ids {
            let id = id.as_i64().ok_or_else(|| {
                ActionError::BadParam("group_action.group_ids must contain integers".into())
            })?;
            openids.push(group_openid(bridge, id).await?.as_str().to_owned());
        }
        action.insert(
            "group_openids".into(),
            Value::Array(openids.into_iter().map(Value::String).collect()),
        );
    }
    if !groups.is_empty() {
        body.insert(
            "group_openids".into(),
            Value::Array(
                groups
                    .iter()
                    .map(|group| Value::String(group.as_str().to_owned()))
                    .collect(),
            ),
        );
    }
    Ok(Value::Object(body))
}

pub(super) async fn strategy_create(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let body = strategy_body(bridge, &params).await?;
    Ok(bridge.qq.join_strategy_create(&body).await?)
}

pub(super) async fn strategy_list(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    Ok(bridge
        .qq
        .join_strategy_list(
            params.get("cursor").and_then(Value::as_str),
            optional_u32(&params, "limit")?,
        )
        .await?)
}

pub(super) async fn strategy_update(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let id = strategy_id(&params)?.to_owned();
    let body = strategy_body(bridge, &params).await?;
    Ok(bridge.qq.join_strategy_update(&id, &body).await?)
}

pub(super) async fn strategy_execute(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let id = strategy_id(&params)?;
    bridge.qq.join_strategy_execute(id).await?;
    Ok(Value::Null)
}

pub(super) async fn strategy_whitelist(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let id = strategy_id(&params)?.to_owned();
    let mut body = params;
    body.remove("strategy_id");
    Ok(bridge
        .qq
        .join_strategy_whitelist(&id, &Value::Object(body))
        .await?)
}

pub(super) async fn strategy_delete(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    let id = strategy_id(&params)?;
    bridge.qq.join_strategy_delete(id).await?;
    Ok(Value::Null)
}
