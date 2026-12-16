//! QQ 事件类型。
//!
//! 按事件名 `t` 反序列化为具体类型；无法识别的 `t` 或解析失败的 `d`
//! 降级为 [`Dispatch::Unknown`]，事件流不中断。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// 一条 QQ 事件。`id` 是 Webhook 的事件 ID。
#[derive(Debug, Clone, PartialEq)]
pub struct Envelope {
    pub id: Option<String>,
    pub dispatch: Dispatch,
    /// 消息事件未经类型转换的 QQ `d`，保留上游的字段和值类型。
    pub raw_message: Option<Value>,
}

impl Envelope {
    /// 从 Webhook/`op=0` 的完整 JSON 构造。缺少 `t` 时返回 `None`。
    pub fn from_json(mut value: Value) -> Option<Self> {
        let map = value.as_object_mut()?;
        let event_type = match map.remove("t")? {
            Value::String(event_type) => event_type,
            _ => return None,
        };
        let id = match map.remove("id") {
            Some(Value::String(id)) => Some(id),
            _ => None,
        };
        let data = map.remove("d").unwrap_or(Value::Null);
        Some(Self::parse(id, &event_type, data))
    }

    pub fn parse(id: Option<String>, event_type: &str, data: Value) -> Self {
        let is_message = matches!(
            event_type,
            "C2C_MESSAGE_CREATE" | "GROUP_AT_MESSAGE_CREATE" | "GROUP_MESSAGE_CREATE"
        );
        if let Some(dispatch) = Dispatch::try_parse_typed(event_type, &data) {
            return Self {
                id,
                dispatch,
                raw_message: is_message.then_some(data),
            };
        }
        let raw_message = is_message.then(|| data.clone());
        Self {
            id,
            dispatch: Dispatch::Unknown {
                t: event_type.to_owned(),
                d: data,
            },
            raw_message,
        }
    }
}

/// QQ 机器人订阅的事件。
#[derive(Debug, Clone, PartialEq)]
pub enum Dispatch {
    C2cMessage(C2cMessage),
    GroupAtMessage(GroupMessage),
    GroupMessage(GroupMessage),
    FriendAdd(UserEvent),
    FriendDel(UserEvent),
    GroupAddRobot(GroupRobotEvent),
    GroupDelRobot(GroupRobotEvent),
    GroupMsgReceive(GroupRobotEvent),
    GroupMsgReject(GroupRobotEvent),
    GroupMemberAdd(GroupMemberEvent),
    GroupMemberRemove(GroupMemberEvent),
    GroupJoinRequest(GroupJoinRequest),
    C2cMsgReceive(UserEvent),
    C2cMsgReject(UserEvent),
    Interaction(Interaction),
    /// 未登记的事件名或解析失败的事件体。`READY` 也走这里，由上层读取机器人昵称。
    Unknown {
        t: String,
        d: Value,
    },
}

impl Dispatch {
    pub fn parse(event_type: &str, data: Value) -> Self {
        Self::try_parse_typed(event_type, &data).unwrap_or_else(|| Self::Unknown {
            t: event_type.to_owned(),
            d: data,
        })
    }

