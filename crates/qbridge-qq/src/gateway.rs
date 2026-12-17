//! QQ Gateway WebSocket 事件源。
//!
//! 负责 `/gateway/bot` 连接发现、多 Shard 调度、Identify/Resume、心跳、按 `s` 去重、断线指数退避重连，
//! 并把会话通过 [`SessionStore`] 交给上层持久化。对外只暴露 `Stream`。

use crate::{
    client::{Client, Intents},
    diagnostics,
    dispatch::Envelope,
    error::Error,
};
use async_trait::async_trait;
use futures_util::{SinkExt, Stream, StreamExt, future::BoxFuture};
use serde_json::{Value, json};
use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    task::{JoinHandle, JoinSet},
    time::{Instant, timeout},
};
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_IDENTIFY_DELAY: Duration = Duration::from_secs(5);

mod checkpoint;
#[cfg(test)]
mod tests;
use checkpoint::CheckpointWriter;
pub use checkpoint::GatewayAcknowledgement;

type DispatchItem = (Envelope, Option<GatewayAcknowledgement>);

/// 单个 Gateway 分片标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Shard {
    pub id: u32,
    pub count: u32,
}

/// Gateway 分片策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ShardConfig {
    /// 启动时通过 `/gateway/bot` 自动采用平台推荐分片数（接口不可用时退回单分片）。
    #[default]
    Auto,
    /// 指定总分片数，当前进程运行全部 `[0..count)` 分片。
    Count(u32),
    /// 仅运行指定分片 `[id, count]`，适用于多进程外部编排。
    Single { id: u32, count: u32 },
}

impl ShardConfig {
    /// 校验分片策略是否合法（零分配）。
    pub fn validate(&self) -> Result<(), Error> {
        match *self {
            Self::Auto => Ok(()),
            Self::Count(0) => Err(Error::invalid_input("gateway shard count must be positive")),
            Self::Count(_) => Ok(()),
            Self::Single { id, count } if count == 0 || id >= count => Err(Error::invalid_input(
                "invalid gateway shard specification: shard id must be smaller than shard count",
            )),
            Self::Single { .. } => Ok(()),
        }
    }
}

/// 可持久化的 Gateway 会话。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub session_id: String,
    pub seq: u64,
    /// 建立该会话时使用的 intents 位掩码；变化后必须重新 Identify。
    pub intents: u64,
    /// 建立该会话时的分片总数；变化后必须重新 Identify。
    pub shard_count: u32,
}

/// 上层提供会话持久化；SDK 不依赖具体数据库。
#[async_trait]
pub trait SessionStore: Send + Sync + 'static {
    async fn load(&self, shard_id: u32) -> Result<Option<Session>, Error>;
    async fn save(&self, shard_id: u32, session: &Session) -> Result<(), Error>;
    async fn clear(&self, shard_id: u32) -> Result<(), Error>;
}

/// 不持久化会话的实现，用于不需要 Resume 的调用方。
pub struct NoopSessionStore;

#[async_trait]
impl SessionStore for NoopSessionStore {
    async fn load(&self, _shard_id: u32) -> Result<Option<Session>, Error> {
        Ok(None)
    }

    async fn save(&self, _shard_id: u32, _session: &Session) -> Result<(), Error> {
        Ok(())
    }

    async fn clear(&self, _shard_id: u32) -> Result<(), Error> {
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub intents: Intents,
    pub shard: ShardConfig,
    pub reconnect_initial: Duration,
    pub reconnect_max: Duration,
    pub ready_timeout: Duration,
    pub identify_delay: Duration,
    pub event_capacity: usize,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            intents: Intents::default(),
            shard: ShardConfig::Auto,
            reconnect_initial: Duration::from_secs(1),
            reconnect_max: Duration::from_secs(30),
            ready_timeout: Duration::from_secs(10),
            identify_delay: DEFAULT_IDENTIFY_DELAY,
            event_capacity: 256,
        }
    }
}

