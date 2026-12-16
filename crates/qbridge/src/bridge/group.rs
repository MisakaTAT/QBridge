//! 群信息、群成员与禁言动作。

use crate::{
    bridge::Bridge,
    error::{ActionError, NotFoundKind, UnsupportedKind},
    store::{
        IdentityKind,
        profile::{GroupMemberProfile, GroupProfileUpdate},
    },
};
use chrono::{DateTime, SecondsFormat};
use qbridge_ob11::action::{
    GetGroupInfo, GetGroupMemberInfo, GetGroupMemberList, SetGroupAddRequest, SetGroupBan,
    SetGroupKick,
};
use qbridge_qq::{GroupOpenId, Member, MemberOpenId, MuteOp, Peer};
use serde_json::{Value, json};
use std::collections::HashSet;

pub async fn info(bridge: &Bridge, request: GetGroupInfo) -> Result<Value, ActionError> {
    let openid = group_openid(bridge, request.group_id).await?;
    let info = bridge.qq.group_info(&openid).await?;
    let count = info.group_member_num;
    let group_id = bridge
        .store
        .identities()
        .number(&Peer::Group(openid))
        .await?;
    let mut result = json!({
        "group_id": group_id,
        "group_name": info.group_name,
        "qq": info,
    });
    if let Some(count) = count {
        result["member_count"] = Value::from(count);
    }
    Ok(result)
}

pub async fn member(bridge: &Bridge, request: GetGroupMemberInfo) -> Result<Value, ActionError> {
    let group = group_openid(bridge, request.group_id).await?;
    let member = member_openid(bridge, request.user_id).await?;
    let (query, cached) = bridge
        .store
        .profiles()
        .start_group_member_query(group.clone(), member.clone(), !request.no_cache)
        .await?;
    let cached = match cached {
        Some(row) if row.expires_at > query.started_at => return Ok(member_data(row)),
        stale => stale,
    };
    let profile = match bridge.qq.group_member(&group, &member).await {
        Ok(info) => {
            bridge
                .store
                .profiles()
                .finish_group_member_query(
                    query,
                    member_update(info),
                    bridge.cache.profile_ttl_secs,
                )
                .await?
        }
        Err(error) => bridge
            .store
            .profiles()
            .group_member_fallback(query, cached, request.no_cache)
            .await?
            .ok_or(error)?,
    };
    Ok(member_data(profile))
}

pub async fn members(bridge: &Bridge, request: GetGroupMemberList) -> Result<Value, ActionError> {
    let group = group_openid(bridge, request.group_id).await?;
    let query = bridge
        .store
        .profiles()
        .start_profile_query(Peer::Group(group.clone()))
        .await?;
    let mut updates = Vec::new();
    let mut members = HashSet::new();
    let mut cursors = HashSet::new();
    let mut cursor = None;
    let complete = loop {
        let page = match bridge.qq.group_members(&group, cursor.as_deref()).await {
            Ok(page) => page,
            Err(error) => {
                tracing::debug!(code = ?error.code(), "QQ member pagination stopped before the final page");
                break false;
            }
        };
        let next = page.next_cursor;
        if !next.is_empty() && !cursors.insert(next.clone()) {
            tracing::warn!("QQ member pagination repeated a cursor");
            break false;
        }
        for member in page.members {
            if members.insert(member.member_openid.clone()) {
                updates.push((member.member_openid.clone(), member_update(member)));
            }
        }
        if next.is_empty() {
            break true;
        }
        cursor = Some(next);
    };
    let profiles = bridge
        .store
        .profiles()
        .finish_group_members_query(query, updates, bridge.cache.profile_ttl_secs, complete)
        .await?;
    Ok(Value::Array(
        profiles.into_iter().map(member_data).collect(),
    ))
}

fn member_data(profile: GroupMemberProfile) -> Value {
    let seconds = |value: Option<i64>| value.and_then(|time| i32::try_from(time).ok()).unwrap_or(0);
    json!({
        "group_id": profile.group_id,
        "user_id": profile.user_id,
        "nickname": profile.nickname.unwrap_or_default(),
        "card": profile.card.unwrap_or_default(),
        "role": profile.role.as_deref().unwrap_or("member"),
        "join_time": seconds(profile.join_time),
        "last_sent_time": seconds(profile.last_sent_time),
        "sex": "unknown",
        "age": 0,
        "area": "",
        "level": "",
        "title": "",
        "title_expire_time": 0,
        "unfriendly": false,
        "card_changeable": false,
    })
}

fn member_update(member: Member) -> GroupProfileUpdate {
    GroupProfileUpdate {
        nickname: member
            .username
            .filter(|name| !name.trim().is_empty())
            .or(member.nickname),
        role: member.member_role,
        join_time: member
            .joined_at
            .as_deref()
            .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
            .map(|time| time.timestamp()),
        union_openid: member.union_openid,
        is_bot: member.bot,
        ..GroupProfileUpdate::default()
    }
}

