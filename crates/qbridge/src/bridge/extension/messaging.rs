//! 消息与互动类扩展动作：合并转发、定向群发、唤醒消息、群消息撤回与互动回应。

use super::integer;
use crate::{
    bridge::{Bridge, query, send},
    error::ActionError,
    store::IdentityKind,
};
use qbridge_ob11::{Action, Message, Segment, Target, action::SendMsg};
use serde::{Deserialize, Deserializer, de::Error as _};
use serde_json::{Map, Value};

#[derive(Deserialize)]
struct Interaction {
    interaction_id: String,
    code: u8,
}

#[derive(Deserialize)]
struct Recall {
    #[serde(deserialize_with = "recall_message_id")]
    message_id: i32,
    #[serde(default, deserialize_with = "recall_group_id")]
    group_id: Option<i64>,
}

fn recall_message_id<'de, D: Deserializer<'de>>(input: D) -> Result<i32, D::Error> {
    let value = Value::deserialize(input)?;
    let id = super::integer_field(&value, "message_id").map_err(D::Error::custom)?;
    i32::try_from(id)
        .map_err(|error| D::Error::custom(format!("message_id must be an int32: {error}")))
}

fn recall_group_id<'de, D: Deserializer<'de>>(input: D) -> Result<Option<i64>, D::Error> {
    let value = Value::deserialize(input)?;
    if value.is_null() {
        return Ok(None);
    }
    super::integer_field(&value, "group_id")
        .map(Some)
        .map_err(D::Error::custom)
}

pub(super) async fn forward(
    bridge: &Bridge,
    name: &str,
    mut params: Map<String, Value>,
    now: i64,
) -> Result<Value, ActionError> {
    let target = match name {
        "send_private_forward_msg" => Target::Private(integer(&params, "user_id")?),
        "send_group_forward_msg" => Target::Group(integer(&params, "group_id")?),
        _ => match params.get("message_type").and_then(Value::as_str) {
            Some("group") => Target::Group(integer(&params, "group_id")?),
            Some("private") => Target::Private(integer(&params, "user_id")?),
            Some(_) => {
                return Err(ActionError::BadParam(
                    "message_type must be private or group".into(),
                ));
            }
            None if params.contains_key("group_id") => Target::Group(integer(&params, "group_id")?),
            None => Target::Private(integer(&params, "user_id")?),
        },
    };
    let messages = params
        .remove("messages")
        .ok_or_else(|| ActionError::BadParam("messages is required".into()))?;
    let Value::Array(items) = messages else {
        return Err(ActionError::BadParam(
            "messages must be a node array".into(),
        ));
    };
    if items.is_empty() {
        return Err(ActionError::BadParam(
            "messages must contain at least one node".into(),
        ));
    }
    let items = items
        .into_iter()
        .map(|item| match item {
            Value::Object(object) if object.contains_key("type") => Ok(Value::Object(object)),
            Value::Object(object) => Ok(serde_json::json!({"type": "node", "data": object})),
            _ => Err(ActionError::BadParam(
                "messages entries must be node objects".into(),
            )),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let message = Message::from_value(Value::Array(items), false)
        .map_err(|error| ActionError::BadParam(error.to_string()))?;
    params.remove("message_type");
    params.remove("user_id");
    params.remove("group_id");
    send::send(
        bridge,
        SendMsg {
            target,
            message,
            extra: params,
        },
        now,
    )
    .await
}

pub(super) async fn put_interaction(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    params
        .get("interaction_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ActionError::BadParam("interaction_id is required".into()))?;
    let request: Interaction = serde_json::from_value(Value::Object(params))
        .map_err(|_| ActionError::BadParam("code must be an integer from 0 to 255".into()))?;
    bridge
        .qq
        .ack_interaction(&request.interaction_id, request.code)
        .await?;
    Ok(Value::Null)
}

pub(super) async fn send_to_group(
    bridge: &Bridge,
    params: Map<String, Value>,
    now: i64,
) -> Result<Value, ActionError> {
    let Action::SendMsg(request) = Action::parse("send_group_msg", params)? else {
        return Err(ActionError::BadParam(
            "invalid send_to_group parameters".into(),
        ));
    };
    send::send(bridge, request, now).await
}

pub(super) async fn send_private_msg_wakeup(
    bridge: &Bridge,
    params: Map<String, Value>,
    now: i64,
) -> Result<Value, ActionError> {
    let Action::SendMsg(mut request) = Action::parse("send_private_msg", params)? else {
        return Err(ActionError::BadParam(
            "invalid send_private_msg_wakeup parameters".into(),
        ));
    };
    let has_wakeup = request
        .message
        .0
        .iter()
        .any(|segment| matches!(segment, Segment::Other { kind, .. } if kind == "wakeup"));
    if !has_wakeup {
        request.message.0.push(Segment::Other {
            kind: "wakeup".into(),
            data: Map::new(),
        });
    }
    send::send(bridge, request, now).await
}

pub(super) async fn delete_group_msg(
    bridge: &Bridge,
    params: Map<String, Value>,
) -> Result<Value, ActionError> {
    if !params.contains_key("message_id") {
        return Err(ActionError::BadParam("message_id is required".into()));
    }
    let Recall {
        message_id,
        group_id: expected_group,
    } = serde_json::from_value(Value::Object(params))
        .map_err(|error| ActionError::BadParam(error.to_string()))?;
    let target = bridge.store.messages().recall_target(message_id).await?;
    let qbridge_qq::Peer::Group(group) = &target.peer else {
        return Err(ActionError::BadParam(
            "delete_group_msg only supports group messages".into(),
        ));
    };
    if let Some(expected) = expected_group
        && bridge
            .store
            .identities()
            .openid(IdentityKind::Group, expected)
            .await?
            .as_deref()
            != Some(group.as_str())
    {
        return Err(ActionError::BadParam(
            "message does not belong to the target group".into(),
        ));
    }
    query::recall(bridge, message_id, target).await
}
