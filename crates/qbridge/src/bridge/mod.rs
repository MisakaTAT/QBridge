//! OB11 与 QQ 之间的转换与动作执行。

pub mod commands;
pub mod events;
pub mod extension;
pub mod forward;
pub mod group;
mod markdown;
mod markdown_image;
pub(crate) mod notices;
pub mod plan;
pub mod query;
mod remote_image;
pub mod send;

pub use commands::IdentityCommandOptions;

use crate::{
    error::{ActionError, UnsupportedKind},
    store::{SENT_CACHE_TTL, Store},
};
use qbridge_ob11::{Action, Call, Event, action::QuickOperation, quick_operation};
use qbridge_qq::{Client, Envelope};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{Mutex, RwLock};

pub struct BotState {
    online: Arc<AtomicBool>,
    nickname: RwLock<String>,
    bot_id: RwLock<Option<String>>,
    has_profile: AtomicBool,
}

impl BotState {
    pub fn new(online: Arc<AtomicBool>) -> Self {
        Self {
            online,
            nickname: RwLock::new("QQ Official Bot".into()),
            bot_id: RwLock::new(None),
            has_profile: AtomicBool::new(false),
        }
    }

    pub fn online(&self) -> bool {
        self.online.load(Ordering::Acquire)
    }

    pub fn online_handle(&self) -> Arc<AtomicBool> {
        self.online.clone()
    }

    pub fn has_profile(&self) -> bool {
        self.has_profile.load(Ordering::Acquire)
    }

    pub async fn nickname(&self) -> String {
        self.nickname.read().await.clone()
    }

    pub async fn set_nickname(&self, nickname: impl Into<String>) {
        *self.nickname.write().await = nickname.into();
        self.has_profile.store(true, Ordering::Release);
    }

    pub async fn bot_id(&self) -> Option<String> {
        self.bot_id.read().await.clone()
    }

    pub async fn set_bot_id(&self, id: impl Into<String>) {
        *self.bot_id.write().await = Some(id.into());
        self.has_profile.store(true, Ordering::Release);
    }
}

/// 默认入站消息本地缓存时长（秒）。
pub const DEFAULT_INBOUND_CACHE_TTL: i64 = 3600;
/// 默认群成员资料缓存时长（秒）。
pub const DEFAULT_PROFILE_CACHE_TTL: i64 = 600;
/// 默认单聊流式消息会话空闲超时（秒）。
pub const DEFAULT_STREAM_SESSION_TTL: i64 = 300;

/// 桥接层可配置缓存与会话生命周期策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachePolicy {
    pub inbound_ttl_secs: i64,
    pub sent_ttl_secs: i64,
    pub profile_ttl_secs: i64,
    pub stream_ttl_secs: i64,
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            inbound_ttl_secs: DEFAULT_INBOUND_CACHE_TTL,
            sent_ttl_secs: SENT_CACHE_TTL,
            profile_ttl_secs: DEFAULT_PROFILE_CACHE_TTL,
            stream_ttl_secs: DEFAULT_STREAM_SESSION_TTL,
        }
    }
}

pub struct Bridge {
    image_client: std::sync::OnceLock<Result<reqwest::Client, ActionError>>,
    pub(crate) qq: Arc<Client>,
    group_member_mentions: bool,
    pub(crate) store: Store,
    pub(crate) self_id: i64,
    pub(crate) state: BotState,
    pub(crate) cache: CachePolicy,
    pub(crate) streams: StreamManager,
    pub(crate) identity_commands: IdentityCommandOptions,
    pub(crate) mapping_file: Option<PathBuf>,
}

#[derive(Clone)]
pub(crate) struct StreamProgress {
    pub id: String,
    pub index: u32,
    pub msg_id: Option<String>,
    pub msg_seq: Option<u32>,
    pub text: String,
    pub local_id: i32,
    pub updated_at: i64,
}

#[derive(Default)]
pub(crate) struct StreamManager {
    sessions: Mutex<HashMap<i64, StreamProgress>>,
    locks: Mutex<HashMap<i64, Arc<Mutex<()>>>>,
}

