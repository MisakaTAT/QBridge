//! QQ Webhook 事件源。
//!
//! Ed25519 验签、回调地址验证（`op=13`）、按 `event_id` 去重，
//! 并把事件作为 `Stream` 交给上层。

use crate::{dispatch::Envelope, error::Error, redact};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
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
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;

const BODY_LIMIT: usize = 1024 * 1024;
const VALIDATION_BODY_LIMIT: usize = 4 * 1024;
const SIGNATURE_MAX_AGE: u64 = 5 * 60;
const SIGNATURE_MAX_FUTURE: u64 = 30;
const DEDUP_TTL: Duration = Duration::from_secs(SIGNATURE_MAX_AGE + SIGNATURE_MAX_FUTURE);
const DEDUP_CAPACITY: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookConfig {
    pub bind: SocketAddr,
    pub path: String,
}

/// 验签与回调验证所需的密钥。
#[derive(Clone)]
pub struct Webhook {
    signing: Arc<SigningKey>,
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
        Ok(Self {
            signing: Arc::new(signing),
            verifying,
        })
    }

    /// 绑定端口并启动 Webhook 服务。端口绑定失败时返回错误。
    pub async fn serve(
        &self,
        config: WebhookConfig,
        event_capacity: usize,
    ) -> Result<WebhookStream, Error> {
        if !config.path.starts_with('/')
            || config.path.len() > 128
            || config.path.contains(['?', '#'])
        {
            return Err(Error::auth(
                "webhook path must start with '/' and be at most 128 bytes",
            ));
        }
        let (events, receiver) = mpsc::channel(event_capacity.max(1));
        let state = WebhookState {
            signing: self.signing.clone(),
            verifying: self.verifying,
            events,
            seen: Default::default(),
        };
        let app = Router::new()
            .route(&config.path, post(handle))
            .layer(DefaultBodyLimit::max(BODY_LIMIT))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind(config.bind)
            .await
            .map_err(|error| {
                Error::network(format!("cannot bind webhook on {}: {error}", config.bind))
            })?;
        let address = listener.local_addr().map_err(|error| {
            Error::network(format!("cannot inspect webhook listener address: {error}"))
        })?;
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let online = Arc::new(AtomicBool::new(true));
        let server_online = online.clone();
        tracing::info!(
            bind = %address,
            path = %config.path,
            "QQ webhook server listening"
        );
        let task = tokio::spawn(async move {
            let result = axum::serve(listener, app)
                .with_graceful_shutdown(async move { server_cancel.cancelled().await })
                .await;
            server_online.store(false, Ordering::Release);
            if let Err(error) = result {
                tracing::warn!(
                    reason = %redact::text(&error.to_string()),
                    "QQ webhook server stopped with an error"
                );
            }
        });
        Ok(WebhookStream {
            receiver,
            cancel,
            task,
            online,
            address,
        })
    }
}

/// Webhook 事件流。丢弃时自动停止 HTTP 服务。
pub struct WebhookStream {
    receiver: mpsc::Receiver<Envelope>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
    online: Arc<AtomicBool>,
    address: SocketAddr,
}

impl WebhookStream {
    pub fn online(&self) -> Arc<AtomicBool> {
        self.online.clone()
    }

    /// 实际绑定的地址。配置使用端口 0 时可从这里取得系统分配的端口。
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// 停止 Webhook 监听并等待监听任务退出。
    pub async fn stop(mut self) {
        self.cancel.cancel();
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

impl Stream for WebhookStream {
    type Item = Envelope;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.receiver.poll_recv(context)
    }
}

impl Drop for WebhookStream {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

#[derive(Clone)]
struct WebhookState {
    signing: Arc<SigningKey>,
    verifying: VerifyingKey,
    events: mpsc::Sender<Envelope>,
    seen: Arc<Mutex<RecentEvents>>,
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

async fn handle(State(state): State<WebhookState>, headers: HeaderMap, body: Bytes) -> Response {
    if !headers.contains_key("X-Signature-Ed25519") {
        if body.len() <= VALIDATION_BODY_LIMIT
            && let Ok(validation) = serde_json::from_slice::<CallbackValidation>(&body)
            && validation.op == 13
        {
            let data = validation.d.as_ref();
            return validation_response(
                &state.signing,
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
    if payload.get("op").and_then(Value::as_u64) == Some(13) && body.len() <= VALIDATION_BODY_LIMIT
    {
        return validation_response(
            &state.signing,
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
        let Some(envelope) = Envelope::from_json(&payload) else {
            tracing::warn!("QQ webhook event omitted its type; acknowledging without dispatch");
            return Json(json!({"op": 12})).into_response();
        };
        let sent = if let Some(event_id) = event_id {
            let mut seen = lock(&state.seen);
            let now = Instant::now();
            seen.expire(now);
            if seen.ids.contains(event_id.as_str()) {
                drop(seen);
                tracing::debug!("QQ webhook duplicate event acknowledged");
                return Json(json!({"op": 12})).into_response();
            }
            let sent = state.events.try_send(envelope);
            if sent.is_ok() {
                seen.record(event_id, now);
            }
            sent
        } else {
            state.events.try_send(envelope)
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
    let message = format!("{event_ts}{plain_token}");
    let signature = signing.sign(message.as_bytes());
    Json(json!({
        "plain_token": plain_token,
        "signature": hex_encode(&signature.to_bytes()),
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
    let mut seed = secret.as_bytes().to_vec();
    while seed.len() < 32 {
        seed.extend_from_slice(secret.as_bytes());
    }
    seed.truncate(32);
    seed.try_into().expect("seed length is exactly 32 bytes")
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(output, "{byte:02x}").expect("writing to a String cannot fail");
    }
    output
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