/// Gateway 事件流。丢弃时自动停止后台任务。
pub struct GatewayStream {
    receiver: mpsc::Receiver<DispatchItem>,
    pending: Option<BoxFuture<'static, Envelope>>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
    online: Arc<AtomicBool>,
}

impl GatewayStream {
    /// 连接是否处于在线状态，供 `get_status` 使用。
    pub fn online(&self) -> Arc<AtomicBool> {
        self.online.clone()
    }

    /// 停止 Gateway 事件流并等待后台任务退出。
    pub async fn stop(mut self) {
        self.cancel.cancel();
        if tokio::time::timeout(Duration::from_secs(2), &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
            let _ = (&mut self.task).await;
        }
    }

    /// 按顺序处理事件，并在处理完成后调用确认句柄。
    /// 消费者应始终使用此方法或始终使用 `Stream` 接口。
    pub async fn next_dispatch(&mut self) -> Option<(Envelope, Option<GatewayAcknowledgement>)> {
        self.receiver.recv().await
    }
}

impl Stream for GatewayStream {
    type Item = Envelope;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut pending = match self.pending.take() {
            Some(pending) => pending,
            None => {
                let Some((envelope, acknowledgement)) =
                    std::task::ready!(self.receiver.poll_recv(context))
                else {
                    return Poll::Ready(None);
                };
                let Some(acknowledgement) = acknowledgement else {
                    return Poll::Ready(Some(envelope));
                };
                Box::pin(async move {
                    acknowledgement.acknowledge().await;
                    envelope
                })
            }
        };
        match pending.as_mut().poll(context) {
            Poll::Ready(envelope) => Poll::Ready(Some(envelope)),
            Poll::Pending => {
                self.pending = Some(pending);
                Poll::Pending
            }
        }
    }
}

impl Drop for GatewayStream {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

/// 启动 Gateway 事件源。
pub fn connect(
    client: Arc<Client>,
    config: GatewayConfig,
    store: Arc<dyn SessionStore>,
) -> GatewayStream {
    let (sender, receiver) = mpsc::channel(config.event_capacity.max(1));
    let cancel = CancellationToken::new();
    let online = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn(run(
        client,
        config,
        store,
        cancel.clone(),
        sender,
        online.clone(),
    ));
    GatewayStream {
        receiver,
        pending: None,
        cancel,
        task,
        online,
    }
}

#[derive(Debug)]
enum Failure {
    Fatal(Error),
    Reconnect { reason: String, ready: bool },
}

fn reconnect(reason: impl Into<String>, ready: bool) -> Failure {
    Failure::Reconnect {
        reason: reason.into(),
        ready,
    }
}

struct DiscoveredGateway {
    url: Url,
    shards: u32,
    max_concurrency: u32,
}

async fn discover_gateway(client: &Client) -> Result<DiscoveredGateway, Failure> {
    match client.gateway_bot().await {
        Ok(bot) => {
            let url = validate_gateway_url(&bot.url).map_err(Failure::Fatal)?;
            let max_concurrency = bot
                .session_start_limit
                .as_ref()
                .map(|limit| limit.max_concurrency)
                .unwrap_or(1)
                .max(1);
            Ok(DiscoveredGateway {
                url,
                shards: bot.shards,
                max_concurrency,
            })
        }
        Err(Error::Api {
            http_status: 404, ..
        }) => {
            let raw_url = client
                .gateway_url()
                .await
                .map_err(|error| client_failure(error, "GET /gateway"))?;
            let url = validate_gateway_url(&raw_url).map_err(Failure::Fatal)?;
            Ok(DiscoveredGateway {
                url,
                shards: 1,
                max_concurrency: 1,
            })
        }
        Err(error) => Err(client_failure(error, "GET /gateway/bot")),
    }
}

fn resolve_shards(setting: ShardConfig, recommended: u32) -> Vec<Shard> {
    debug_assert!(setting.validate().is_ok());
    debug_assert!(recommended >= 1);
    match setting {
        ShardConfig::Auto => (0..recommended)
            .map(|id| Shard {
                id,
                count: recommended,
            })
            .collect(),
        ShardConfig::Count(count) => (0..count).map(|id| Shard { id, count }).collect(),
        ShardConfig::Single { id, count } => vec![Shard { id, count }],
    }
}

struct IdentifyWindow {
    used: usize,
    until: Instant,
}

struct IdentifyLimiter {
    max_concurrency: usize,
    delay: Duration,
    window: tokio::sync::Mutex<IdentifyWindow>,
}

impl IdentifyLimiter {
    fn new(max_concurrency: u32, delay: Duration) -> Self {
        Self {
            max_concurrency: usize::try_from(max_concurrency.max(1)).unwrap_or(1),
            delay,
            window: tokio::sync::Mutex::new(IdentifyWindow {
                used: 0,
                until: Instant::now(),
            }),
        }
    }

