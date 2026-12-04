use super::{Client, Failure, discover_gateway};
use axum::{
    Json, Router,
    http::StatusCode,
    routing::{get, post},
};
use serde_json::{Value, json};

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
    let result = run_once(
        &client,
        &GatewayConfig::default(),
        shard,
        Some(url),
        &checkpoint,
        &CancellationToken::new(),
        &out,
        &Arc::new(OnlineTracker::new(Arc::default())),
        &IdentifyLimiter::new(1, Duration::ZERO),
        &mut None,
    )
    .await;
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
