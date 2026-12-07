//! 正反向 WebSocket 共用的收发逻辑，接收文本和 UTF-8 二进制消息。

use axum::extract::ws::Message as AxumMessage;
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

pub enum Ws {
    Forward(Box<axum::extract::ws::WebSocket>),
    Reverse(Box<WebSocketStream<MaybeTlsStream<TcpStream>>>),
}

impl Ws {
    pub async fn send_text(&mut self, text: &str) -> bool {
        let result = match self {
            Self::Forward(socket) => {
                match timeout(
                    WS_WRITE_TIMEOUT,
                    socket.send(AxumMessage::Text(text.to_owned().into())),
                )
                .await
                {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(error)) => Err(error.to_string()),
                    Err(_) => Err("write timed out".into()),
                }
            }
            Self::Reverse(socket) => {
                match timeout(
                    WS_WRITE_TIMEOUT,
                    socket.send(Message::Text(text.to_owned().into())),
                )
                .await
                {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(error)) => Err(qbridge_qq::diagnostics::websocket(&error)),
                    Err(_) => Err("write timed out".into()),
                }
            }
        };
        if let Err(reason) = result {
            tracing::warn!(reason, "OB11 WebSocket write failed");
            return false;
        }
        true
    }

    pub async fn next_text(&mut self) -> Option<String> {
        loop {
            let binary = match self {
                Self::Forward(socket) => match socket.recv().await? {
                    Ok(AxumMessage::Text(text)) => return Some(text.to_string()),
                    Ok(AxumMessage::Binary(bytes)) => bytes,
                    Ok(AxumMessage::Close(_)) => return None,
                    Ok(AxumMessage::Ping(payload)) => {
                        match timeout(WS_WRITE_TIMEOUT, socket.send(AxumMessage::Pong(payload)))
                            .await
                        {
                            Ok(Ok(())) => continue,
                            Ok(Err(error)) => {
                                tracing::warn!(reason = %error, "OB11 forward WebSocket pong failed");
                                return None;
                            }
                            Err(_) => {
                                tracing::warn!("OB11 forward WebSocket pong timed out");
                                return None;
                            }
                        }
                    }
                    Ok(AxumMessage::Pong(_)) => continue,
                    Err(error) => {
                        tracing::warn!(reason = %error, "OB11 forward WebSocket read failed");
                        return None;
                    }
                },
                Self::Reverse(socket) => match socket.next().await? {
                    Ok(Message::Text(text)) => return Some(text.to_string()),
                    Ok(Message::Binary(bytes)) => bytes,
                    Ok(Message::Close(_)) => return None,
                    Ok(Message::Ping(payload)) => {
                        match timeout(WS_WRITE_TIMEOUT, socket.send(Message::Pong(payload))).await {
                            Ok(Ok(())) => continue,
                            Ok(Err(error)) => {
                                tracing::warn!(reason = %qbridge_qq::diagnostics::websocket(&error), "OB11 reverse WebSocket pong failed");
                                return None;
                            }
                            Err(_) => {
                                tracing::warn!("OB11 reverse WebSocket pong timed out");
                                return None;
                            }
                        }
                    }
                    Ok(_) => continue,
                    Err(error) => {
                        tracing::warn!(reason = %qbridge_qq::diagnostics::websocket(&error), "OB11 reverse WebSocket read failed");
                        return None;
                    }
                },
            };
            match String::from_utf8(binary.into()) {
                Ok(text) => return Some(text),
                Err(error) => {
                    tracing::warn!(reason = %error, "OB11 WebSocket binary message is not valid UTF-8")
                }
            }
        }
    }

    pub async fn close(&mut self) {
        match self {
            Self::Forward(socket) => {
                let _ = timeout(WS_CLOSE_TIMEOUT, socket.close()).await;
            }
            Self::Reverse(socket) => {
                let _ = timeout(WS_CLOSE_TIMEOUT, SinkExt::close(&mut **socket)).await;
            }
        }
    }
}
