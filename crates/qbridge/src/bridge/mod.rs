//! OB11 与 QQ 之间的转换与动作执行。

pub mod commands;
pub mod events;
pub mod extension;
mod face;
mod flight;
pub mod forward;
pub mod group;
mod local_image;
mod markdown;
mod markdown_image;
mod materials;
mod message_cache;
pub(crate) mod notices;
pub mod plan;
pub mod query;
mod remote_image;
mod rich_image;
pub mod send;

pub use commands::IdentityCommandOptions;

use crate::{
    error::{ActionError, UnsupportedKind},
    store::{SENT_CACHE_TTL, Store},
};
use qbridge_ob11::{Action, Call, Event, action::QuickOperation, quick_operation};
use qbridge_qq::{Client, Envelope, GroupOpenId, MemberOpenId, Peer, UserOpenId};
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
/// 默认远程图片 URL 缓存时长（秒）
pub const DEFAULT_IMAGE_URL_TTL: i64 = 7 * 24 * 60 * 60;
/// 默认远程图片正文内存预算（MiB）
pub const DEFAULT_IMAGE_MEMORY_BUDGET_MIB: usize = 512;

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
    image_tasks: flight::ImageTasks,
    remote_images: remote_image::RemoteImages,
    local_images: local_image::LocalImages,
    materials: Arc<materials::Materials>,
    rich_images: rich_image::RichImages,
    pub(crate) qq: Arc<Client>,
    group_member_mentions: bool,
    prepend_self_mention_on_group_at: bool,
    pub(crate) store: Store,
    pub(crate) self_id: i64,
    pub(crate) state: BotState,
    pub(crate) cache: CachePolicy,
    pub(crate) streams: StreamManager,
    pub(crate) handled_commands: CommandDeduper,
    pub(crate) identity_commands: IdentityCommandOptions,
    pub(crate) mapping_file: Option<PathBuf>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.image_tasks.cancel();
    }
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

const MAX_HANDLED_COMMANDS: usize = 4_096;

#[derive(Default)]
pub(crate) struct CommandDeduper {
    inner: std::sync::Mutex<HandledCommands>,
}

#[derive(Default)]
struct HandledCommands {
    seen: std::collections::HashSet<(qbridge_qq::Peer, String)>,
    order: std::collections::VecDeque<(qbridge_qq::Peer, String)>,
}

