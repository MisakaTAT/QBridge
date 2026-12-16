//! QQ 通知事件 → OB11 notice 事件。

use crate::{
    bridge::{
        Bridge,
        events::{EventError, parse_time, parse_time_value},
    },
    store::{IdentityKind, profile::GroupProfileUpdate},
};
use qbridge_ob11::{
    Event, EventKind,
    event::{GroupRequestType, NoticeEvent, RequestEvent, RequestKind},
};
use qbridge_qq::{
    GroupOpenId, MemberOpenId,
    dispatch::{GroupJoinRequest, GroupMemberEvent, GroupRobotEvent, Interaction, UserEvent},
};
use serde_json::{Map, Value};

struct NoticeSpec<'a> {
    notice_type: &'static str,
    sub_type: Option<&'static str>,
    group_id: Option<i64>,
    operator_id: Option<i64>,
    user_id: i64,
    event_type: &'static str,
    event_id: Option<&'a str>,
    data: Value,
}

pub(super) async fn translate_user_notice(
    bridge: &Bridge,
    event_id: Option<&str>,
    event: &UserEvent,
    event_type: &'static str,
    notice_type: &'static str,
    sub_type: Option<&'static str>,
) -> Result<Option<Event>, EventError> {
    let time = parse_time(event.timestamp.as_deref())?;
    let user_id = bridge
        .store
        .identities()
        .identity(IdentityKind::User, &event.openid)
        .await?;
    Ok(Some(notice_event(
        bridge,
        time,
        build_notice(NoticeSpec {
            notice_type,
            sub_type,
            group_id: None,
            operator_id: None,
            user_id,
            event_type,
            event_id,
            data: serde_json::to_value(event).unwrap_or(Value::Null),
        }),
    )))
}

pub(super) async fn translate_group_robot_notice(
    bridge: &Bridge,
    event_id: Option<&str>,
    event: &GroupRobotEvent,
    event_type: &'static str,
    notice_type: &'static str,
    sub_type: &'static str,
    user_is_self: bool,
) -> Result<Option<Event>, EventError> {
    if event_type == "GROUP_DEL_ROBOT" {
        let group =
            GroupOpenId::new(event.group_openid.as_str()).map_err(|_| "invalid group OpenID")?;
        bridge
            .store
            .profiles()
            .remove_group_profiles(group, None)
            .await?;
    }
    let time = parse_time(event.timestamp.as_deref())?;
    let group_id = bridge
        .store
        .identities()
        .identity(IdentityKind::Group, &event.group_openid)
        .await?;
    let operator_openid = event
        .op_member_openid
        .as_deref()
        .ok_or("group event omitted op_member_openid")?;
    let operator = bridge
        .store
        .identities()
        .identity(IdentityKind::User, operator_openid)
        .await?;
    Ok(Some(notice_event(
        bridge,
        time,
        build_notice(NoticeSpec {
            notice_type,
            sub_type: Some(sub_type),
            group_id: Some(group_id),
            operator_id: Some(operator),
            user_id: if user_is_self {
                bridge.self_id
            } else {
                operator
            },
            event_type,
            event_id,
            data: serde_json::to_value(event).unwrap_or(Value::Null),
        }),
    )))
}

pub(super) async fn translate_interaction(
    bridge: &Bridge,
    event_id: Option<&str>,
    event: &Interaction,
) -> Result<Option<Event>, EventError> {
    let time = parse_time(event.timestamp.as_deref())?;
    let (user_id, group_id) = match event.chat_type {
        Some(1) => {
            let group_openid = event
                .group_openid
                .as_deref()
                .ok_or("group interaction omitted group_openid")?;
            let member_openid = event
                .group_member_openid
                .as_deref()
                .ok_or("group interaction omitted group_member_openid")?;
            (
                bridge
                    .store
                    .identities()
                    .identity(IdentityKind::User, member_openid)
                    .await?,
                Some(
                    bridge
                        .store
                        .identities()
                        .identity(IdentityKind::Group, group_openid)
                        .await?,
                ),
            )
        }
        Some(2) => {
            let openid = event
                .user_openid
                .as_deref()
                .ok_or("C2C interaction omitted user_openid")?;
            (
                bridge
                    .store
                    .identities()
                    .identity(IdentityKind::User, openid)
                    .await?,
                None,
            )
        }
        _ => return Ok(None),
    };
    let mut notice = build_notice(NoticeSpec {
        notice_type: "interaction",
        sub_type: Some("button"),
        group_id,
        operator_id: Some(user_id),
        user_id,
        event_type: "INTERACTION_CREATE",
        event_id,
        data: serde_json::to_value(event).unwrap_or(Value::Null),
    });
    notice
        .extra
        .insert("interaction_id".into(), Value::String(event.id.clone()));
    Ok(Some(notice_event(bridge, time, notice)))
}