impl StreamManager {
    pub(crate) async fn lock_user(&self, user_id: i64) -> Arc<Mutex<()>> {
        let mut locks = self.locks.lock().await;
        locks
            .entry(user_id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub(crate) async fn get_valid(
        &self,
        user_id: i64,
        now: i64,
        ttl_secs: i64,
    ) -> Option<StreamProgress> {
        let mut sessions = self.sessions.lock().await;
        let progress = sessions.get(&user_id)?;
        if now.saturating_sub(progress.updated_at) >= ttl_secs {
            sessions.remove(&user_id);
            return None;
        }
        Some(progress.clone())
    }

    pub(crate) async fn set(&self, user_id: i64, progress: StreamProgress) {
        self.sessions.lock().await.insert(user_id, progress);
    }

    pub(crate) async fn remove(&self, user_id: i64) {
        self.sessions.lock().await.remove(&user_id);
    }

    pub(crate) async fn clean_expired(&self, now: i64, ttl_secs: i64) -> usize {
        let mut sessions = self.sessions.lock().await;
        let before = sessions.len();
        sessions.retain(|_, progress| now.saturating_sub(progress.updated_at) < ttl_secs);
        let removed = before - sessions.len();
        let mut locks = self.locks.lock().await;
        locks.retain(|user, lock| sessions.contains_key(user) || Arc::strong_count(lock) > 1);
        removed
    }
}

impl Bridge {
    pub fn new(qq: Arc<Client>, store: Store, self_id: i64, online: Arc<AtomicBool>) -> Self {
        Self::with_cache(qq, store, self_id, online, CachePolicy::default())
    }

    pub fn with_cache(
        qq: Arc<Client>,
        store: Store,
        self_id: i64,
        online: Arc<AtomicBool>,
        cache: CachePolicy,
    ) -> Self {
        Self {
            qq,
            group_member_mentions: true,
            image_client: Default::default(),
            store,
            self_id,
            state: BotState::new(online),
            cache,
            streams: StreamManager::default(),
            identity_commands: IdentityCommandOptions::default(),
            mapping_file: None,
        }
    }

    /// 使用指定的网络地址解析图片服务域名。
    pub fn with_image_host(mut self, host: &str, address: std::net::SocketAddr) -> Self {
        let client = remote_image::client_builder(None)
            .resolve(host, address)
            .build()
            .map_err(qbridge_qq::diagnostics::http)
            .map_err(ActionError::BadParam);
        self.image_client = client.into();
        self
    }

    pub(crate) fn with_image_proxy(mut self, proxy: Option<reqwest::Proxy>) -> Self {
        if let Some(proxy) = proxy {
            self.image_client = remote_image::client_builder(Some(proxy))
                .build()
                .map_err(qbridge_qq::diagnostics::http)
                .map_err(ActionError::BadParam)
                .into();
        }
        self
    }

    fn image_http(&self) -> Result<reqwest::Client, ActionError> {
        self.image_client
            .get_or_init(|| {
                remote_image::client_builder(None)
                    .build()
                    .map_err(qbridge_qq::diagnostics::http)
                    .map_err(ActionError::BadParam)
            })
            .clone()
    }

    pub fn with_group_member_mentions(mut self, enabled: bool) -> Self {
        self.group_member_mentions = enabled;
        self
    }

    /// 配置内置身份映射指令与独立持久化映射文件路径。
    pub fn with_identity_commands(
        mut self,
        options: IdentityCommandOptions,
        mapping_file: Option<PathBuf>,
    ) -> Self {
        self.identity_commands = options;
        self.mapping_file = mapping_file;
        self
    }

    /// 清理超时的单聊流式消息会话，返回清理条数。
    pub async fn clean_expired_streams(&self, now: i64) -> usize {
        self.streams
            .clean_expired(now, self.cache.stream_ttl_secs)
            .await
    }

    pub fn self_id(&self) -> i64 {
        self.self_id
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn state(&self) -> &BotState {
        &self.state
    }

    /// 主动拉取机器人自身资料并更新本地状态（Webhook 模式下用于补齐昵称与自身 ID）。
    pub async fn sync_bot_profile(&self) -> Result<qbridge_qq::BotProfile, ActionError> {
        let profile = self.qq.me().await?;
        if !profile.username.is_empty() {
            self.state.set_nickname(profile.username.clone()).await;
        }
        if !profile.id.is_empty() {
            self.state.set_bot_id(profile.id.clone()).await;
        }
        Ok(profile)
    }

    pub async fn execute(&self, action: Action) -> Result<Value, ActionError> {
        match action {
            Action::HandleQuickOperation(operation) => self.quick_operation(operation).await,
            other => self.execute_action(other).await,
        }
    }

    async fn execute_action(&self, action: Action) -> Result<Value, ActionError> {
        let now = unix_now();
        match action {
            Action::SendMsg(request) => send::send(self, request, now).await,
            Action::DeleteMsg(request) => query::delete_msg(self, request).await,
            Action::GetMsg(request) => query::get_msg(self, request, now).await,
            Action::GetImage(request) => query::get_image(self, &request.file, now).await,
            Action::GetGroupInfo(request) => group::info(self, request).await,
            Action::GetGroupMemberInfo(request) => group::member(self, request).await,
            Action::GetGroupMemberList(request) => group::members(self, request).await,
            Action::GetStrangerInfo(request) => query::stranger_info(self, request, now).await,
            Action::SetGroupBan(request) => group::ban(self, request, now).await,
            Action::SetGroupKick(request) => group::kick(self, request).await,
            Action::SetGroupAddRequest(request) => group::add_request(self, request).await,
            Action::GetLoginInfo => query::login_info(self).await,
            Action::GetGroupList => {
                extension::execute(self, "get_group_list", Map::new(), now).await
            }
            Action::GetFriendList => {
                extension::execute(self, "get_friend_list", Map::new(), now).await
            }
            Action::GetOnlineClients => Err(ActionError::Unsupported(UnsupportedKind::Action)),
            Action::GetStatus => query::status(self),
            Action::GetVersionInfo => query::version(),
            Action::CanSendImage | Action::CanSendRecord => Ok(json!({"yes": true})),
            Action::CleanCache => query::clean_cache(self, now).await,
            Action::Extension { name, params } => {
                extension::execute(self, &name, params, now).await
            }
            Action::SetRestart(_) | Action::HandleQuickOperation(_) => {
                Err(ActionError::Unsupported(UnsupportedKind::Action))
            }
        }
    }

    async fn quick_operation(&self, operation: QuickOperation) -> Result<Value, ActionError> {
        let expanded =
            quick_operation::expand(self.self_id, &operation.context, &operation.operation)?;
        let mut calls = Vec::with_capacity(expanded.len());
        for (name, params) in expanded {
            calls.push(Call::parse(name, params)?);
        }
        for call in calls {
            self.execute_action(call.action).await?;
        }
        Ok(Value::Null)
    }

    pub async fn translate(&self, envelope: Envelope) -> Option<Event> {
        events::translate(self, envelope).await
    }
}

pub(crate) fn unix_now() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
