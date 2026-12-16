//! QQ Webhook 事件源。
//!
//! 使用 Ed25519 验证请求签名，并处理回调地址验证（`op=13`）。
//! [`Webhook::serve`] 将事件放入内存队列后即向 QQ 确认接收。
//! 桥接服务使用 [`Webhook::bind_with_inbox`]，在事件写入 SQLite 后才确认接收。

use crate::{dispatch::Envelope, error::Error, redact};
use axum::{
    Json, Router,
    body::{Bytes, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use futures_util::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashSet, VecDeque},
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Semaphore, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

const BODY_LIMIT: usize = 1024 * 1024;
const VALIDATION_BODY_LIMIT: usize = 4 * 1024;
const VALIDATION_EVENT_TS_MAX_LEN: usize = 20;
const VALIDATION_PLAIN_TOKEN_MAX_LEN: usize = 256;
const MAX_CONCURRENT_REQUESTS: usize = 256;
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(15);
const INBOX_ENQUEUE_TIMEOUT: Duration = Duration::from_secs(5);
const SIGNATURE_MAX_AGE: u64 = 5 * 60;
const SIGNATURE_MAX_FUTURE: u64 = 30;
const DEDUP_TTL: Duration = Duration::from_secs(SIGNATURE_MAX_AGE + SIGNATURE_MAX_FUTURE);
const DEDUP_CAPACITY: usize = 65_536;

/// 校验 Webhook 路径是否合法且可安全注册到路由器。
pub fn is_valid_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= 128
        && !path.bytes().any(|byte| {
            byte <= 0x20 || byte == 0x7f || matches!(byte, b'?' | b'#' | b'{' | b'}' | b'\\')
        })
}

/// 保存已通过签名验证的事件。新事件保存成功或已按事件 ID 去重时返回 `Ok(())`。
/// 保存失败时返回 `Err`，Webhook 服务将以 HTTP 503 请求 QQ 重试。
#[async_trait::async_trait]
pub trait WebhookInbox: Send + Sync {
    async fn enqueue(&self, event_id: Option<String>, body: Bytes) -> Result<(), String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookConfig {
    pub bind: SocketAddr,
    pub path: String,
}

/// 验签与回调验证所需的密钥。
#[derive(Clone)]
pub struct Webhook {
    signing: SigningKey,
    verifying: VerifyingKey,
}

impl Webhook {
    /// 从 QQ 应用的 client secret 派生 Ed25519 密钥。
    pub fn new(secret: &str) -> Result<Self, Error> {
        if secret.is_empty() {
            return Err(Error::auth("webhook secret is empty"));
        }
        let seed = webhook_seed(secret);
        let signing = SigningKey::from_bytes(&seed);
        let verifying = signing.verifying_key();
        Ok(Self { signing, verifying })
    }

    /// 绑定端口并启动 Webhook 服务。端口绑定失败时返回错误。
    pub async fn serve(
        &self,
        config: WebhookConfig,
        event_capacity: usize,
    ) -> Result<WebhookStream, Error> {
        let (events, receiver) = mpsc::channel(event_capacity.max(1));
        let listener = self
            .bind(
                config,
                Delivery::Memory {
                    events,
                    seen: Default::default(),
                },
            )
            .await?;
        Ok(WebhookStream {
            receiver,
            server: listener.start(),
        })
    }

    /// 绑定端口，暂不处理回调。调用 [`WebhookListener::start`] 后开始接收事件。
    pub async fn bind_with_inbox(
        &self,
        config: WebhookConfig,
        inbox: Arc<dyn WebhookInbox>,
    ) -> Result<WebhookListener, Error> {
        self.bind(config, Delivery::Durable(inbox)).await
    }

