use super::*;
use crate::config::Config;
use std::time::Duration;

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
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        "Bearer initial-password".parse().unwrap(),
    );
    let request = tokio::spawn(change_password(
        State(state.clone()),
        headers,
        Json(ChangePasswordRequest {
            new_password: "updated-password".into(),
        }),
    ));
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
