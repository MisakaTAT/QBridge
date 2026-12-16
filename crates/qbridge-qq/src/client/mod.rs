//! QQ 官方 API v2 的 HTTP 客户端。
//!
//! 所有接口共用 [`Client::request`]：路径模板用于拼接 URL 和记录日志，
//! 日志中不会出现 OpenID。

mod auth;
mod group;
mod http;
mod media_image;
mod upload;

pub use media_image::MediaImageUploadError;
pub use upload::MediaHashes;

use crate::{
    error::Error,
    message::{BotProfile, MediaUpload, OutgoingMessage, SentMessage, UploadedMedia, UserInfo},
    openid::{GroupOpenId, Peer, UserOpenId},
};
use auth::CachedToken;
use http::{endpoint, network_error, pagination_query, path_segment};
use reqwest::{Client as HttpClient, Method, header::HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::Mutex;
use url::Url;

const API_BASE: &str = "https://api.bot.qq.com";
const TOKEN_URL: &str = "https://bots.qq.com/app/getAppAccessToken";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const BOT_ME: &str = "/users/@me";
const USER_INFO: &str = "/v2/users/{user_openid}/info";
const USER_MESSAGES: &str = "/v2/users/{openid}/messages";
const USER_STREAM_MESSAGES: &str = "/v2/users/{openid}/stream_messages";
const GROUP_MESSAGES: &str = "/v2/groups/{openid}/messages";
const USER_FILES: &str = "/v2/users/{openid}/files";
const GROUP_FILES: &str = "/v2/groups/{openid}/files";
const USER_RECALL: &str = "/v2/users/{openid}/messages/{message_id}";
const GROUP_RECALL: &str = "/v2/groups/{openid}/messages/{message_id}";
const GENERATE_URL_LINK: &str = "/v2/generate_url_link";
const CUSTOM_MENU: &str = "/v2/menu";
const PANELS: &str = "/v2/panels";
const PANEL: &str = "/v2/panels/{panel_id}";
const PANEL_TARGET: &str = "/v2/panels/{panel_id}/target";
const INTERACTION_ACK: &str = "/interactions/{interaction_id}";
const GATEWAY: &str = "/gateway";
const GATEWAY_BOT: &str = "/gateway/bot";

/// Gateway 订阅的 intents 位掩码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Intents(u64);

impl Intents {
    /// 群聊与单聊消息事件（`GROUP_AND_C2C_EVENT`，1<<25）。
    pub const GROUP_AND_C2C: Self = Self(1 << 25);
    /// 群成员与入群申请事件（`GROUP_MEMBER_EVENT`，1<<24）。
    pub const GROUP_MEMBER: Self = Self(1 << 24);
    /// 按钮与菜单互动事件（`INTERACTION`，1<<26）。
    pub const INTERACTION: Self = Self(1 << 26);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn bits(self) -> u64 {
        self.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn has(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for Intents {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        self.union(other)
    }
}

impl Default for Intents {
    fn default() -> Self {
        Self::GROUP_AND_C2C
            .union(Self::INTERACTION)
            .union(Self::GROUP_MEMBER)
    }
}

/// QQ 官方 API 客户端。
pub struct Client {
    http: HttpClient,
    base: Url,
    token_url: Url,
    app_id: String,
    secret: String,
    token: Mutex<Option<CachedToken>>,
}

#[derive(Deserialize)]
struct GatewayUrl {
    url: String,
}

fn default_shards() -> u32 {
    1
}

fn default_max_concurrency() -> u32 {
    1
}

/// `/gateway/bot` 返回的会话启动限额信息。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SessionStartLimit {
    #[serde(default)]
    pub total: u32,
    #[serde(default)]
    pub remaining: u32,
    #[serde(default)]
    pub reset_after: u64,
    #[serde(default = "default_max_concurrency")]
    pub max_concurrency: u32,
}

/// `/gateway/bot` 返回的带分片建议的 Gateway 信息。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GatewayBot {
    pub url: String,
    #[serde(default = "default_shards")]
    pub shards: u32,
    #[serde(default)]
    pub session_start_limit: Option<SessionStartLimit>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StreamRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_mode: Option<String>,
    pub input_state: u8,
    pub index: u32,
    pub content_type: String,
    pub content_raw: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_msg_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg_seq: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct ShareLink {
    data: ShareLinkData,
}

#[derive(Debug, Deserialize)]
struct ShareLinkData {
    url: String,
}

impl Client {
    /// 使用官方地址构造客户端。
    pub fn new(app_id: impl Into<String>, secret: impl Into<String>) -> Result<Self, Error> {
        Self::with_endpoints(app_id, secret, API_BASE, TOKEN_URL)
    }

    /// 使用指定地址构造客户端。用于本地测试或私有部署。
    pub fn with_endpoints(
        app_id: impl Into<String>,
        secret: impl Into<String>,
        api_base: &str,
        token_url: &str,
    ) -> Result<Self, Error> {
        let app_id = app_id.into();
        let secret = secret.into();
        if app_id.is_empty() || secret.is_empty() {
            return Err(Error::auth("app_id and secret are required"));
        }
        HeaderValue::from_str(&app_id)
            .map_err(|error| Error::auth(format!("invalid app_id header: {error}")))?;
        let base = endpoint(api_base)?;
        let token_url = endpoint(token_url)?;
        let http = HttpClient::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(network_error)?;
        Ok(Self {
            http,
            base,
            token_url,
            app_id,
            secret,
            token: Mutex::new(None),
        })
    }

    /// 发送消息。`to` 决定单聊或群聊。
    pub async fn send_message(
        &self,
        to: &Peer,
        body: &OutgoingMessage,
    ) -> Result<SentMessage, Error> {
        let route = match to {
            Peer::User(_) => USER_MESSAGES,
            Peer::Group(_) => GROUP_MESSAGES,
        };
        self.request_json(Method::POST, route, &[to.openid()], &[], Some(body))
            .await
    }

    /// 发送 C2C 流式消息分片。
    pub async fn send_stream(
        &self,
        user: &UserOpenId,
        body: &StreamRequest,
    ) -> Result<SentMessage, Error> {
        self.request_json(
            Method::POST,
            USER_STREAM_MESSAGES,
            &[user.as_str()],
            &[],
            Some(body),
        )
        .await
    }

    /// 上传富媒体，返回可复用的 `file_info`。
    pub async fn upload_media(
        &self,
        to: &Peer,
        body: &MediaUpload,
    ) -> Result<UploadedMedia, Error> {
        let route = match to {
            Peer::User(_) => USER_FILES,
            Peer::Group(_) => GROUP_FILES,
        };
        self.request_json(Method::POST, route, &[to.openid()], &[], Some(body))
            .await
    }

    /// 撤回机器人自己发送的消息。
    pub async fn recall(&self, to: &Peer, message_id: &str) -> Result<(), Error> {
        let message_id = path_segment(message_id, "message_id")?;
        let route = match to {
            Peer::User(_) => USER_RECALL,
            Peer::Group(_) => GROUP_RECALL,
        };
        self.request::<serde::de::IgnoredAny>(
            Method::DELETE,
            route,
            &[to.openid(), message_id],
            &[],
            None,
        )
        .await
        .map(|_| ())
    }

    /// 撤回群消息，可选择隐藏撤回提示。
    pub async fn recall_group(
        &self,
        group: &GroupOpenId,
        message_id: &str,
        hide_tip: bool,
    ) -> Result<(), Error> {
        let message_id = path_segment(message_id, "message_id")?;
        let query = if hide_tip {
            vec![("hidetip", "true")]
        } else {
            Vec::new()
        };
        self.request::<serde::de::IgnoredAny>(
            Method::DELETE,
            GROUP_RECALL,
            &[group.as_str(), message_id],
            &query,
            None,
        )
        .await
        .map(|_| ())
    }

    pub async fn generate_share_link(&self, callback_data: Option<&str>) -> Result<String, Error> {
        let body = json!({"callback_data": callback_data.unwrap_or_default()});
        let response: ShareLink = self
            .request(Method::POST, GENERATE_URL_LINK, &[], &[], Some(&body))
            .await?;
        Ok(response.data.url)
    }

    pub async fn custom_menu(&self) -> Result<Value, Error> {
        self.request(Method::GET, CUSTOM_MENU, &[], &[], None).await
    }

    pub async fn put_custom_menu(&self, body: &Value) -> Result<Value, Error> {
        self.request(Method::PUT, CUSTOM_MENU, &[], &[], Some(body))
            .await
    }

    pub async fn panels(
        &self,
        scope: &str,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Value, Error> {
        if scope.is_empty() {
            return Err(Error::invalid_input("panel scope is required"));
        }
        let mut owned = vec![("scope", scope.to_owned())];
        owned.extend(pagination_query(cursor, limit));
        let query = owned
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect::<Vec<_>>();
        self.request(Method::GET, PANELS, &[], &query, None).await
    }

    pub async fn create_panel(&self, body: &Value) -> Result<Value, Error> {
        self.request(Method::POST, PANELS, &[], &[], Some(body))
            .await
    }

    pub async fn panel(&self, id: &str) -> Result<Value, Error> {
        self.request(Method::GET, PANEL, &[id], &[], None).await
    }

    pub async fn update_panel(&self, id: &str, body: &Value) -> Result<Value, Error> {
        self.request(Method::PUT, PANEL, &[id], &[], Some(body))
            .await
    }

    pub async fn delete_panel(&self, id: &str) -> Result<(), Error> {
        self.request::<serde::de::IgnoredAny>(Method::DELETE, PANEL, &[id], &[], None)
            .await
            .map(|_| ())
    }

    pub async fn set_panel_target(&self, id: &str, body: &Value) -> Result<(), Error> {
        self.request::<serde::de::IgnoredAny>(Method::PUT, PANEL_TARGET, &[id], &[], Some(body))
            .await
            .map(|_| ())
    }

    /// QQ 官方头像直链（openid 不是 QQ 号，必须使用 qqapp 形式）。
    pub fn avatar_url(&self, openid: &str) -> String {
        format!("https://q.qlogo.cn/qqapp/{}/{openid}/640", self.app_id)
    }

    /// 查询当前机器人自身资料。
    pub async fn me(&self) -> Result<BotProfile, Error> {
        self.request(Method::GET, BOT_ME, &[], &[], None).await
    }

    /// 查询单聊用户基本信息。
    pub async fn user_info(&self, user: &UserOpenId) -> Result<UserInfo, Error> {
        self.request(Method::GET, USER_INFO, &[user.as_str()], &[], None)
            .await
    }

    /// 回应互动事件。
    pub async fn ack_interaction(&self, id: &str, code: u8) -> Result<(), Error> {
        let id = path_segment(id, "interaction_id")?;
        let body = json!({ "code": code });
        self.request::<serde::de::IgnoredAny>(Method::PUT, INTERACTION_ACK, &[id], &[], Some(&body))
            .await
            .map(|_| ())
    }

    /// 获取 Gateway WebSocket 地址。
    pub async fn gateway_url(&self) -> Result<String, Error> {
        let response: GatewayUrl = self.request_retry_cached_auth(Method::GET, GATEWAY).await?;
        if response.url.is_empty() {
            return Err(Error::decode("gateway response omitted url"));
        }
        Ok(response.url)
    }

    /// 获取带分片建议与启动限额的 Gateway 信息。
    pub async fn gateway_bot(&self) -> Result<GatewayBot, Error> {
        let response: GatewayBot = self
            .request_retry_cached_auth(Method::GET, GATEWAY_BOT)
            .await?;
        if response.url.is_empty() {
            return Err(Error::decode("gateway/bot response omitted url"));
        }
        if response.shards == 0 {
            return Err(Error::decode("gateway/bot response returned zero shards"));
        }
        Ok(response)
    }
}