    async fn acquire(&self, cancel: &CancellationToken) -> bool {
        if cancel.is_cancelled() {
            return false;
        }
        if self.delay.is_zero() {
            return true;
        }
        let mut window = self.window.lock().await;
        if cancel.is_cancelled() {
            return false;
        }
        let now = Instant::now();
        if window.used == 0 || now >= window.until {
            window.used = 1;
            window.until = now + self.delay;
            return true;
        }
        if window.used < self.max_concurrency {
            window.used += 1;
            return true;
        }
        let wait = window.until.saturating_duration_since(now);
        tokio::select! {
            _ = cancel.cancelled() => false,
            _ = tokio::time::sleep(wait) => {
                window.used = 1;
                window.until = Instant::now() + self.delay;
                true
            }
        }
    }
}

struct OnlineTracker {
    online: Arc<AtomicBool>,
    connected: std::sync::Mutex<usize>,
}

impl OnlineTracker {
    fn new(online: Arc<AtomicBool>) -> Self {
        Self {
            online,
            connected: std::sync::Mutex::new(0),
        }
    }

    fn enter(self: &Arc<Self>) -> OnlineGuard {
        let mut connected = self
            .connected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *connected += 1;
        self.online.store(true, Ordering::Release);
        OnlineGuard(self.clone())
    }

