//! 反向 WebSocket 客户端。

use super::{
    Hub,
    session::{self, Role},
    ws::Ws,
};
use std::{sync::Arc, time::Duration};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest, http::HeaderValue, protocol::WebSocketConfig,
};

#[derive(Debug, Clone)]
pub struct ReverseConfig {
    pub url: url::Url,
    pub role: Role,
    pub reconnect: Duration,
}

pub fn spawn(hub: Arc<Hub>, config: ReverseConfig) -> JoinHandle<()> {
    tokio::spawn(run(hub, config))
}

pub(crate) async fn run(hub: Arc<Hub>, config: ReverseConfig) {
    let cancel = hub.cancellation();
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let connection = tokio::select! {
            _ = cancel.cancelled() => break,
            connection = connect(&hub, &config) => connection,
        };
        match connection {
            Ok(socket) => {
                tracing::info!(
                    role = config.role.header(),
                    "OB11 reverse WebSocket connected"
                );
                session::run(
                    hub.clone(),
                    config.role,
                    Ws::Reverse(Box::new(socket)),
                    cancel.clone(),
                )
                .await;
                tracing::info!(
                    role = config.role.header(),
                    "OB11 reverse WebSocket disconnected"
                );
            }
            Err(reason) => {
                tracing::warn!(
                    role = config.role.header(),
                    reason,
                    "OB11 reverse WebSocket connection failed"
                );
            }
        }
        if cancel.is_cancelled() {
            break;
        }
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(config.reconnect) => {}
        }
    }
}

async fn connect(
    hub: &Arc<Hub>,
    config: &ReverseConfig,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    String,
> {
    let mut request = config
        .url
        .as_str()
        .into_client_request()
        .map_err(|error| qbridge_qq::diagnostics::websocket(&error))?;
    let self_id = HeaderValue::from_str(&hub.self_id().to_string())
        .map_err(|error| format!("invalid self_id header: {error}"))?;
    request.headers_mut().insert("X-Self-ID", self_id);
    request.headers_mut().insert(
        "X-Client-Role",
        HeaderValue::from_static(config.role.header()),
    );
    request.headers_mut().insert(
        "User-Agent",
        HeaderValue::from_str(&format!("qbridge/{}", crate::VERSION))
            .map_err(|error| format!("invalid User-Agent header: {error}"))?,
    );
    if let Some(token) = hub.access_token() {
        let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|error| format!("invalid access_token header: {error}"))?;
        authorization.set_sensitive(true);
        request.headers_mut().insert("Authorization", authorization);
    }
    let mut socket_config = WebSocketConfig::default();
    socket_config.max_message_size = Some(hub.max_ws_bytes());
    socket_config.max_frame_size = Some(hub.max_ws_bytes());
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async_with_config(request, Some(socket_config), false),
    )
    .await
    .map_err(|error| format!("reverse WebSocket connect timed out: {error}"))?;
    result.map(|(socket, _)| socket).map_err(|error| {
        format!(
            "reverse WebSocket handshake failed: {}",
            qbridge_qq::diagnostics::websocket(&error)
        )
    })
}
