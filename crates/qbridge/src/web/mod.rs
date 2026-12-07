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
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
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
    Router::new()
        .route("/", get(index))
        .route("/assets/app.css", get(app_css_asset))
        .route("/assets/app.js", get(app_js_asset))
        .route("/api/health", get(health))
        .route("/api/status", get(status))
        .route("/api/auth/change-password", post(change_password))
        .route("/api/config", get(get_config).put(save_config))
        .route("/api/config/validate", post(validate_config))
        .route("/api/logs", get(get_logs))
        .route("/api/logs/level", axum::routing::put(save_log_level))
        .route(
            "/api/mappings",
            get(get_mappings).post(add_mapping).delete(delete_mapping),
        )
        .route("/api/mappings/identities", get(get_known_identities))
        .route("/api/restart", post(restart))
        .with_state(state)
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

async fn authorize(state: &WebState, headers: &HeaderMap) -> Option<Response> {
    let expected = state.token.read().await;
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim);
    match provided {
        Some(token) if constant_time_eq(token.as_bytes(), expected.as_bytes()) => None,
        _ => Some(
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "管理密码无效或未登录"})),
            )
                .into_response(),
        ),
    }
}

fn password_change_gate(state: &WebState) -> Option<Response> {
    if state.must_change_password() {
        Some(
            (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "请先修改初始密码后再进行配置",
                    "code": "PASSWORD_CHANGE_REQUIRED",
                })),
            )
                .into_response(),
        )
    } else {
        None
    }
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

async fn status(State(state): State<WebState>, headers: HeaderMap) -> Response {
    if let Some(response) = authorize(&state, &headers).await {
        return response;
    }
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
        }))
        .into_response(),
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
            .into_response()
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
) -> Response {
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
) -> Response
where
    F: FnOnce(WebState) -> Fut + Send + 'static,
    Fut: Future<Output = Response> + Send + 'static,
{
    if let Some(response) = authorize(&state, &headers).await {
        return response;
    }
    let guard = state.config_write.clone().lock_owned().await;
    if let Some(response) = authorize(&state, &headers).await {
        return response;
    }
    if require_changed_password && let Some(response) = password_change_gate(&state) {
        return response;
    }
    match tokio::spawn(async move {
        let _guard = guard;
        operation(state).await
    })
    .await
    {
        Ok(response) => response,
        Err(error) => internal_error(error),
    }
}

async fn persist_password(state: WebState, request: ChangePasswordRequest) -> Response {
    let new_password = request.new_password.trim().to_owned();
    if new_password.len() < MIN_PASSWORD_LEN {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("新密码长度至少为 {MIN_PASSWORD_LEN} 位")})),
        )
            .into_response();
    }
    let current = state.token.read().await.clone();
    if state.must_change_password() && constant_time_eq(new_password.as_bytes(), current.as_bytes())
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "新密码不能与初始密码相同"})),
        )
            .into_response();
    }

    // 若配置文件已存在，同步持久化新密码到 [web].token。
    let path = state.config_path.clone();
    let web_bind = state.web_bind;
    let password_for_save = new_password.clone();
    let persisted = match tokio::task::spawn_blocking(move || {
        let Some(mut config) = load_existing_config(&path).map_err(|error| error.to_string())?
        else {
            return Ok::<bool, String>(false);
        };
        let web = config.web.get_or_insert(WebConfig {
            enabled: true,
            bind: web_bind,
            token: None,
        });
        web.token = Some(Secret::Literal(password_for_save));
        config.save(&path).map_err(|error| error.to_string())?;
        Ok(true)
    })
    .await
    {
        Ok(Ok(saved)) => saved,
        Ok(Err(error)) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error})),
            )
                .into_response();
        }
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
                .into_response();
        }
    };

    state.set_token(new_password).await;
    state.set_must_change_password(false);
    state.set_persist_session_token(true);

    Json(json!({
        "ok": true,
        "must_change_password": false,
        "persisted": persisted,
    }))
    .into_response()
}

