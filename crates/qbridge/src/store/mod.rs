//! SQLite 状态存储。
//!
//! 文件库使用独立的写线程和只读连接池。结构版本由 `PRAGMA user_version` 记录。

use qbridge_qq::{GroupOpenId, MemberOpenId, Peer, UserOpenId};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

mod gateway;
pub(crate) mod images;
mod inbox;
mod mapping;
mod outbox;
pub(crate) mod profile;
mod schema;
pub(crate) use inbox::{Inbox, InboxReader};
pub use mapping::{
    CustomMappings, IdentityIdMode, IdentityKind, IdentityOptions, MappingChange, MappingError,
    UnregisterOutcome,
};
pub(crate) use mapping::{IdentityError, KnownIdentity};
pub(crate) use outbox::Outbox;
use serde::Serialize;
use serde_json::Value;
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Semaphore, mpsc, oneshot};

/// 机器人发送消息的本地缓存时长。
pub const SENT_CACHE_TTL: i64 = 3600;

/// 存储错误。桥接层把它映射为 `ActionError`。
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid storage configuration")]
    InvalidConfig,
    #[error("database operation failed: {0}")]
    Database(String),
    #[error("webhook inbox is full")]
    InboxFull,
    #[error("the database belongs to a different app_id")]
    AppMismatch,
    #[error(
        "database schema version {0} is not supported for automatic migration. Stop QBridge, keep mappings.toml, back up the database at storage.path, then move or delete the database and restart"
    )]
    SchemaVersion(i64),
    #[error(
        "database schema version {found} is newer than supported version {supported}; upgrade QBridge instead of deleting the database"
    )]
    SchemaVersionTooNew { found: i64, supported: i64 },
    #[error("no database migration path from schema version {from} to {target}")]
    MigrationPathMissing { from: i64, target: i64 },
    #[error("deterministic identity id collision")]
    IdentityCollision,
    #[error(
        "identity.mode, salt or bits differ from the database; restore the original settings or use a new storage.path"
    )]
    IdentityPolicyMismatch,
    #[error(
        "OneBot ID {0} conflicts with the bot self_id; choose another self_id or supply a custom mapping"
    )]
    SelfIdConflict(i64),
    #[error("target id is already bound to another OpenID")]
    MappingConflict,
    #[error("mapping file error: {0}")]
    MappingFile(String),
    #[error("unknown target")]
    UnknownTarget,
    #[error("message is not cached")]
    MessageNotCached,
    #[error("reply context is unavailable")]
    ReplyContextUnavailable,
    #[error("reply limit exceeded")]
    ReplyLimitExceeded,
    #[error("quote reference is unavailable")]
    QuoteReferenceUnavailable,
    #[error("message is not owned by the bot")]
    NotOwned,
    #[error("message id space is exhausted")]
    IdExhausted,
    #[error("cached message content is invalid")]
    InvalidContent,
    #[error("cached message JSON: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ReplyError {
    #[error("reply context is unavailable")]
    Unavailable,
    #[error("reply limit exceeded")]
    LimitExceeded,
    #[error(transparent)]
    Storage(Error),
}

impl From<Error> for ReplyError {
    fn from(error: Error) -> Self {
        match error {
            Error::ReplyContextUnavailable => Self::Unavailable,
            Error::ReplyLimitExceeded => Self::LimitExceeded,
            error => Self::Storage(error),
        }
    }
}

impl From<ReplyError> for Error {
    fn from(error: ReplyError) -> Self {
        match error {
            ReplyError::Unavailable => Self::ReplyContextUnavailable,
            ReplyError::LimitExceeded => Self::ReplyLimitExceeded,
            ReplyError::Storage(error) => error,
        }
    }
}

fn database(error: rusqlite::Error) -> Error {
    let detail = match error {
        // A trigger can echo arbitrary row contents through RAISE().
        rusqlite::Error::SqliteFailure(code, _)
            if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER =>
        {
            code.to_string()
        }
        rusqlite::Error::SqlInputError { msg, .. } => msg,
        other => other.to_string(),
    };
    Error::Database(detail)
}

pub(crate) fn passive_window(peer: &Peer) -> i64 {
    match peer {
        Peer::User(_) => qbridge_qq::limits::PRIVATE_PASSIVE_WINDOW_SECS,
        Peer::Group(_) => qbridge_qq::limits::GROUP_PASSIVE_WINDOW_SECS,
    }
}

fn reply_limits(peer: &Peer) -> (i64, i64) {
    use qbridge_qq::limits::*;
    match peer {
        Peer::User(_) => (PRIVATE_REPLY_LIMIT, PRIVATE_REPLY_LIMIT),
        Peer::Group(_) => (GROUP_ADMIN_REPLY_LIMIT, GROUP_STANDARD_REPLY_LIMIT),
    }
}

fn reply_fifo_sql(peer: &Peer) -> &'static str {
    match peer {
        Peer::User(_) => {
            "SELECT id, official_id, next_seq FROM message \
             WHERE type='private' AND user_openid=?1 AND source_type=0 \
             AND expires>?2 AND created>?3 AND created<=?2+30 AND next_seq<=?4 \
             ORDER BY created ASC, id ASC LIMIT 1"
        }
        Peer::Group(_) => {
            "SELECT id, official_id, next_seq FROM message \
             WHERE type='group' AND group_openid=?1 AND source_type=0 \
             AND expires>?2 AND created>?3 AND created<=?2+30 AND next_seq<=?4 \
             ORDER BY created ASC, id ASC LIMIT 1"
        }
    }
}

