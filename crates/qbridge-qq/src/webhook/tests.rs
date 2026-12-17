use super::*;

#[tokio::test]
async fn closed_event_queue_reports_receiver_loss_and_keeps_event_retryable() {
    let webhook = Webhook::new("dummy").unwrap();
    let (events, receiver) = mpsc::channel(1);
    drop(receiver);
    let state = Arc::new(WebhookState {
        signing: webhook.signing.clone(),
        verifying: webhook.verifying,
        delivery: Delivery::Memory {
            events,
            seen: Mutex::new(RecentEvents::default()),
        },
        inflight: Semaphore::new(MAX_CONCURRENT_REQUESTS),
    });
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
        crate::hex_encode(&signature.to_bytes()).parse().unwrap(),
    );
    let mut request = Request::new(axum::body::Body::from(body));
    *request.headers_mut() = headers;
    let response = handle(State(state.clone()), request).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let response = axum::body::to_bytes(response.into_body(), 256)
        .await
        .unwrap();
    assert!(std::str::from_utf8(&response).unwrap().contains("closed"));
    let Delivery::Memory { seen, .. } = &state.delivery else {
        panic!("expected memory delivery");
    };
    assert!(lock(seen).ids.is_empty());
}

#[test]
fn webhook_seed_repeats_short_and_truncates_long_secrets() {
    assert_eq!(webhook_seed("ab"), *b"abababababababababababababababab");
    let long = "0123456789abcdef0123456789abcdefEXTRA";
    assert_eq!(webhook_seed(long), *b"0123456789abcdef0123456789abcdef");
}

#[test]
fn is_valid_path_rejects_axum_v07_wildcard_and_param_segments() {
    assert!(is_valid_path("/qq/webhook"));
    assert!(is_valid_path("/a:b/c*d"));
    for invalid in [
        "qq/webhook",
        "/qq/:hook",
        "/:id",
        "/*",
        "/qq/*rest",
        "/qq/{id}",
        "/qq/webhook?a=1",
        "/qq/webhook#frag",
        "/qq/web hook",
    ] {
        assert!(!is_valid_path(invalid), "should reject {invalid}");
    }
}

#[tokio::test]
async fn body_length_limit_and_oversized_validation_return_413() {
    let webhook = Webhook::new("dummy").unwrap();
    let (events, _receiver) = mpsc::channel(1);
    let state = Arc::new(WebhookState {
        signing: webhook.signing.clone(),
        verifying: webhook.verifying,
        delivery: Delivery::Memory {
            events,
            seen: Mutex::new(RecentEvents::default()),
        },
        inflight: Semaphore::new(MAX_CONCURRENT_REQUESTS),
    });

    // Body exceeding BODY_LIMIT triggers LengthLimitError downcast -> 413
    let huge = vec![b'a'; BODY_LIMIT + 1];
    let response = handle(
        State(state.clone()),
        Request::new(axum::body::Body::from(huge)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Unsigned oversized op=13 is rejected as 401 without parsing JSON
    let padding = "x".repeat(VALIDATION_BODY_LIMIT);
    let oversized_validation = format!(
        r#"{{"op":13,"d":{{"plain_token":"tok","event_ts":"1700000000"}},"pad":"{padding}"}}"#
    );
    let response = handle(
        State(state.clone()),
        Request::new(axum::body::Body::from(oversized_validation.clone())),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // Signed oversized op=13 reaches handle_validation and is rejected with 413
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .to_string();
    let mut signed = timestamp.as_bytes().to_vec();
    signed.extend_from_slice(oversized_validation.as_bytes());
    let signature = webhook.signing.sign(&signed);
    let mut headers = HeaderMap::new();
    headers.insert("X-Signature-Timestamp", timestamp.parse().unwrap());
    headers.insert(
        "X-Signature-Ed25519",
        crate::hex_encode(&signature.to_bytes()).parse().unwrap(),
    );
    let mut request = Request::new(axum::body::Body::from(oversized_validation));
    *request.headers_mut() = headers;
    let response = handle(State(state), request).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
}
