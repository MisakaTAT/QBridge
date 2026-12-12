//! OB11 HTTP API 与正向 WebSocket。

use super::{
    ActionIds, Hub,
    session::{self, Role},
    ws::Ws,
};
use crate::error::ActionError;
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, FromRequest, Path, Query, Request, State,
        ws::{WebSocketUpgrade, rejection::WebSocketUpgradeRejection},
    },
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response as HttpResponse},
    routing::{any, get},
};
use qbridge_ob11::{Call, Response};
use serde_json::{Map, Value};
use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{sync::Semaphore, time::timeout};
use tokio_util::sync::CancellationToken;

const MAX_CONCURRENT_HTTP: usize = 256;
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Routes {
    pub http: bool,
    pub forward_ws: bool,
}

impl Routes {
    pub const HTTP: Self = Self {
        http: true,
        forward_ws: false,
    };
    pub const FORWARD_WS: Self = Self {
        http: false,
        forward_ws: true,
    };
    pub const BOTH: Self = Self {
        http: true,
        forward_ws: true,
    };
}

pub async fn serve(
    hub: Arc<Hub>,
    bind: SocketAddr,
    cancel: CancellationToken,
    routes: Routes,
) -> Result<(), std::io::Error> {
    let listener = tokio::net::TcpListener::bind(bind).await?;
    serve_listener(hub, listener, cancel, routes).await
}

/// 使用已绑定的监听器启动服务，便于调用方提前获知端口。
pub async fn serve_listener(
    hub: Arc<Hub>,
    listener: tokio::net::TcpListener,
    cancel: CancellationToken,
    routes: Routes,
) -> Result<(), std::io::Error> {
    let bind = listener.local_addr()?;
    tracing::info!(
        bind = %bind,
        http = routes.http,
        forward_ws = routes.forward_ws,
        "OB11 HTTP server listening"
    );
    axum::serve(listener, router(hub, routes))
        .with_graceful_shutdown(async move { cancel.cancelled().await })
        .await
}

pub fn router(hub: Arc<Hub>, routes: Routes) -> Router {
    let body_limit = hub.max_body_bytes();
    let mut router = Router::new();
    if routes.forward_ws {
        router = router
            .route("/", get(ws_universal))
            .route("/api", get(ws_api))
            .route("/api/", get(ws_api))
            .route("/event", get(ws_event))
            .route("/event/", get(ws_event));
    }
    if routes.http {
        router = router
            .route("/{action}", any(http_action))
            .route("/{action}/", any(http_action));
    }
    router
        .layer(Extension(Arc::new(Semaphore::new(MAX_CONCURRENT_HTTP))))
        .layer(DefaultBodyLimit::max(body_limit))
        .with_state(hub)
}

