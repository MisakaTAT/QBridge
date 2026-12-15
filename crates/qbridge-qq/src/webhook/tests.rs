use super::*;

#[tokio::test]
async fn closed_event_queue_reports_receiver_loss_and_keeps_event_retryable() {
    let webhook = Webhook::new("dummy").unwrap();
    let (events, receiver) = mpsc::channel(1);
    drop(receiver);
    let seen = Arc::new(Mutex::new(RecentEvents::default()));
    let state = WebhookState {
        signing: webhook.signing.clone(),
        verifying: webhook.verifying,
        delivery: Delivery::Memory {
            events,
            seen: seen.clone(),
        },
        inflight: Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS)),
    };
    let body =
        Bytes::from_static(br#"{"op":0,"t":"FRIEND_ADD","id":"one","d":{"openid":"dummy"}}"#);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .to_string();
    let mut signed = timestamp.as_bytes().to_vec();
    signed.extend_from_slice(&body);
    let signature = webhook.signing.sign(&signed);
    let mut headers = HeaderMap::new();
    headers.insert("X-Signature-Timestamp", timestamp.parse().unwrap());
    headers.insert(
        "X-Signature-Ed25519",
        hex_encode(&signature.to_bytes()).parse().unwrap(),
    );
    let mut request = Request::new(axum::body::Body::from(body));
    *request.headers_mut() = headers;
    let response = handle(State(state), request).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let response = axum::body::to_bytes(response.into_body(), 256)
        .await
        .unwrap();
    assert!(std::str::from_utf8(&response).unwrap().contains("closed"));
    assert!(lock(&seen).ids.is_empty());
}