pub(super) fn notice_event(bridge: &Bridge, time: i64, notice: NoticeEvent) -> Event {
    Event {
        time,
        self_id: bridge.self_id,
        kind: EventKind::Notice(notice),
    }
}

fn qq_extra(event_type: &str, event_id: Option<&str>, data: Value) -> Value {
    let mut qq = Map::new();
    qq.insert("event_type".into(), Value::String(event_type.into()));
    if let Some(event_id) = event_id {
        qq.insert("event_id".into(), Value::String(event_id.into()));
    }
    qq.insert("data".into(), data);
    Value::Object(qq)
}

fn build_notice(spec: NoticeSpec<'_>) -> NoticeEvent {
    let mut event = NoticeEvent::custom(spec.notice_type, spec.user_id);
    event.sub_type = spec.sub_type.map(str::to_owned);
    event.group_id = spec.group_id;
    event.operator_id = spec.operator_id;
    event.extra.insert(
        "qq".into(),
        qq_extra(spec.event_type, spec.event_id, spec.data),
    );
    event
}

pub(super) async fn translate_group_member(
    bridge: &Bridge,
    event_id: Option<&str>,
    event: &GroupMemberEvent,
    event_type: &'static str,
    added: bool,
) -> Result<Option<Event>, EventError> {
    let event_time = parse_time_value(event.timestamp.as_ref()).ok();
    let time = event_time.unwrap_or_else(|| bridge.store.now());
    let group =
        GroupOpenId::new(event.group_openid.as_str()).map_err(|_| "invalid group OpenID")?;
    let member =
        MemberOpenId::new(event.member_openid.as_str()).map_err(|_| "invalid member OpenID")?;
    if added {
        let update = GroupProfileUpdate {
            nickname: event.username.clone(),
            join_time: event_time,
            ..GroupProfileUpdate::default()
        };
        bridge
            .store
            .profiles()
            .observe_group(
                group,
                vec![(member, update)],
                bridge.cache.profile_ttl_secs,
                time,
            )
            .await?;
    } else {
        bridge
            .store
            .profiles()
            .remove_group_profiles(group, Some(member))
            .await?;
    }
    let group_id = bridge
        .store
        .identities()
        .identity(IdentityKind::Group, &event.group_openid)
        .await?;
    let user_id = bridge
        .store
        .identities()
        .identity(IdentityKind::User, &event.member_openid)
        .await?;
    let operator = match event.op_member_openid.as_deref() {
        Some(openid) if openid != event.member_openid => Some(
            bridge
                .store
                .identities()
                .identity(IdentityKind::User, openid)
                .await?,
        ),
        _ => None,
    };
    let (notice_type, sub_type) = if added {
        ("group_increase", "approve")
    } else if operator.is_some() {
        ("group_decrease", "kick")
    } else {
        ("group_decrease", "leave")
    };
    Ok(Some(notice_event(
        bridge,
        time,
        build_notice(NoticeSpec {
            notice_type,
            sub_type: Some(sub_type),
            group_id: Some(group_id),
            operator_id: operator,
            user_id,
            event_type,
            event_id,
            data: serde_json::to_value(event).unwrap_or(Value::Null),
        }),
    )))
}

pub(super) async fn translate_group_join_request(
    bridge: &Bridge,
    event_id: Option<&str>,
    event: &GroupJoinRequest,
) -> Result<Option<Event>, EventError> {
    let time = parse_time_value(event.apply_at.as_ref()).unwrap_or_else(|_| bridge.store.now());
    let group_id = bridge
        .store
        .identities()
        .identity(IdentityKind::Group, &event.group_openid)
        .await?;
    let user_id = bridge
        .store
        .identities()
        .identity(IdentityKind::User, &event.member_openid)
        .await?;
    let flag = crate::bridge::group::join_flag(group_id, user_id, &event.join_request_id);
    let mut request = RequestEvent {
        kind: RequestKind::Group {
            sub_type: GroupRequestType::Add,
            group_id,
        },
        user_id,
        comment: event.risk_tips.clone().unwrap_or_default(),
        flag,
        extra: Map::new(),
    };
    request.extra.insert(
        "qq".into(),
        qq_extra(
            "GROUP_JOIN_REQUEST",
            event_id,
            serde_json::to_value(event).unwrap_or(Value::Null),
        ),
    );
    Ok(Some(Event {
        time,
        self_id: bridge.self_id,
        kind: EventKind::Request(request),
    }))
}