    fn try_parse_typed(event_type: &str, data: &Value) -> Option<Self> {
        macro_rules! typed {
            ($variant:ident, $ty:ty) => {
                match <$ty as Deserialize>::deserialize(data) {
                    Ok(event) => return Some(Self::$variant(event)),
                    Err(error) => {
                        tracing::warn!(
                            event_type,
                            reason = %crate::redact::text(&error.to_string()),
                            "QQ event payload does not match its type; downgrading to Unknown"
                        );
                    }
                }
            };
        }
        match event_type {
            "C2C_MESSAGE_CREATE" => typed!(C2cMessage, C2cMessage),
            "GROUP_AT_MESSAGE_CREATE" => typed!(GroupAtMessage, GroupMessage),
            "GROUP_MESSAGE_CREATE" => typed!(GroupMessage, GroupMessage),
            "FRIEND_ADD" => typed!(FriendAdd, UserEvent),
            "FRIEND_DEL" => typed!(FriendDel, UserEvent),
            "GROUP_ADD_ROBOT" => typed!(GroupAddRobot, GroupRobotEvent),
            "GROUP_DEL_ROBOT" => typed!(GroupDelRobot, GroupRobotEvent),
            "GROUP_MSG_RECEIVE" => typed!(GroupMsgReceive, GroupRobotEvent),
            "GROUP_MSG_REJECT" => typed!(GroupMsgReject, GroupRobotEvent),
            "GROUP_MEMBER_ADD" => typed!(GroupMemberAdd, GroupMemberEvent),
            "GROUP_MEMBER_REMOVE" => typed!(GroupMemberRemove, GroupMemberEvent),
            "GROUP_JOIN_REQUEST" => typed!(GroupJoinRequest, GroupJoinRequest),
            "C2C_MSG_RECEIVE" => typed!(C2cMsgReceive, UserEvent),
            "C2C_MSG_REJECT" => typed!(C2cMsgReject, UserEvent),
            "INTERACTION_CREATE" => typed!(Interaction, Interaction),
            _ => {}
        }
        tracing::debug!(event_type, "QQ event has no typed mapping");
        None
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Author {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub user_openid: Option<String>,
    #[serde(default)]
    pub member_openid: Option<String>,
    #[serde(default)]
    pub union_openid: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub nickname: Option<String>,
    #[serde(default)]
    pub member_nickname: Option<String>,
    #[serde(default)]
    pub avatar: Option<String>,
    #[serde(default)]
    pub member_role: Option<String>,
    #[serde(default)]
    pub bot: Option<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Author {
    /// 单聊发送者。
    pub fn user_openid(&self) -> Option<&str> {
        self.user_openid.as_deref()
    }

    /// 群聊发送者。
    pub fn member_openid(&self) -> Option<&str> {
        self.member_openid.as_deref()
    }

    /// 提及列表或作者中的成员 OpenID，按 `member_openid` → `id` → `user_openid` 回退。
    pub fn mention_openid(&self) -> Option<&str> {
        self.member_openid
            .as_deref()
            .filter(|id| !id.is_empty())
            .or_else(|| self.id.as_deref().filter(|id| !id.is_empty()))
            .or_else(|| self.user_openid.as_deref().filter(|id| !id.is_empty()))
    }

    /// 发送者昵称，优先使用 `username`，兼容旧载荷的 `nickname`。
    pub fn display_nickname(&self) -> Option<&str> {
        self.username
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| {
                self.nickname
                    .as_deref()
                    .filter(|name| !name.trim().is_empty())
            })
    }

    /// 群内昵称（群名片）。
    pub fn group_card(&self) -> Option<&str> {
        self.member_nickname
            .as_deref()
            .filter(|card| !card.trim().is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Attachment {
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub width: Option<u64>,
    #[serde(default)]
    pub height: Option<u64>,
    #[serde(default)]
    pub voice_wav_url: Option<String>,
    #[serde(default)]
    pub asr_refer_text: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn deserialize_timestamp<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(deserialize_opt_timestamp(deserializer)?.unwrap_or_default())
}

fn deserialize_opt_timestamp<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawTimestamp {
        String(String),
        Signed(i64),
        Unsigned(u64),
    }

    Ok(
        Option::<RawTimestamp>::deserialize(deserializer)?.map(|value| match value {
            RawTimestamp::String(text) => text,
            RawTimestamp::Signed(number) => number.to_string(),
            RawTimestamp::Unsigned(number) => number.to_string(),
        }),
    )
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct C2cMessage {
    pub id: String,
    #[serde(default)]
    pub content: String,
    #[serde(default, deserialize_with = "deserialize_timestamp")]
    pub timestamp: String,
    pub author: Author,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub message_scene: Option<Value>,
    #[serde(default)]
    pub message_type: Option<i64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupMessage {
    pub id: String,
    #[serde(default)]
    pub content: String,
    #[serde(default, deserialize_with = "deserialize_timestamp")]
    pub timestamp: String,
    pub author: Author,
    pub group_openid: String,
    #[serde(default)]
    pub union_group_openid: Option<String>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<Author>,
    #[serde(default)]
    pub message_scene: Option<Value>,
    #[serde(default)]
    pub message_type: Option<i64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserEvent {
    pub openid: String,
    #[serde(default, deserialize_with = "deserialize_opt_timestamp")]
    pub timestamp: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupRobotEvent {
    pub group_openid: String,
    #[serde(default)]
    pub union_group_openid: Option<String>,
    #[serde(default)]
    pub op_member_openid: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_timestamp")]
    pub timestamp: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Interaction {
    pub id: String,
    #[serde(rename = "type", default)]
    pub kind: Option<i64>,
    #[serde(default)]
    pub chat_type: Option<i64>,
    #[serde(default)]
    pub group_openid: Option<String>,
    #[serde(default)]
    pub group_member_openid: Option<String>,
    #[serde(default)]
    pub user_openid: Option<String>,
    #[serde(default)]
    pub button_data: Option<String>,
    #[serde(default)]
    pub button_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_timestamp")]
    pub timestamp: Option<String>,
    #[serde(default)]
    pub data: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupMemberEvent {
    pub group_openid: String,
    #[serde(default)]
    pub union_group_openid: Option<String>,
    pub member_openid: String,
    #[serde(default)]
    pub op_member_openid: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub timestamp: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupJoinRequest {
    pub group_openid: String,
    #[serde(default)]
    pub union_group_openid: Option<String>,
    pub join_request_id: String,
    pub member_openid: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub apply_at: Option<Value>,
    #[serde(default)]
    pub risk_tips: Option<String>,
    #[serde(default)]
    pub apply_source: Option<String>,
    #[serde(default)]
    pub invited_by: Option<String>,
    #[serde(default)]
    pub bot: Option<bool>,
    #[serde(default)]
    pub verify_info: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialize_opt_timestamp_accepts_string_int_and_null() {
        let from_str: UserEvent =
            serde_json::from_str(r#"{"openid":"u1","timestamp":"2026-01-01T00:00:00Z"}"#).unwrap();
        assert_eq!(from_str.timestamp.as_deref(), Some("2026-01-01T00:00:00Z"));

        let from_int: UserEvent =
            serde_json::from_str(r#"{"openid":"u1","timestamp":1700000000}"#).unwrap();
        assert_eq!(from_int.timestamp.as_deref(), Some("1700000000"));

        let from_null: UserEvent =
            serde_json::from_str(r#"{"openid":"u1","timestamp":null}"#).unwrap();
        assert_eq!(from_null.timestamp, None);

        let omitted: UserEvent = serde_json::from_str(r#"{"openid":"u1"}"#).unwrap();
        assert_eq!(omitted.timestamp, None);
    }
}