    async fn bind(
        &self,
        config: WebhookConfig,
        delivery: Delivery,
    ) -> Result<WebhookListener, Error> {
        if !is_valid_path(&config.path) {
            return Err(Error::invalid_input(
                "webhook path must start with '/', be at most 128 bytes, and contain no query, fragment, braces, or whitespace",
            ));
        }
        let state = Arc::new(WebhookState {
            signing: self.signing.clone(),
            verifying: self.verifying,
            delivery,
            inflight: Semaphore::new(MAX_CONCURRENT_REQUESTS),
        });
        let app = Router::new()
            .route(&config.path, post(handle))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind(config.bind)
            .await
            .map_err(|error| {
                Error::network(format!("cannot bind webhook on {}: {error}", config.bind))
            })?;
        let address = listener.local_addr().map_err(|error| {
            Error::network(format!("cannot inspect webhook listener address: {error}"))
        })?;
        Ok(WebhookListener {
            listener,
            address,
            app,
            path: config.path,
        })
    }
}

pub struct WebhookListener {
    listener: tokio::net::TcpListener,
    address: SocketAddr,
    app: Router,
    path: String,
}

impl WebhookListener {
    pub fn start(self) -> WebhookServer {
        let Self {
            listener,
            address,
            app,
            path,
        } = self;
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let stopped = cancel.clone();
        let online = Arc::new(AtomicBool::new(true));
        let server_online = online.clone();
        tracing::info!(
            bind = %address,
            %path,
            "QQ webhook server listening"
        );
        let task = tokio::spawn(async move {
            struct ShutdownGuard {
                online: Arc<AtomicBool>,
                stopped: CancellationToken,
            }
            impl Drop for ShutdownGuard {
                fn drop(&mut self) {
                    self.online.store(false, Ordering::Release);
                    self.stopped.cancel();
                }
            }
            let _guard = ShutdownGuard {
                online: server_online,
                stopped,
            };
            let result = axum::serve(listener, app)
                .with_graceful_shutdown(async move { server_cancel.cancelled().await })
                .await;
            if let Err(error) = result {
                tracing::warn!(
                    reason = %redact::text(&error.to_string()),
                    "QQ webhook server stopped with an error"
                );
            }
        });
        WebhookServer {
            cancel,
            task,
            online,
            address,
        }
    }
}

/// Webhook 事件流。丢弃时自动停止 HTTP 服务。
pub struct WebhookStream {
    receiver: mpsc::Receiver<Envelope>,
    server: WebhookServer,
}

pub struct WebhookServer {
    cancel: CancellationToken,
    task: JoinHandle<()>,
    online: Arc<AtomicBool>,
    address: SocketAddr,
}

impl WebhookStream {
    pub fn online(&self) -> Arc<AtomicBool> {
        self.server.online()
    }

    /// 实际绑定的地址。配置使用端口 0 时可从这里取得系统分配的端口。
    pub fn address(&self) -> SocketAddr {
        self.server.address
    }

    /// 停止 Webhook 监听并等待监听任务退出。
    pub async fn stop(self) {
        self.server.stop().await;
    }
}

impl WebhookServer {
    pub fn online(&self) -> Arc<AtomicBool> {
        self.online.clone()
    }

    pub async fn stopped(&self) {
        self.cancel.cancelled().await;
    }

    pub async fn stop(mut self) {
        self.cancel.cancel();
        if tokio::time::timeout(Duration::from_secs(5), &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
            let _ = (&mut self.task).await;
        }
    }
}

impl Stream for WebhookStream {
    type Item = Envelope;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.receiver.poll_recv(context)
    }
}

impl Drop for WebhookServer {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

struct WebhookState {
    signing: SigningKey,
    verifying: VerifyingKey,
    delivery: Delivery,
    inflight: Semaphore,
}

enum Delivery {
    Memory {
        events: mpsc::Sender<Envelope>,
        seen: Mutex<RecentEvents>,
    },
    Durable(Arc<dyn WebhookInbox>),
}

#[derive(Default)]
struct RecentEvents {
    ids: HashSet<Arc<str>>,
    order: VecDeque<(Instant, Arc<str>)>,
}

impl RecentEvents {
    fn expire(&mut self, now: Instant) {
        while self
            .order
            .front()
            .is_some_and(|(time, _)| now.duration_since(*time) >= DEDUP_TTL)
        {
            self.remove_oldest();
        }
    }

    fn record(&mut self, id: String, now: Instant) {
        if self.order.len() >= DEDUP_CAPACITY {
            self.remove_oldest();
        }
        let id: Arc<str> = id.into();
        self.ids.insert(id.clone());
        self.order.push_back((now, id));
    }

