use super::{Client, http::pagination_query};
use crate::{
    error::Error,
    message::{GroupInfo, Member, MemberPage, MuteOp},
    openid::{GroupOpenId, MemberOpenId},
};
use reqwest::Method;
use serde_json::{Value, json};

const GROUP_INFO: &str = "/v2/groups/{group_openid}/info";
const GROUP_MEMBER: &str = "/v2/groups/{group_openid}/members/{member_openid}";
const GROUP_MEMBERS: &str = "/v2/groups/{group_openid}/members";
const GROUP_MUTE: &str = "/v2/groups/{group_openid}/restrict_chat_setting";
const GROUP_REMOVE_MEMBERS: &str = "/v2/groups/{group_openid}/batch_remove_members";
const GROUP_APPROVE_JOIN: &str = "/v2/groups/{group_openid}/approval_join_request/{member_openid}";
const GROUP_BOT_STATE: &str = "/v2/groups/{group_openid}/bot_state";
const GROUP_JOIN_REQUESTS: &str = "/v2/groups/{group_openid}/join_request_list";
const GROUP_BLACKLIST: &str = "/v2/groups/{group_openid}/member_blacklist";
const JOIN_STRATEGY: &str = "/v2/groups/join_approval_strategy";
const JOIN_STRATEGY_ITEM: &str = "/v2/groups/join_approval_strategy/{strategy_id}";
const JOIN_STRATEGY_EXECUTE: &str = "/v2/groups/join_approval_strategy/{strategy_id}/execute";
const JOIN_STRATEGY_WHITELIST: &str =
    "/v2/groups/join_approval_strategy/{strategy_id}/whitelist_users";

impl Client {
    /// 批量移除群成员，单次最多 20 个。
    pub async fn remove_group_members(
        &self,
        group: &GroupOpenId,
        members: &[MemberOpenId],
        add_to_blacklist: bool,
    ) -> Result<(), Error> {
        if members.is_empty() || members.len() > 20 {
            return Err(Error::decode(
                "remove_group_members requires 1 to 20 members",
            ));
        }
        let openids = members.iter().map(MemberOpenId::as_str).collect::<Vec<_>>();
        let body = json!({
            "member_openids": openids,
            "add_to_member_blacklist": add_to_blacklist,
        });
        self.request::<serde::de::IgnoredAny>(
            Method::POST,
            GROUP_REMOVE_MEMBERS,
            &[group.as_str()],
            &[],
            Some(&body),
        )
        .await
        .map(|_| ())
    }

    pub async fn bot_group_state(&self, group: &GroupOpenId) -> Result<Value, Error> {
        self.request(Method::GET, GROUP_BOT_STATE, &[group.as_str()], &[], None)
            .await
    }

