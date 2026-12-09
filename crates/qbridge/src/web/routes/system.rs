//! 健康检查、运行状态、日志查看/调级与进程内重启接口。

use super::super::{
    RuntimeState, WebState,
    auth::{WebError, WebResult, config_mutation},
    reload_pending,
};
use crate::config::{Config, LogLevel};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

pub(in crate::web) async fn health(State(state): State<WebState>) -> Json<Value> {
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

pub(in crate::web) async fn status(State(state): State<WebState>) -> Json<Value> {
    let config_exists = state.config.path().exists();
    let must_change_password = state.must_change_password();
    let runtime = state.runtime.read().await.clone();
    match runtime {
        RuntimeState::Setup { last_error } => Json(json!({
            "version": crate::VERSION,
            "mode": "setup",
            "web_bind": state.web_bind.to_string(),
            "config_path": state.config.path().display().to_string(),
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
                "config_path": state.config.path().display().to_string(),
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

pub(in crate::web) async fn get_logs(State(state): State<WebState>) -> WebResult<Response> {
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
pub(in crate::web) struct LogLevelRequest {
    level: LogLevel,
}

pub(in crate::web) async fn save_log_level(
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
    let controller = state.config.clone();
    tokio::task::spawn_blocking(move || -> Result<(), WebError> {
        let mut config = Config::load(controller.path()).map_err(WebError::internal)?;
        config.logging.level = level;
        controller.save(&config).map_err(WebError::internal)?;
        logging.set_level(level).map_err(WebError::internal)?;
        Ok(())
    })
    .await
    .map_err(WebError::internal)??;
    Ok(Json(json!({"level": level})))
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
