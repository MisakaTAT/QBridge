//! 非标准扩展动作：按业务域分发至消息、群管/策略与平台配置子模块。

mod group;
mod messaging;
mod platform;

use crate::{bridge::Bridge, error::ActionError};
use serde_json::{Map, Value};

pub async fn execute(
    bridge: &Bridge,
    name: &str,
    params: Map<String, Value>,
    now: i64,
) -> Result<Value, ActionError> {
    match name {
        "send_private_forward_msg" | "send_group_forward_msg" | "send_forward_msg" => {
            messaging::forward(bridge, name, params, now).await
        }
        "send_to_group" => messaging::send_to_group(bridge, params, now).await,
        "send_private_msg_wakeup" => messaging::send_private_msg_wakeup(bridge, params, now).await,
        "delete_group_msg" => messaging::delete_group_msg(bridge, params).await,
        "put_interaction" => messaging::put_interaction(bridge, params).await,
        "get_group_ban" => group::group_ban(bridge, params).await,
        "get_group_join_request_list" => group::join_request_list(bridge, params).await,
        "get_group_bot_state" => group::bot_state(bridge, params).await,
        "get_group_member_blacklist" => group::member_blacklist(bridge, params).await,
        "set_group_member_blacklist" => group::set_member_blacklist(bridge, params).await,
        "get_group_list" => group::group_list(bridge).await,
        "get_friend_list" => group::friend_list(bridge, now).await,
        "get_avatar" => group::avatar(bridge, params).await,
        "get_robot_share_link" => group::share_link(bridge, params).await,
        "join_approval_strategy_create" => group::strategy_create(bridge, params).await,
        "join_approval_strategy_list" => group::strategy_list(bridge, params).await,
        "join_approval_strategy_update" => group::strategy_update(bridge, params).await,
        "join_approval_strategy_execute" => group::strategy_execute(bridge, params).await,
        "join_approval_strategy_whitelist" => group::strategy_whitelist(bridge, params).await,
        "join_approval_strategy_delete" => group::strategy_delete(bridge, params).await,
        "get_custom_menu" => bridge.qq.custom_menu().await.map_err(Into::into),
        "set_custom_menu" => platform::set_custom_menu(bridge, params).await,
        "get_panel_list" => platform::panel_list(bridge, params).await,
        "create_panel" => bridge
            .qq
            .create_panel(&Value::Object(params))
            .await
            .map_err(Into::into),
        "get_panel" => platform::panel(bridge, params).await,
        "set_panel" => platform::set_panel(bridge, params).await,
        "delete_panel" => platform::delete_panel(bridge, params).await,
        "set_panel_target" => platform::set_panel_target(bridge, params).await,
        "get_media_image_list" => platform::media_image_list(bridge, params).await,
        "upload_media_image" => platform::upload_media_image(bridge, params).await,
        "delete_media_image" => platform::delete_media_image(bridge, params).await,
        _ => Err(ActionError::UnknownAction),
    }
}

pub(super) fn optional_u32(
    params: &Map<String, Value>,
    key: &str,
) -> Result<Option<u32>, ActionError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .map(Some)
            .ok_or_else(|| ActionError::BadParam(format!("{key} must be a positive integer"))),
        Some(Value::String(text)) => text.parse().map(Some).map_err(|error| {
            ActionError::BadParam(format!("{key} must be a positive integer: {error}"))
        }),
        Some(_) => Err(ActionError::BadParam(format!(
            "{key} must be a positive integer"
        ))),
    }
}

pub(super) fn user_ids(params: &Map<String, Value>) -> Result<Vec<i64>, ActionError> {
    let mut ids = Vec::new();
    if let Some(id) = params.get("user_id") {
        ids.push(integer_value(id, "user_id")?);
    }
    if let Some(values) = params.get("user_ids") {
        let values = values
            .as_array()
            .ok_or_else(|| ActionError::BadParam("user_ids must be an array".into()))?;
        for value in values {
            ids.push(integer_value(value, "user_ids")?);
        }
    }
    if ids.is_empty() || ids.len() > 20 {
        return Err(ActionError::BadParam(
            "user_id/user_ids must contain 1 to 20 users".into(),
        ));
    }
    Ok(ids)
}

fn integer_value(value: &Value, key: &str) -> Result<i64, ActionError> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .ok_or_else(|| ActionError::BadParam(format!("{key} must contain integers"))),
        Value::String(text) => text.parse().map_err(|error| {
            ActionError::BadParam(format!("{key} must contain integers: {error}"))
        }),
        _ => Err(ActionError::BadParam(format!(
            "{key} must contain integers"
        ))),
    }
}

pub(super) fn integer(params: &Map<String, Value>, key: &str) -> Result<i64, ActionError> {
    integer_field(params.get(key).unwrap_or(&Value::Null), key).map_err(ActionError::BadParam)
}

fn integer_field(value: &Value, key: &str) -> Result<i64, String> {
    if let Value::String(text) = value
        && text.trim() != text
    {
        let error = text.parse::<i64>().unwrap_err();
        return Err(format!("{key} must be an integer: {error}"));
    }
    qbridge_ob11::lenient::int(value).map_err(|error| match value {
        Value::Number(_) => format!("{key} must be an integer"),
        Value::String(_) => format!(
            "{key} must be an integer: {}",
            error
                .to_string()
                .trim_start_matches("expected an integer: ")
        ),
        _ => format!("{key} is required"),
    })
}