fn reply_id_sql(peer: &Peer) -> &'static str {
    match peer {
        Peer::User(_) => {
            "SELECT id FROM message WHERE type='private' AND user_openid=?1 AND reference=?2 \
             AND expires>?3 AND (source_type=2 OR official_id<>?4) \
             ORDER BY source_type=2, id DESC LIMIT 1"
        }
        Peer::Group(_) => {
            "SELECT id FROM message WHERE type='group' AND group_openid=?1 AND reference=?2 \
             AND expires>?3 AND (source_type=2 OR official_id<>?4) \
             ORDER BY source_type=2, id DESC LIMIT 1"
        }
    }
}

fn quote_sql(peer: &Peer) -> &'static str {
    match peer {
        Peer::User(_) => {
            "SELECT reference, source_type FROM message WHERE id=?1 AND \
             (source_type=2 OR (type='private' AND user_openid=?2 AND expires>?3))"
        }
        Peer::Group(_) => {
            "SELECT reference, source_type FROM message WHERE id=?1 AND \
             (source_type=2 OR (type='group' AND group_openid=?2 AND expires>?3))"
        }
    }
}

fn reserve_reply_by_id_sql(peer: &Peer) -> &'static str {
    match peer {
        Peer::User(_) => {
            "SELECT id, official_id, next_seq FROM message \
             WHERE id=?1 AND type='private' AND user_openid=?2 AND source_type=0 \
             AND expires>?3 AND created>?4 AND created<=?3+30"
        }
        Peer::Group(_) => {
            "SELECT id, official_id, next_seq FROM message \
             WHERE id=?1 AND type='group' AND group_openid=?2 AND source_type=0 \
             AND expires>?3 AND created>?4 AND created<=?3+30"
        }
    }
}

fn reply_window_exists_sql(peer: &Peer) -> &'static str {
    match peer {
        Peer::User(_) => {
            "SELECT 1 FROM message \
             WHERE type='private' AND user_openid=?1 AND source_type=0 \
             AND expires>?2 AND created>?3 AND created<=?2+30 \
             LIMIT 1"
        }
        Peer::Group(_) => {
            "SELECT 1 FROM message \
             WHERE type='group' AND group_openid=?1 AND source_type=0 \
             AND expires>?2 AND created>?3 AND created<=?2+30 \
             LIMIT 1"
        }
    }
}

fn mark_reply_exhausted_sql(peer: &Peer) -> &'static str {
    match peer {
        Peer::User(_) => {
            "UPDATE message SET next_seq=MAX(next_seq, ?1) \
             WHERE id=?2 AND type='private' AND user_openid=?3 AND source_type=0"
        }
        Peer::Group(_) => {
            "UPDATE message SET next_seq=MAX(next_seq, ?1) \
             WHERE id=?2 AND type='group' AND group_openid=?3 AND source_type=0"
        }
    }
}

fn message_scope(peer: &Peer) -> &'static str {
    match peer {
        Peer::User(_) => "private",
        Peer::Group(_) => "group",
    }
}

fn message_targets(peer: &Peer) -> (Option<&str>, Option<&str>) {
    match peer {
        Peer::User(user) => (Some(user.as_str()), None),
        Peer::Group(group) => (None, Some(group.as_str())),
    }
}

fn stored_peer(kind: &str, user: Option<&str>, group: Option<&str>) -> Result<Peer, Error> {
    match (kind, user, group) {
        ("private", Some(user), None) => UserOpenId::new(user).map(Peer::User),
        ("group", _, Some(group)) => GroupOpenId::new(group).map(Peer::Group),
        _ => return Err(Error::InvalidContent),
    }
    .map_err(|_| Error::InvalidContent)
}

pub struct InboundBody<'a> {
    pub data: &'a Value,
    pub event_type: &'a str,
    pub event_id: Option<&'a str>,
    pub member: Option<&'a MemberOpenId>,
    pub bot_mention_id: Option<&'a str>,
    pub segments: &'a Value,
}

pub(crate) struct MessageTransaction<'a> {
    store: &'a Store,
    transaction: &'a Transaction<'a>,
    create_mappings: bool,
    now: i64,
}

