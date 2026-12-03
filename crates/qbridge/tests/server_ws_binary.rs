mod common;

use common::{StubHandler, hub_options, start_http};
use futures_util::{SinkExt, StreamExt};
use qbridge::server::{Hub, reverse, session::Role};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

fn hub() -> Arc<Hub> {
    let mut options = hub_options();
    options.max_ws_bytes = 2 * 1024 * 1024;
    Hub::new(Arc::new(StubHandler::new(10_000)), options)
}

async fn check_binary_action<S: AsyncRead + AsyncWrite + Unpin>(mut socket: WebSocketStream<S>) {
    let connect = socket.next().await.unwrap().unwrap();
    assert!(connect.is_text());

    let invalid = b"{\"action\":\"get_login_info\",\"echo\":\"\xff\"}";
    socket
        .send(Message::Binary(invalid.as_slice().into()))
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_millis(100), socket.next())
            .await
            .is_err()
    );

    let image = format!("base64://{}", "QUJD".repeat(256 * 1024));
    let request = json!({
        "action": "send_private_msg",
        "params": {"user_id": 42, "message": [{"type": "image", "data": {"file": image}}]},
        "echo": "图片"
    });
    socket
        .send(Message::Binary(
            serde_json::to_vec(&request).unwrap().into(),
        ))
        .await
        .unwrap();
    let reply = timeout(Duration::from_secs(3), socket.next())
        .await
        .expect("timed out waiting for the binary action response")
        .unwrap()
        .unwrap();
    let Message::Text(text) = reply else {
        panic!("expected a text response");
    };
    let response: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(response["echo"], "图片");
    assert_eq!(response["retcode"], 0);
}

#[tokio::test]
async fn forward_websocket_handles_binary_actions() {
    let server = start_http(hub()).await;
    let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{}/", server.addr))
        .await
        .unwrap();
    check_binary_action(socket).await;
}

#[tokio::test]
async fn reverse_websocket_handles_binary_actions() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hub = hub();
    let task = reverse::spawn(
        hub.clone(),
        reverse::ReverseConfig {
            url: format!("ws://{addr}/").parse().unwrap(),
            role: Role::Universal,
            reconnect: Duration::from_secs(1),
        },
    );
    let (peer, _) = timeout(Duration::from_secs(3), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let socket = tokio_tungstenite::accept_async(peer).await.unwrap();
    check_binary_action(socket).await;
    hub.shutdown();
    task.await.unwrap();
}