    fn leave(&self) {
        let mut connected = self
            .connected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *connected = connected.saturating_sub(1);
        self.online.store(*connected > 0, Ordering::Release);
    }
}

struct OnlineGuard(Arc<OnlineTracker>);

impl Drop for OnlineGuard {
    fn drop(&mut self) {
        self.0.leave();
    }
}

async fn run(
    client: Arc<Client>,
    config: GatewayConfig,
    store: Arc<dyn SessionStore>,
    cancel: CancellationToken,
    out: mpsc::Sender<DispatchItem>,
    online: Arc<AtomicBool>,
) {
    if let Err(error) = config.shard.validate() {
        tracing::warn!(
            reason = %error.log_detail(),
            "QQ Gateway terminated by invalid shard configuration"
        );
        return;
    }
    let mut backoff = config.reconnect_initial;
    let discovered = loop {
        if cancel.is_cancelled() {
            return;
        }
        match discover_gateway(&client).await {
            Ok(discovered) => break discovered,
            Err(Failure::Fatal(error)) => {
                tracing::warn!(
                    reason = %error.log_detail(),
                    "QQ Gateway terminated by a non-recoverable error"
                );
                return;
            }
            Err(Failure::Reconnect { reason, .. }) => {
                tracing::warn!(reason, "QQ Gateway discovery retrying");
                sleep_or_cancel(backoff, &cancel).await;
                backoff = (backoff * 2).min(config.reconnect_max);
            }
        }
    };
    let shards = resolve_shards(config.shard, discovered.shards);
    let tracker = Arc::new(OnlineTracker::new(online));
    let limiter = Arc::new(IdentifyLimiter::new(
        discovered.max_concurrency,
        config.identify_delay,
    ));
    let mut tasks = JoinSet::new();
    for shard in shards {
        let runner = ShardRunner {
            client: client.clone(),
            config: config.clone(),
            shard,
            initial_url: Some(discovered.url.clone()),
            checkpoint: Arc::new(CheckpointWriter::new(store.clone(), shard)),
            cancel: cancel.clone(),
            out: out.clone(),
            tracker: tracker.clone(),
            limiter: limiter.clone(),
            session: None,
        };
        tasks.spawn(async move { runner.run().await });
    }
    while let Some(result) = tasks.join_next().await {
        if let Err(error) = &result {
            tracing::warn!(reason = %error, "QQ Gateway shard task failed");
        }
        if matches!(result, Ok(true) | Err(_)) {
            cancel.cancel();
        }
    }
}

struct ShardRunner {
    client: Arc<Client>,
    config: GatewayConfig,
    shard: Shard,
    initial_url: Option<Url>,
    checkpoint: Arc<CheckpointWriter>,
    cancel: CancellationToken,
    out: mpsc::Sender<DispatchItem>,
    tracker: Arc<OnlineTracker>,
    limiter: Arc<IdentifyLimiter>,
    session: Option<Session>,
}

enum LoopAction {
    Continue,
    Break(bool),
}

impl ShardRunner {
    async fn run(mut self) -> bool {
        self.load_persisted_session().await;
        let mut backoff = self.config.reconnect_initial;
        let mut fatal = false;
        loop {
            if self.cancel.is_cancelled() {
                break;
            }
            match self.run_once().await {
                Ok(ready) => {
                    if self.cancel.is_cancelled() {
                        break;
                    }
                    if ready {
                        backoff = self.config.reconnect_initial;
                    }
                    sleep_or_cancel(backoff, &self.cancel).await;
                    backoff = (backoff * 2).min(self.config.reconnect_max);
                }
                Err(Failure::Fatal(error)) => {
                    tracing::warn!(
                        shard_id = self.shard.id,
                        shard_count = self.shard.count,
                        reason = %error.log_detail(),
                        "QQ Gateway terminated by a non-recoverable error"
                    );
                    fatal = true;
                    break;
                }
                Err(Failure::Reconnect { reason, ready }) => {
                    tracing::warn!(
                        shard_id = self.shard.id,
                        shard_count = self.shard.count,
                        reason,
                        ready,
                        "QQ Gateway reconnecting"
                    );
                    if ready {
                        backoff = self.config.reconnect_initial;
                    }
                    sleep_or_cancel(backoff, &self.cancel).await;
                    backoff = (backoff * 2).min(self.config.reconnect_max);
                }
            }
        }
        fatal
    }

    async fn load_persisted_session(&mut self) {
        self.session = match self.checkpoint.store.load(self.shard.id).await {
            Ok(Some(session))
                if session.intents == self.config.intents.bits()
                    && session.shard_count == self.shard.count =>
            {
                self.checkpoint
                    .activate(&session.session_id, Some(session.seq))
                    .await;
                Some(session)
            }
            Ok(Some(_)) => {
                tracing::info!(
                    shard_id = self.shard.id,
                    shard_count = self.shard.count,
                    "persisted Gateway session intents or shard count changed; starting a new session"
                );
                self.checkpoint.clear().await;
                None
            }
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(
                    shard_id = self.shard.id,
                    shard_count = self.shard.count,
                    reason = %error.log_detail(),
                    "cannot load persisted Gateway session; starting without Resume"
                );
                None
            }
        };
    }