    pub async fn join_requests(
        &self,
        group: &GroupOpenId,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Value, Error> {
        let owned = pagination_query(cursor, limit);
        let query = owned
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect::<Vec<_>>();
        self.request(
            Method::GET,
            GROUP_JOIN_REQUESTS,
            &[group.as_str()],
            &query,
            None,
        )
        .await
    }

    pub async fn group_blacklist(
        &self,
        group: &GroupOpenId,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Value, Error> {
        let owned = pagination_query(cursor, limit);
        let query = owned
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect::<Vec<_>>();
        self.request(
            Method::GET,
            GROUP_BLACKLIST,
            &[group.as_str()],
            &query,
            None,
        )
        .await
    }

    pub async fn update_group_blacklist(
        &self,
        group: &GroupOpenId,
        op: &str,
        members: &[MemberOpenId],
    ) -> Result<Value, Error> {
        if !matches!(op, "add" | "del") || members.is_empty() || members.len() > 20 {
            return Err(Error::decode(
                "blacklist op must be add/del with 1 to 20 members",
            ));
        }
        let openids = members.iter().map(MemberOpenId::as_str).collect::<Vec<_>>();
        let body = json!({"op": op, "member_openids": openids});
        self.request(
            Method::POST,
            GROUP_BLACKLIST,
            &[group.as_str()],
            &[],
            Some(&body),
        )
        .await
    }

    pub async fn join_strategy_create(&self, body: &Value) -> Result<Value, Error> {
        self.request(Method::POST, JOIN_STRATEGY, &[], &[], Some(body))
            .await
    }

    pub async fn join_strategy_list(
        &self,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Value, Error> {
        let owned = pagination_query(cursor, limit);
        let query = owned
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect::<Vec<_>>();
        self.request(Method::GET, JOIN_STRATEGY, &[], &query, None)
            .await
    }

    pub async fn join_strategy_update(&self, id: &str, body: &Value) -> Result<Value, Error> {
        self.request(Method::PATCH, JOIN_STRATEGY_ITEM, &[id], &[], Some(body))
            .await
    }

    pub async fn join_strategy_execute(&self, id: &str) -> Result<(), Error> {
        self.request::<serde::de::IgnoredAny>(
            Method::POST,
            JOIN_STRATEGY_EXECUTE,
            &[id],
            &[],
            Some(&json!({})),
        )
        .await
        .map(|_| ())
    }

    pub async fn join_strategy_whitelist(&self, id: &str, body: &Value) -> Result<Value, Error> {
        self.request(
            Method::POST,
            JOIN_STRATEGY_WHITELIST,
            &[id],
            &[],
            Some(body),
        )
        .await
    }

    pub async fn join_strategy_delete(&self, id: &str) -> Result<(), Error> {
        self.request::<serde::de::IgnoredAny>(Method::DELETE, JOIN_STRATEGY_ITEM, &[id], &[], None)
            .await
            .map(|_| ())
    }

    /// 审批入群申请。
    pub async fn approve_join_request(
        &self,
        group: &GroupOpenId,
        member: &MemberOpenId,
        join_request_id: &str,
        approve: bool,
        reason: Option<&str>,
    ) -> Result<(), Error> {
        if join_request_id.is_empty() {
            return Err(Error::decode("join_request_id is empty"));
        }
        let mut body = json!({
            "op": if approve { "approve" } else { "decline" },
            "join_request_id": join_request_id,
        });
        if !approve && let Some(reason) = reason.filter(|reason| !reason.is_empty()) {
            body["reject_reason"] = Value::String(reason.to_owned());
        }
        self.request::<serde::de::IgnoredAny>(
            Method::POST,
            GROUP_APPROVE_JOIN,
            &[group.as_str(), member.as_str()],
            &[],
            Some(&body),
        )
        .await
        .map(|_| ())
    }

    pub async fn group_info(&self, group: &GroupOpenId) -> Result<GroupInfo, Error> {
        self.request(Method::GET, GROUP_INFO, &[group.as_str()], &[], None)
            .await
    }

    pub async fn group_member(
        &self,
        group: &GroupOpenId,
        member: &MemberOpenId,
    ) -> Result<Member, Error> {
        let info: Member = self
            .request(
                Method::GET,
                GROUP_MEMBER,
                &[group.as_str(), member.as_str()],
                &[],
                None,
            )
            .await?;
        if &info.member_openid != member {
            return Err(Error::decode("QQ returned a different group member"));
        }
        Ok(info)
    }

    /// 查询一页群成员。`cursor` 为空表示第一页。
    pub async fn group_members(
        &self,
        group: &GroupOpenId,
        cursor: Option<&str>,
    ) -> Result<MemberPage, Error> {
        let mut query = Vec::new();
        if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
            query.push(("cursor", cursor));
        }
        let page: MemberPage = self
            .request(Method::GET, GROUP_MEMBERS, &[group.as_str()], &query, None)
            .await?;
        if page.members.len() > 30 {
            return Err(Error::decode(
                "QQ returned more than 30 group members in one page",
            ));
        }
        Ok(page)
    }

    /// 查询群禁言设置。
    pub async fn group_mute_setting(&self, group: &GroupOpenId) -> Result<Value, Error> {
        self.request(Method::GET, GROUP_MUTE, &[group.as_str()], &[], None)
            .await
    }

    /// 批量设置群成员禁言状态。
    pub async fn set_member_mute(&self, group: &GroupOpenId, ops: &[MuteOp]) -> Result<(), Error> {
        if ops.is_empty() {
            return Err(Error::decode("at least one mute operation is required"));
        }
        let members = serde_json::to_value(ops)
            .map_err(|error| Error::decode(format!("cannot encode mute operations: {error}")))?;
        let body = json!({ "members": members });
        self.request::<serde::de::IgnoredAny>(
            Method::POST,
            GROUP_MUTE,
            &[group.as_str()],
            &[],
            Some(&body),
        )
        .await
        .map(|_| ())
    }
}
