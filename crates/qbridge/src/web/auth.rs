//! Web 面板鉴权、密码修改门禁、令牌生成与统一错误响应。

use super::WebState;
use crate::config::{Error as ConfigError, Secret, WebConfig};
use axum::{
    Json,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha1::Sha1;
use std::{
    collections::HashMap,
    future::Future,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

const MIN_PASSWORD_LEN: usize = 6;
const AUTH_FREE_FAILURES: u32 = 5;
const AUTH_MAX_LOCKOUT_SECS: u64 = 60;
const AUTH_FAILURE_WINDOW: Duration = Duration::from_secs(300);
const AUTH_TRACKER_LIMIT: usize = 4096;

static TOKEN_MAC_KEY: LazyLock<[u8; 32]> = LazyLock::new(|| {
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).expect("operating system randomness is unavailable");
    key
});

struct FailureRecord {
    failures: u32,
    blocked_until: Option<Instant>,
    last_seen: Instant,
}

#[derive(Default)]
pub(super) struct AuthRateLimiter {
    records: Mutex<HashMap<IpAddr, FailureRecord>>,
}

impl AuthRateLimiter {
    fn check(&self, ip: IpAddr) -> Result<(), u64> {
        let now = Instant::now();
        let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(record) = records.get(&ip) {
            if let Some(until) = record.blocked_until
                && until > now
            {
                let remaining = until.duration_since(now).as_secs().max(1);
                return Err(remaining);
            }
            if now.duration_since(record.last_seen) >= AUTH_FAILURE_WINDOW {
                records.remove(&ip);
            }
        }
        Ok(())
    }

    fn record_failure(&self, ip: IpAddr) -> u32 {
        let now = Instant::now();
        let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        if records.len() >= AUTH_TRACKER_LIMIT && !records.contains_key(&ip) {
            records.retain(|_, record| now.duration_since(record.last_seen) < AUTH_FAILURE_WINDOW);
            if records.len() >= AUTH_TRACKER_LIMIT
                && let Some((&oldest_ip, _)) = records.iter().min_by_key(|(_, r)| r.last_seen)
            {
                records.remove(&oldest_ip);
            }
        }
        let record = records.entry(ip).or_insert(FailureRecord {
            failures: 0,
            blocked_until: None,
            last_seen: now,
        });
        if now.duration_since(record.last_seen) >= AUTH_FAILURE_WINDOW {
            record.failures = 0;
            record.blocked_until = None;
        }
        record.failures = record.failures.saturating_add(1);
        record.last_seen = now;
        if record.failures > AUTH_FREE_FAILURES {
            let exponent = (record.failures - AUTH_FREE_FAILURES - 1).min(6);
            let secs = (1u64 << exponent).min(AUTH_MAX_LOCKOUT_SECS);
            record.blocked_until = Some(now + Duration::from_secs(secs));
        }
        record.failures
    }

    fn record_success(&self, ip: IpAddr) {
        let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        records.remove(&ip);
    }
}

/// 生成随机初始密码。
pub fn generate_token() -> String {
    try_generate_token().expect("operating system randomness is unavailable")
}

pub(crate) fn try_generate_token() -> Result<String, std::io::Error> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| std::io::Error::other(error.to_string()))?;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut output, "{byte:02x}");
    }
    Ok(output)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let key = &*TOKEN_MAC_KEY;
    let mut left_mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC accepts 32-byte key");
    left_mac.update(left);
    let mut right_mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC accepts 32-byte key");
    right_mac.update(right);
    let right_tag = right_mac.finalize().into_bytes();
    left_mac.verify_slice(&right_tag).is_ok()
}

pub(super) struct WebError {
    status: StatusCode,
    body: Value,
}

impl WebError {
    pub(super) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            body: json!({"error": message.into()}),
        }
    }

    pub(super) fn custom(status: StatusCode, body: Value) -> Self {
        Self { status, body }
    }

    pub(super) fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub(super) fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "管理密码无效或未登录")
    }

    pub(super) fn password_change_required() -> Self {
        Self::custom(
            StatusCode::FORBIDDEN,
            json!({
                "error": "请先修改初始密码后再进行配置",
                "code": "PASSWORD_CHANGE_REQUIRED",
            }),
        )
    }

    pub(super) fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    pub(super) fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    pub(super) fn internal(error: impl std::fmt::Display) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
    }

    pub(super) fn service_unavailable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, message)
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

