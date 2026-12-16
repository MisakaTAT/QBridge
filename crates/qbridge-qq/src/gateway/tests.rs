use super::{Client, Failure, Shard, ShardConfig, discover_gateway, resolve_shards};
use axum::{
    Json, Router,
    http::StatusCode,
    routing::{get, post},
};
use serde_json::{Value, json};

#[test]
fn shard_config_validate_and_resolve_shards() {
    assert!(ShardConfig::Auto.validate().is_ok());
    assert!(ShardConfig::Count(2).validate().is_ok());
    assert!(ShardConfig::Single { id: 1, count: 3 }.validate().is_ok());
    assert!(matches!(
        ShardConfig::Count(0).validate(),
        Err(crate::Error::InvalidInput(_))
    ));
    assert!(matches!(
        ShardConfig::Single { id: 0, count: 0 }.validate(),
        Err(crate::Error::InvalidInput(_))
    ));
    assert!(matches!(
        ShardConfig::Single { id: 2, count: 2 }.validate(),
        Err(crate::Error::InvalidInput(_))
    ));

    assert_eq!(
        resolve_shards(ShardConfig::Auto, 2),
        vec![Shard { id: 0, count: 2 }, Shard { id: 1, count: 2 }]
    );
    assert_eq!(
        resolve_shards(ShardConfig::Count(3), 1),
        vec![
            Shard { id: 0, count: 3 },
            Shard { id: 1, count: 3 },
            Shard { id: 2, count: 3 },
        ]
    );
    assert_eq!(
        resolve_shards(ShardConfig::Single { id: 1, count: 4 }, 2),
        vec![Shard { id: 1, count: 4 }]
    );
}

#[test]
fn parser_cause_gateway_and_endpoint_urls() {
    for raw in ["private-path", "wss://private-host:bad-port"] {
        let cause = url::Url::parse(raw).unwrap_err().to_string();
        let gateway = super::validate_gateway_url(raw).unwrap_err().log_detail();
        let api = Client::with_endpoints("app", "s", raw, "https://example.org")
            .err()
            .unwrap()
            .to_string();
        for message in [gateway, api] {
            assert!(
                message.contains(&cause) && !message.contains("private-"),
                "{message}"
            );
        }
    }
}

async fn discovery_retry(token: Value, bot_status: StatusCode, bot: Value) -> String {
    let app = Router::new()
        .route("/token", post(|| async move { Json(token) }))
        .route(
            "/gateway/bot",
            get(move || async move { (bot_status, Json(bot)) }),
        )
        .route(
            "/gateway",
            get(|| async { (StatusCode::SERVICE_UNAVAILABLE, "upstream unavailable") }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = Client::with_endpoints("app", "dummy", &base, &format!("{base}/token")).unwrap();
    let result = discover_gateway(&client).await;
    server.abort();
    let Err(Failure::Reconnect {
        reason,
        ready: false,
    }) = result
    else {
        panic!("expected discovery to retry");
    };
    reason
}

#[tokio::test]
async fn discovery_retry_reports_the_failed_route_and_api_codes() {
    let token = json!({"access_token": "dummy", "expires_in": 600});
    let reason = discovery_retry(
        token.clone(),
        StatusCode::FORBIDDEN,
        json!({
            "code": 11253, "message": "permission denied for \"gateway\"", "trace_id": "gw-123"
        }),
    )
    .await;
    assert!(reason.contains("GET /gateway/bot"), "{reason}");
    assert!(
        reason.contains("403") && reason.contains("11253"),
        "{reason}"
    );
    assert!(
        reason.contains("permission denied for \"gateway\"") && reason.contains("gw-123"),
        "{reason}"
    );

    let reason = discovery_retry(token, StatusCode::NOT_FOUND, Value::Null).await;
    assert!(
        reason.contains("GET /gateway") && !reason.contains("/gateway/bot"),
        "{reason}"
    );
    assert!(
        reason.contains("503") && reason.ends_with("upstream unavailable"),
        "{reason}"
    );
}

#[tokio::test]
async fn discovery_retry_identifies_decode_and_token_failures() {
    let reason = discovery_retry(
        json!({"access_token": "dummy", "expires_in": 600}),
        StatusCode::OK,
        json!({
            "url": "wss://example.org", "shards": 0
        }),
    )
    .await;
    assert!(reason.contains("zero shards"), "{reason}");

    let reason = discovery_retry(
        json!({"code": 100001, "message": "token refresh rate limited", "trace_id": "token-456"}),
        StatusCode::OK,
        Value::Null,
    )
    .await;
    assert!(
        reason.contains("getAppAccessToken") && reason.contains("100001"),
        "{reason}"
    );
    assert!(
        reason.contains("token refresh rate limited") && reason.contains("token-456"),
        "{reason}"
    );
}

#[tokio::test]
async fn discovery_preserves_serde_type_and_missing_field_errors() {
    let invalid_concurrency = "not-a-number";
    let reason = discovery_retry(
        json!({"access_token": "dummy", "expires_in": 600}),
        StatusCode::OK,
        json!({
            "url": "wss://example.org",
            "session_start_limit": {"max_concurrency": invalid_concurrency}
        }),
    )
    .await;
    assert!(
        reason.contains("invalid type: string")
            && reason.contains(invalid_concurrency)
            && reason.contains("expected u32"),
        "{reason}"
    );
    let reason = discovery_retry(json!({"expires_in":1}), StatusCode::OK, Value::Null).await;
    assert!(
        reason.contains("access_token") && reason.contains("missing"),
        "{reason}"
    );
}

#[tokio::test]
async fn reports_safe_tcp_error_kind_when_token_endpoint_is_unreachable() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let client =
        Client::with_endpoints("app", "dummy", &base, &format!("{base}/secret-path")).unwrap();
    let detail = client.access_token().await.unwrap_err().to_string();
    assert!(
        detail.contains("tcp connect error") && !detail.contains("secret-path"),
        "{detail}"
    );
}

async fn gateway_attempt(url: url::Url) -> String {
    use super::*;
    let shard = Shard { id: 0, count: 1 };
    let checkpoint = Arc::new(CheckpointWriter::new(Arc::new(NoopSessionStore), shard));
    let (out, _rx) = mpsc::channel(1);
    let client =
        Client::with_endpoints("app", "dummy", "http://localhost", "http://localhost/token")
            .unwrap();
    let mut runner = ShardRunner {
        client: Arc::new(client),
        config: GatewayConfig::default(),
        shard,
        initial_url: Some(url),
        checkpoint,
        cancel: CancellationToken::new(),
        out,
        tracker: Arc::new(OnlineTracker::new(Arc::default())),
        limiter: Arc::new(IdentifyLimiter::new(1, Duration::ZERO)),
        session: None,
    };
    let result = runner.run_once().await;
    let Err(Failure::Reconnect { reason, .. }) = result else {
        panic!("expected reconnect")
    };
    reason
}

#[tokio::test]
async fn handshake_rejection_preserves_http_status_without_peer_content() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/sensitive-url", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let app = Router::new().fallback(|| async { (StatusCode::FORBIDDEN, "sensitive-body") });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let reason = gateway_attempt(url).await;
    server.abort();
    assert!(
        reason.contains("handshake") && reason.contains("403") && !reason.contains("sensitive"),
        "{reason}"
    );
}

