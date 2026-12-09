//! 配置读取、校验与保存接口。

use super::super::{
    RuntimeState, WebState,
    auth::{WebError, WebResult, config_mutation},
    dto::ConfigDto,
    load_existing_config, reload_pending,
};
use crate::{
    config::{Config, Error as ConfigError, ResolvedConfig},
    store::CustomMappings,
};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde_json::json;
use std::sync::atomic::Ordering;

pub(in crate::web) async fn get_config(State(state): State<WebState>) -> WebResult {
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
) -> Result<(Config, ResolvedConfig), (StatusCode, String)> {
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

pub(in crate::web) async fn validate_config(
    State(state): State<WebState>,
    Json(dto): Json<ConfigDto>,
) -> WebResult {
    let current_token = state.token.read().await.clone();
    match build_and_validate_config(&state, dto, &current_token).await {
        Ok(_) => Ok(Json(json!({"valid": true}))),
        Err((status, error)) => Err(WebError::custom(
            status,
            json!({"valid": false, "error": error}),
        )),
    }
}

pub(in crate::web) async fn save_config(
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