pub(super) type WebResult<T = Json<Value>> = Result<T, WebError>;

pub(super) async fn authorize(state: &WebState, headers: &HeaderMap) -> Result<(), WebError> {
    let expected = state.token.read().await;
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim);
    match provided {
        Some(token) if constant_time_eq(token.as_bytes(), expected.as_bytes()) => Ok(()),
        _ => Err(WebError::unauthorized()),
    }
}

pub(super) fn password_change_gate(state: &WebState) -> Result<(), WebError> {
    if state.must_change_password() {
        Err(WebError::password_change_required())
    } else {
        Ok(())
    }
}

pub(super) async fn require_auth(
    State(state): State<WebState>,
    request: Request,
    next: Next,
) -> Response {
    let peer_ip = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    if let Err(retry_after) = state.auth_limiter.check(peer_ip) {
        let mut response = WebError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "登录尝试过于频繁，请稍后重试",
        )
        .into_response();
        if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        return response;
    }
    if let Err(error) = authorize(&state, request.headers()).await {
        let failures = state.auth_limiter.record_failure(peer_ip);
        tracing::warn!(
            peer_ip = %peer_ip,
            failures,
            "QBridge Web UI authentication failed"
        );
        return error.into_response();
    }
    state.auth_limiter.record_success(peer_ip);
    next.run(request).await
}

pub(super) async fn require_changed_password(
    State(state): State<WebState>,
    request: Request,
    next: Next,
) -> Response {
    if let Err(error) = password_change_gate(&state) {
        return error.into_response();
    }
    next.run(request).await
}

pub(super) async fn config_mutation<F, Fut>(
    state: WebState,
    headers: HeaderMap,
    require_changed_password: bool,
    operation: F,
) -> WebResult
where
    F: FnOnce(WebState) -> Fut + Send + 'static,
    Fut: Future<Output = WebResult> + Send + 'static,
{
    authorize(&state, &headers).await?;
    let guard = state.config.lock_owned().await;
    authorize(&state, &headers).await?;
    if require_changed_password {
        password_change_gate(&state)?;
    }
    tokio::spawn(async move {
        let _guard = guard;
        operation(state).await
    })
    .await
    .map_err(WebError::internal)?
}

#[derive(Debug, Deserialize)]
pub(super) struct ChangePasswordRequest {
    pub(super) new_password: String,
}

pub(super) async fn change_password(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(request): Json<ChangePasswordRequest>,
) -> WebResult {
    config_mutation(state, headers, false, |state| {
        persist_password(state, request)
    })
    .await
}

async fn persist_password(state: WebState, request: ChangePasswordRequest) -> WebResult {
    let new_password = request.new_password.trim().to_owned();
    if new_password.chars().count() < MIN_PASSWORD_LEN {
        return Err(WebError::bad_request(format!(
            "新密码长度至少为 {MIN_PASSWORD_LEN} 位"
        )));
    }
    let current = state.token.read().await.clone();
    if state.must_change_password() && constant_time_eq(new_password.as_bytes(), current.as_bytes())
    {
        return Err(WebError::bad_request("新密码不能与初始密码相同"));
    }

    // 若配置文件已存在，同步持久化新密码到 [web].token。
    let controller = state.config.clone();
    let web_bind = state.web_bind;
    let password_for_save = new_password.clone();
    let persisted = tokio::task::spawn_blocking(move || -> Result<bool, ConfigError> {
        let Some(mut config) = controller.load()? else {
            return Ok(false);
        };
        let web = config.web.get_or_insert(WebConfig {
            enabled: true,
            bind: web_bind,
            token: None,
        });
        web.token = Some(Secret::Literal(password_for_save));
        controller.save(&config)?;
        Ok(true)
    })
    .await
    .map_err(WebError::internal)?
    .map_err(WebError::internal)?;

    state.set_token(new_password).await;
    state.set_must_change_password(false);
    state.set_persist_session_token(true);

    Ok(Json(json!({
        "ok": true,
        "must_change_password": false,
        "persisted": persisted,
    })))
}
