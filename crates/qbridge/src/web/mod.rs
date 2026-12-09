//! 内置 Web 初始化与配置管理服务。

pub mod dto;

#[cfg(test)]
mod tests;

use crate::{
    bridge::Bridge,
    config::{Config, Error as ConfigError, LogLevel, Secret, WebConfig},
    logging::Logging,
    server::Hub,
    store::{CustomMappings, Error as StoreError, IdentityKind, UnregisterOutcome},
};
use axum::{
    Json, Router,
    extract::{Query, Request, State},
    handler::Handler as _,
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post, put},
};
use dto::ConfigDto;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::TcpListener,
    sync::{Mutex, RwLock, mpsc},
};
use tokio_util::sync::CancellationToken;

const INDEX_HTML: &str = include_str!("index.html");
const APP_CSS: &str = include_str!("app.css");
const APP_JS: &str = include_str!("app.js");
const MIN_PASSWORD_LEN: usize = 6;
static CSS_VERSION: LazyLock<String> = LazyLock::new(|| format!("{:x}", Sha1::digest(APP_CSS)));
static JS_VERSION: LazyLock<String> = LazyLock::new(|| format!("{:x}", Sha1::digest(APP_JS)));
static VERSIONED_INDEX: LazyLock<String> = LazyLock::new(|| {
    INDEX_HTML
        .replace(
            "/assets/app.css",
            &format!("/assets/app.css?v={}", *CSS_VERSION),
        )
        .replace(
            "/assets/app.js",
            &format!("/assets/app.js?v={}", *JS_VERSION),
        )
});

/// 生成随机初始密码（Unix 读取 `/dev/urandom`，其他平台使用高熵哈希回退）。
pub fn generate_token() -> String {
    let bytes = random_bytes();
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

#[cfg(unix)]
fn random_bytes() -> [u8; 16] {
    use std::io::Read;
    let mut buf = [0u8; 16];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom")
        && file.read_exact(&mut buf).is_ok()
    {
        return buf;
    }
    fallback_random_bytes()
}

#[cfg(not(unix))]
fn random_bytes() -> [u8; 16] {
    fallback_random_bytes()
}

fn fallback_random_bytes() -> [u8; 16] {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut hash = Sha1::new();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    hash.update(now.as_nanos().to_le_bytes());
    hash.update(std::process::id().to_le_bytes());
    let state = RandomState::new();
    hash.update(state.build_hasher().finish().to_le_bytes());
    let digest = hash.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

#[derive(Clone)]
pub enum RuntimeState {
    Setup {
        last_error: Option<String>,
    },
    Running {
        bridge: Arc<Bridge>,
        hub: Arc<Hub>,
        mapping_file: PathBuf,
    },
}

#[derive(Clone)]
pub struct WebState {
    config_path: PathBuf,
    web_bind: SocketAddr,
    token: Arc<RwLock<String>>,
    must_change_password: Arc<AtomicBool>,
    persist_session_token: Arc<AtomicBool>,
    runtime: Arc<RwLock<RuntimeState>>,
    reload: mpsc::Sender<u64>,
    logging: Option<Logging>,
    config_write: Arc<Mutex<()>>,
}

impl WebState {
    pub fn new(
        config_path: PathBuf,
        web_bind: SocketAddr,
        token: String,
        must_change_password: bool,
        persist_session_token: bool,
        runtime: RuntimeState,
        reload: mpsc::Sender<u64>,
    ) -> Self {
        Self {
            config_path,
            web_bind,
            token: Arc::new(RwLock::new(token)),
            must_change_password: Arc::new(AtomicBool::new(must_change_password)),
            persist_session_token: Arc::new(AtomicBool::new(persist_session_token)),
            runtime: Arc::new(RwLock::new(runtime)),
            reload,
            logging: None,
            config_write: Default::default(),
        }
    }

    pub fn with_logging(mut self, logging: Logging) -> Self {
        self.logging = Some(logging);
        self
    }

    pub(crate) fn with_config_write(mut self, lock: Arc<Mutex<()>>) -> Self {
        self.config_write = lock;
        self
    }

    pub async fn set_runtime(&self, runtime: RuntimeState) {
        *self.runtime.write().await = runtime;
    }

    pub async fn set_token(&self, token: String) {
        *self.token.write().await = token;
    }

    pub fn set_must_change_password(&self, required: bool) {
        self.must_change_password.store(required, Ordering::Relaxed);
    }

    pub fn must_change_password(&self) -> bool {
        self.must_change_password.load(Ordering::Relaxed)
    }

    pub fn set_persist_session_token(&self, persist: bool) {
        self.persist_session_token.store(persist, Ordering::Relaxed);
    }

    pub async fn token(&self) -> String {
        self.token.read().await.clone()
    }
}

pub fn router(state: WebState) -> Router {
    let password_gate =
        middleware::from_fn_with_state(state.clone(), require_changed_password);

    let public = Router::new()
        .route("/", get(index))
        .route("/assets/app.css", get(app_css_asset))
        .route("/assets/app.js", get(app_js_asset))
        .route("/api/health", get(health));

    let password_gated_routes = Router::new()
        .route("/api/config/validate", post(validate_config))
        .route("/api/logs", get(get_logs))
        .route("/api/logs/level", put(save_log_level))
        .route("/api/restart", post(restart))
        .route_layer(password_gate.clone());

    let authed = Router::new()
        .route("/api/status", get(status))
        .route("/api/auth/change-password", post(change_password))
        .route(
            "/api/config",
            get(get_config).put(save_config.layer(password_gate.clone())),
        )
        .route(
            "/api/mappings",
            get(get_mappings)
                .post(add_mapping.layer(password_gate.clone()))
                .delete(delete_mapping.layer(password_gate)),
        )
        .route("/api/mappings/identities", get(get_known_identities))
        .merge(password_gated_routes)
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth));

    public.merge(authed).with_state(state)
}

