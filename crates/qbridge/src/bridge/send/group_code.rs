//! `[CQ:set_group,...]` 扩展动作码执行逻辑。

use crate::{
    bridge::{Bridge, QuickMessage, group},
    error::ActionError,
};
use qbridge_ob11::Target;
use qbridge_qq::{BlacklistOp, GroupOpenId, MemberOpenId, MuteOp};
use serde_json::{Map, Value};

pub(super) enum GroupAction {
    Ban(GroupOpenId, MuteOp),
    Kick(GroupOpenId, Vec<MemberOpenId>, bool),
    Blacklist(GroupOpenId, BlacklistOp, Vec<MemberOpenId>),
    AddRequest(GroupOpenId, MemberOpenId, String, bool, String),
    ExecuteStrategy(String),
    DeleteStrategy(String),
}

impl GroupAction {
    pub(super) async fn execute(self, bridge: &Bridge) -> Result<(), ActionError> {
        match self {
            Self::Ban(group, operation) => bridge.qq.set_member_mute(&group, &[operation]).await?,
            Self::Kick(group, members, add_blacklist) => {
                bridge
                    .qq
                    .remove_group_members(&group, &members, add_blacklist)
                    .await?;
            }
            Self::Blacklist(group, operation, members) => {
                bridge
                    .qq
                    .update_group_blacklist(&group, operation, &members)
                    .await?;
            }
            Self::AddRequest(group, member, id, approve, reason) => {
                bridge
                    .qq
                    .approve_join_request(
                        &group,
                        &member,
                        &id,
                        approve,
                        (!approve).then_some(reason.as_str()),
                    )
                    .await?;
            }
            Self::ExecuteStrategy(id) => bridge.qq.join_strategy_execute(&id).await?,
            Self::DeleteStrategy(id) => bridge.qq.join_strategy_delete(&id).await?,
        }
        Ok(())
    }
}

pub(super) async fn prepare(
    bridge: &Bridge,
    target: Target,
    data: &Map<String, Value>,
    now: i64,
    binding: Option<&QuickMessage>,
) -> Result<GroupAction, ActionError> {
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
            let group = bound_group(bridge, group_id, binding).await?;
            let member = bound_member(bridge, integer_param(data, "user_id")?, binding).await?;
            Ok(GroupAction::Ban(
                group,
                group::mute_operation(member, duration, now)?,
            ))
        }
        "kick" | "blacklist_add" | "blacklist_del" => {
            let ids = parse_user_ids(data)?;
            let group_openid = bound_group(bridge, group_id, binding).await?;
            let mut members = Vec::with_capacity(ids.len());
            for id in ids {
                members.push(bound_member(bridge, id, binding).await?);
            }
            if action == "kick" {
                Ok(GroupAction::Kick(
                    group_openid,
                    members,
                    bool_param(data, "add_blacklist")?,
                ))
            } else {
                let operation = if action == "blacklist_add" {
                    BlacklistOp::Add
                } else {
                    BlacklistOp::Delete
                };
                Ok(GroupAction::Blacklist(group_openid, operation, members))
            }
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
            Ok(GroupAction::AddRequest(
                bound_group(bridge, group_id, binding).await?,
                bound_member(bridge, user_id, binding).await?,
                request_id.to_owned(),
                bool_param(data, "approve")?,
                data.get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            ))
        }
        "strategy_execute" | "strategy_delete" => {
            let strategy_id = data
                .get("strategy_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| ActionError::BadParam("strategy_id is required".into()))?;
            if action == "strategy_execute" {
                Ok(GroupAction::ExecuteStrategy(strategy_id.to_owned()))
            } else {
                Ok(GroupAction::DeleteStrategy(strategy_id.to_owned()))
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

async fn bound_group(
    bridge: &Bridge,
    id: i64,
    binding: Option<&QuickMessage>,
) -> Result<GroupOpenId, ActionError> {
    if let Some(binding) = binding
        && binding.group_id == Some(id)
    {
        return binding.group_sender().map(|(group, _)| group.clone());
    }
    group::group_openid(bridge, id).await
}

async fn bound_member(
    bridge: &Bridge,
    id: i64,
    binding: Option<&QuickMessage>,
) -> Result<MemberOpenId, ActionError> {
    if let Some(binding) = binding
        && binding.user_id == id
    {
        return match &binding.peer {
            qbridge_qq::Peer::Group(_) => binding.group_sender().map(|(_, member)| member.clone()),
            qbridge_qq::Peer::User(user) => MemberOpenId::new(user.as_str())
                .map_err(|_| crate::store::Error::ReplyContextUnavailable.into()),
        };
    }
    group::member_openid(bridge, id).await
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
