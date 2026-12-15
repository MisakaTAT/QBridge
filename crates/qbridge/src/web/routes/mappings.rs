//! 身份映射查询与 CRUD 接口。

use super::super::{
    WebState,
    auth::{WebError, WebResult, config_mutation},
    dto::decimal_id,
};
use crate::{
    mappings::{Binding, EditError, MappingSummary, Removal},
    store::{IdentityError, IdentityKind, KnownIdentity, MappingError},
};
use axum::{
    Json,
    extract::{Query, State},
    http::HeaderMap,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Serialize)]
struct MappingEntry {
    openid: String,
    #[serde(with = "decimal_id")]
    id: i64,
}

fn identities(rows: Vec<KnownIdentity>) -> Vec<serde_json::Value> {
    rows.into_iter()
        .map(|row| {
            json!({
                "entity_id": row.onebot_id.to_string(),
                "kind": row.kind,
                "openid": row.openid,
            })
        })
        .collect()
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
    #[serde(with = "decimal_id")]
    id: i64,
}

#[derive(Debug, Deserialize)]
pub(in crate::web) struct MappingDeleteRequest {
    kind: String,
    openid: String,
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
    let mut rows = runtime
        .known_identities(
            query.q.trim().to_owned(),
            query.offset,
            i64::from(limit) + 1,
        )
        .await
        .map_err(WebError::internal)?;
    let has_more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    Ok(Json(
        json!({"known_identities": identities(rows), "has_more": has_more}),
    ))
}

pub(in crate::web) async fn get_mappings(
    State(state): State<WebState>,
    Query(query): Query<MappingListQuery>,
) -> WebResult {
    let runtime = state.runtime.read().await.clone();
    let MappingSummary {
        path,
        mappings,
        known_identities,
    } = runtime
        .mappings(&state.config, state.web_bind)
        .map_err(WebError::internal)?
        .summary(query.include_known.unwrap_or(true))
        .await
        .map_err(WebError::internal)?;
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
        "mapping_file": path.display().to_string(),
        "groups": groups,
        "users": users,
        "known_identities": identities(known_identities),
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
    let binding = runtime
        .mappings(&state.config, state.web_bind)
        .map_err(WebError::internal)?
        .bind(kind, openid, request.id)
        .await
        .map_err(|error| match error {
            EditError::Identity(IdentityError::Conflict)
            | EditError::File(MappingError::Duplicate(_, _)) => {
                WebError::conflict("目标 ID 已被其他实体占用")
            }
            EditError::Identity(IdentityError::InvalidMapping) => {
                WebError::bad_request("OpenID 或目标 ID 无效")
            }
            EditError::InvalidTarget { .. } | EditError::File(MappingError::Invalid(_)) => {
                WebError::bad_request(error.to_string())
            }
            other => WebError::internal(other),
        })?;
    Ok(Json(match binding {
        Binding::Staged => json!({"ok": true, "entity_id": request.id.to_string()}),
        Binding::Applied(change) => json!({
            "ok": true,
            "entity_id": change.onebot_id.to_string(),
            "previous_id": change.previous_id.map(|id| id.to_string()),
            "changed": change.changed,
        }),
    }))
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
    let removal = runtime
        .mappings(&state.config, state.web_bind)
        .map_err(WebError::internal)?
        .unbind(kind, openid)
        .await
        .map_err(|error| match error {
            EditError::Identity(IdentityError::Conflict) => {
                WebError::conflict("自动分配的号码已被占用")
            }
            EditError::Identity(IdentityError::InvalidMapping) => {
                WebError::bad_request("OpenID 无效")
            }
            EditError::File(MappingError::Invalid(_)) => WebError::bad_request(error.to_string()),
            other => WebError::internal(other),
        })?;
    match removal {
        Removal::NotMapped => Err(WebError::not_found("未找到对应的自定义映射")),
        Removal::Staged { previous_id } => Ok(Json(
            json!({"ok": true, "previous_id": previous_id.to_string()}),
        )),
        Removal::Applied {
            previous_id,
            new_id,
        } => Ok(Json(json!({
            "ok": true,
            "previous_id": previous_id.to_string(),
            "new_id": new_id.to_string(),
        }))),
    }
}
