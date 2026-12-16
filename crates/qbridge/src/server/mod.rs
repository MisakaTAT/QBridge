//! OB11 服务端：HTTP API、正向/反向 WebSocket、HTTP POST 与动作队列。

pub mod http;
pub mod post;
pub mod reverse;
pub mod session;
pub mod ws;

use crate::{
    error::ActionError,
    infra::{Backlog, OutboxStore, WEBSOCKET_OUTBOX, unix_now},
};
use async_trait::async_trait;
use qbridge_ob11::{
    Action, Call, Event, EventKind, MessageFormat, Mode, Response, Target,
    event::{BotStatus, LifecycleType, MetaEvent},
    quick_operation,
};
use serde::Serialize;
use serde_json::{Map, Value};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Notify, Semaphore, broadcast, mpsc};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::Instrument;
use url::Url;

const ASYNC_CONCURRENCY: usize = 16;
const OUTBOX_POLL: Duration = Duration::from_secs(1);
const WS_BACKPRESSURE_POLL: Duration = Duration::from_millis(50);
const OUTBOX_BATCH: usize = 8;

#[derive(Debug, Clone, PartialEq)]
pub enum ActionOutcome {
    Ok(Value),
    Accepted,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct HttpPostDeliveryStats {
    pub queued: usize,
    pub queue_rejected: u64,
    pub retry_exhausted: u64,
    pub persistent_pending: Option<u64>,
    pub oldest_wait_secs: Option<u64>,
    pub targets: Vec<PostTargetStats>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PostTargetStats {
    pub index: usize,
    pub queued: usize,
    pub queue_rejected: u64,
    pub retry_exhausted: u64,
    pub persistent_pending: Option<u64>,
    pub oldest_wait_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct EventDeliveryStats {
    pub http_post: HttpPostDeliveryStats,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CallContext {
    event_delivery: EventDeliveryStats,
}

impl CallContext {
    pub fn new(event_delivery: EventDeliveryStats) -> Self {
        Self { event_delivery }
    }

    pub fn event_delivery(&self) -> &EventDeliveryStats {
        &self.event_delivery
    }
}

#[async_trait]
pub trait Handler: Send + Sync + 'static {
    fn self_id(&self) -> i64;
    async fn call(&self, call: Call, context: CallContext) -> Result<ActionOutcome, ActionError>;

    /// 判断快速操作里的文本/表情回复是否需要自动附加发送者 `@`。
    fn should_mention_sender(&self, _reply: &qbridge_ob11::Message) -> bool {
        true
    }

    fn expand_quick_operation(
        &self,
        context: &serde_json::Map<String, Value>,
        operation: &serde_json::Map<String, Value>,
    ) -> Result<Vec<quick_operation::ExpandedAction>, qbridge_ob11::action::ParseError> {
        quick_operation::expand_with_sender_mention(self.self_id(), context, operation, |reply| {
            self.should_mention_sender(reply)
        })
    }

    async fn post_message_operation(
        &self,
        _context: &serde_json::Map<String, Value>,
        _operation: &serde_json::Map<String, Value>,
    ) -> Option<Result<(), ActionError>> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct PostTargetConfig {
    pub url: Url,
    pub secret: Option<String>,
    pub timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct HubOptions {
    pub message_format: MessageFormat,
    pub access_token: Option<String>,
    pub max_body_bytes: usize,
    pub max_ws_bytes: usize,
    pub queue_capacity: usize,
    pub rate_limit: Duration,
    pub heartbeat_ms: u64,
    pub online: Arc<AtomicBool>,
    pub http_posts: Vec<PostTargetConfig>,
}

impl Default for HubOptions {
    fn default() -> Self {
        Self {
            message_format: MessageFormat::Array,
            access_token: None,
            max_body_bytes: 64 * 1024 * 1024,
            max_ws_bytes: 64 * 1024 * 1024,
            queue_capacity: 256,
            rate_limit: Duration::from_millis(500),
            heartbeat_ms: 15_000,
            online: Arc::new(AtomicBool::new(true)),
            http_posts: Vec::new(),
        }
    }
}

struct PostTarget {
    queue: mpsc::Sender<post::Delivery>,
    rejected: AtomicU64,
    exhausted: AtomicU64,
}

pub struct Hub {
    handler: Arc<dyn Handler>,
    format: MessageFormat,
    access_token: Option<String>,
    max_body_bytes: usize,
    max_ws_bytes: usize,
    events: broadcast::Sender<Arc<str>>,
    events_capacity: usize,
    ws_consumed: Arc<Notify>,
    post_targets: Vec<PostTarget>,
    outbox: Option<Arc<dyn OutboxStore>>,
    async_tx: mpsc::Sender<Queued>,
    rate_tx: mpsc::Sender<Queued>,
    cancel: CancellationToken,
    tasks: TaskTracker,
    shutting_down: AtomicBool,
    next_request: AtomicU64,
    heartbeat_ms: u64,
    online: Arc<AtomicBool>,
    pub(crate) post_client: reqwest::Client,
}

struct Queued {
    action: Action,
    span: tracing::Span,
    started: Instant,
}

#[derive(Debug, Default)]
struct ActionIds {
    user_id: Option<i64>,
    group_id: Option<i64>,
}

enum ParsedRequest {
    Dispatch {
        call: Call,
        ids: ActionIds,
        echo: Option<Value>,
    },
    Reject(Response),
}

impl ActionIds {
    fn from_params(params: &Map<String, Value>) -> Self {
        let extract = |map: &Map<String, Value>| {
            let id = |key: &str| {
                let value = map.get(key)?;
                value
                    .as_i64()
                    .or_else(|| value.as_str()?.trim().parse().ok())
            };
            Self {
                user_id: id("user_id"),
                group_id: id("group_id"),
            }
        };
        let ids = extract(params);
        if ids.user_id.is_none()
            && ids.group_id.is_none()
            && let Some(context) = params.get("context").and_then(Value::as_object)
        {
            return extract(context);
        }
        ids
    }

    fn from_action(action: &Action) -> Self {
        let (user_id, group_id) = match action {
            Action::SendMsg(request) => match request.target {
                Target::Private(id) => (Some(id), None),
                Target::Group(id) => (None, Some(id)),
            },
            Action::GetGroupInfo(request) => (None, Some(request.group_id)),
            Action::GetGroupMemberList(request) => (None, Some(request.group_id)),
            Action::GetStrangerInfo(request) => (Some(request.user_id), None),
            Action::GetGroupMemberInfo(request) => (Some(request.user_id), Some(request.group_id)),
            Action::SetGroupBan(request) => (Some(request.user_id), Some(request.group_id)),
            Action::SetGroupKick(request) => (Some(request.user_id), Some(request.group_id)),
            Action::HandleQuickOperation(request) => return Self::from_params(&request.context),
            Action::Extension { params, .. } => return Self::from_params(params),
            _ => return Self::default(),
        };
        Self { user_id, group_id }
    }
}

impl Hub {
    pub fn new(handler: Arc<dyn Handler>, options: HubOptions) -> Arc<Self> {
        Self::build(handler, options, None)
    }

    pub(crate) fn with_outbox(
        handler: Arc<dyn Handler>,
        options: HubOptions,
        outbox: Option<Arc<dyn OutboxStore>>,
        websocket: bool,
    ) -> Arc<Self> {
        let hub = Self::build(handler, options, outbox);
        if websocket {
            hub.spawn_websocket_delivery();
        }
        hub
    }

    fn build(
        handler: Arc<dyn Handler>,
        options: HubOptions,
        outbox: Option<Arc<dyn OutboxStore>>,
    ) -> Arc<Self> {
        let capacity = options.queue_capacity.max(1);
        let events_capacity = capacity.max(16);
        let (events, _) = broadcast::channel(events_capacity);
        let ws_consumed = Arc::new(Notify::new());
        let (async_tx, async_rx) = mpsc::channel(capacity);
        let (rate_tx, rate_rx) = mpsc::channel(capacity);
        let mut post_targets = Vec::new();
        let mut post_receivers = Vec::new();
        for _ in 0..options.http_posts.len() {
            let (sender, receiver) = mpsc::channel(capacity);
            post_targets.push(PostTarget {
                queue: sender,
                rejected: AtomicU64::new(0),
                exhausted: AtomicU64::new(0),
            });
            post_receivers.push(receiver);
        }
        let post_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| {
                tracing::warn!(
                    "cannot build the HTTP POST client; redirects stay enabled by default"
                );
                reqwest::Client::new()
            });
        let hub = Arc::new(Self {
            handler,
            format: options.message_format,
            access_token: options.access_token,
            max_body_bytes: options.max_body_bytes,
            max_ws_bytes: options.max_ws_bytes,
            events,
            events_capacity,
            ws_consumed,
            post_targets,
            outbox,
            async_tx,
            rate_tx,
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
            shutting_down: AtomicBool::new(false),
            next_request: AtomicU64::new(1),
            heartbeat_ms: options.heartbeat_ms,
            online: options.online,
            post_client,
        });
        spawn_action_workers(&hub, async_rx, rate_rx, options.rate_limit);
        for (index, (config, receiver)) in options
            .http_posts
            .into_iter()
            .zip(post_receivers)
            .enumerate()
        {
            post::spawn(&hub, config, receiver, index);
        }
        if hub.heartbeat_ms > 0 {
            spawn_heartbeat(&hub);
        }
        hub
    }

    pub fn self_id(&self) -> i64 {
        self.handler.self_id()
    }

    pub fn online(&self) -> Arc<AtomicBool> {
        self.online.clone()
    }

    pub fn message_format(&self) -> MessageFormat {
        self.format
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<str>> {
        let receiver = self.events.subscribe();
        if let Some(outbox) = &self.outbox {
            outbox.notify();
        }
        receiver
    }

    pub(crate) fn notify_ws_consumed(&self) {
        self.ws_consumed.notify_one();
    }

    pub(crate) fn outbox(&self) -> Option<&Arc<dyn OutboxStore>> {
        self.outbox.as_ref()
    }

    pub(crate) fn publish_inbound(&self, event: Event) {
        if let Some(outbox) = &self.outbox
            && matches!(event.kind, EventKind::Message(_))
        {
            tracing::debug!(
                event = %qbridge_qq::redact::value(&event.to_value(self.format)),
                "OB11 message queued for delivery"
            );
            outbox.notify();
        } else {
            self.publish(event);
        }
    }

    fn spawn_websocket_delivery(self: &Arc<Self>) {
        let Some(outbox) = self.outbox.clone() else {
            return;
        };
        let mut changed = outbox.subscribe();
        let events = self.events.clone();
        let watermark = (self.events_capacity / 2).max(1);
        let ws_consumed = self.ws_consumed.clone();
        let cancel = self.cancellation();
        self.spawn_background(async move {
            let mut completed = Vec::with_capacity(OUTBOX_BATCH);
            loop {
                if cancel.is_cancelled() {
                    break;
                }
                let _ = changed.borrow_and_update();
                let mut retry_poll = false;
                let mut backpressured = false;
                if !completed.is_empty() || events.receiver_count() > 0 {
                    let result = async {
                        if completed.is_empty() {
                            if events.len() >= watermark {
                                backpressured = true;
                                return Ok(false);
                            }
                            let budget = (watermark - events.len()).clamp(1, OUTBOX_BATCH);
                            for item in outbox.pending(WEBSOCKET_OUTBOX.into(), budget).await? {
                                if cancel.is_cancelled() {
                                    break;
                                }
                                if item.expires > outbox.now() {
                                    if events.len() >= watermark {
                                        backpressured = true;
                                        break;
                                    }
                                    if events.send(item.payload.into()).is_err() {
                                        break;
                                    }
                                }
                                completed.push(item.id);
                                tokio::task::yield_now().await;
                            }
                        }
                        if completed.is_empty() {
                            return Ok(false);
                        }
                        outbox.complete(WEBSOCKET_OUTBOX.into(), &completed).await?;
                        completed.clear();
                        Ok::<_, String>(!backpressured)
                    }
                    .await;
                    match result {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(error) => {
                            retry_poll = true;
                            tracing::warn!(reason = %error, "could not drain WebSocket message outbox");
                        }
                    }
                }
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = changed.changed(), if !backpressured => {},
                    _ = ws_consumed.notified(), if backpressured => {},
                    _ = tokio::time::sleep(WS_BACKPRESSURE_POLL), if backpressured => {},
                    _ = tokio::time::sleep(OUTBOX_POLL), if retry_poll => {},
                }
            }
        });
    }

    pub(crate) fn access_token(&self) -> Option<&str> {
        self.access_token.as_deref()
    }

    pub(crate) fn max_body_bytes(&self) -> usize {
        self.max_body_bytes
    }

    pub(crate) fn max_ws_bytes(&self) -> usize {
        self.max_ws_bytes
    }

    pub(crate) fn cancellation(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// 序列化一次，字符串广播给 WS，JSON 同时进入每个 POST 队列。
    pub fn publish(&self, event: Event) {
        let value = event.to_value(self.format);
        let post_type = value.get("post_type").and_then(Value::as_str);
        tracing::debug!(
            post_type,
            event = %qbridge_qq::redact::value(&value),
            "OB11 event published"
        );
        let text = match serde_json::to_string(&value) {
            Ok(text) => Arc::<str>::from(text),
            Err(error) => {
                tracing::warn!(reason = %error, "cannot serialize an OB11 event");
                return;
            }
        };
        let value = Arc::new(value);
        let _ = self.events.send(text.clone());
        for (index, target) in self.post_targets.iter().enumerate() {
            let delivery = post::Delivery {
                text: text.clone(),
                value: value.clone(),
            };
            if let Err(error) = target.queue.try_send(delivery) {
                target.rejected.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    target = index,
                    reason = if matches!(error, mpsc::error::TrySendError::Full(_)) {
                        "queue full"
                    } else {
                        "closed"
                    },
                    "HTTP POST delivery queue rejected an event"
                );
            }
        }
    }

    pub fn delivery_stats(&self) -> EventDeliveryStats {
        let mut stats = HttpPostDeliveryStats::default();
        for (index, target) in self.post_targets.iter().enumerate() {
            let queued = target
                .queue
                .max_capacity()
                .saturating_sub(target.queue.capacity());
            let queue_rejected = target.rejected.load(Ordering::Relaxed);
            let retry_exhausted = target.exhausted.load(Ordering::Relaxed);
            stats.queued += queued;
            stats.queue_rejected += queue_rejected;
            stats.retry_exhausted += retry_exhausted;
            stats.targets.push(PostTargetStats {
                index,
                queued,
                queue_rejected,
                retry_exhausted,
                persistent_pending: None,
                oldest_wait_secs: None,
            });
        }
        EventDeliveryStats { http_post: stats }
    }

    /// 按上报地址汇总内存队列和数据库中的待上报记录。若数据库查询失败，
    /// 仍返回内存统计，并以 `None` 区分无法获取的统计值和实际的零值。
    pub async fn delivery_snapshot(&self) -> EventDeliveryStats {
        let mut snapshot = self.delivery_stats();
        let stats = &mut snapshot.http_post;
        let backlogs = match &self.outbox {
            Some(outbox) if !stats.targets.is_empty() => match outbox.backlogs().await {
                Ok(backlogs) => backlogs,
                Err(reason) => {
                    tracing::warn!(reason, "could not read POST delivery statistics");
                    return snapshot;
                }
            },
            _ => Default::default(),
        };
        let mut total = Backlog::default();
        for target in &mut stats.targets {
            let backlog = self
                .outbox
                .as_ref()
                .and_then(|outbox| outbox.destination(target.index))
                .and_then(|key| backlogs.get(key))
                .copied()
                .unwrap_or_default();
            target.persistent_pending = Some(backlog.pending);
            target.oldest_wait_secs = Some(backlog.oldest_wait_secs);
            total.pending += backlog.pending;
            total.oldest_wait_secs = total.oldest_wait_secs.max(backlog.oldest_wait_secs);
        }
        stats.persistent_pending = Some(total.pending);
        stats.oldest_wait_secs = Some(total.oldest_wait_secs);
        snapshot
    }

    pub fn publish_lifecycle(&self, sub_type: LifecycleType) {
        self.publish(Event {
            time: unix_now(),
            self_id: self.self_id(),
            kind: EventKind::MetaEvent(MetaEvent::Lifecycle { sub_type }),
        });
    }

    fn publish_heartbeat(&self) {
        let online = self.online.load(Ordering::Acquire);
        self.publish(Event {
            time: unix_now(),
            self_id: self.self_id(),
            kind: EventKind::MetaEvent(MetaEvent::Heartbeat {
                status: BotStatus {
                    online: Some(online),
                    good: online,
                    extra: Default::default(),
                },
                interval: self.heartbeat_ms,
            }),
        });
    }

    fn parse_request(
        transport: &'static str,
        method: Option<&str>,
        action: &str,
        params: serde_json::Map<String, Value>,
        echo: Option<Value>,
    ) -> ParsedRequest {
        tracing::debug!(
            transport,
            method,
            action,
            echo = echo
                .as_ref()
                .map(qbridge_qq::redact::value)
                .map(tracing::field::display),
            params = %qbridge_qq::redact::map(&params),
            "OB11 inbound request"
        );
        let ids = ActionIds::from_params(&params);
        match Call::parse(action, params) {
            Ok(call) => ParsedRequest::Dispatch { call, ids, echo },
            Err(error) => {
                let error = ActionError::from(error);
                tracing::warn!(
                    transport,
                    method,
                    action,
                    user_id = ids.user_id,
                    group_id = ids.group_id,
                    retcode = error.retcode(),
                    reason = error.reason(),
                    detail = %error.log_detail(),
                    "OB11 inbound request rejected"
                );
                ParsedRequest::Reject(Response::from(error).with_echo(echo))
            }
        }
    }

    /// 执行一个动作。异步与限速模式只负责入队。
    pub async fn dispatch(self: &Arc<Self>, call: Call) -> Response {
        self.dispatch_with_ids(call, ActionIds::default()).await
    }

    async fn dispatch_with_ids(self: &Arc<Self>, call: Call, ids: ActionIds) -> Response {
        let ids = if matches!(&call.action, Action::HandleQuickOperation(_))
            || (ids.user_id.is_none() && ids.group_id.is_none())
        {
            ActionIds::from_action(&call.action)
        } else {
            ids
        };
        let request_id = self.next_request.fetch_add(1, Ordering::Relaxed);
        let span = tracing::warn_span!(
            "ob11_action",
            request_id,
            action = action_name(&call.action),
            user_id = ids.user_id,
            group_id = ids.group_id,
            status = tracing::field::Empty,
            retcode = tracing::field::Empty,
            elapsed_ms = tracing::field::Empty
        );
        if self.is_shutting_down() {
            span.in_scope(|| tracing::warn!("OB11 action rejected while shutting down"));
            return ActionError::ShuttingDown.into();
        }
        match call.mode {
            Mode::Sync => {
                self.clone()
                    .execute(call.action, span, Instant::now())
                    .await
            }
            Mode::Async | Mode::RateLimited => {
                let queue = if call.mode == Mode::Async {
                    &self.async_tx
                } else {
                    &self.rate_tx
                };
                let span_for_log = span.clone();
                let queued = Queued {
                    action: call.action,
                    span,
                    started: Instant::now(),
                };
                match queue.try_send(queued) {
                    Ok(()) => {
                        span_for_log.in_scope(|| {
                            tracing::debug!(mode = ?call.mode, "OB11 action queued");
                        });
                        Response::accepted()
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        span_for_log.in_scope(|| {
                            tracing::warn!(mode = ?call.mode, "OB11 action queue full");
                        });
                        ActionError::QueueFull.into()
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        span_for_log.in_scope(|| {
                            tracing::warn!(mode = ?call.mode, "OB11 action rejected while shutting down");
                        });
                        ActionError::ShuttingDown.into()
                    }
                }
            }
        }
    }

    async fn execute(
        self: Arc<Self>,
        action: Action,
        span: tracing::Span,
        started: Instant,
    ) -> Response {
        let span_for_log = span.clone();
        async move {
            let context = if matches!(&action, Action::GetStatus) {
                CallContext::new(self.delivery_snapshot().await)
            } else {
                CallContext::new(self.delivery_stats())
            };
            let result = self
                .handler
                .call(
                    Call {
                        action,
                        mode: Mode::Sync,
                    },
                    context,
                )
                .await;
            let (status, retcode) = match &result {
                Ok(ActionOutcome::Ok(_)) => ("ok", 0),
                Ok(ActionOutcome::Accepted) => ("async", 1),
                Err(error) => ("failed", error.retcode()),
            };
            span.record("status", status);
            span.record("retcode", retcode);
            span.record("elapsed_ms", started.elapsed().as_millis() as u64);
            match result {
                Ok(ActionOutcome::Ok(data)) => {
                    tracing::info!(retcode, "OB11 action completed");
                    Response::ok(data)
                }
                Ok(ActionOutcome::Accepted) => {
                    tracing::info!(retcode, "OB11 action completed");
                    Response::accepted()
                }
                Err(error) => {
                    tracing::warn!(
                        retcode = error.retcode(),
                        reason = error.reason(),
                        detail = %error.log_detail(),
                        "OB11 action failed"
                    );
                    error.into()
                }
            }
        }
        .instrument(span_for_log)
        .await
    }

    /// 用 HTTP POST 的事件上下文展开响应里的快速操作。
    pub async fn quick_operation(self: &Arc<Self>, context: &Value, operation: &Value) {
        let (Some(context), Some(operation)) = (context.as_object(), operation.as_object()) else {
            return;
        };
        if context.get("post_type").and_then(Value::as_str) == Some("message")
            && let Some(result) = self
                .handler
                .post_message_operation(context, operation)
                .await
        {
            if let Err(error) = result {
                tracing::warn!(reason = %error.log_detail(), "POST message quick operation failed");
            }
            return;
        }
        let expanded = match self.handler.expand_quick_operation(context, operation) {
            Ok(expanded) => expanded,
            Err(error) => {
                tracing::debug!(
                    reason = %qbridge_qq::redact::text(&error.to_string()),
                    "HTTP POST response did not contain a valid quick operation"
                );
                return;
            }
        };
        let mut calls = Vec::with_capacity(expanded.len());
        for (name, params) in expanded {
            match Call::parse(name, params) {
                Ok(call) => calls.push(call),
                Err(error) => {
                    tracing::warn!(
                        action = name,
                        reason = %ActionError::from(error).log_detail(),
                        "quick operation contains an action that cannot be executed"
                    );
                    return;
                }
            }
        }
        for call in calls {
            let response = self.dispatch(call).await;
            if response.retcode != 0 && response.retcode != 1 {
                tracing::warn!(
                    retcode = response.retcode,
                    reason = response.reason.as_deref().unwrap_or_default(),
                    "quick operation failed"
                );
            }
        }
    }

    pub(crate) fn spawn_background(
        &self,
        future: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        self.tasks.spawn(future);
    }

    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.cancel.cancel();
        self.tasks.close();
    }

    pub async fn wait_stopped(&self) {
        self.shutdown();
        self.tasks.wait().await;
    }
}

fn spawn_action_workers(
    hub: &Arc<Hub>,
    mut async_rx: mpsc::Receiver<Queued>,
    mut rate_rx: mpsc::Receiver<Queued>,
    rate_limit: Duration,
) {
    let weak = Arc::downgrade(hub);
    let cancel = hub.cancel.clone();
    let semaphore = Arc::new(Semaphore::new(ASYNC_CONCURRENCY));
    hub.spawn_background(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                item = async_rx.recv() => {
                    let Some(item) = item else { break };
                    let Some(hub) = weak.upgrade() else { break };
                    let permit = tokio::select! {
                        _ = cancel.cancelled() => break,
                        permit = semaphore.clone().acquire_owned() => match permit {
                            Ok(permit) => permit,
                            Err(_) => break,
                        },
                    };
                    let task_cancel = cancel.clone();
                    let worker_hub = hub.clone();
                    hub.spawn_background(async move {
                        let _permit = permit;
                        tokio::select! {
                            _ = task_cancel.cancelled() => {}
                            _ = worker_hub.execute(item.action, item.span, item.started) => {}
                        }
                    });
                }
            }
        }
    });
    let weak = Arc::downgrade(hub);
    let cancel = hub.cancel.clone();
    hub.spawn_background(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                item = rate_rx.recv() => {
                    let Some(item) = item else { break };
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(rate_limit) => {}
                    }
                    let Some(hub) = weak.upgrade() else { break };
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = hub.execute(item.action, item.span, item.started) => {}
                    }
                }
            }
        }
    });
}