impl MessageTransaction<'_> {
    pub(crate) fn number(&self, kind: IdentityKind, openid: &str) -> Result<i64, Error> {
        if self.create_mappings {
            self.store.ensure_mapping(self.transaction, kind, openid)
        } else {
            mapping::mapping_id(self.transaction, kind, openid)?.ok_or(Error::InvalidContent)
        }
    }

    pub(crate) fn reply_id(
        &self,
        peer: &Peer,
        reference: &str,
        official_id: &str,
    ) -> Result<Option<i32>, Error> {
        let mut statement = self
            .transaction
            .prepare_cached(reply_id_sql(peer))
            .map_err(database)?;
        statement
            .query_row(
                params![peer.openid(), reference, self.now, official_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(database)
    }

    pub(crate) fn save_snapshot(
        &self,
        peer: &Peer,
        reference: &str,
        ttl_secs: i64,
        segments: &Value,
    ) -> Result<i32, Error> {
        let transaction = self.transaction;
        schema::ensure_id_available(transaction)?;
        let kind = message_scope(peer);
        let (user, group) = message_targets(peer);
        transaction
            .execute(
                "INSERT INTO message(type,user_openid,group_openid,source_type,created,expires,
                                     onebot_content,reference)
                 VALUES(?1,?2,?3,2,?4,?5,?6,?7)",
                params![
                    kind,
                    user,
                    group,
                    self.now,
                    self.now.saturating_add(ttl_secs),
                    serde_json::to_string(segments)?,
                    reference
                ],
            )
            .map_err(database)?;
        let id = i32::try_from(transaction.last_insert_rowid()).map_err(|_| Error::IdExhausted)?;
        schema::index_images(transaction, id, segments)?;
        Ok(id)
    }

    pub(crate) fn save_inbound(
        &self,
        peer: &Peer,
        official_id: &str,
        created: i64,
        expires: i64,
        content: InboundBody<'_>,
        reference: Option<&str>,
    ) -> Result<Option<i32>, Error> {
        if !content.data.is_object() {
            return Err(Error::InvalidContent);
        }
        let transaction = self.transaction;
        schema::ensure_id_available(transaction)?;
        let kind = message_scope(peer);
        let (private, group) = message_targets(peer);
        let user = private.or_else(|| content.member.map(MemberOpenId::as_str));
        let raw = serde_json::to_string(content.data)?;
        let inserted = transaction
            .execute(
                "INSERT INTO message(type,user_openid,group_openid,official_id,source_type,created,expires,
                                     content,event_type,event_id,bot_mention_id,reference)
                 VALUES(?1,?2,?3,?4,0,?5,?6,?7,?8,?9,?10,?11) ON CONFLICT DO NOTHING",
                params![kind, user, group, official_id, created, expires, raw, content.event_type,
                        content.event_id, content.bot_mention_id, reference],
            )
            .map_err(database)?;
        if inserted == 0 {
            return Ok(None);
        }
        let id = i32::try_from(transaction.last_insert_rowid()).map_err(|_| Error::IdExhausted)?;
        schema::index_images(transaction, id, content.segments)?;
        Ok(Some(id))
    }

    pub(crate) fn message(&self, id: i32) -> Result<Option<CachedMessage>, Error> {
        Messages::read_message(self.transaction, id, self.now)
    }
}

#[derive(Debug)]
pub struct CachedMessage {
    pub peer: Peer,
    pub official_id: Option<String>,
    pub created: i64,
    pub reference: Option<String>,
    pub content: CachedContent,
}

