//! 内置 Web 初始化与配置管理服务。

mod assets;
mod auth;
pub mod dto;
mod routes;

#[cfg(test)]
mod tests;

pub use crate::management::RuntimeState;
pub use auth::generate_token;
pub(crate) use auth::try_generate_token;

use crate::{
    config::{Config, ConfigController, Error as ConfigError},
    logging::Logging,
};
use axum::{
    Router,
    extract::Request,
    handler::Handler as _,
    http::{HeaderName, HeaderValue, header},
    middleware::{self, Next},
    response::Response,
    routing::{get, post, put},
};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    net::TcpListener,
    sync::{RwLock, mpsc},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct WebState {
    config: ConfigController,
    web_bind: SocketAddr,
    token: Arc<RwLock<String>>,
    must_change_password: Arc<AtomicBool>,
    persist_session_token: Arc<AtomicBool>,
    runtime: Arc<RwLock<RuntimeState>>,
    logging: Option<Logging>,
    auth_limiter: Arc<auth::AuthRateLimiter>,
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
        Self::with_controller(
            ConfigController::new(config_path, reload),
            web_bind,
            token,
            must_change_password,
            persist_session_token,
            runtime,
        )
    }

    pub(crate) fn with_controller(
        config: ConfigController,
        web_bind: SocketAddr,
        token: String,
        must_change_password: bool,
        persist_session_token: bool,
        runtime: RuntimeState,
    ) -> Self {
        Self {
            config,
            web_bind,
            token: Arc::new(RwLock::new(token)),
            must_change_password: Arc::new(AtomicBool::new(must_change_password)),
            persist_session_token: Arc::new(AtomicBool::new(persist_session_token)),
            runtime: Arc::new(RwLock::new(runtime)),
            logging: None,
            auth_limiter: Arc::new(auth::AuthRateLimiter::default()),
        }
    }

    pub fn with_logging(mut self, logging: Logging) -> Self {
        self.logging = Some(logging);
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

    pub fn persist_session_token(&self) -> bool {
        self.persist_session_token.load(Ordering::Relaxed)
    }

    pub async fn token(&self) -> String {
        self.token.read().await.clone()
    }
}

pub fn router(state: WebState) -> Router {
    let password_gate =
        middleware::from_fn_with_state(state.clone(), auth::require_changed_password);

    let public = Router::new()
        .route("/", get(assets::index))
        .route("/assets/app.css", get(assets::app_css_asset))
        .route("/assets/{name}", get(assets::script_asset))
        .route("/api/health", get(routes::system::health));

    let password_gated_routes = Router::new()
        .route(
            "/api/config/validate",
            post(routes::config::validate_config),
        )
        .route(
            "/api/mappings",
            get(routes::mappings::get_mappings)
                .post(routes::mappings::add_mapping)
                .delete(routes::mappings::delete_mapping),
        )
        .route(
            "/api/mappings/identities",
            get(routes::mappings::get_known_identities),
        )
        .route("/api/logs", get(routes::system::get_logs))
        .route("/api/logs/level", put(routes::system::save_log_level))
        .route("/api/restart", post(routes::system::restart))
        .route_layer(password_gate.clone());

    let authed = Router::new()
        .route("/api/status", get(routes::system::status))
        .route("/api/auth/change-password", post(auth::change_password))
        .route(
            "/api/config",
            get(routes::config::get_config).put(routes::config::save_config.layer(password_gate)),
        )
        .merge(password_gated_routes)
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ));

    public
        .merge(authed)
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

async fn security_headers(request: Request, next: Next) -> Response {
    let is_api = request.uri().path().starts_with("/api/");
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    if is_api {
        headers
            .entry(header::CACHE_CONTROL)
            .or_insert_with(|| HeaderValue::from_static("no-store"));
    } else {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'self'; script-src 'self'; style-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
            ),
        );
    }
    response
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
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move { cancel.cancelled().await })
    .await
}

async fn load_config_blocking(state: &WebState) -> Result<Option<Config>, ConfigError> {
    let controller = state.config.clone();
    tokio::task::spawn_blocking(move || controller.load())
        .await
        .map_err(|error| ConfigError::Io(std::io::Error::other(error)))?
}

fn reload_pending(state: &WebState) -> bool {
    state.config.request_reload()
}
