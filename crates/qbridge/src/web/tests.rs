use super::*;
use crate::config::Config;
use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use std::time::Duration;
use tower::ServiceExt;

#[tokio::test]
async fn cancelled_password_request_finishes_updating_memory_after_saving() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("test-config.toml");
    let address = "127.0.0.1:0".parse().unwrap();
    Config::starter_template(address).save(&path).unwrap();
    let (reload, _receiver) = mpsc::channel(1);
    let state = WebState::new(
        path.clone(),
        address,
        "initial-password".into(),
        true,
        true,
        RuntimeState::Setup { last_error: None },
        reload,
    );
    let token_reader = state.token.read().await;
    let app = router(state.clone());
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/change-password")
        .header(header::AUTHORIZATION, "Bearer initial-password")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"new_password":"updated-password"}"#))
        .unwrap();
    let request = tokio::spawn(app.oneshot(req));
    tokio::time::timeout(Duration::from_secs(3), async {
        while !tokio::fs::read_to_string(&path)
            .await
            .unwrap()
            .contains("updated-password")
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    request.abort();
    let _ = request.await;
    drop(token_reader);
    let _guard = tokio::time::timeout(Duration::from_secs(3), state.config.lock())
        .await
        .unwrap();
    assert_eq!(state.token().await, "updated-password");
    assert!(!state.must_change_password());
}

#[tokio::test]
async fn save_log_level_falls_back_in_setup_for_broken_toml_and_enforces_password_gate() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("broken.toml");
    std::fs::write(&path, "[invalid toml").unwrap();
    let address = "127.0.0.1:0".parse().unwrap();
    let (reload, _receiver) = mpsc::channel(1);
    let (logging, _dispatch) = Logging::new();
    let state = WebState::new(
        path,
        address,
        "admin-password".into(),
        true,
        false,
        RuntimeState::Setup {
            last_error: Some("toml error".into()),
        },
        reload,
    )
    .with_logging(logging);

    // Must-change-password gate rejects log level changes before password change.
    let gated = router(state.clone())
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/logs/level")
                .header(header::AUTHORIZATION, "Bearer admin-password")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"level":"debug"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gated.status(), StatusCode::FORBIDDEN);

    // Once password changed, broken TOML in Setup mode still lets in-memory log level update.
    state.set_must_change_password(false);
    let ok = router(state)
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/logs/level")
                .header(header::AUTHORIZATION, "Bearer admin-password")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"level":"debug"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
}
