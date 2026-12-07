//! `[CQ:set_group,...]` 扩展动作码执行逻辑。

use crate::{
    bridge::{Bridge, group},
    error::ActionError,
};
use qbridge_ob11::Target;
use serde_json::{Map, Value};

pub(super) async fn run(
    bridge: &Bridge,
    target: Target,
    data: &Map<String, Value>,
    now: i64,
) -> Result<(), ActionError> {
    let action = data
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| ActionError::BadParam("set_group action is required".into()))?;
    let group_id = match target {
        Target::Group(id) if !data.contains_key("group_id") => id,
        _ => integer_param(data, "group_id")?,
    };
    match action {
        "ban" => {
            let duration = match data.get("duration") {
                None => 0,
                Some(value) => qbridge_ob11::lenient::uint(value).map_err(|error| {
                    ActionError::BadParam(format!("set_group duration: {error}"))
                })?,
            };
            group::ban(
                bridge,
                qbridge_ob11::action::SetGroupBan {
                    group_id,
                    user_id: integer_param(data, "user_id")?,
                    duration,
                },
                now,
            )
            .await
            .map(|_| ())
        }
        "kick" => {
            let ids = parse_user_ids(data)?;
            let add_blacklist = bool_param(data, "add_blacklist")?;
            let group_openid = group::group_openid(bridge, group_id).await?;
            let mut members = Vec::with_capacity(ids.len());
            for id in ids {
                members.push(group::member_openid(bridge, id).await?);
            }
            bridge
                .qq
                .remove_group_members(&group_openid, &members, add_blacklist)
                .await?;
            Ok(())
        }
        "blacklist_add" | "blacklist_del" => {
            let ids = parse_user_ids(data)?;
            let group_openid = group::group_openid(bridge, group_id).await?;
            let mut members = Vec::with_capacity(ids.len());
            for id in ids {
                members.push(group::member_openid(bridge, id).await?);
            }
            let op = if action == "blacklist_add" {
                "add"
            } else {
                "del"
            };
            Ok(bridge
                .qq
                .update_group_blacklist(&group_openid, op, &members)
                .await
                .map(|_| ())?)
        }
        "add_request" => {
            let user_id = integer_param(data, "user_id")?;
            let request_id = data
                .get("flag")
                .and_then(Value::as_str)
                .filter(|flag| !flag.is_empty())
                .ok_or_else(|| {
                    ActionError::BadParam("set_group add_request requires flag".into())
                })?;
            group::add_request(
                bridge,
                qbridge_ob11::action::SetGroupAddRequest {
                    flag: group::join_flag(group_id, user_id, request_id),
                    sub_type: "add".into(),
                    approve: bool_param(data, "approve")?,
                    reason: data
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                },
            )
            .await
            .map(|_| ())
        }
        "strategy_execute" | "strategy_delete" => {
            let strategy_id = data
                .get("strategy_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| ActionError::BadParam("strategy_id is required".into()))?;
            if action == "strategy_execute" {
                Ok(bridge.qq.join_strategy_execute(strategy_id).await?)
            } else {
                Ok(bridge.qq.join_strategy_delete(strategy_id).await?)
            }
        }
        "whole_ban" => Err(ActionError::Unsupported(
            crate::error::UnsupportedKind::Action,
        )),
        _ => Err(ActionError::BadParam(format!(
            "unknown set_group action {action}"
        ))),
    }
}

fn integer_param(data: &Map<String, Value>, key: &str) -> Result<i64, ActionError> {
    data.get(key)
        .and_then(Value::as_i64)
        .or_else(|| {
            data.get(key)
                .and_then(Value::as_str)
                .and_then(|value| value.parse().ok())
        })
        .ok_or_else(|| ActionError::BadParam(format!("set_group requires integer {key}")))
}

fn bool_param(data: &Map<String, Value>, key: &str) -> Result<bool, ActionError> {
    match data.get(key) {
        None => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(Value::String(value)) if value == "true" => Ok(true),
        Some(Value::String(value)) if value == "false" => Ok(false),
        _ => Err(ActionError::BadParam(format!(
            "set_group {key} must be boolean"
        ))),
    }
}

fn parse_user_ids(data: &Map<String, Value>) -> Result<Vec<i64>, ActionError> {
    let mut ids = Vec::new();
    if data.contains_key("user_id") {
        ids.push(integer_param(data, "user_id")?);
    }
    if let Some(text) = data.get("user_ids").and_then(Value::as_str) {
        for part in text.split(',') {
            if !part.is_empty() {
                ids.push(part.parse().map_err(|error| {
                    ActionError::BadParam(format!("user_ids must be integers: {error}"))
                })?);
            }
        }
    }
    if ids.is_empty() || ids.len() > 20 {
        return Err(ActionError::BadParam(
            "set_group requires 1 to 20 users".into(),
        ));
    }
    Ok(ids)
}
