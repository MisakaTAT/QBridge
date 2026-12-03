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
        match self {
            Self::Forward(socket) => socket
                .send(AxumMessage::Text(text.to_owned().into()))
                .await
                .is_ok(),
            Self::Reverse(socket) => socket
                .send(Message::Text(text.to_owned().into()))
                .await
                .is_ok(),
        }
    }

    pub async fn next_text(&mut self) -> Option<String> {
        loop {
            let binary = match self {
                Self::Forward(socket) => match socket.recv().await?.ok()? {
                    AxumMessage::Text(text) => return Some(text.to_string()),
                    AxumMessage::Binary(bytes) => bytes,
                    AxumMessage::Close(_) => return None,
                    AxumMessage::Ping(payload) => {
                        let _ = socket.send(AxumMessage::Pong(payload)).await;
                        continue;
                    }
                    AxumMessage::Pong(_) => continue,
                },
                Self::Reverse(socket) => match socket.next().await?.ok()? {
                    Message::Text(text) => return Some(text.to_string()),
                    Message::Binary(bytes) => bytes,
                    Message::Close(_) => return None,
                    Message::Ping(payload) => {
                        let _ = socket.send(Message::Pong(payload)).await;
                        continue;
                    }
                    _ => continue,
                },
            };
            match String::from_utf8(binary.into()) {
                Ok(text) => return Some(text),
                Err(_) => tracing::warn!("OB11 WebSocket binary message is not valid UTF-8"),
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