pub async fn serve(
    state: WebState,
    bind: SocketAddr,
    cancel: CancellationToken,
) -> Result<(), std::io::Error> {
    let listener = TcpListener::bind(bind).await?;
    serve_listener(state, listener, cancel).await
}

pub async fn serve_listener(
    state: WebState,
    listener: TcpListener,
    cancel: CancellationToken,
) -> Result<(), std::io::Error> {
    let bind = listener.local_addr()?;
    tracing::info!(bind = %bind, "QBridge Web UI listening");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async move { cancel.cancelled().await })
        .await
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

struct WebError {
    status: StatusCode,
    body: Value,
}

impl WebError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            body: json!({"error": message.into()}),
        }
    }

    fn custom(status: StatusCode, body: Value) -> Self {
        Self { status, body }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "管理密码无效或未登录")
    }

    fn password_change_required() -> Self {
        Self::custom(
            StatusCode::FORBIDDEN,
            json!({
                "error": "请先修改初始密码后再进行配置",
                "code": "PASSWORD_CHANGE_REQUIRED",
            }),
        )
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    fn internal(error: impl std::fmt::Display) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
    }

    fn service_unavailable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, message)
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

type WebResult<T = Json<Value>> = Result<T, WebError>;

async fn authorize(state: &WebState, headers: &HeaderMap) -> Result<(), WebError> {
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

fn password_change_gate(state: &WebState) -> Result<(), WebError> {
    if state.must_change_password() {
        Err(WebError::password_change_required())
    } else {
        Ok(())
    }
}

async fn require_auth(State(state): State<WebState>, request: Request, next: Next) -> Response {
    if let Err(error) = authorize(&state, request.headers()).await {
        return error.into_response();
    }
    next.run(request).await
}

async fn require_changed_password(
    State(state): State<WebState>,
    request: Request,
    next: Next,
) -> Response {
    if let Err(error) = password_change_gate(&state) {
        return error.into_response();
    }
    next.run(request).await
}

async fn index() -> Response {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Html(VERSIONED_INDEX.as_str()),
    )
        .into_response()
}

#[derive(Deserialize)]
struct AssetQuery {
    v: Option<String>,
}