impl CommandDeduper {
    /// 记录已处理的内置指令 `(peer, msg_id)`；若已处理过则返回 `false`。
    pub(crate) fn record(&self, peer: &qbridge_qq::Peer, msg_id: &str) -> bool {
        if msg_id.is_empty() {
            return true;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (peer.clone(), msg_id.to_owned());
        if !inner.seen.insert(key.clone()) {
            return false;
        }
        inner.order.push_back(key);
        while inner.order.len() > MAX_HANDLED_COMMANDS {
            if let Some(oldest) = inner.order.pop_front() {
                inner.seen.remove(&oldest);
            }
        }
        true
    }
}

#[derive(Default)]
pub(crate) struct StreamManager {
    sessions: Mutex<HashMap<UserOpenId, StreamProgress>>,
    locks: Mutex<HashMap<UserOpenId, Arc<Mutex<()>>>>,
}

impl StreamManager {
    pub(crate) async fn lock_user(&self, user: &UserOpenId) -> Arc<Mutex<()>> {
        let mut locks = self.locks.lock().await;
        locks
            .entry(user.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub(crate) async fn get_valid(
        &self,
        user: &UserOpenId,
        now: i64,
        ttl_secs: i64,
    ) -> Option<StreamProgress> {
        let mut sessions = self.sessions.lock().await;
        let progress = sessions.get(user)?;
        if now.saturating_sub(progress.updated_at) >= ttl_secs {
            sessions.remove(user);
            return None;
        }
        Some(progress.clone())
    }

    pub(crate) async fn set(&self, user: &UserOpenId, progress: StreamProgress) {
        self.sessions.lock().await.insert(user.clone(), progress);
    }

    pub(crate) async fn remove(&self, user: &UserOpenId) {
        self.sessions.lock().await.remove(user);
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
        let image_tasks = flight::ImageTasks::default();
        Self {
            remote_images: remote_image::RemoteImages::new(store.clone(), image_tasks.clone()),
            local_images: local_image::LocalImages::default(),
            materials: Arc::new(materials::Materials::new(
                store.clone(),
                qq.clone(),
                image_tasks.clone(),
            )),
            rich_images: rich_image::RichImages::default(),
            image_tasks,
            qq,
            group_member_mentions: true,
            prepend_self_mention_on_group_at: false,
            store,
            self_id,
            state: BotState::new(online),
            cache,
            streams: StreamManager::default(),
            handled_commands: CommandDeduper::default(),
            identity_commands: IdentityCommandOptions::default(),
            mapping_file: None,
        }
    }

    /// 使用指定的网络地址解析图片服务域名。
    pub fn with_image_host(mut self, host: &str, address: std::net::SocketAddr) -> Self {
        self.remote_images.resolve_host(host, address);
        self
    }

    pub(crate) fn with_image_download(
        mut self,
        proxy: Option<reqwest::Proxy>,
        domains: Vec<String>,
        budget_bytes: usize,
        url_ttl_secs: i64,
    ) -> Self {
        self.remote_images
            .configure(proxy, domains, budget_bytes, url_ttl_secs);
        self
    }

    pub(crate) async fn sync_image_materials(&self) -> Result<(), ActionError> {
        self.materials.refresh().await
    }

    pub(crate) async fn stop_image_tasks(&self) {
        self.image_tasks.stop().await;
    }

    pub fn with_group_member_mentions(mut self, enabled: bool) -> Self {
        self.group_member_mentions = enabled;
        self
    }

    pub fn with_prepend_self_mention_on_group_at(mut self, enabled: bool) -> Self {
        self.prepend_self_mention_on_group_at = enabled;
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
        let context = &operation.context;
        if context.get("post_type").and_then(Value::as_str) == Some("message")
            && let Some(id) = context
                .get("message_id")
                .and_then(|id| qbridge_ob11::lenient::int32(id).ok())
            && self.store.is_snapshot(id).await?
        {
            return Err(crate::store::Error::ReplyContextUnavailable.into());
        }
        let expanded = quick_operation::expand_with_sender_mention(
            self.self_id,
            &operation.context,
            &operation.operation,
            send::should_mention_sender,
        )?;
        let mut calls = Vec::with_capacity(expanded.len());
        for (name, params) in expanded {
            calls.push(Call::parse(name, params)?);
        }
        for call in calls {
            self.execute_action(call.action).await?;
        }
        Ok(Value::Null)
    }

    pub(crate) async fn post_message_operation(
        &self,
        context: &Map<String, Value>,
        operation: &Map<String, Value>,
    ) -> Result<(), ActionError> {
        let calls = quick_operation::expand_with_sender_mention(
            self.self_id,
            context,
            operation,
            send::should_mention_sender,
        )?
        .into_iter()
        .map(|(name, params)| Call::parse(name, params))
        .collect::<Result<Vec<_>, _>>()?;
        if calls.is_empty() {
            return Ok(());
        }
        let unavailable = crate::store::Error::ReplyContextUnavailable;
        let id = context
            .get("message_id")
            .and_then(Value::as_i64)
            .and_then(|id| i32::try_from(id).ok())
            .ok_or(unavailable)?;
        let now = unix_now();
        let message = self
            .store
            .message(id, now)
            .await?
            .ok_or(crate::store::Error::ReplyContextUnavailable)?;
        let crate::store::CachedContent::Inbound { member, .. } = message.content else {
            return Err(crate::store::Error::ReplyContextUnavailable.into());
        };
        let binding = QuickMessage {
            peer: message.peer,
            member,
            group_id: context.get("group_id").and_then(Value::as_i64),
            user_id: context
                .get("user_id")
                .and_then(Value::as_i64)
                .ok_or(crate::store::Error::ReplyContextUnavailable)?,
        };
        let mut first_error = None;
        for call in calls {
            let result = match call.action {
                Action::SendMsg(request) => {
                    send::send_bound(self, request, now, Some(&binding)).await
                }
                Action::SetGroupKick(request) => {
                    async {
                        let (group, member) = binding.group_sender()?;
                        self.qq
                            .remove_group_members(
                                group,
                                std::slice::from_ref(member),
                                request.reject_add_request || request.add_blacklist,
                            )
                            .await?;
                        Ok(Value::Null)
                    }
                    .await
                }
                Action::SetGroupBan(request) => {
                    async {
                        let (group, member) = binding.group_sender()?;
                        let operation =
                            group::mute_operation(member.clone(), request.duration, now)?;
                        self.qq.set_member_mute(group, &[operation]).await?;
                        Ok(Value::Null)
                    }
                    .await
                }
                action => self.execute_action(action).await,
            };
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub async fn translate(&self, envelope: Envelope) -> Option<Event> {
        events::translate(self, envelope).await
    }
}

struct QuickMessage {
    peer: Peer,
    member: Option<MemberOpenId>,
    group_id: Option<i64>,
    user_id: i64,
}

impl QuickMessage {
    fn group_sender(&self) -> Result<(&GroupOpenId, &MemberOpenId), ActionError> {
        match (&self.peer, &self.member) {
            (Peer::Group(group), Some(member)) => Ok((group, member)),
            _ => Err(crate::store::Error::ReplyContextUnavailable.into()),
        }
    }
}

pub(crate) fn unix_now() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use qbridge_qq::{GroupOpenId, Peer, UserOpenId};

    #[test]
    fn command_deduper_ignores_duplicates_per_peer_and_evicts_oldest() {
        let deduper = CommandDeduper::default();
        let group = Peer::Group(GroupOpenId::new("GROUP_OPENID").unwrap());
        let user = Peer::User(UserOpenId::new("USER_OPENID").unwrap());

        assert!(deduper.record(&group, "msg-1"));
        assert!(!deduper.record(&group, "msg-1"));
        assert!(deduper.record(&user, "msg-1"));
        assert!(deduper.record(&group, ""));

        for i in 0..MAX_HANDLED_COMMANDS {
            assert!(deduper.record(&group, &format!("evict-{i}")));
        }
        assert!(deduper.record(&group, "msg-1"));
    }
}