fn load_existing_config(path: &Path) -> Result<Option<Config>, ConfigError> {
    match Config::load(path) {
        Ok(config) => Ok(Some(config)),
        Err(ConfigError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn internal_error(error: impl std::fmt::Display) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": error.to_string()})),
    )
        .into_response()
}

async fn get_config(State(state): State<WebState>, headers: HeaderMap) -> Response {
    if let Some(response) = authorize(&state, &headers).await {
        return response;
    }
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
        Err(error) => return internal_error(error),
    };
    let dto = ConfigDto::from_config(&config, state.web_bind);
    Json(json!({
        "config_path": state.config_path.display().to_string(),
        "is_default": is_default,
        "parse_error": parse_error,
        "config": dto,
    }))
    .into_response()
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

async fn validate_config(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(dto): Json<ConfigDto>,
) -> Response {
    if let Some(response) = authorize(&state, &headers).await {
        return response;
    }
    if let Some(response) = password_change_gate(&state) {
        return response;
    }
    let current_token = state.token.read().await.clone();
    match build_and_validate_config(&state, dto, &current_token).await {
        Ok(_) => Json(json!({"valid": true})).into_response(),
        Err((status, error)) => {
            (status, Json(json!({"valid": false, "error": error}))).into_response()
        }
    }
}

async fn save_config(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(dto): Json<ConfigDto>,
) -> Response {
    config_mutation(state, headers, true, |state| persist_config(state, dto)).await
}

async fn persist_config(state: WebState, dto: ConfigDto) -> Response {
    let current_token = state.token.read().await.clone();
    let (config, resolved) = match build_and_validate_config(&state, dto, &current_token).await {
        Ok(result) => result,
        Err((status, error)) => {
            return (status, Json(json!({"error": error}))).into_response();
        }
    };
    let path = state.config_path.clone();
    let saved = tokio::task::spawn_blocking(move || config.save(&path)).await;
    match saved {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
                .into_response();
        }
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
                .into_response();
        }
    }
    if let Some(new_token) = resolved.web.token {
        state.set_token(new_token).await;
    }
    if !reload_pending(&state) {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({
            "saved": true, "reloading": false, "error": "配置已保存，自动重载不可用。请手动重启 QBridge。",
        }))).into_response();
    }
    Json(json!({
        "saved": true,
        "reloading": true,
        "web_enabled": resolved.web.enabled,
        "web_bind": resolved.web.bind.to_string(),
    }))
    .into_response()
}

async fn get_logs(State(state): State<WebState>, headers: HeaderMap) -> Response {
    if let Some(response) = authorize(&state, &headers)
        .await
        .or_else(|| password_change_gate(&state))
    {
        return response;
    }
    let Some(logging) = &state.logging else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "日志查看不可用"})),
        )
            .into_response();
    };
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(logging.recent()),
    )
        .into_response()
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
) -> Response {
    if let Some(response) = authorize(&state, &headers)
        .await
        .or_else(|| password_change_gate(&state))
    {
        return response;
    }
    let Some(logging) = state.logging else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "日志级别切换不可用"})),
        )
            .into_response();
    };
    let guard = state.config_write.lock_owned().await;
    let result = tokio::task::spawn_blocking(move || -> Result<(), crate::app::AppError> {
        let _guard = guard;
        let mut config = Config::load(&state.config_path)?;
        config.logging.level = request.level;
        config.save(&state.config_path)?;
        logging.set_level(request.level)?;
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"level": request.level})).into_response(),
        Ok(Err(error)) => internal_error(error),
        Err(error) => internal_error(error),
    }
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
    headers: HeaderMap,
    Query(query): Query<IdentityPageQuery>,
) -> Response {
    if let Some(response) = authorize(&state, &headers).await {
        return response;
    }
    let limit = query.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) || query.offset < 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "limit 必须在 1 至 100 之间，offset 必须为非负整数"})),
        )
            .into_response();
    }
    let runtime = state.runtime.read().await.clone();
    let mut rows = match runtime {
        RuntimeState::Running { bridge, .. } => match bridge
            .store()
            .known_identities(
                query.q.trim().to_owned(),
                query.offset,
                i64::from(limit) + 1,
            )
            .await
        {
            Ok(rows) => rows,
            Err(error) => return internal_error(error),
        },
        RuntimeState::Setup { .. } => Vec::new(),
    };
    let has_more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    Json(json!({"known_identities": rows, "has_more": has_more})).into_response()
}

async fn get_mappings(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<MappingListQuery>,
) -> Response {
    if let Some(response) = authorize(&state, &headers).await {
        return response;
    }
    let runtime = state.runtime.read().await.clone();
    let (mapping_file, self_id) = match resolve_mapping_context(&state, &runtime) {
        Ok(context) => context,
        Err(error) => return internal_error(error),
    };
    let (mappings, known_identities) = match runtime {
        RuntimeState::Running { bridge, .. } => {
            let mappings = match bridge.store().custom_mappings().await {
                Ok(mappings) => mappings,
                Err(error) => return internal_error(error),
            };
            let known = if query.include_known.unwrap_or(true) {
                match bridge.store().known_identities(String::new(), 0, -1).await {
                    Ok(rows) => rows,
                    Err(error) => return internal_error(error),
                }
            } else {
                Vec::new()
            };
            (mappings, known)
        }
        RuntimeState::Setup { .. } => {
            let path = mapping_file.clone();
            match tokio::task::spawn_blocking(move || CustomMappings::load(&path, self_id)).await {
                Ok(Ok(mappings)) => (mappings, Vec::new()),
                Ok(Err(error)) => return internal_error(error),
                Err(error) => return internal_error(error),
            }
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
    Json(json!({
        "mapping_file": mapping_file.display().to_string(),
        "groups": groups,
        "users": users,
        "known_identities": known_identities,
    }))
    .into_response()
}

fn parse_mapping_kind(kind: &str) -> Option<IdentityKind> {
    match kind {
        "group" => Some(IdentityKind::Group),
        "user" => Some(IdentityKind::User),
        _ => None,
    }
}

fn invalid_kind_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": "kind must be 'group' or 'user'"})),
    )
        .into_response()
}