    async fn run_once(&mut self) -> Result<bool, Failure> {
        let url = match self.initial_url.take() {
            Some(url) => url,
            None => discover_gateway(&self.client).await?.url,
        };
        tracing::info!(
            shard_id = self.shard.id,
            shard_count = self.shard.count,
            endpoint = %url.origin().ascii_serialization(),
            "QQ Gateway connecting"
        );
        let mut socket_config = WebSocketConfig::default();
        socket_config.max_message_size = Some(MAX_MESSAGE_BYTES);
        socket_config.max_frame_size = Some(MAX_MESSAGE_BYTES);
        let (socket, _) = timeout(
            CONNECT_TIMEOUT,
            tokio_tungstenite::connect_async_with_config(url.as_str(), Some(socket_config), false),
        )
        .await
        .map_err(|error| reconnect(format!("gateway connect timed out: {error}"), false))?
        .map_err(|error| {
            reconnect(
                format!(
                    "gateway handshake failed: {}",
                    diagnostics::websocket(&error)
                ),
                false,
            )
        })?;
        tracing::info!(
            shard_id = self.shard.id,
            shard_count = self.shard.count,
            "QQ Gateway WebSocket connected"
        );
        let _guard = self.tracker.enter();

        let (mut sink, mut stream) = socket.split();
        let (control_tx, mut control_rx) = mpsc::channel::<Control>(8);
        let writer = tokio::spawn(async move {
            while let Some(frame) = control_rx.recv().await {
                let message = match frame {
                    Control::Text(text) => Message::Text(text.into()),
                    Control::Pong(data) => Message::Pong(data.into()),
                };
                sink.send(message)
                    .await
                    .map_err(|error| diagnostics::websocket(&error))?;
            }
            Ok(())
        });
        let (fail_tx, mut fail_rx) = mpsc::channel::<&'static str>(1);
        let deadline = tokio::time::sleep(self.config.ready_timeout);
        tokio::pin!(deadline);

        let mut conn = ShardConnection::new(self, control_tx, writer, fail_tx);
        let result = loop {
            tokio::select! {
                biased;
                _ = conn.runner.cancel.cancelled() => break Ok(conn.ready),
                writer_result = &mut conn.writer => {
                    break Err(reconnect(writer_stopped(writer_result), conn.ready));
                }
                reason = fail_rx.recv() => {
                    break Err(reconnect(reason.unwrap_or("heartbeat stopped"), conn.ready));
                }
                _ = &mut deadline, if !conn.ready => {
                    break Err(reconnect("gateway ready timeout", false));
                }
                incoming = stream.next() => {
                    let Some(incoming) = incoming else {
                        break Err(reconnect("gateway peer disconnected", conn.ready));
                    };
                    let message = match incoming {
                        Ok(message) => message,
                        Err(error) => {
                            break Err(reconnect(
                                format!("gateway receive failed: {}", diagnostics::websocket(&error)),
                                conn.ready,
                            ));
                        }
                    };
                    match conn.handle_message(message, deadline.as_mut()).await {
                        Ok(LoopAction::Continue) => {}
                        Ok(LoopAction::Break(ready)) => break Ok(ready),
                        Err(failure) => break Err(failure),
                    }
                }
            }
        };

        conn.shutdown();
        result
    }
}

struct ShardConnection<'a> {
    runner: &'a mut ShardRunner,
    control_tx: mpsc::Sender<Control>,
    writer: JoinHandle<Result<(), String>>,
    fail_tx: mpsc::Sender<&'static str>,
    sequence: Arc<AtomicU64>,
    ack_pending: Arc<AtomicBool>,
    backpressured: Arc<AtomicBool>,
    heartbeat: Option<JoinHandle<()>>,
    hello: bool,
    ready: bool,
    last_seq: Option<u64>,
}

