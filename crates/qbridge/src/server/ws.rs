//! 正反向 WebSocket 共用的收发逻辑，接收文本和 UTF-8 二进制消息。

use axum::extract::ws::Message as AxumMessage;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

pub enum Ws {
    Forward(Box<axum::extract::ws::WebSocket>),
    Reverse(Box<WebSocketStream<MaybeTlsStream<TcpStream>>>),
}

impl Ws {
    pub async fn send_text(&mut self, text: &str) -> bool {
        let result = match self {
            Self::Forward(socket) => socket
                .send(AxumMessage::Text(text.to_owned().into()))
                .await
                .map_err(|error| error.to_string()),
            Self::Reverse(socket) => socket
                .send(Message::Text(text.to_owned().into()))
                .await
                .map_err(|error| qbridge_qq::diagnostics::websocket(&error)),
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
                        if let Err(error) = socket.send(AxumMessage::Pong(payload)).await {
                            tracing::warn!(reason = %error, "OB11 forward WebSocket pong failed");
                            return None;
                        }
                        continue;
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
                        if let Err(error) = socket.send(Message::Pong(payload)).await {
                            tracing::warn!(reason = %qbridge_qq::diagnostics::websocket(&error), "OB11 reverse WebSocket pong failed");
                            return None;
                        }
                        continue;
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
                let _ = socket.close().await;
            }
            Self::Reverse(socket) => {
                let _ = SinkExt::close(&mut **socket).await;
            }
        }
    }
}
