use super::*;
use crate::server::{ActionOutcome, CallContext, Handler, HubOptions};
use async_trait::async_trait;
use axum::{Router, extract::ws::WebSocketUpgrade, routing::get};
use futures_util::{SinkExt, StreamExt};
use qbridge_ob11::Call;
use serde_json::json;
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use tokio::sync::Semaphore;

struct GatedHandler(Arc<Semaphore>);

#[async_trait]
impl Handler for GatedHandler {
    fn self_id(&self) -> i64 {
        10_000
    }

    async fn call(&self, _call: Call, _context: CallContext) -> Result<ActionOutcome, ActionError> {
        self.0.acquire().await.unwrap().forget();
        Ok(ActionOutcome::Ok(json!({"ok": true})))
    }
}

#[tokio::test]
async fn bounds_pending_requests_while_delivering_events_and_reaping_replies() {
    let permits = Arc::new(Semaphore::new(4));
    let peak = Arc::new(AtomicUsize::new(0));
    let hub = Hub::new(
        Arc::new(GatedHandler(permits.clone())),
        HubOptions {
            heartbeat_ms: 0,
            ..HubOptions::default()
        },
    );
    let active_tasks = Arc::new(AtomicUsize::new(usize::MAX));
    let server_hub = hub.clone();
    let server_peak = peak.clone();
    let server_active = active_tasks.clone();
    let cancel = CancellationToken::new();
    let server_cancel = cancel.clone();
    let app = Router::new().route(
        "/ws",
        get(move |ws: WebSocketUpgrade| {
            let hub = server_hub.clone();
            let peak = server_peak.clone();
            let active = server_active.clone();
            let cancel = server_cancel.clone();
            async move {
                ws.on_upgrade(move |socket| async move {
                    run_with_observer(
                        hub,
                        Role::Universal,
                        Ws::Forward(Box::new(socket)),
                        cancel,
                        move |len| {
                            peak.fetch_max(len, Ordering::Relaxed);
                            active.store(len, Ordering::Release);
                        },
                    )
                    .await;
                })
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    let _connect = socket.next().await.unwrap().unwrap();

    for index in 0..8 {
        let payload = if index % 2 == 0 {
            json!({"action": "get_login_info", "params": {}, "echo": index})
        } else {
            json!({"action": "send_msg", "params": {}, "echo": index})
        };
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                payload.to_string().into(),
            ))
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            reply,
            tokio_tungstenite::tungstenite::Message::Text(_)
        ));
    }

    let count = CONCURRENT_REQUESTS * 2;
    for index in 0..count {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"action":"get_login_info", "echo":index})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while peak.load(Ordering::Acquire) < CONCURRENT_REQUESTS {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    hub.publish_lifecycle(LifecycleType::Enable);
    let event = tokio::time::timeout(Duration::from_secs(2), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(event.to_text().unwrap()).unwrap()["sub_type"],
        "enable"
    );
    permits.add_permits(count);
    let mut echoes = Vec::new();
    for _ in 0..count {
        let reply = tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        echoes.push(
            serde_json::from_str::<Value>(reply.to_text().unwrap()).unwrap()["echo"]
                .as_u64()
                .unwrap() as usize,
        );
    }
    echoes.sort_unstable();
    assert_eq!(echoes, (0..count).collect::<Vec<_>>());
    assert!(
        peak.load(Ordering::Acquire) <= CONCURRENT_REQUESTS,
        "peak: {}",
        peak.load(Ordering::Acquire)
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while active_tasks.load(Ordering::Acquire) != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "completed tasks were not reaped; remaining={}",
            active_tasks.load(Ordering::Acquire)
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    cancel.cancel();
    hub.shutdown();
    server.abort();
}