impl<'a> ShardConnection<'a> {
    fn new(
        runner: &'a mut ShardRunner,
        control_tx: mpsc::Sender<Control>,
        writer: JoinHandle<Result<(), String>>,
        fail_tx: mpsc::Sender<&'static str>,
    ) -> Self {
        let initial_seq = runner.session.as_ref().map(|s| s.seq);
        Self {
            runner,
            control_tx,
            writer,
            fail_tx,
            sequence: Arc::new(AtomicU64::new(initial_seq.unwrap_or(0))),
            ack_pending: Arc::new(AtomicBool::new(false)),
            backpressured: Arc::new(AtomicBool::new(false)),
            heartbeat: None,
            hello: false,
            ready: false,
            last_seq: initial_seq,
        }
    }

    fn shutdown(&mut self) {
        if let Some(heartbeat) = self.heartbeat.take() {
            heartbeat.abort();
        }
        self.writer.abort();
    }
}

impl Drop for ShardConnection<'_> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl<'a> ShardConnection<'a> {
    async fn send_control(&mut self, frame: Control) -> Result<(), Failure> {
        if self.control_tx.send(frame).await.is_err() {
            return Err(reconnect(
                writer_stopped((&mut self.writer).await),
                self.ready,
            ));
        }
        Ok(())
    }

    async fn reset_session(&mut self) {
        self.runner.session = None;
        self.sequence.store(0, Ordering::Release);
        self.runner.checkpoint.clear().await;
    }

    async fn handle_message(
        &mut self,
        message: Message,
        deadline: Pin<&mut tokio::time::Sleep>,
    ) -> Result<LoopAction, Failure> {
        match message {
            Message::Text(text) => self.handle_text_frame(&text, deadline).await,
            Message::Ping(payload) => {
                self.send_control(Control::Pong(payload.to_vec())).await?;
                Ok(LoopAction::Continue)
            }
            Message::Close(frame) => Err(self.handle_close(frame).await),
            _ => Ok(LoopAction::Continue),
        }
    }

    async fn handle_text_frame(
        &mut self,
        text: &str,
        deadline: Pin<&mut tokio::time::Sleep>,
    ) -> Result<LoopAction, Failure> {
        let payload: Value = serde_json::from_str(text).map_err(|error| {
            reconnect(format!("gateway sent invalid JSON: {error}"), self.ready)
        })?;
        match payload.get("op").and_then(Value::as_u64) {
            Some(10) => self.handle_hello(&payload, deadline).await,
            Some(11) => {
                self.ack_pending.store(false, Ordering::Release);
                Ok(LoopAction::Continue)
            }
            Some(1) => {
                let payload = heartbeat_payload(self.sequence.load(Ordering::Acquire));
                self.send_control(Control::Text(payload.to_string()))
                    .await?;
                Ok(LoopAction::Continue)
            }
            Some(7) => Err(reconnect("gateway requested reconnect", self.ready)),
            Some(9) => {
                tracing::warn!("QQ Gateway invalidated the session; clearing it");
                self.reset_session().await;
                Err(reconnect("gateway invalidated the session", false))
            }
            Some(0) => self.handle_dispatch(payload).await,
            _ => Ok(LoopAction::Continue),
        }
    }

    async fn handle_hello(
        &mut self,
        payload: &Value,
        deadline: Pin<&mut tokio::time::Sleep>,
    ) -> Result<LoopAction, Failure> {
        if self.hello {
            return Err(reconnect("gateway sent duplicate hello", self.ready));
        }
        let interval = payload["d"]["heartbeat_interval"]
            .as_u64()
            .filter(|value| (1..=300_000).contains(value));
        let Some(interval) = interval else {
            return Err(Failure::Fatal(Error::decode(
                "gateway hello omitted a valid heartbeat_interval",
            )));
        };
        self.hello = true;
        let token = self
            .runner
            .client
            .access_token()
            .await
            .map_err(|error| client_failure(error, "access token unavailable"))?;
        let auth = match self.runner.session.as_ref() {
            Some(session) => json!({
                "op": 6,
                "d": {
                    "token": format!("QQBot {token}"),
                    "session_id": session.session_id,
                    "seq": session.seq,
                }
            }),
            None => {
                if !self.runner.limiter.acquire(&self.runner.cancel).await {
                    return Ok(LoopAction::Break(self.ready));
                }
                json!({
                    "op": 2,
                    "d": {
                        "token": format!("QQBot {token}"),
                        "intents": self.runner.config.intents.bits(),
                        "shard": [self.runner.shard.id, self.runner.shard.count],
                    }
                })
            }
        };
        self.send_control(Control::Text(auth.to_string())).await?;
        // 排队等待 IdentifyLimiter 耗时不计入鉴权后的 READY 超时窗口。
        deadline.reset(Instant::now() + self.runner.config.ready_timeout);
        self.heartbeat = Some(spawn_heartbeat(
            interval,
            self.control_tx.clone(),
            self.sequence.clone(),
            self.ack_pending.clone(),
            self.backpressured.clone(),
            self.fail_tx.clone(),
            self.runner.cancel.clone(),
        ));
        Ok(LoopAction::Continue)
    }

    async fn handle_dispatch(&mut self, mut payload: Value) -> Result<LoopAction, Failure> {
        let seq = payload.get("s").and_then(Value::as_u64);
        let event_type = payload.get("t").and_then(Value::as_str).unwrap_or_default();
        if event_type == "RESUMED" && self.runner.session.is_some() && !self.ready {
            self.ready = true;
            tracing::info!(
                shard_id = self.runner.shard.id,
                shard_count = self.runner.shard.count,
                "QQ Gateway session resumed"
            );
        }
        if event_type != "READY"
            && let (Some(seq), Some(prev)) = (seq, self.last_seq)
            && seq <= prev
        {
            return Ok(LoopAction::Continue);
        }
        tracing::debug!(
            source = "gateway",
            shard_id = self.runner.shard.id,
            event_type,
            seq,
            payload = %crate::redact::value(&payload),
            "QQ raw event received"
        );
        let (event_type, event_id, data) = match payload.as_object_mut() {
            Some(map) => {
                let event_type = match map.remove("t") {
                    Some(Value::String(event_type)) => event_type,
                    _ => String::new(),
                };
                let event_id = match map.remove("id") {
                    Some(Value::String(id)) => Some(id),
                    _ => None,
                };
                let data = map.remove("d").unwrap_or(Value::Null);
                (event_type, event_id, data)
            }
            None => (String::new(), None, Value::Null),
        };
        if event_type == "READY" {
            let session_id = data
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty());
            let Some(session_id) = session_id else {
                return Err(Failure::Fatal(Error::decode(
                    "gateway READY omitted session_id",
                )));
            };
            let new_session = Session {
                session_id: session_id.to_owned(),
                seq: seq.unwrap_or(0),
                intents: self.runner.config.intents.bits(),
                shard_count: self.runner.shard.count,
            };
            self.last_seq = seq;
            self.runner.checkpoint.activate(session_id, None).await;
            self.runner.session = Some(new_session);
            self.ready = true;
            tracing::info!(
                shard_id = self.runner.shard.id,
                shard_count = self.runner.shard.count,
                "QQ Gateway ready"
            );
        }
        if let Some(seq) = seq {
            self.last_seq = Some(seq);
            self.sequence.store(seq, Ordering::Release);
            if let Some(current) = self.runner.session.as_mut() {
                current.seq = seq;
            }
        }
        let envelope = Envelope::parse(
            event_id,
            if event_type.is_empty() {
                "UNKNOWN"
            } else {
                &event_type
            },
            data,
        );
        self.backpressured.store(true, Ordering::Release);
        let confirmed_sequence = seq.or((event_type == "READY").then_some(0));
        let acknowledgement = self
            .runner
            .checkpoint
            .acknowledgement(confirmed_sequence, self.runner.config.intents.bits())
            .await;
        let sent = tokio::select! {
            _ = self.runner.cancel.cancelled() => return Ok(LoopAction::Break(self.ready)),
            sent = self.runner.out.send((envelope, acknowledgement)) => sent,
        };
        self.backpressured.store(false, Ordering::Release);
        if sent.is_err() {
            return Ok(LoopAction::Break(self.ready));
        }
        Ok(LoopAction::Continue)
    }

    async fn handle_close(
        &mut self,
        frame: Option<tokio_tungstenite::tungstenite::protocol::CloseFrame>,
    ) -> Failure {
        let code = frame.as_ref().map(|frame| u16::from(frame.code));
        if let Some(code) = code {
            let detail = crate::error::ws_codes::reason(code).unwrap_or("unknown");
            tracing::warn!(
                shard_id = self.runner.shard.id,
                shard_count = self.runner.shard.count,
                close_code = code,
                reason = detail,
                "QQ Gateway closed by peer"
            );
            if crate::error::ws_codes::is_fatal(code) {
                return Failure::Fatal(Error::auth(format!(
                    "gateway rejected connection: {detail} (close code {code})"
                )));
            }
            if crate::error::ws_codes::should_reset_session(code) {
                self.reset_session().await;
            }
        }
        reconnect("gateway closed by peer", self.ready)
    }
}

