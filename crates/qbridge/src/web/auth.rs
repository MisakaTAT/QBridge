//! Web 面板鉴权、密码修改门禁、令牌生成与统一错误响应。

use super::WebState;
use crate::config::{Error as ConfigError, Secret, WebConfig};
use axum::{
    Json,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::future::Future;

const MIN_PASSWORD_LEN: usize = 6;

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
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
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
    if let Err(error) = authorize(&state, request.headers()).await {
        return error.into_response();
    }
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
    if new_password.len() < MIN_PASSWORD_LEN {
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
