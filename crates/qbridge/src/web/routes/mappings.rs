//! 身份映射查询与 CRUD 接口。

use super::super::{
    RuntimeState, WebState,
    auth::{WebError, WebResult, config_mutation},
    load_existing_config,
};
use crate::{
    config::{Config, Error as ConfigError},
    store::{CustomMappings, IdentityError, IdentityKind, UnregisterOutcome},
};
use axum::{
    Json,
    extract::{Query, State},
    http::HeaderMap,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;

#[derive(Debug, Serialize)]
struct MappingEntry {
    openid: String,
    id: i64,
}

#[derive(Deserialize)]
pub(in crate::web) struct MappingListQuery {
    include_known: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(in crate::web) struct IdentityPageQuery {
    q: String,
    offset: i64,
    limit: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub(in crate::web) struct MappingUpsertRequest {
    kind: String,
    openid: String,
    id: i64,
}

#[derive(Debug, Deserialize)]
pub(in crate::web) struct MappingDeleteRequest {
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

pub(in crate::web) async fn get_known_identities(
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
            .identities()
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

pub(in crate::web) async fn get_mappings(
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
                .identities()
                .custom_mappings()
                .await
                .map_err(WebError::internal)?;
            let known = if query.include_known.unwrap_or(true) {
                bridge
                    .store()
                    .identities()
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

pub(in crate::web) async fn add_mapping(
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
                .identities()
                .register_custom_mapping(kind, &openid, request.id, Some(&mapping_file), self_id)
                .await
                .map_err(|error| match error {
                    IdentityError::Conflict => WebError::conflict("目标 ID 已被其他实体占用"),
                    IdentityError::InvalidMapping => WebError::bad_request("OpenID 或目标 ID 无效"),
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

pub(in crate::web) async fn delete_mapping(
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
                .identities()
                .unregister_custom_mapping(kind, &openid, Some(&mapping_file), self_id)
                .await
                .map_err(|error| match error {
                    IdentityError::Conflict => WebError::conflict("自动分配的号码已被占用"),
                    IdentityError::InvalidMapping => WebError::bad_request("OpenID 无效"),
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