async fn sleep_or_cancel(duration: Duration, cancel: &CancellationToken) {
    tokio::select! {
        _ = cancel.cancelled() => {}
        _ = tokio::time::sleep(duration) => {}
    }
}

enum Control {
    Text(String),
    Pong(Vec<u8>),
}

fn writer_stopped(result: Result<Result<(), String>, tokio::task::JoinError>) -> String {
    match result {
        Ok(Ok(())) => "gateway writer control channel closed".into(),
        Ok(Err(detail)) => format!("gateway write failed: {detail}"),
        Err(error) => format!("gateway writer failed: {error}"),
    }
}

fn spawn_heartbeat(
    interval_ms: u64,
    control: mpsc::Sender<Control>,
    sequence: Arc<AtomicU64>,
    ack_pending: Arc<AtomicBool>,
    backpressured: Arc<AtomicBool>,
    fail: mpsc::Sender<&'static str>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    let interval = Duration::from_millis(interval_ms);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval_at(Instant::now() + interval, interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    // 下游背压时读取循环暂停，无法及时收 op=11 ACK，此时跳过超时判死但仍继续发心跳保活。
                    let is_backpressured = backpressured.load(Ordering::Acquire);
                    if !is_backpressured && ack_pending.swap(true, Ordering::AcqRel) {
                        let _ = fail.send("gateway heartbeat acknowledgement timed out").await;
                        break;
                    }
                    let payload = heartbeat_payload(sequence.load(Ordering::Acquire));
                    if control.send(Control::Text(payload.to_string())).await.is_err() {
                        let _ = fail.send("gateway heartbeat send failed").await;
                        break;
                    }
                }
            }
        }
    })
}

fn heartbeat_payload(sequence: u64) -> Value {
    json!({
        "op": 1,
        "d": if sequence == 0 { Value::Null } else { Value::from(sequence) },
    })
}

fn client_failure(error: Error, operation: &'static str) -> Failure {
    if let Error::Auth(detail) = error {
        Failure::Fatal(Error::auth(format!("{operation}: {detail}")))
    } else {
        reconnect(format!("{operation}: {}", error.log_detail()), false)
    }
}

fn validate_gateway_url(raw: &str) -> Result<Url, Error> {
    let url =
        Url::parse(raw).map_err(|error| Error::decode(format!("invalid gateway URL: {error}")))?;
    let loopback = match url.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(host)) => host.is_loopback(),
        Some(url::Host::Ipv6(host)) => host.is_loopback(),
        None => false,
    };
    if !(url.scheme() == "wss" || url.scheme() == "ws" && loopback)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::decode(
            "gateway URL must use WSS (or WS on loopback) without credentials or fragment",
        ));
    }
    Ok(url)
}