    fn remove_oldest(&mut self) {
        if let Some((_, id)) = self.order.pop_front() {
            self.ids.remove(&id);
        }
    }
}

#[derive(Deserialize)]
struct CallbackValidation {
    op: u64,
    d: Option<ValidationFields>,
}

#[derive(Deserialize)]
struct ValidationFields {
    plain_token: Option<String>,
    event_ts: Option<String>,
}

fn is_length_limit_error(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(err) = current {
        if err.is::<http_body_util::LengthLimitError>() {
            return true;
        }
        current = err.source();
    }
    false
}

fn handle_validation(
    signing: &SigningKey,
    body_len: usize,
    plain_token: Option<&str>,
    event_ts: Option<&str>,
) -> Response {
    if body_len > VALIDATION_BODY_LIMIT {
        tracing::warn!(
            bytes = body_len,
            "QQ webhook rejected oversized callback validation payload"
        );
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"error": "validation payload too large"})),
        )
            .into_response();
    }
    validation_response(signing, plain_token, event_ts)
}

async fn handle(State(state): State<Arc<WebhookState>>, request: Request) -> Response {
    let Ok(_permit) = state.inflight.try_acquire() else {
        tracing::warn!("QQ webhook rejected request due to concurrency limit");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "too many concurrent requests"})),
        )
            .into_response();
    };
    let (parts, body) = request.into_parts();
    let headers = parts.headers;
    let body = match tokio::time::timeout(BODY_READ_TIMEOUT, to_bytes(body, BODY_LIMIT)).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(error)) => {
            let status = if is_length_limit_error(&error) {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            tracing::warn!(
                reason = %redact::text(&error.to_string()),
                "QQ webhook could not read request body"
            );
            return (status, Json(json!({"error": "invalid request body"}))).into_response();
        }
        Err(_) => {
            tracing::warn!("QQ webhook timed out while reading request body");
            return (
                StatusCode::REQUEST_TIMEOUT,
                Json(json!({"error": "request body read timed out"})),
            )
                .into_response();
        }
    };
    if !headers.contains_key("X-Signature-Ed25519") {
        if body.len() <= VALIDATION_BODY_LIMIT
            && let Ok(validation) = serde_json::from_slice::<CallbackValidation>(&body)
            && validation.op == 13
        {
            let data = validation.d.as_ref();
            return handle_validation(
                &state.signing,
                body.len(),
                data.and_then(|data| data.plain_token.as_deref()),
                data.and_then(|data| data.event_ts.as_deref()),
            );
        }
        return invalid_signature("missing signature");
    }
    if let Err(reason) = verify_signature(&state.verifying, &headers, &body) {
        return invalid_signature(&reason);
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(payload) => payload,
        Err(error) => {
            tracing::warn!(
                reason = %redact::text(&error.to_string()),
                "QQ webhook rejected invalid JSON"
            );
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": error.to_string()})),
            )
                .into_response();
        }
    };
    if payload.get("op").and_then(Value::as_u64) == Some(13) {
        return handle_validation(
            &state.signing,
            body.len(),
            payload["d"]["plain_token"].as_str(),
            payload["d"]["event_ts"].as_str(),
        );
    }
    if payload.get("op").and_then(Value::as_u64) == Some(0) {
        let event_id = payload
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let event_type = payload.get("t").and_then(Value::as_str);
        tracing::debug!(
            source = "webhook",
            event_id = event_id.as_deref(),
            event_type,
            payload = %redact::value(&payload),
            "QQ raw event received"
        );
        if event_type.is_none() {
            tracing::warn!("QQ webhook event omitted its type; acknowledging without dispatch");
            return Json(json!({"op": 12})).into_response();
        }
        let (events, seen) = match &state.delivery {
            Delivery::Memory { events, seen } => (events, seen),
            Delivery::Durable(inbox) => {
                match tokio::time::timeout(INBOX_ENQUEUE_TIMEOUT, inbox.enqueue(event_id, body))
                    .await
                {
                    Ok(Ok(())) => return Json(json!({"op": 12})).into_response(),
                    Ok(Err(reason)) => {
                        tracing::warn!(
                            reason,
                            "QQ webhook persistence failed; asking the platform to retry"
                        );
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    Err(_) => {
                        tracing::warn!(
                            "QQ webhook persistence timed out; asking the platform to retry"
                        );
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                }
            }
        };
        let envelope = Envelope::from_json(payload).expect("event type checked");
        let sent = if let Some(event_id) = event_id {
            let mut seen = lock(seen);
            let now = Instant::now();
            seen.expire(now);
            if seen.ids.contains(event_id.as_str()) {
                drop(seen);
                tracing::debug!("QQ webhook duplicate event acknowledged");
                return Json(json!({"op": 12})).into_response();
            }
            let sent = events.try_send(envelope);
            if sent.is_ok() {
                seen.record(event_id, now);
            }
            sent
        } else {
            events.try_send(envelope)
        };
        if let Err(error) = sent {
            let reason = match error {
                mpsc::error::TrySendError::Full(_) => "event queue full",
                mpsc::error::TrySendError::Closed(_) => "event queue closed",
            };
            tracing::warn!(
                reason,
                "QQ webhook event delivery failed; asking the platform to retry"
            );
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": reason})),
            )
                .into_response();
        }
    }
    Json(json!({"op": 12})).into_response()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn invalid_signature(reason: &str) -> Response {
    tracing::warn!(reason, "QQ webhook signature verification failed");
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": "invalid signature"})),
    )
        .into_response()
}