impl AssetQuery {
    fn cache_control(&self, version: &str) -> &'static str {
        if self.v.as_deref() == Some(version) {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        }
    }
}

async fn app_css_asset(Query(query): Query<AssetQuery>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, query.cache_control(&CSS_VERSION)),
        ],
        APP_CSS,
    )
        .into_response()
}

async fn app_js_asset(Query(query): Query<AssetQuery>) -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (header::CACHE_CONTROL, query.cache_control(&JS_VERSION)),
        ],
        APP_JS,
    )
        .into_response()
}

async fn health(State(state): State<WebState>) -> Json<Value> {
    let mode = match &*state.runtime.read().await {
        RuntimeState::Setup { .. } => "setup",
        RuntimeState::Running { .. } => "running",
    };
    Json(json!({
        "ok": true,
        "version": crate::VERSION,
        "mode": mode,
        "web_bind": state.web_bind.to_string(),
        "must_change_password": state.must_change_password(),
    }))
}

async fn status(State(state): State<WebState>) -> Json<Value> {
    let config_exists = state.config_path.exists();
    let must_change_password = state.must_change_password();
    let runtime = state.runtime.read().await.clone();
    match runtime {
        RuntimeState::Setup { last_error } => Json(json!({
            "version": crate::VERSION,
            "mode": "setup",
            "web_bind": state.web_bind.to_string(),
            "config_path": state.config_path.display().to_string(),
            "config_exists": config_exists,
            "must_change_password": must_change_password,
            "last_error": last_error,
            "qq_online": false,
            "self_id": Value::Null,
            "bot_nickname": Value::Null,
            "identity_stats": Value::Null,
            "event_delivery": Value::Null,
        })),
        RuntimeState::Running { bridge, hub, .. } => {
            let nickname = bridge.state().nickname().await;
            Json(json!({
                "version": crate::VERSION,
                "mode": "running",
                "web_bind": state.web_bind.to_string(),
                "config_path": state.config_path.display().to_string(),
                "config_exists": config_exists,
                "must_change_password": must_change_password,
                "last_error": Value::Null,
                "qq_online": bridge.state().online(),
                "self_id": bridge.self_id(),
                "bot_nickname": nickname,
                "identity_stats": bridge.store().identity_stats(),
                "event_delivery": hub.delivery_stats(),
            }))
        }
    }
}

#[derive(Debug, Deserialize)]
struct ChangePasswordRequest {
    new_password: String,
}

async fn change_password(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(request): Json<ChangePasswordRequest>,
) -> WebResult {
    config_mutation(state, headers, false, |state| {
        persist_password(state, request)
    })
    .await
}