fn spawn_heartbeat(hub: &Arc<Hub>) {
    let weak = Arc::downgrade(hub);
    let cancel = hub.cancel.clone();
    let interval = Duration::from_millis(hub.heartbeat_ms.max(1));
    hub.spawn_background(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let Some(hub) = weak.upgrade() else { break };
                    hub.publish_heartbeat();
                }
            }
        }
    });
}

pub(crate) fn action_name(action: &Action) -> &str {
    match action {
        Action::SendMsg(_) => "send_msg",
        Action::DeleteMsg(_) => "delete_msg",
        Action::GetMsg(_) => "get_msg",
        Action::GetImage(_) => "get_image",
        Action::GetGroupInfo(_) => "get_group_info",
        Action::GetGroupMemberInfo(_) => "get_group_member_info",
        Action::GetGroupMemberList(_) => "get_group_member_list",
        Action::GetStrangerInfo(_) => "get_stranger_info",
        Action::SetGroupBan(_) => "set_group_ban",
        Action::SetGroupKick(_) => "set_group_kick",
        Action::SetGroupAddRequest(_) => "set_group_add_request",
        Action::GetLoginInfo => "get_login_info",
        Action::GetGroupList => "get_group_list",
        Action::GetFriendList => "get_friend_list",
        Action::GetOnlineClients => "get_online_clients",
        Action::GetStatus => "get_status",
        Action::GetVersionInfo => "get_version_info",
        Action::CanSendImage => "can_send_image",
        Action::CanSendRecord => "can_send_record",
        Action::CleanCache => "clean_cache",
        Action::SetRestart(_) => "set_restart",
        Action::HandleQuickOperation(_) => ".handle_quick_operation",
        Action::Extension { name, .. } => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Notify;

    struct BlockingHandler {
        started: Arc<Notify>,
        dropped: Arc<AtomicBool>,
    }

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[async_trait]
    impl Handler for BlockingHandler {
        fn self_id(&self) -> i64 {
            10_000
        }

        async fn call(
            &self,
            _call: Call,
            _context: CallContext,
        ) -> Result<ActionOutcome, ActionError> {
            let _flag = DropFlag(self.dropped.clone());
            self.started.notify_one();
            std::future::pending::<()>().await;
            Ok(ActionOutcome::Ok(Value::Null))
        }
    }

    #[tokio::test]
    async fn websocket_outbox_observes_an_enqueue_during_the_empty_read() {
        use std::sync::Mutex;
        use tokio::sync::watch;

        struct TestOutbox {
            changed: watch::Sender<()>,
            pending: Mutex<Vec<(i32, String)>>,
            read_empty: Notify,
            finish_read: Notify,
            completed: Mutex<Vec<i32>>,
            confirmed: Notify,
        }

        #[async_trait]
        impl OutboxStore for TestOutbox {
            fn notify(&self) {
                self.changed.send_replace(());
            }

            fn subscribe(&self) -> watch::Receiver<()> {
                self.changed.subscribe()
            }

            fn destination(&self, _index: usize) -> Option<&str> {
                None
            }

            async fn pending(
                &self,
                _destination: String,
                limit: usize,
            ) -> Result<Vec<crate::infra::PendingDelivery>, String> {
                let snapshot: Vec<_> = self
                    .pending
                    .lock()
                    .unwrap()
                    .iter()
                    .take(limit)
                    .map(|(id, payload)| crate::infra::PendingDelivery {
                        id: *id,
                        payload: payload.clone(),
                        expires: i64::MAX,
                    })
                    .collect();
                if snapshot.is_empty() {
                    self.read_empty.notify_one();
                    self.finish_read.notified().await;
                }
                Ok(snapshot)
            }

            async fn backlogs(&self) -> Result<std::collections::HashMap<String, Backlog>, String> {
                Ok(Default::default())
            }

            async fn complete(&self, _destination: String, ids: &[i32]) -> Result<(), String> {
                self.pending
                    .lock()
                    .unwrap()
                    .retain(|(id, _)| !ids.contains(id));
                self.completed.lock().unwrap().extend_from_slice(ids);
                self.confirmed.notify_one();
                Ok(())
            }
        }

        let deadline = Duration::from_secs(3);
        let outbox = Arc::new(TestOutbox {
            changed: watch::channel(()).0,
            pending: Mutex::default(),
            read_empty: Notify::new(),
            finish_read: Notify::new(),
            completed: Mutex::default(),
            confirmed: Notify::new(),
        });
        let hub = Hub::with_outbox(
            Arc::new(BlockingHandler {
                started: Arc::default(),
                dropped: Arc::default(),
            }),
            HubOptions {
                heartbeat_ms: 0,
                ..HubOptions::default()
            },
            Some(outbox.clone()),
            true,
        );
        let mut events = hub.subscribe();
        tokio::time::timeout(deadline, outbox.read_empty.notified())
            .await
            .unwrap();
        outbox
            .pending
            .lock()
            .unwrap()
            .extend([(1, "first".into()), (2, "second".into())]);
        outbox.notify();
        outbox.finish_read.notify_one();
        for expected in ["first", "second"] {
            assert_eq!(
                &*tokio::time::timeout(deadline, events.recv())
                    .await
                    .unwrap()
                    .unwrap(),
                expected
            );
        }
        tokio::time::timeout(deadline, outbox.confirmed.notified())
            .await
            .unwrap();
        assert_eq!(*outbox.completed.lock().unwrap(), [1, 2]);
        hub.shutdown();
        outbox.finish_read.notify_one();
        hub.wait_stopped().await;
    }

    #[tokio::test]
    async fn websocket_delivers_a_message_committed_before_the_publisher_stopped() {
        use crate::store::{Outbox, Store};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("messages.sqlite");
        let now = unix_now();
        let envelope = || {
            qbridge_qq::Envelope::from_json(serde_json::json!({
                "t": "C2C_MESSAGE_CREATE",
                "d": {
                    "id": "QQ-MESSAGE", "content": "before restart", "timestamp": now,
                    "author": {"user_openid": "ORIGINAL"}
                }
            }))
            .unwrap()
        };
        let open = || Store::open(&path, "1234").unwrap();
        let make_bridge = |store| {
            crate::bridge::Bridge::new(
                Arc::new(qbridge_qq::Client::new("1234", "test").unwrap()),
                store,
                10_000,
                Arc::new(AtomicBool::new(false)),
            )
        };

        let store = open();
        let outbox = Outbox::new(
            store.clone(),
            MessageFormat::String,
            vec![WEBSOCKET_OUTBOX.to_owned(), "other".to_owned()],
        );
        let expected = crate::bridge::events::translate_with_outbox(
            &make_bridge(store),
            envelope(),
            Some(&outbox),
        )
        .await
        .unwrap()
        .to_value(MessageFormat::String);
        drop(outbox);

        let store = open();
        let outbox = Arc::new(
            Outbox::for_delivery(
                store.clone(),
                MessageFormat::String,
                std::iter::empty(),
                true,
            )
            .unwrap(),
        );
        let hub = Hub::with_outbox(
            Arc::new(BlockingHandler {
                started: Arc::new(Notify::new()),
                dropped: Arc::default(),
            }),
            HubOptions {
                heartbeat_ms: 0,
                ..HubOptions::default()
            },
            Some(outbox.clone()),
            true,
        );
        assert!(
            crate::bridge::events::translate_with_outbox(
                &make_bridge(store),
                envelope(),
                Some(&outbox),
            )
            .await
            .is_none()
        );

        let mut ws = hub.subscribe();
        let payload = tokio::time::timeout(Duration::from_secs(3), ws.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&payload).unwrap(), expected);
        hub.wait_stopped().await;
        assert!(
            outbox
                .pending(WEBSOCKET_OUTBOX.into(), 1)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!outbox.pending("other".into(), 1).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn wait_stopped_cancels_in_flight_async_actions() {
        let started = Arc::new(Notify::new());
        let dropped = Arc::new(AtomicBool::new(false));
        let hub = Hub::new(
            Arc::new(BlockingHandler {
                started: started.clone(),
                dropped: dropped.clone(),
            }),
            HubOptions {
                heartbeat_ms: 0,
                ..HubOptions::default()
            },
        );
        let call = Call::parse("get_status_async", serde_json::Map::new()).unwrap();
        let response = hub.dispatch(call).await;
        assert_eq!(response.status, qbridge_ob11::Status::Async);

        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("async worker should start");
        tokio::time::timeout(Duration::from_secs(2), hub.wait_stopped())
            .await
            .expect("hub shutdown should cancel in-flight async tasks");
        assert!(dropped.load(Ordering::Acquire));
    }

    #[test]
    fn parse_request_extracts_ids_and_preserves_echo_on_rejection() {
        let mut params = serde_json::Map::new();
        params.insert("group_id".into(), serde_json::json!(42));
        params.insert("message".into(), serde_json::json!("hi"));
        let ParsedRequest::Dispatch { call, ids, echo } = Hub::parse_request(
            "http",
            Some("POST"),
            "send_group_msg",
            params,
            Some(serde_json::json!("req-1")),
        ) else {
            panic!("expected valid request to parse");
        };
        assert_eq!(action_name(&call.action), "send_msg");
        assert_eq!(ids.group_id, Some(42));
        assert_eq!(echo, Some(serde_json::json!("req-1")));

        let ParsedRequest::Reject(rejected) = Hub::parse_request(
            "ws",
            None,
            "send_group_msg",
            serde_json::Map::new(),
            Some(serde_json::json!(99)),
        ) else {
            panic!("expected invalid params to be rejected");
        };
        assert_eq!(rejected.status, qbridge_ob11::Status::Failed);
        assert_eq!(rejected.echo, Some(serde_json::json!(99)));
    }
}