#[derive(Debug)]
pub enum CachedContent {
    Inbound {
        data: Value,
        event_type: String,
        event_id: Option<String>,
        member: Option<MemberOpenId>,
        bot_mention_id: Option<String>,
    },
    Outbound(Value),
    Snapshot(Value),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quote {
    /// 原生引用索引；入站消息可能没有。
    pub reference: Option<String>,
    pub inbound: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyContext {
    pub message_id: i32,
    pub official_id: String,
    pub sequence: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecallTarget {
    pub peer: Peer,
    pub official_id: String,
    pub inbound: bool,
}

#[derive(Debug, Default)]
struct IdentityMetrics {
    lookups: AtomicU64,
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
    profile_hits: AtomicU64,
    profile_misses: AtomicU64,
    binds: AtomicU64,
    unbinds: AtomicU64,
    cleaned_messages: AtomicU64,
    cleaned_profiles: AtomicU64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IdentityStats {
    pub lookups: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub profile_hits: u64,
    pub profile_misses: u64,
    pub binds: u64,
    pub unbinds: u64,
    pub cleaned_messages: u64,
    pub cleaned_profiles: u64,
}

const READER_POOL_SIZE: usize = 4;
const WRITER_QUEUE_SIZE: usize = 64;

type WriteOperation = Box<dyn FnOnce(&mut Connection) + Send>;

#[derive(Clone)]
struct Writer(mpsc::Sender<WriteOperation>);

impl Writer {
    fn start(connection: Arc<Mutex<Connection>>) -> Result<Self, Error> {
        let (sender, mut receiver) = mpsc::channel::<WriteOperation>(WRITER_QUEUE_SIZE);
        std::thread::Builder::new()
            .name("qbridge-sqlite-writer".into())
            .spawn(move || {
                while let Some(operation) = receiver.blocking_recv() {
                    let Ok(mut connection) = connection.lock() else {
                        break;
                    };
                    operation(&mut connection);
                }
            })
            .map_err(|error| Error::Database(error.to_string()))?;
        Ok(Self(sender))
    }

    async fn call<T, F>(&self, operation: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, Error> + Send + 'static,
    {
        let (response, result) = oneshot::channel();
        self.0
            .send(Box::new(move |connection| {
                let _ = response.send(operation(connection));
            }))
            .await
            .map_err(|_| Error::Database("SQLite writer stopped".into()))?;
        result
            .await
            .map_err(|_| Error::Database("SQLite writer stopped".into()))?
    }
}

fn supports_shared_readers(path: &Path) -> bool {
    let Some(raw) = path.to_str() else {
        return true;
    };
    !raw.is_empty()
        && raw != ":memory:"
        && !raw.starts_with("file::memory:")
        && !raw.contains("mode=memory")
}

#[derive(Clone)]
enum Readers {
    Shared(Writer),
    Pool {
        connections: Arc<[Mutex<Connection>]>,
        next: Arc<AtomicUsize>,
        available: Arc<Semaphore>,
    },
}

impl Readers {
    fn open(path: &Path, writer: &Writer) -> Result<Self, Error> {
        if !supports_shared_readers(path) {
            return Ok(Self::Shared(writer.clone()));
        }
        let mut connections = Vec::with_capacity(READER_POOL_SIZE);
        for _ in 0..READER_POOL_SIZE {
            let connection = Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(database)?;
            connection
                .busy_timeout(Duration::from_secs(5))
                .map_err(database)?;
            connection
                .execute_batch("PRAGMA query_only=ON;")
                .map_err(database)?;
            connections.push(Mutex::new(connection));
        }
        Ok(Self::Pool {
            connections: connections.into(),
            next: Arc::new(AtomicUsize::new(0)),
            available: Arc::new(Semaphore::new(READER_POOL_SIZE)),
        })
    }

    async fn call<T, F>(&self, operation: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, Error> + Send + 'static,
    {
        match self {
            Self::Shared(writer) => writer.call(move |connection| operation(connection)).await,
            Self::Pool {
                connections,
                next,
                available,
            } => {
                let permit = available
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|error| Error::Database(error.to_string()))?;
                let connections = connections.clone();
                let start = next.fetch_add(1, Ordering::Relaxed) % connections.len();
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    for offset in 0..connections.len() {
                        let slot = (start + offset) % connections.len();
                        match connections[slot].try_lock() {
                            Ok(connection) => return operation(&connection),
                            Err(std::sync::TryLockError::WouldBlock)
                            | Err(std::sync::TryLockError::Poisoned(_)) => continue,
                        }
                    }
                    for offset in 0..connections.len() {
                        let slot = (start + offset) % connections.len();
                        if let Ok(connection) = connections[slot].lock() {
                            return operation(&connection);
                        }
                    }
                    Err(Error::Database("reader connection lock poisoned".into()))
                })
                .await
                .map_err(|error| Error::Database(error.to_string()))?
            }
        }
    }
}

#[derive(Clone)]
pub struct Store {
    #[cfg(test)]
    connection: Arc<Mutex<Connection>>,
    writer: Writer,
    clock: fn() -> i64,
    readers: Readers,
    app_id: Arc<str>,
    identity_cache: Arc<Mutex<mapping::IdentityCache>>,
    identity_options: IdentityOptions,
    reserved_self_id: Arc<AtomicI64>,
    mapping_edits: Arc<tokio::sync::Mutex<()>>,
    metrics: Arc<IdentityMetrics>,
    profile_queries: Arc<Mutex<profile::ProfileQueries>>,
}

impl Store {
    /// 等待此前已提交到单写线程的所有 SQLite 写操作执行完毕。
    pub(crate) async fn flush(&self) -> Result<(), Error> {
        self.call(|_| Ok(())).await
    }

    pub(crate) fn now(&self) -> i64 {
        (self.clock)()
    }

    pub(crate) fn images(&self) -> images::Images<'_> {
        images::Images(self)
    }

    pub(crate) fn profiles(&self) -> profile::Profiles<'_> {
        profile::Profiles(self)
    }

    pub(crate) fn messages(&self) -> Messages<'_> {
        Messages(self)
    }

    pub(crate) fn identities(&self) -> mapping::Identities<'_> {
        mapping::Identities(self)
    }

    /// 打开数据库并检查结构版本与 app_id。默认使用确定性哈希 ID。
    pub fn open(path: &Path, app_id: &str) -> Result<Self, Error> {
        Self::open_with_identity(path, app_id, IdentityOptions::default())
    }

    /// 使用指定 ID 策略打开数据库。
    pub fn open_with_identity(
        path: &Path,
        app_id: &str,
        identity_options: IdentityOptions,
    ) -> Result<Self, Error> {
        Self::open_with_clock(path, app_id, identity_options, crate::infra::unix_now)
    }

    fn open_with_clock(
        path: &Path,
        app_id: &str,
        identity_options: IdentityOptions,
        clock: fn() -> i64,
    ) -> Result<Self, Error> {
        if app_id.trim().is_empty()
            || identity_options.salt.is_empty()
            || identity_options.bits == 0
            || identity_options.bits > 63
        {
            return Err(Error::InvalidConfig);
        }
        if path != Path::new(":memory:")
            && let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(|error| Error::Database(error.to_string()))?;
        }
        let mut connection = Connection::open(path).map_err(database)?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(database)?;
        connection
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;",
            )
            .map_err(database)?;
        schema::prepare(&mut connection, Some(path), Some(app_id))?;
        let stored: Option<String> = connection
            .query_row("SELECT app_id FROM meta WHERE id=1", [], |row| row.get(0))
            .optional()
            .map_err(database)?;
        match stored {
            Some(stored) if stored != app_id => return Err(Error::AppMismatch),
            Some(_) => {}
            None => {
                connection
                    .execute(
                        "INSERT INTO meta(id, app_id) VALUES(1, ?1)",
                        params![app_id],
                    )
                    .map_err(database)?;
            }
        }
        identity_options.bind_policy(&connection)?;
        let connection = Arc::new(Mutex::new(connection));
        let writer = Writer::start(connection.clone())?;
        let readers = Readers::open(path, &writer)?;
        Ok(Self {
            #[cfg(test)]
            connection,
            writer,
            clock,
            readers,
            app_id: Arc::from(app_id),
            identity_cache: Arc::new(Mutex::new(mapping::IdentityCache::default())),
            identity_options,
            reserved_self_id: Arc::new(AtomicI64::new(0)),
            mapping_edits: Arc::default(),
            metrics: Arc::new(IdentityMetrics::default()),
            profile_queries: Arc::default(),
        })
    }

    async fn call<T, F>(&self, operation: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, Error> + Send + 'static,
    {
        self.writer.call(operation).await
    }

    async fn read<T, F>(&self, operation: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, Error> + Send + 'static,
    {
        self.readers.call(operation).await
    }

    pub fn identity_stats(&self) -> IdentityStats {
        IdentityStats {
            lookups: self.metrics.lookups.load(Ordering::Relaxed),
            cache_hits: self.metrics.cache_hits.load(Ordering::Relaxed),
            cache_misses: self.metrics.cache_misses.load(Ordering::Relaxed),
            profile_hits: self.metrics.profile_hits.load(Ordering::Relaxed),
            profile_misses: self.metrics.profile_misses.load(Ordering::Relaxed),
            binds: self.metrics.binds.load(Ordering::Relaxed),
            unbinds: self.metrics.unbinds.load(Ordering::Relaxed),
            cleaned_messages: self.metrics.cleaned_messages.load(Ordering::Relaxed),
            cleaned_profiles: self.metrics.cleaned_profiles.load(Ordering::Relaxed),
        }
    }

    pub(crate) async fn with_message_transaction<T: Send + 'static>(
        &self,
        create_mappings: bool,
        now: i64,
        operation: impl FnOnce(&MessageTransaction<'_>) -> Result<Option<T>, Error> + Send + 'static,
    ) -> Result<Option<T>, Error> {
        let store = self.clone();
        self.call(move |connection| {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(database)?;
            let result = operation(&MessageTransaction {
                store: &store,
                transaction: &transaction,
                create_mappings,
                now,
            })?;
            // 重复事件入库返回 None，此时连同可能新建的引用快照一起回滚。
            if result.is_some() {
                transaction.commit().map_err(database)?;
            }
            Ok(result)
        })
        .await
    }
}

pub(crate) struct Messages<'a>(&'a Store);