async fn config_mutation<F, Fut>(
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
    let guard = state.config_write.clone().lock_owned().await;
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
    let path = state.config_path.clone();
    let web_bind = state.web_bind;
    let password_for_save = new_password.clone();
    let persisted = tokio::task::spawn_blocking(move || -> Result<bool, ConfigError> {
        let Some(mut config) = load_existing_config(&path)? else {
            return Ok(false);
        };
        let web = config.web.get_or_insert(WebConfig {
            enabled: true,
            bind: web_bind,
            token: None,
        });
        web.token = Some(Secret::Literal(password_for_save));
        config.save(&path)?;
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

fn load_existing_config(path: &Path) -> Result<Option<Config>, ConfigError> {
    match Config::load(path) {
        Ok(config) => Ok(Some(config)),
        Err(ConfigError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

async fn get_config(State(state): State<WebState>) -> WebResult {
    let (config, is_default, parse_error) = match load_existing_config(&state.config_path) {
        Ok(Some(config)) => (config, false, None),
        Ok(None) => (Config::starter_template(state.web_bind), true, None),
        Err(error @ ConfigError::Toml(_))
            if matches!(*state.runtime.read().await, RuntimeState::Setup { .. }) =>
        {
            (
                Config::starter_template(state.web_bind),
                true,
                Some(error.to_string()),
            )
        }
        Err(error) => return Err(WebError::internal(error)),
    };
    let dto = ConfigDto::from_config(&config, state.web_bind);
    Ok(Json(json!({
        "config_path": state.config_path.display().to_string(),
        "is_default": is_default,
        "parse_error": parse_error,
        "config": dto,
    })))
}

async fn build_and_validate_config(
    state: &WebState,
    dto: ConfigDto,
    current_token: &str,
) -> Result<(Config, crate::config::ResolvedConfig), (StatusCode, String)> {
    let existing = match load_existing_config(&state.config_path) {
        Ok(existing) => existing,
        Err(ConfigError::Toml(_))
            if matches!(*state.runtime.read().await, RuntimeState::Setup { .. }) =>
        {
            None
        }
        Err(error) => return Err((StatusCode::INTERNAL_SERVER_ERROR, error.to_string())),
    };
    let session_token = state
        .persist_session_token
        .load(Ordering::Relaxed)
        .then_some(current_token);
    let invalid = |message| (StatusCode::BAD_REQUEST, message);
    let config = dto
        .into_config(existing.as_ref(), session_token)
        .map_err(invalid)?;
    let resolved = config
        .resolve()
        .map_err(|error| invalid(error.to_string()))?;
    CustomMappings::load(&resolved.mapping_file, resolved.self_id)
        .map_err(|error| invalid(error.to_string()))?;
    Ok((config, resolved))
}

async fn validate_config(State(state): State<WebState>, Json(dto): Json<ConfigDto>) -> WebResult {
    let current_token = state.token.read().await.clone();
    match build_and_validate_config(&state, dto, &current_token).await {
        Ok(_) => Ok(Json(json!({"valid": true}))),
        Err((status, error)) => Err(WebError::custom(
            status,
            json!({"valid": false, "error": error}),
        )),
    }
}

async fn save_config(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(dto): Json<ConfigDto>,
) -> WebResult {
    config_mutation(state, headers, true, |state| persist_config(state, dto)).await
}

async fn persist_config(state: WebState, dto: ConfigDto) -> WebResult {
    let current_token = state.token.read().await.clone();
    let (config, resolved) = build_and_validate_config(&state, dto, &current_token)
        .await
        .map_err(|(status, error)| WebError::new(status, error))?;
    let path = state.config_path.clone();
    tokio::task::spawn_blocking(move || config.save(&path))
        .await
        .map_err(WebError::internal)?
        .map_err(WebError::internal)?;
    if let Some(new_token) = resolved.web.token {
        state.set_token(new_token).await;
    }
    if !reload_pending(&state) {
        return Err(WebError::custom(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "saved": true,
                "reloading": false,
                "error": "配置已保存，自动重载不可用。请手动重启 QBridge。",
            }),
        ));
    }
    Ok(Json(json!({
        "saved": true,
        "reloading": true,
        "web_enabled": resolved.web.enabled,
        "web_bind": resolved.web.bind.to_string(),
    })))
}

async fn get_logs(State(state): State<WebState>) -> WebResult<Response> {
    let logging = state
        .logging
        .as_ref()
        .ok_or_else(|| WebError::service_unavailable("日志查看不可用"))?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(logging.recent()),
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogLevelRequest {
    level: LogLevel,
}

async fn save_log_level(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(request): Json<LogLevelRequest>,
) -> WebResult {
    config_mutation(state, headers, true, move |state| {
        persist_log_level(state, request.level)
    })
    .await
}

async fn persist_log_level(state: WebState, level: LogLevel) -> WebResult {
    let logging = state
        .logging
        .clone()
        .ok_or_else(|| WebError::service_unavailable("日志级别切换不可用"))?;
    let path = state.config_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), WebError> {
        let mut config = Config::load(&path).map_err(WebError::internal)?;
        config.logging.level = level;
        config.save(&path).map_err(WebError::internal)?;
        logging.set_level(level).map_err(WebError::internal)?;
        Ok(())
    })
    .await
    .map_err(WebError::internal)??;
    Ok(Json(json!({"level": level})))
}

#[derive(Debug, Serialize)]
struct MappingEntry {
    openid: String,
    id: i64,
}

#[derive(Deserialize)]
struct MappingListQuery {
    include_known: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct IdentityPageQuery {
    q: String,
    offset: i64,
    limit: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct MappingUpsertRequest {
    kind: String,
    openid: String,
    id: i64,
}

#[derive(Debug, Deserialize)]
struct MappingDeleteRequest {
    kind: String,
    openid: String,
}

fn resolve_mapping_context(
    state: &WebState,
    runtime: &RuntimeState,
) -> Result<(PathBuf, i64), ConfigError> {
    match runtime {
        RuntimeState::Running {
            bridge,
            mapping_file,
            ..
        } => Ok((mapping_file.clone(), bridge.self_id())),
        RuntimeState::Setup { .. } => {
            let config = load_existing_config(&state.config_path)?
                .unwrap_or_else(|| Config::starter_template(state.web_bind));
            Ok((config.identity.mapping_file, config.self_id))
        }
    }
}

async fn get_known_identities(
    State(state): State<WebState>,
    Query(query): Query<IdentityPageQuery>,
) -> WebResult {
    let limit = query.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) || query.offset < 0 {
        return Err(WebError::bad_request(
            "limit 必须在 1 至 100 之间，offset 必须为非负整数",
        ));
    }
    let runtime = state.runtime.read().await.clone();
    let mut rows = match runtime {
        RuntimeState::Running { bridge, .. } => bridge
            .store()
            .known_identities(
                query.q.trim().to_owned(),
                query.offset,
                i64::from(limit) + 1,
            )
            .await
            .map_err(WebError::internal)?,
        RuntimeState::Setup { .. } => Vec::new(),
    };
    let has_more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    Ok(Json(
        json!({"known_identities": rows, "has_more": has_more}),
    ))
}

async fn get_mappings(
    State(state): State<WebState>,
    Query(query): Query<MappingListQuery>,
) -> WebResult {
    let runtime = state.runtime.read().await.clone();
    let (mapping_file, self_id) =
        resolve_mapping_context(&state, &runtime).map_err(WebError::internal)?;
    let (mappings, known_identities) = match runtime {
        RuntimeState::Running { bridge, .. } => {
            let mappings = bridge
                .store()
                .custom_mappings()
                .await
                .map_err(WebError::internal)?;
            let known = if query.include_known.unwrap_or(true) {
                bridge
                    .store()
                    .known_identities(String::new(), 0, -1)
                    .await
                    .map_err(WebError::internal)?
            } else {
                Vec::new()
            };
            (mappings, known)
        }
        RuntimeState::Setup { .. } => {
            let path = mapping_file.clone();
            let mappings =
                tokio::task::spawn_blocking(move || CustomMappings::load(&path, self_id))
                    .await
                    .map_err(WebError::internal)?
                    .map_err(WebError::internal)?;
            (mappings, Vec::new())
        }
    };
    let groups: Vec<MappingEntry> = mappings
        .groups
        .into_iter()
        .map(|(openid, id)| MappingEntry { openid, id })
        .collect();
    let users: Vec<MappingEntry> = mappings
        .users
        .into_iter()
        .map(|(openid, id)| MappingEntry { openid, id })
        .collect();
    Ok(Json(json!({
        "mapping_file": mapping_file.display().to_string(),
        "groups": groups,
        "users": users,
        "known_identities": known_identities,
    })))
}

fn parse_mapping_kind(kind: &str) -> Result<IdentityKind, WebError> {
    match kind {
        "group" => Ok(IdentityKind::Group),
        "user" => Ok(IdentityKind::User),
        _ => Err(WebError::bad_request("kind must be 'group' or 'user'")),
    }
}

async fn add_mapping(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(request): Json<MappingUpsertRequest>,
) -> WebResult {
    config_mutation(state, headers, true, |state| upsert_mapping(state, request)).await
}

async fn upsert_mapping(state: WebState, request: MappingUpsertRequest) -> WebResult {
    let kind = parse_mapping_kind(&request.kind)?;
    let openid = request.openid.trim().to_owned();
    let runtime = state.runtime.read().await.clone();
    let (mapping_file, self_id) =
        resolve_mapping_context(&state, &runtime).map_err(WebError::internal)?;
    if request.id <= 0 || request.id == self_id {
        return Err(WebError::bad_request(format!(
            "ID 必须是正整数且不能等于 self_id ({self_id})"
        )));
    }
    match runtime {
        RuntimeState::Running { bridge, .. } => {
            let change = bridge
                .store()
                .register_custom_mapping(kind, &openid, request.id, Some(&mapping_file), self_id)
                .await
                .map_err(|error| match error {
                    StoreError::MappingConflict => WebError::conflict("目标 ID 已被其他实体占用"),
                    StoreError::InvalidConfig => WebError::bad_request("OpenID 或目标 ID 无效"),
                    other => WebError::internal(other),
                })?;
            Ok(Json(json!({
                "ok": true,
                "entity_id": change.onebot_id,
                "previous_id": change.previous_id,
                "changed": change.changed,
            })))
        }
        RuntimeState::Setup { .. } => {
            tokio::task::spawn_blocking(move || {
                let mut mappings = CustomMappings::load(&mapping_file, self_id)?;
                mappings.entries_mut(kind).insert(openid, request.id);
                mappings.validate(self_id)?;
                mappings.save(&mapping_file)?;
                Ok::<(), crate::store::MappingError>(())
            })
            .await
            .map_err(WebError::internal)?
            .map_err(|error| WebError::bad_request(error.to_string()))?;
            Ok(Json(json!({"ok": true, "entity_id": request.id})))
        }
    }
}

async fn delete_mapping(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(request): Json<MappingDeleteRequest>,
) -> WebResult {
    config_mutation(state, headers, true, |state| remove_mapping(state, request)).await
}

async fn remove_mapping(state: WebState, request: MappingDeleteRequest) -> WebResult {
    let kind = parse_mapping_kind(&request.kind)?;
    let openid = request.openid.trim().to_owned();
    let runtime = state.runtime.read().await.clone();
    let (mapping_file, self_id) =
        resolve_mapping_context(&state, &runtime).map_err(WebError::internal)?;
    match runtime {
        RuntimeState::Running { bridge, .. } => {
            let outcome = bridge
                .store()
                .unregister_custom_mapping(kind, &openid, Some(&mapping_file), self_id)
                .await
                .map_err(|error| match error {
                    StoreError::MappingConflict => WebError::conflict("自动分配的号码已被占用"),
                    StoreError::InvalidConfig => WebError::bad_request("OpenID 无效"),
                    other => WebError::internal(other),
                })?;
            match outcome {
                UnregisterOutcome::NotMapped => Err(WebError::not_found("未找到对应的自定义映射")),
                UnregisterOutcome::Unbound {
                    previous_id,
                    new_id,
                } => Ok(Json(json!({
                    "ok": true,
                    "previous_id": previous_id,
                    "new_id": new_id,
                }))),
            }
        }
        RuntimeState::Setup { .. } => {
            let removed = tokio::task::spawn_blocking(move || {
                let mut mappings = CustomMappings::load(&mapping_file, self_id)?;
                kind.validate_openid(&openid)?;
                let removed = mappings.entries_mut(kind).remove(&openid);
                if removed.is_none() {
                    return Ok::<Option<i64>, crate::store::MappingError>(None);
                }
                mappings.save(&mapping_file)?;
                Ok(removed)
            })
            .await
            .map_err(WebError::internal)?
            .map_err(WebError::internal)?;
            match removed {
                Some(previous_id) => Ok(Json(json!({"ok": true, "previous_id": previous_id}))),
                None => Err(WebError::not_found("未找到对应的自定义映射")),
            }
        }
    }
}

fn reload_pending(state: &WebState) -> bool {
    matches!(
        state.reload.try_send(100),
        Ok(()) | Err(mpsc::error::TrySendError::Full(_))
    )
}

async fn restart(State(state): State<WebState>) -> WebResult {
    if reload_pending(&state) {
        Ok(Json(json!({"restarting": true})))
    } else {
        Err(WebError::custom(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"restarting": false, "error": "重载服务不可用，请手动重启 QBridge。"}),
        ))
    }
}
