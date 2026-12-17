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

    // In Setup mode with broken TOML, password change succeeds in memory without deadlocking recovery.
    let changed = router(state.clone())
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/auth/change-password")
                .header(header::AUTHORIZATION, "Bearer admin-password")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"new_password":"recovered-password"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(changed.status(), StatusCode::OK);
    assert!(!state.must_change_password());
    assert_eq!(state.token().await, "recovered-password");

    // Once password changed, broken TOML in Setup mode still lets in-memory log level update.
    let ok = router(state)
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/logs/level")
                .header(header::AUTHORIZATION, "Bearer recovered-password")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"level":"debug"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
}

#[tokio::test]
async fn setup_mode_allows_inspecting_and_repairing_conflicting_mappings_file() {
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("qbridge.toml");
    let mappings_path = temp.path().join("mappings.toml");
    let address = "127.0.0.1:0".parse().unwrap();
    let mut cfg = Config::starter_template(address);
    cfg.self_id = 10000;
    cfg.identity.mapping_file = mappings_path.clone();
    cfg.save(&config_path).unwrap();
    // Write a mappings.toml that conflicts with self_id = 10000.
    std::fs::write(&mappings_path, "[users]\nUSER_A = 10000\nUSER_B = 10000\n").unwrap();

    let (reload, _receiver) = mpsc::channel(1);
    let state = WebState::new(
        config_path,
        address,
        "admin-password".into(),
        false,
        false,
        RuntimeState::Setup {
            last_error: Some("mapping conflict".into()),
        },
        reload,
    );

    let listed = router(state.clone())
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/mappings")
                .header(header::AUTHORIZATION, "Bearer admin-password")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);

    // Rebinding USER_A to a valid non-conflicting ID succeeds even while USER_B still conflicts.
    let rebound = router(state.clone())
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/mappings")
                .header(header::AUTHORIZATION, "Bearer admin-password")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"kind":"user","openid":"USER_A","id":"10001"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rebound.status(), StatusCode::OK);

    // Deleting the second conflicting entry succeeds and leaves a valid mappings.toml.
    let deleted = router(state)
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/mappings")
                .header(header::AUTHORIZATION, "Bearer admin-password")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"kind":"user","openid":"USER_B"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);

    let repaired = crate::store::CustomMappings::load(&mappings_path, 10000).unwrap();
    assert_eq!(repaired.users.get("USER_A"), Some(&10001));
    assert!(!repaired.users.contains_key("USER_B"));
}