impl Messages<'_> {
    /// 缓存完整 QQ 事件体。重复的官方 ID 返回 None。
    pub async fn save_inbound(
        &self,
        peer: &Peer,
        official_id: &str,
        created: i64,
        expires: i64,
        content: InboundBody<'_>,
        reference: Option<&str>,
    ) -> Result<Option<i32>, Error> {
        let peer = peer.clone();
        let official_id = official_id.to_owned();
        let reference = reference.map(str::to_owned);
        let data = content.data.clone();
        let event_type = content.event_type.to_owned();
        let event_id = content.event_id.map(str::to_owned);
        let member = content.member.cloned();
        let bot_mention_id = content.bot_mention_id.map(str::to_owned);
        let segments = content.segments.clone();
        self.0
            .with_message_transaction(false, created, move |messages| {
                messages.save_inbound(
                    &peer,
                    &official_id,
                    created,
                    expires,
                    InboundBody {
                        data: &data,
                        event_type: &event_type,
                        event_id: event_id.as_deref(),
                        member: member.as_ref(),
                        bot_mention_id: bot_mention_id.as_deref(),
                        segments: &segments,
                    },
                    reference.as_deref(),
                )
            })
            .await
    }

    /// 缓存机器人发出的消息段，返回本地消息 ID。
    pub async fn save_outbound(
        &self,
        peer: &Peer,
        official_id: &str,
        created: i64,
        expires: i64,
        segments: &Value,
        reference: Option<&str>,
    ) -> Result<i32, Error> {
        if !segments.is_array() {
            return Err(Error::InvalidContent);
        }
        let peer = peer.clone();
        let official_id = official_id.to_owned();
        let reference = reference.map(str::to_owned);
        let segments = serde_json::to_string(segments)?;
        self.0.call(move |connection| {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(database)?;
            schema::ensure_id_available(&transaction)?;
            let kind = message_scope(&peer);
            let (user, group) = message_targets(&peer);
            transaction
                .execute(
                    "INSERT INTO message(type,user_openid,group_openid,official_id,source_type,created,
                                         expires,onebot_content,reference)
                     VALUES(?1,?2,?3,?4,1,?5,?6,?7,?8)",
                    params![
                        kind,
                        user,
                        group,
                        official_id,
                        created,
                        expires,
                        segments,
                        reference
                    ],
                )
                .map_err(database)?;
            let id =
                i32::try_from(transaction.last_insert_rowid()).map_err(|_| Error::IdExhausted)?;
            transaction.commit().map_err(database)?;
            Ok(id)
        })
        .await
    }

    /// 更新流式消息的累计正文、事件时间、过期时间与可选引用索引。
    pub async fn update_outbound(
        &self,
        id: i32,
        created: i64,
        expires: i64,
        segments: &Value,
        reference: Option<&str>,
    ) -> Result<(), Error> {
        if !segments.is_array() {
            return Err(Error::InvalidContent);
        }
        let reference = reference
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let segments = serde_json::to_string(segments)?;
        self.0
            .call(move |connection| {
                let updated = connection
                    .execute(
                        "UPDATE message SET onebot_content=?1, created=?2, expires=?3,
                     reference=COALESCE(?4, reference) WHERE id=?5 AND source_type=1",
                        params![segments, created, expires, reference, id],
                    )
                    .map_err(database)?;
                if updated == 0 {
                    return Err(Error::MessageNotCached);
                }
                Ok(())
            })
            .await
    }

    pub async fn message(&self, id: i32, now: i64) -> Result<Option<CachedMessage>, Error> {
        self.0
            .read(move |connection| Self::read_message(connection, id, now))
            .await
    }

    fn read_message(
        connection: &Connection,
        id: i32,
        now: i64,
    ) -> Result<Option<CachedMessage>, Error> {
        let row = connection.query_row(
                "SELECT type, user_openid, group_openid, official_id, created, reference, source_type,
                        content, onebot_content, event_type, event_id, bot_mention_id
                 FROM message WHERE id=?1 AND expires>?2",
                params![id, now],
                |row| Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get(10)?,
                    row.get(11)?,
                )),
            ).optional().map_err(database)?;
        let Some((
            kind,
            user,
            group,
            official_id,
            created,
            reference,
            source_type,
            raw,
            segments,
            event_type,
            event_id,
            bot_mention_id,
        )) = row
        else {
            return Ok(None);
        };
        let peer = stored_peer(&kind, user.as_deref(), group.as_deref())?;
        let content = match source_type {
            0 => {
                let raw = raw.ok_or(Error::InvalidContent)?;
                let member = if kind == "group" {
                    Some(
                        MemberOpenId::new(user.ok_or(Error::InvalidContent)?)
                            .map_err(|_| Error::InvalidContent)?,
                    )
                } else {
                    None
                };
                CachedContent::Inbound {
                    data: serde_json::from_str(&raw)?,
                    event_type: event_type.ok_or(Error::InvalidContent)?,
                    event_id,
                    member,
                    bot_mention_id,
                }
            }
            1 | 2 => {
                let segments = serde_json::from_str(&segments.ok_or(Error::InvalidContent)?)?;
                if source_type == 1 {
                    CachedContent::Outbound(segments)
                } else {
                    CachedContent::Snapshot(segments)
                }
            }
            _ => return Err(Error::InvalidContent),
        };
        Ok(Some(CachedMessage {
            peer,
            official_id,
            created,
            reference,
            content,
        }))
    }

    pub(crate) async fn is_snapshot(&self, id: i32) -> Result<bool, Error> {
        self.0
            .read(move |connection| {
                let mut statement = connection
                    .prepare_cached(
                        "SELECT EXISTS(SELECT 1 FROM message WHERE id=?1 AND source_type=2)",
                    )
                    .map_err(database)?;
                statement
                    .query_row([id], |row| row.get(0))
                    .map_err(database)
            })
            .await
    }

    /// 查询消息的引用信息。机器人消息缺少原生引用索引时报错。
    pub async fn quote(&self, peer: &Peer, id: i32, now: i64) -> Result<Quote, Error> {
        let sql = quote_sql(peer);
        let openid = peer.openid().to_owned();
        self.0
            .read(move |connection| {
                let mut statement = connection.prepare_cached(sql).map_err(database)?;
                let row: Option<(Option<String>, i64)> = statement
                    .query_row(params![id, openid, now], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .optional()
                    .map_err(database)?;
                let (reference, source_type) = row.ok_or(Error::ReplyContextUnavailable)?;
                let reference = reference.filter(|reference| !reference.is_empty());
                let inbound = match source_type {
                    0 => true,
                    1 if reference.is_some() => false,
                    1 | 2 => return Err(Error::QuoteReferenceUnavailable),
                    _ => return Err(Error::InvalidContent),
                };
                Ok(Quote { reference, inbound })
            })
            .await
    }

    /// 原子预留一次被动回复上下文。
    pub async fn reserve_reply(
        &self,
        peer: &Peer,
        reply: Option<i32>,
        now: i64,
    ) -> Result<ReplyContext, ReplyError> {
        let by_id_sql = reserve_reply_by_id_sql(peer);
        let fifo_sql = reply_fifo_sql(peer);
        let window_exists_sql = reply_window_exists_sql(peer);
        let openid = peer.openid().to_owned();
        let passive_cutoff = now.saturating_sub(passive_window(peer));
        let (limit, preferred_limit) = reply_limits(peer);
        self.0
            .call(move |connection| {
                let transaction = connection
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(database)?;
                let (id, official_id, sequence) = match reply {
                    Some(id) => {
                        let mut statement =
                            transaction.prepare_cached(by_id_sql).map_err(database)?;
                        let selected: Option<(i32, String, i64)> = statement
                            .query_row(params![id, openid, now, passive_cutoff], |row| {
                                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                            })
                            .optional()
                            .map_err(database)?;
                        let (id, official_id, sequence) =
                            selected.ok_or(Error::ReplyContextUnavailable)?;
                        if sequence > limit {
                            return Err(Error::ReplyLimitExceeded);
                        }
                        (id, official_id, sequence)
                    }
                    None => {
                        let mut fifo = transaction.prepare_cached(fifo_sql).map_err(database)?;
                        let mut select = |max_sequence| {
                            fifo.query_row(
                                params![openid, now, passive_cutoff, max_sequence],
                                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                            )
                            .optional()
                            .map_err(database)
                        };
                        let mut selected = select(preferred_limit)?;
                        if selected.is_none() && preferred_limit < limit {
                            selected = select(limit)?;
                        }
                        if let Some(row) = selected {
                            row
                        } else {
                            let mut exists = transaction
                                .prepare_cached(window_exists_sql)
                                .map_err(database)?;
                            let has_any_in_window: Option<i64> = exists
                                .query_row(params![openid, now, passive_cutoff], |row| row.get(0))
                                .optional()
                                .map_err(database)?;
                            return Err(if has_any_in_window.is_some() {
                                Error::ReplyLimitExceeded
                            } else {
                                Error::ReplyContextUnavailable
                            });
                        }
                    }
                };
                transaction
                    .execute(
                        "UPDATE message SET next_seq=next_seq+1 WHERE id=?1",
                        params![id],
                    )
                    .map_err(database)?;
                transaction.commit().map_err(database)?;
                Ok(ReplyContext {
                    message_id: id,
                    official_id,
                    sequence: u32::try_from(sequence).unwrap_or(u32::MAX),
                })
            })
            .await
            .map_err(Into::into)
    }

    /// 将某条入站消息的被动回复额度标记为已耗尽，避免后续继续选中。
    pub async fn mark_reply_exhausted(&self, message_id: i32, peer: &Peer) -> Result<(), Error> {
        let exhausted = reply_limits(peer).0.saturating_add(1);
        let sql = mark_reply_exhausted_sql(peer);
        let openid = peer.openid().to_owned();
        self.0
            .call(move |connection| {
                let mut statement = connection.prepare_cached(sql).map_err(database)?;
                statement
                    .execute(params![exhausted, message_id, openid])
                    .map_err(database)?;
                Ok(())
            })
            .await
    }

    pub async fn recall_target(&self, id: i32) -> Result<RecallTarget, Error> {
        self.0.read(move |connection| {
            let mut statement = connection
                .prepare_cached(
                    "SELECT type, user_openid, group_openid, official_id, source_type FROM message WHERE id=?1",
                )
                .map_err(database)?;
            let row = statement
                .query_row([id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                })
                .optional()
                .map_err(database)?;
            let (kind, user, group, official_id, source_type) = row.ok_or(Error::MessageNotCached)?;
            let inbound = match source_type {
                0 => true,
                1 => false,
                2 => return Err(Error::NotOwned),
                _ => return Err(Error::InvalidContent),
            };
            let official_id = official_id.ok_or(Error::InvalidContent)?;
            let peer = stored_peer(&kind, user.as_deref(), group.as_deref())?;
            Ok(RecallTarget { peer, official_id, inbound })
        }).await
    }

    /// 删除机器人自己发出的缓存消息。
    pub async fn remove_outbound(&self, id: i32) -> Result<(), Error> {
        self.0
            .call(move |connection| {
                let source_type: Option<i64> = connection
                    .query_row(
                        "SELECT source_type FROM message WHERE id=?1",
                        params![id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(database)?;
                match source_type {
                    None => Err(Error::MessageNotCached),
                    Some(0 | 2) => Err(Error::NotOwned),
                    Some(1) => {
                        connection
                            .execute("DELETE FROM message WHERE id=?1", params![id])
                            .map_err(database)?;
                        Ok(())
                    }
                    Some(_) => Err(Error::InvalidContent),
                }
            })
            .await
    }

    /// 撤回成功后删除消息缓存，入站和机器人消息都适用。
    pub async fn remove_recalled(&self, id: i32) -> Result<(), Error> {
        self.0
            .call(move |connection| {
                let removed = connection
                    .execute(
                        "DELETE FROM message WHERE id=?1 AND source_type IN (0,1)",
                        params![id],
                    )
                    .map_err(database)?;
                if removed == 0 {
                    return Err(Error::MessageNotCached);
                }
                Ok(())
            })
            .await
    }

    /// 在入站消息及引用快照的图片索引中查找 URL。
    pub async fn image_url(&self, file: &str, now: i64) -> Result<Option<String>, Error> {
        let file = file.to_owned();
        self.0
            .read(move |connection| {
                let mut statement = connection
                    .prepare_cached(
                        "SELECT i.url FROM message_image i JOIN message m ON m.id=i.message_id \
                     WHERE i.alias=?1 AND m.expires>?2 ORDER BY i.message_id DESC LIMIT 1",
                    )
                    .map_err(database)?;
                statement
                    .query_row(params![file, now], |row| row.get(0))
                    .optional()
                    .map_err(database)
            })
            .await
    }
}

impl Store {
    pub async fn save_inbound(
        &self,
        peer: &Peer,
        official_id: &str,
        created: i64,
        expires: i64,
        content: InboundBody<'_>,
        reference: Option<&str>,
    ) -> Result<Option<i32>, Error> {
        self.messages()
            .save_inbound(peer, official_id, created, expires, content, reference)
            .await
    }

    pub async fn save_outbound(
        &self,
        peer: &Peer,
        official_id: &str,
        created: i64,
        expires: i64,
        segments: &Value,
        reference: Option<&str>,
    ) -> Result<i32, Error> {
        self.messages()
            .save_outbound(peer, official_id, created, expires, segments, reference)
            .await
    }

    pub async fn update_outbound(
        &self,
        id: i32,
        created: i64,
        expires: i64,
        segments: &Value,
        reference: Option<&str>,
    ) -> Result<(), Error> {
        self.messages()
            .update_outbound(id, created, expires, segments, reference)
            .await
    }

    pub async fn message(&self, id: i32, now: i64) -> Result<Option<CachedMessage>, Error> {
        self.messages().message(id, now).await
    }

    pub async fn quote(&self, peer: &Peer, id: i32, now: i64) -> Result<Quote, Error> {
        self.messages().quote(peer, id, now).await
    }

    pub async fn reserve_reply(
        &self,
        peer: &Peer,
        reply: Option<i32>,
        now: i64,
    ) -> Result<ReplyContext, Error> {
        Ok(self.messages().reserve_reply(peer, reply, now).await?)
    }

    pub async fn mark_reply_exhausted(&self, message_id: i32, peer: &Peer) -> Result<(), Error> {
        self.messages().mark_reply_exhausted(message_id, peer).await
    }

    pub async fn recall_target(&self, id: i32) -> Result<RecallTarget, Error> {
        self.messages().recall_target(id).await
    }

    pub async fn remove_outbound(&self, id: i32) -> Result<(), Error> {
        self.messages().remove_outbound(id).await
    }

    pub async fn remove_recalled(&self, id: i32) -> Result<(), Error> {
        self.messages().remove_recalled(id).await
    }

    pub async fn image_url(&self, file: &str, now: i64) -> Result<Option<String>, Error> {
        self.messages().image_url(file, now).await
    }
}

impl Store {
    /// 删除过期消息，返回删除条数。
    pub async fn clean_expired(&self, now: i64) -> Result<usize, Error> {
        self.call(move |connection| {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(database)?;
            let messages = transaction
                .execute("DELETE FROM message WHERE expires<=?1", params![now])
                .map_err(database)?;
            let profiles = transaction
                .execute(
                    "DELETE FROM private_profile_cache WHERE expires_at<=?1",
                    params![now],
                )
                .map_err(database)?;
            images::clean_expired(&transaction, now)?;
            transaction
                .execute("DELETE FROM webhook_inbox WHERE dedup_until<=?1", [now])
                .map_err(database)?;
            transaction.commit().map_err(database)?;
            Ok((messages, profiles))
        })
        .await
        .map(|(messages, profiles)| {
            self.metrics
                .cleaned_messages
                .fetch_add(messages as u64, Ordering::Relaxed);
            self.metrics
                .cleaned_profiles
                .fetch_add(profiles as u64, Ordering::Relaxed);
            messages
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_fifo_uses_index_order_without_a_temporary_sort() {
        let store = Store::open(Path::new(":memory:"), "app").unwrap();
        let connection = store.connection.lock().unwrap();
        for (kind, peer) in [
            ("private", Peer::User(UserOpenId::new("peer").unwrap())),
            ("group", Peer::Group(GroupOpenId::new("peer").unwrap())),
        ] {
            let mut query = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {}", reply_fifo_sql(&peer)))
                .unwrap();
            let plan: Vec<String> = query
                .query_map(params!["peer", 100, 0, 50], |row| row.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(
                plan.iter()
                    .any(|step| step.contains(&format!("message_{kind}_reply"))),
                "{plan:?}"
            );
            assert!(
                plan.iter().all(|step| !step.contains("TEMP B-TREE")),
                "{plan:?}"
            );
        }
    }

    #[test]
    fn configures_wal_with_normal_synchronous_and_shared_read_access() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("qbridge.sqlite");
        let store = Store::open(&path, "app").unwrap();
        {
            let connection = store.connection.lock().unwrap();
            let journal_mode: String = connection
                .query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .unwrap();
            let locking_mode: String = connection
                .query_row("PRAGMA locking_mode", [], |row| row.get(0))
                .unwrap();
            let synchronous: i64 = connection
                .query_row("PRAGMA synchronous", [], |row| row.get(0))
                .unwrap();
            assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
            assert_eq!(locking_mode.to_ascii_lowercase(), "normal");
            assert_eq!(synchronous, 1); // NORMAL
        }

        // 外部只读连接（如 sqlite3 CLI 或只读连接池）在 Store 存活期间应可正常查询。
        let reader = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        let app_id: String = reader
            .query_row("SELECT app_id FROM meta WHERE id=1", [], |row| row.get(0))
            .unwrap();
        assert_eq!(app_id, "app");
    }

    #[tokio::test]
    async fn file_store_reads_do_not_block_on_writer_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("qbridge.sqlite");
        let store = Store::open(&path, "app").unwrap();
        let user_id = store
            .identity(IdentityKind::User, "USER_OPENID")
            .await
            .unwrap();
        let peer = Peer::User(UserOpenId::new("USER_OPENID").unwrap());
        let msg_id = store
            .save_outbound(
                &peer,
                "OUT_1",
                100,
                1000,
                &serde_json::json!([{"type": "text", "data": {"text": "hi"}}]),
                None,
            )
            .await
            .unwrap();
        store.identity_cache.lock().unwrap().clear();

        // 在独立线程中持有写连接锁，验证只读连接池可并发完成查询而不被写锁阻塞。
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let writer = store.connection.clone();
        let holder = std::thread::spawn(move || {
            let _guard = writer.lock().unwrap();
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        locked_rx.recv().unwrap();

        let cached = tokio::time::timeout(Duration::from_secs(2), store.message(msg_id, 200))
            .await
            .expect("read blocked on writer lock")
            .unwrap();
        assert!(cached.is_some());
        let openid = tokio::time::timeout(
            Duration::from_secs(2),
            store.openid(IdentityKind::User, user_id),
        )
        .await
        .expect("openid read blocked on writer lock")
        .unwrap();
        assert_eq!(openid.as_deref(), Some("USER_OPENID"));

        let _ = release_tx.send(());
        holder.join().unwrap();
    }
}
