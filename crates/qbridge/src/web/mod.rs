//! 内置 Web 初始化与配置管理服务。

mod assets;
mod auth;
pub mod dto;
mod routes;

#[cfg(test)]
mod tests;

pub use auth::generate_token;

use crate::{
    bridge::Bridge,
    config::{Config, Error as ConfigError},
    logging::Logging,
    server::Hub,
};
use axum::{
    Router,
    handler::Handler as _,
    middleware,
    routing::{get, post, put},
};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    net::TcpListener,
    sync::{Mutex, RwLock, mpsc},
};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
use {
    auth::{ChangePasswordRequest, change_password},
    axum::{
        Json,
        extract::State,
        http::{HeaderMap, header},
    },
};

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
        middleware::from_fn_with_state(state.clone(), auth::require_changed_password);

    let public = Router::new()
        .route("/", get(assets::index))
        .route("/assets/app.css", get(assets::app_css_asset))
        .route("/assets/app.js", get(assets::app_js_asset))
        .route("/api/health", get(routes::system::health));

    let password_gated_routes = Router::new()
        .route(
            "/api/config/validate",
            post(routes::config::validate_config),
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
            get(routes::config::get_config)
                .put(routes::config::save_config.layer(password_gate.clone())),
        )
        .route(
            "/api/mappings",
            get(routes::mappings::get_mappings)
                .post(routes::mappings::add_mapping.layer(password_gate.clone()))
                .delete(routes::mappings::delete_mapping.layer(password_gate)),
        )
        .route(
            "/api/mappings/identities",
            get(routes::mappings::get_known_identities),
        )
        .merge(password_gated_routes)
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ));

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

fn load_existing_config(path: &Path) -> Result<Option<Config>, ConfigError> {
    match Config::load(path) {
        Ok(config) => Ok(Some(config)),
        Err(ConfigError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn reload_pending(state: &WebState) -> bool {
    matches!(
        state.reload.try_send(100),
        Ok(()) | Err(mpsc::error::TrySendError::Full(_))
    )
}
