//! 健康检查、运行状态、日志查看/调级与进程内重启接口。

use super::super::{
    RuntimeState, WebState,
    auth::{WebError, WebResult, config_mutation},
    reload_pending,
};
use crate::{
    config::{Error as ConfigError, LogLevel},
    logging::RecentLogs,
    management::RuntimeStatus,
};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(in crate::web) async fn health(State(state): State<WebState>) -> Json<Value> {
    let mode = state.runtime.read().await.mode();
    Json(json!({
        "ok": true,
        "version": crate::VERSION,
        "mode": mode,
        "web_bind": state.web_bind.to_string(),
        "must_change_password": state.must_change_password(),
    }))
}

#[derive(Serialize)]
pub(in crate::web) struct StatusResponse {
    version: &'static str,
    web_bind: String,
    config_path: String,
    config_exists: bool,
    must_change_password: bool,
    #[serde(flatten)]
    runtime: RuntimeStatus,
}

pub(in crate::web) async fn status(State(state): State<WebState>) -> Json<StatusResponse> {
    let config_exists = state.config.path().exists();
    let must_change_password = state.must_change_password();
    let runtime = state.runtime.read().await.clone();
    Json(StatusResponse {
        version: crate::VERSION,
        web_bind: state.web_bind.to_string(),
        config_path: state.config.path().display().to_string(),
        config_exists,
        must_change_password,
        runtime: runtime.status().await,
    })
}

pub(in crate::web) async fn get_logs(State(state): State<WebState>) -> WebResult<Json<RecentLogs>> {
    let logging = state
        .logging
        .as_ref()
        .ok_or_else(|| WebError::service_unavailable("日志查看不可用"))?;
    Ok(Json(logging.recent()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::web) struct LogLevelRequest {
    level: LogLevel,
}

pub(in crate::web) async fn save_log_level(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(request): Json<LogLevelRequest>,
) -> WebResult {
    config_mutation(state, headers, move |state| {
        persist_log_level(state, request.level)
    })
    .await
}

async fn persist_log_level(state: WebState, level: LogLevel) -> WebResult {
    let logging = state
        .logging
        .clone()
        .ok_or_else(|| WebError::service_unavailable("日志级别切换不可用"))?;
    let in_setup = matches!(*state.runtime.read().await, RuntimeState::Setup { .. });
    let controller = state.config.clone();
    let persisted = tokio::task::spawn_blocking(move || -> Result<bool, WebError> {
        let persisted = match controller.load() {
            Ok(Some(mut config)) => {
                config.logging.level = level;
                controller.save(&config).map_err(WebError::internal)?;
                true
            }
            Ok(None) => false,
            Err(ConfigError::Toml(_)) if in_setup => false,
            Err(error) => return Err(WebError::internal(error)),
        };
        logging.set_level(level).map_err(WebError::internal)?;
        Ok(persisted)
    })
    .await
    .map_err(WebError::internal)??;
    Ok(Json(json!({"level": level, "persisted": persisted})))
}

pub(in crate::web) async fn restart(State(state): State<WebState>) -> WebResult {
    if reload_pending(&state) {
        Ok(Json(json!({"restarting": true})))
    } else {
        Err(WebError::custom(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"restarting": false, "error": "重载服务不可用，请手动重启 QBridge。"}),
        ))
    }
}