async fn http_action(
    State(hub): State<Arc<Hub>>,
    Path(action): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    Extension(slots): Extension<Arc<Semaphore>>,
    request: Request,
) -> HttpResponse {
    let method = request.method().clone();
    if let Err(status) = authorize(&hub, request.headers(), &query) {
        tracing::warn!(
            method = %method,
            action,
            status = status.as_u16(),
            "OB11 HTTP request unauthorized"
        );
        return status.into_response();
    }
    let Ok(_permit) = slots.try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let mut params = Map::new();
    for (key, value) in &query {
        if key != "access_token" {
            params.insert(key.clone(), Value::String(value.clone()));
        }
    }
    match method {
        Method::GET => {}
        Method::POST => {
            let content_type = request
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let body = match content_type.as_str() {
                "application/json" | "application/x-www-form-urlencoded" => {
                    match timeout(BODY_READ_TIMEOUT, Bytes::from_request(request, &hub)).await {
                        Ok(Ok(body)) => body,
                        Ok(Err(error)) => return error.into_response(),
                        Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
                    }
                }
                _ => Bytes::new(),
            };
            if content_type == "application/json" {
                match serde_json::from_slice::<Value>(&body) {
                    Ok(Value::Object(body)) => params.extend(body),
                    Ok(_) => {
                        tracing::warn!(
                            method = %method,
                            action,
                            status = StatusCode::BAD_REQUEST.as_u16(),
                            "OB11 HTTP request body must be a JSON object"
                        );
                        return StatusCode::BAD_REQUEST.into_response();
                    }
                    Err(error) => {
                        tracing::warn!(
                            method = %method,
                            action,
                            status = StatusCode::BAD_REQUEST.as_u16(),
                            reason = %qbridge_qq::redact::text(&error.to_string()),
                            "OB11 HTTP request body is not valid JSON"
                        );
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(failure(ActionError::BadParam(error.to_string()))),
                        )
                            .into_response();
                    }
                }
            } else if content_type == "application/x-www-form-urlencoded" {
                let mut form = Map::new();
                for (key, value) in url::form_urlencoded::parse(&body) {
                    form.insert(key.into_owned(), Value::String(value.into_owned()));
                }
                params.extend(form);
            } else {
                tracing::warn!(
                    method = %method,
                    action,
                    content_type,
                    status = StatusCode::NOT_ACCEPTABLE.as_u16(),
                    "OB11 HTTP request content type not acceptable"
                );
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
        }
        _ => {
            tracing::warn!(
                method = %method,
                action,
                status = StatusCode::METHOD_NOT_ALLOWED.as_u16(),
                "OB11 HTTP request method not allowed"
            );
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
    }
    let echo = params.remove("echo");
    tracing::debug!(
        transport = "http",
        method = %method,
        action,
        echo = echo
            .as_ref()
            .map(qbridge_qq::redact::value)
            .map(tracing::field::display),
        params = %qbridge_qq::redact::map(&params),
        "OB11 inbound request"
    );
    let ids = ActionIds::from_params(&params);
    let call = match Call::parse(&action, params) {
        Ok(call) => call,
        Err(error) => {
            let error = ActionError::from(error);
            tracing::warn!(
                transport = "http",
                method = %method,
                action,
                user_id = ids.user_id,
                group_id = ids.group_id,
                retcode = error.retcode(),
                reason = error.reason(),
                detail = %error.log_detail(),
                "OB11 inbound request rejected"
            );
            let response = failure(error).with_echo(echo);
            return Json(response).into_response();
        }
    };
    let response = hub.dispatch_with_ids(call, ids).await.with_echo(echo);
    Json(response).into_response()
}

fn failure(error: ActionError) -> Response {
    Response::failed(error.retcode(), error.reason(), error.message())
}

async fn ws_universal(
    State(hub): State<Arc<Hub>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> HttpResponse {
    upgrade(hub, Role::Universal, query, headers, ws).await
}

async fn ws_api(
    State(hub): State<Arc<Hub>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> HttpResponse {
    upgrade(hub, Role::Api, query, headers, ws).await
}

async fn ws_event(
    State(hub): State<Arc<Hub>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> HttpResponse {
    upgrade(hub, Role::Event, query, headers, ws).await
}

async fn upgrade(
    hub: Arc<Hub>,
    role: Role,
    query: HashMap<String, String>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> HttpResponse {
    if let Err(status) = authorize(&hub, &headers, &query) {
        tracing::warn!(
            role = role.header(),
            status = status.as_u16(),
            "OB11 forward WebSocket unauthorized"
        );
        return status.into_response();
    }
    let Ok(ws) = ws else {
        tracing::warn!(
            role = role.header(),
            status = StatusCode::BAD_REQUEST.as_u16(),
            "OB11 forward WebSocket upgrade rejected"
        );
        return StatusCode::BAD_REQUEST.into_response();
    };
    let cancel = hub.cancellation();
    let max = hub.max_ws_bytes();
    ws.max_message_size(max)
        .max_frame_size(max)
        .on_upgrade(move |socket| async move {
            tracing::info!(role = role.header(), "OB11 forward WebSocket connected");
            session::run(hub, role, Ws::Forward(Box::new(socket)), cancel).await;
            tracing::info!(role = role.header(), "OB11 forward WebSocket disconnected");
        })
}

fn authorize(
    hub: &Hub,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Result<(), StatusCode> {
    let Some(expected) = hub.access_token() else {
        return Ok(());
    };
    let header = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    let provided = header.or_else(|| query.get("access_token").map(String::as_str));
    match provided {
        None => Err(StatusCode::UNAUTHORIZED),
        Some(provided) if provided == expected => Ok(()),
        Some(_) => Err(StatusCode::FORBIDDEN),
    }
}