#[tokio::test]
async fn shard_connection_handles_dispatch_heartbeat_and_session_reset() {
    use super::*;
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

    let client = Arc::new(
        Client::with_endpoints("1", "secret", "http://127.0.0.1:9", "http://127.0.0.1:9").unwrap(),
    );
    let shard = Shard { id: 0, count: 1 };
    let (out, mut out_rx) = mpsc::channel(8);
    let mut runner = ShardRunner {
        client,
        config: GatewayConfig::default(),
        shard,
        initial_url: None,
        checkpoint: Arc::new(CheckpointWriter::new(Arc::new(NoopSessionStore), shard)),
        cancel: CancellationToken::new(),
        out,
        tracker: Arc::new(OnlineTracker::new(Arc::default())),
        limiter: Arc::new(IdentifyLimiter::new(1, Duration::ZERO)),
        session: None,
    };
    let (control_tx, mut control_rx) = mpsc::channel(8);
    let writer = tokio::spawn(async { Ok(()) });
    let (fail_tx, _fail_rx) = mpsc::channel(1);
    let deadline = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(deadline);

    let mut conn = ShardConnection::new(&mut runner, control_tx, writer, fail_tx);
    conn.ack_pending.store(true, Ordering::Release);
    assert!(matches!(
        conn.handle_text_frame(r#"{"op":11}"#, deadline.as_mut())
            .await
            .unwrap(),
        LoopAction::Continue
    ));
    assert!(!conn.ack_pending.load(Ordering::Acquire));

    assert!(matches!(
        conn.handle_text_frame(
            r#"{"op":0,"s":1,"t":"READY","d":{"session_id":"S1"}}"#,
            deadline.as_mut()
        )
        .await
        .unwrap(),
        LoopAction::Continue
    ));
    assert!(conn.ready);
    assert_eq!(
        conn.runner.session.as_ref().map(|s| s.session_id.as_str()),
        Some("S1")
    );
    assert!(out_rx.try_recv().is_ok());

    // Duplicate sequence <= 1 is ignored.
    assert!(matches!(
        conn.handle_text_frame(
            r#"{"op":0,"s":1,"t":"FRIEND_ADD","d":{"openid":"U1"}}"#,
            deadline.as_mut()
        )
        .await
        .unwrap(),
        LoopAction::Continue
    ));
    assert!(out_rx.try_recv().is_err());

    // op=1 triggers immediate heartbeat with latest seq.
    assert!(matches!(
        conn.handle_text_frame(r#"{"op":1}"#, deadline.as_mut())
            .await
            .unwrap(),
        LoopAction::Continue
    ));
    let Some(Control::Text(hb)) = control_rx.recv().await else {
        panic!("expected heartbeat frame");
    };
    assert_eq!(
        serde_json::from_str::<Value>(&hb).unwrap(),
        json!({"op": 1, "d": 1})
    );

    // op=9 clears session and requests reconnect with ready=false.
    let err = conn
        .handle_text_frame(r#"{"op":9}"#, deadline.as_mut())
        .await
        .err()
        .unwrap();
    assert!(matches!(err, Failure::Reconnect { ready: false, .. }));
    assert!(conn.runner.session.is_none());
    assert_eq!(conn.sequence.load(Ordering::Acquire), 0);

    // Fatal close code produces Failure::Fatal.
    let fatal = conn
        .handle_close(Some(CloseFrame {
            code: CloseCode::from(4004),
            reason: "auth failed".into(),
        }))
        .await;
    assert!(matches!(fatal, Failure::Fatal(Error::Auth(_))));
    conn.shutdown();
}

#[tokio::test]
async fn abrupt_peer_disconnect_reports_missing_close_handshake() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/sensitive-url", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(socket).await.unwrap();
    });
    let reason = gateway_attempt(url).await;
    server.await.unwrap();
    assert!(
        reason.contains("receive") && reason.contains("closing handshake"),
        "{reason}"
    );
}