async fn add_mapping(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(request): Json<MappingUpsertRequest>,
) -> Response {
    config_mutation(state, headers, true, |state| upsert_mapping(state, request)).await
}

async fn upsert_mapping(state: WebState, request: MappingUpsertRequest) -> Response {
    let Some(kind) = parse_mapping_kind(&request.kind) else {
        return invalid_kind_response();
    };
    let openid = request.openid.trim().to_owned();
    let runtime = state.runtime.read().await.clone();
    let (mapping_file, self_id) = match resolve_mapping_context(&state, &runtime) {
        Ok(context) => context,
        Err(error) => return internal_error(error),
    };
    if request.id <= 0 || request.id == self_id {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("ID 必须是正整数且不能等于 self_id ({self_id})")})),
        )
            .into_response();
    }
    match runtime {
        RuntimeState::Running { bridge, .. } => match bridge
            .store()
            .register_custom_mapping(kind, &openid, request.id, Some(&mapping_file), self_id)
            .await
        {
            Ok(change) => Json(json!({
                "ok": true,
                "entity_id": change.onebot_id,
                "previous_id": change.previous_id,
                "changed": change.changed,
            }))
            .into_response(),
            Err(StoreError::MappingConflict) => (
                StatusCode::CONFLICT,
                Json(json!({"error": "目标 ID 已被其他实体占用"})),
            )
                .into_response(),
            Err(StoreError::InvalidConfig) => (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "OpenID 或目标 ID 无效"})),
            )
                .into_response(),
            Err(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
                .into_response(),
        },
        RuntimeState::Setup { .. } => {
            let result = tokio::task::spawn_blocking(move || {
                let mut mappings = CustomMappings::load(&mapping_file, self_id)?;
                mappings.entries_mut(kind).insert(openid, request.id);
                mappings.validate(self_id)?;
                mappings.save(&mapping_file)?;
                Ok::<(), crate::store::MappingError>(())
            })
            .await;
            match result {
                Ok(Ok(())) => Json(json!({"ok": true, "entity_id": request.id})).into_response(),
                Ok(Err(error)) => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": error.to_string()})),
                )
                    .into_response(),
                Err(error) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": error.to_string()})),
                )
                    .into_response(),
            }
        }
    }
}

async fn delete_mapping(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(request): Json<MappingDeleteRequest>,
) -> Response {
    config_mutation(state, headers, true, |state| remove_mapping(state, request)).await
}

async fn remove_mapping(state: WebState, request: MappingDeleteRequest) -> Response {
    let Some(kind) = parse_mapping_kind(&request.kind) else {
        return invalid_kind_response();
    };
    let openid = request.openid.trim().to_owned();
    let runtime = state.runtime.read().await.clone();
    let (mapping_file, self_id) = match resolve_mapping_context(&state, &runtime) {
        Ok(context) => context,
        Err(error) => return internal_error(error),
    };
    match runtime {
        RuntimeState::Running { bridge, .. } => match bridge
            .store()
            .unregister_custom_mapping(kind, &openid, Some(&mapping_file), self_id)
            .await
        {
            Ok(UnregisterOutcome::NotMapped) => (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "未找到对应的自定义映射"})),
            )
                .into_response(),
            Ok(UnregisterOutcome::Unbound {
                previous_id,
                new_id,
            }) => Json(json!({
                "ok": true,
                "previous_id": previous_id,
                "new_id": new_id,
            }))
            .into_response(),
            Err(StoreError::MappingConflict) => (
                StatusCode::CONFLICT,
                Json(json!({"error": "自动分配的号码已被占用"})),
            )
                .into_response(),
            Err(StoreError::InvalidConfig) => (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "OpenID 无效"})),
            )
                .into_response(),
            Err(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error.to_string()})),
            )
                .into_response(),
        },
        RuntimeState::Setup { .. } => {
            let result = tokio::task::spawn_blocking(move || {
                let mut mappings = CustomMappings::load(&mapping_file, self_id)?;
                kind.validate_openid(&openid)?;
                let removed = mappings.entries_mut(kind).remove(&openid);
                if removed.is_none() {
                    return Ok::<Option<i64>, crate::store::MappingError>(None);
                }
                mappings.save(&mapping_file)?;
                Ok(removed)
            })
            .await;
            match result {
                Ok(Ok(Some(previous_id))) => {
                    Json(json!({"ok": true, "previous_id": previous_id})).into_response()
                }
                Ok(Ok(None)) => (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": "未找到对应的自定义映射"})),
                )
                    .into_response(),
                Ok(Err(error)) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": error.to_string()})),
                )
                    .into_response(),
                Err(error) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": error.to_string()})),
                )
                    .into_response(),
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

async fn restart(State(state): State<WebState>, headers: HeaderMap) -> Response {
    if let Some(response) = authorize(&state, &headers).await {
        return response;
    }
    if let Some(response) = password_change_gate(&state) {
        return response;
    }
    if reload_pending(&state) {
        Json(json!({"restarting": true})).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"restarting": false, "error": "重载服务不可用，请手动重启 QBridge。"})),
        )
            .into_response()
    }
}