fn is_valid_event_ts(event_ts: &str) -> bool {
    !event_ts.is_empty()
        && event_ts.len() <= VALIDATION_EVENT_TS_MAX_LEN
        && event_ts.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_valid_plain_token(plain_token: &str) -> bool {
    !plain_token.is_empty()
        && plain_token.len() <= VALIDATION_PLAIN_TOKEN_MAX_LEN
        && plain_token.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
        })
}

fn validation_response(
    signing: &SigningKey,
    plain_token: Option<&str>,
    event_ts: Option<&str>,
) -> Response {
    let Some(plain_token) = plain_token else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "missing plain_token"})),
        )
            .into_response();
    };
    let Some(event_ts) = event_ts else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "missing event_ts"})),
        )
            .into_response();
    };
    if !is_valid_event_ts(event_ts) || !is_valid_plain_token(plain_token) {
        tracing::warn!("QQ webhook rejected malformed callback validation payload");
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid validation token or timestamp"})),
        )
            .into_response();
    }
    let message = format!("{event_ts}{plain_token}");
    let signature = signing.sign(message.as_bytes());
    Json(json!({
        "plain_token": plain_token,
        "signature": crate::hex_encode(&signature.to_bytes()),
    }))
    .into_response()
}

fn verify_signature(
    verifying: &VerifyingKey,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(), String> {
    let signature = headers
        .get("X-Signature-Ed25519")
        .ok_or("missing signature")?
        .to_str()
        .map_err(|error| format!("invalid signature header: {error}"))?;
    let timestamp = headers
        .get("X-Signature-Timestamp")
        .ok_or("missing timestamp")?
        .to_str()
        .map_err(|error| format!("invalid timestamp header: {error}"))?;
    let seconds: u64 = timestamp
        .parse()
        .map_err(|_| "invalid signature timestamp")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "system clock is before the Unix epoch")?
        .as_secs();
    if seconds < now.saturating_sub(SIGNATURE_MAX_AGE)
        || seconds > now.saturating_add(SIGNATURE_MAX_FUTURE)
    {
        return Err("signature timestamp is outside the allowed window".into());
    }
    let signature = hex_decode(signature).ok_or("invalid signature encoding")?;
    let signature: [u8; 64] = signature.try_into().map_err(|bytes: Vec<u8>| {
        format!(
            "invalid signature length: expected 64 bytes, got {}",
            bytes.len()
        )
    })?;
    let signature = Signature::from_bytes(&signature);
    let mut message = Vec::with_capacity(timestamp.len() + body.len());
    message.extend_from_slice(timestamp.as_bytes());
    message.extend_from_slice(body);
    verifying
        .verify_strict(&message, &signature)
        .map_err(|error| format!("signature mismatch: {error}"))
}

fn webhook_seed(secret: &str) -> [u8; 32] {
    let mut seed = [0u8; 32];
    for (slot, byte) in seed
        .iter_mut()
        .zip(secret.as_bytes().iter().copied().cycle())
    {
        *slot = byte;
    }
    seed
}

fn hex_decode(value: &str) -> Option<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        return None;
    }
    let mut bytes = Vec::with_capacity(value.len() / 2);
    for pair in value.as_bytes().chunks(2) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        bytes.push((high * 16 + low) as u8);
    }
    Some(bytes)
}

#[cfg(test)]
mod tests;