pub async fn kick(bridge: &Bridge, request: SetGroupKick) -> Result<Value, ActionError> {
    let group = group_openid(bridge, request.group_id).await?;
    let member = member_openid(bridge, request.user_id).await?;
    kick_member(
        bridge,
        &group,
        &member,
        request.reject_add_request || request.add_blacklist,
    )
    .await
}

pub(super) async fn kick_member(
    bridge: &Bridge,
    group: &GroupOpenId,
    member: &MemberOpenId,
    add_blacklist: bool,
) -> Result<Value, ActionError> {
    bridge
        .qq
        .remove_group_members(group, std::slice::from_ref(member), add_blacklist)
        .await?;
    Ok(Value::Null)
}

pub async fn add_request(
    bridge: &Bridge,
    request: SetGroupAddRequest,
) -> Result<Value, ActionError> {
    if request.sub_type != "add" {
        return Err(ActionError::Unsupported(UnsupportedKind::Action));
    }
    let (group_id, user_id, join_request_id) = parse_join_flag(&request.flag).ok_or_else(|| {
        ActionError::BadParam("flag is not a QBridge group join request flag".into())
    })?;
    let group = group_openid(bridge, group_id).await?;
    let member = member_openid(bridge, user_id).await?;
    let reason = (!request.approve).then_some(request.reason.as_str());
    bridge
        .qq
        .approve_join_request(&group, &member, &join_request_id, request.approve, reason)
        .await?;
    Ok(Value::Null)
}

pub fn join_flag(group_id: i64, user_id: i64, join_request_id: &str) -> String {
    format!("qq_group:{group_id}:{user_id}:{join_request_id}")
}

fn parse_join_flag(flag: &str) -> Option<(i64, i64, String)> {
    let mut parts = flag.splitn(4, ':');
    if parts.next()? != "qq_group" {
        return None;
    }
    let group = parts.next()?.parse().ok()?;
    let user = parts.next()?.parse().ok()?;
    let join_request_id = parts.next()?.to_owned();
    if join_request_id.is_empty() {
        return None;
    }
    Some((group, user, join_request_id))
}

pub async fn ban(bridge: &Bridge, request: SetGroupBan, now: i64) -> Result<Value, ActionError> {
    let group = group_openid(bridge, request.group_id).await?;
    let member = member_openid(bridge, request.user_id).await?;
    ban_member(bridge, &group, &member, request.duration, now).await
}

pub(super) async fn ban_member(
    bridge: &Bridge,
    group: &GroupOpenId,
    member: &MemberOpenId,
    duration: u64,
    now: i64,
) -> Result<Value, ActionError> {
    let operation = mute_operation(member.clone(), duration, now)?;
    bridge.qq.set_member_mute(group, &[operation]).await?;
    Ok(Value::Null)
}

pub(super) fn mute_operation(
    member: MemberOpenId,
    duration: u64,
    now: i64,
) -> Result<MuteOp, ActionError> {
    if duration == 0 {
        Ok(MuteOp::delete(member))
    } else {
        let duration = i64::try_from(duration)
            .map_err(|error| ActionError::BadParam(format!("invalid ban duration: {error}")))?;
        let expires_at = now
            .checked_add(duration)
            .ok_or_else(|| ActionError::BadParam("invalid ban duration".into()))?;
        let expires = DateTime::from_timestamp(expires_at, 0)
            .ok_or_else(|| ActionError::BadParam("invalid ban duration".into()))?
            .to_rfc3339_opts(SecondsFormat::Secs, true);
        Ok(MuteOp::add(member, expires))
    }
}

pub(super) async fn group_openid(
    bridge: &Bridge,
    group_id: i64,
) -> Result<GroupOpenId, ActionError> {
    let openid = bridge
        .store
        .identities()
        .openid(IdentityKind::Group, group_id)
        .await?
        .ok_or(ActionError::NotFound(NotFoundKind::UnknownTarget))?;
    GroupOpenId::new(openid).map_err(|_| ActionError::NotFound(NotFoundKind::UnknownTarget))
}

pub(super) async fn member_openid(
    bridge: &Bridge,
    user_id: i64,
) -> Result<MemberOpenId, ActionError> {
    let openid = bridge
        .store
        .identities()
        .openid(IdentityKind::User, user_id)
        .await?
        .ok_or(ActionError::NotFound(NotFoundKind::UnknownTarget))?;
    MemberOpenId::new(openid).map_err(|_| ActionError::NotFound(NotFoundKind::UnknownTarget))
}
