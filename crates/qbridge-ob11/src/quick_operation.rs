//! 快速操作：把事件上下文和操作对象展开成类型化动作。
//!
//! 规则见 OB11 文档 event/message.md、event/request.md 中的“快速操作”。

use crate::{
    action::{
        Action, MessageRef, ParseError, SendMsg, SetGroupAddRequest, SetGroupBan, SetGroupKick,
        Target,
    },
    lenient::parse_uint_ref,
    message::{AtTarget, Message, Segment},
};
use serde_json::{Map, Value};

pub fn expand(
    self_id: i64,
    context: &Map<String, Value>,
    operation: &Map<String, Value>,
) -> Result<Vec<Action>, ParseError> {
    expand_with_sender_mention(self_id, context, operation, |_| true)
}

/// 用原始回复段决定是否添加自动提及。
pub fn expand_with_sender_mention(
    self_id: i64,
    context: &Map<String, Value>,
    operation: &Map<String, Value>,
    should_mention: impl FnOnce(&Message) -> bool,
) -> Result<Vec<Action>, ParseError> {
    if context
        .get("self_id")
        .is_some_and(|id| id.as_i64() != Some(self_id))
    {
        return Err(bad("context self_id does not match"));
    }
    let mut actions = Vec::new();
    match context.get("post_type").and_then(Value::as_str) {
        Some("message") => message(context, operation, should_mention, &mut actions)?,
        Some("request") => request(context, operation, &mut actions)?,
        Some("notice" | "meta_event") if operation.is_empty() => {}
        _ => return Err(bad("context does not support quick operations")),
    }
    Ok(actions)
}

fn message(
    context: &Map<String, Value>,
    operation: &Map<String, Value>,
    should_mention: impl FnOnce(&Message) -> bool,
    actions: &mut Vec<Action>,
) -> Result<(), ParseError> {
    let group = match context.get("message_type").and_then(Value::as_str) {
        Some("private") => None,
        Some("group") => Some(integer(context, "group_id")?),
        _ => return Err(bad("context requires message_type private or group")),
    };
    let user = integer(context, "user_id")?;
    let anonymous = context.get("anonymous").filter(|value| !value.is_null());
    let auto_escape = flag(operation, "auto_escape", false)?;
    let at_sender = flag(operation, "at_sender", true)?;
    let delete = flag(operation, "delete", false)?;
    let kick = flag(operation, "kick", false)?;
    let ban = flag(operation, "ban", false)?;
    if let Some(reply) = operation.get("reply") {
        let mut message = Message::from_value(reply.clone(), auto_escape)?;
        if group.is_some() && anonymous.is_none() && at_sender && should_mention(&message) {
            message.0.insert(0, Segment::At(AtTarget::User(user)));
        }
        let target = match group {
            Some(group) => Target::Group(group),
            None => Target::Private(user),
        };
        actions.push(Action::SendMsg(SendMsg {
            target,
            message,
            extra: Map::new(),
        }));
    }
    let Some(group) = group else {
        return Ok(());
    };
    if delete {
        let message_id = i32::try_from(integer(context, "message_id")?)
            .map_err(|_| bad("context requires int32 message_id"))?;
        actions.push(Action::DeleteMsg(MessageRef { message_id }));
    }
    if kick && anonymous.is_none() {
        actions.push(Action::SetGroupKick(SetGroupKick {
            group_id: group,
            user_id: user,
            reject_add_request: false,
            add_blacklist: false,
        }));
    }
    if ban {
        if anonymous.is_some() {
            return Err(ParseError::Unsupported("set_group_anonymous_ban".into()));
        }
        let duration = match operation.get("ban_duration") {
            None => 1800,
            Some(value) => parse_uint_ref(value).map_err(ParseError::BadParam)?,
        };
        actions.push(Action::SetGroupBan(SetGroupBan {
            group_id: group,
            user_id: user,
            duration,
        }));
    }
    Ok(())
}

fn request(
    context: &Map<String, Value>,
    operation: &Map<String, Value>,
    actions: &mut Vec<Action>,
) -> Result<(), ParseError> {
    let Some(approve) = operation.get("approve") else {
        return Ok(());
    };
    let Some(approve) = approve.as_bool() else {
        return Err(bad("operation approve must be boolean"));
    };
    let request_flag = context
        .get("flag")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("context requires string flag"))?;
    match context.get("request_type").and_then(Value::as_str) {
        Some("friend") => return Err(ParseError::Unsupported("set_friend_add_request".into())),
        Some("group") => {
            let sub_type = context
                .get("sub_type")
                .and_then(Value::as_str)
                .ok_or_else(|| bad("context requires string sub_type"))?;
            let reason = match operation.get("reason") {
                None => String::new(),
                Some(Value::String(text)) => text.clone(),
                Some(_) => return Err(bad("operation reason must be string")),
            };
            actions.push(Action::SetGroupAddRequest(SetGroupAddRequest {
                flag: request_flag.to_owned(),
                sub_type: sub_type.to_owned(),
                approve,
                reason,
            }));
        }
        _ => return Err(bad("context requires request_type friend or group")),
    }
    Ok(())
}

fn bad(message: &str) -> ParseError {
    ParseError::BadParam(message.to_owned())
}

fn integer(context: &Map<String, Value>, key: &str) -> Result<i64, ParseError> {
    context
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| ParseError::BadParam(format!("context requires integer {key}")))
}

fn flag(operation: &Map<String, Value>, key: &str, default: bool) -> Result<bool, ParseError> {
    match operation.get(key) {
        None => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(ParseError::BadParam(format!(
            "operation {key} must be boolean"
        ))),
    }
}
