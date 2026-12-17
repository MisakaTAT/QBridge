use async_trait::async_trait;
use qbridge::{
    app::{self, CustomEndpoints, StartupOptions},
    bridge::Bridge,
    config::Config,
    error::ActionError,
    server::{ActionOutcome, CallContext, Handler, Hub, HubOptions},
    store::{IdentityKind, Store},
    web::{RuntimeState, WebState, generate_token, serve_listener},
};
use qbridge_ob11::Call;
use qbridge_qq::Client;
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{net::TcpListener, sync::mpsc};
use tokio_util::sync::CancellationToken;

#[path = "web/identities.rs"]
mod identities;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "qbridge-web-test-{prefix}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct DummyHandler;

#[async_trait]
impl Handler for DummyHandler {
    fn self_id(&self) -> i64 {
        10_000
    }

    async fn call(&self, _call: Call, _context: CallContext) -> Result<ActionOutcome, ActionError> {
        Ok(ActionOutcome::Ok(json!({})))
    }
}

struct TestServer {
    addr: SocketAddr,
    reload_rx: mpsc::Receiver<u64>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn start(
        config_path: PathBuf,
        token: &str,
        must_change_password: bool,
        persist_session_token: bool,
        runtime: RuntimeState,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (reload_tx, reload_rx) = mpsc::channel(4);
        let state = WebState::new(
            config_path,
            addr,
            token.to_owned(),
            must_change_password,
            persist_session_token,
            runtime,
            reload_tx,
        );
        let cancel = CancellationToken::new();
        let task = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                let _ = serve_listener(state, listener, cancel).await;
            }
        });
        Self {
            addr,
            reload_rx,
            cancel,
            task,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    async fn stop(self) {
        self.cancel.cancel();
        let _ = self.task.await;
    }
}

async fn free_addr() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap()
}

#[test]
fn html_uses_offline_static_assets_and_supported_intents() {
    let html = include_str!("../src/web/assets/index.html");
    assert!(html.contains("/assets/app.css"));
    assert!(html.contains("/assets/app.js"));
    assert!(!html.contains("/assets/tailwindcss.min.js"));
    assert!(!html.contains("<style>"));
    assert!(!html.contains("cdn.tailwindcss.com"));
    assert!(!html.contains("cdn.jsdelivr.net"));
    let expected = json!(
        Config::starter_template("127.0.0.1:5780".parse().unwrap())
            .qq
            .intents
    );
    for attr in ["data-init-intent=\"", "data-intent=\""] {
        let found: Vec<&str> = html
            .split(attr)
            .skip(1)
            .map(|part| part.split_once('"').unwrap().0)
            .collect();
        assert_eq!(json!(found), expected, "mismatch for {attr}");
    }
}

#[test]
fn places_image_download_proxy_in_system_settings() {
    let html = include_str!("../src/web/assets/index.html");
    let proxy_control = r#"data-secret="image-download-proxy""#;
    let (_, system) = html.split_once(r#"<section data-page="system""#).unwrap();
    let (system, _) = system.split_once("</section>").unwrap();
    assert!(system.contains(proxy_control));
    assert_eq!(html.matches(proxy_control).count(), 1);
    for example in [
        "http://127.0.0.1:7890",
        "https://proxy.example.com:8443",
        "socks5://127.0.0.1:1080",
        "socks5h://127.0.0.1:1080",
        "http://proxy-user:proxy-password@127.0.0.1:7890",
        "socks5h://proxy-user:proxy-password@127.0.0.1:1080",
    ] {
        assert!(system.contains(example), "missing proxy example: {example}");
    }
}

#[tokio::test]
async fn serves_offline_tailwind_and_enforces_initial_password_change() {
    let dir = TempDir::new("init-gate");
    let init_pwd = generate_token();
    assert_eq!(init_pwd.len(), 32);
    let server = TestServer::start(
        dir.join("qbridge.toml"),
        &init_pwd,
        true,
        true,
        RuntimeState::Setup { last_error: None },
    )
    .await;
    let client = reqwest::Client::new();

    // Index & offline static CSS/JS assets.
    let index = client.get(server.url("/")).send().await.unwrap();
    assert_eq!(index.status(), 200);
    let html = index.text().await.unwrap();
    assert!(html.contains("/assets/app.css"));
    assert!(html.contains("/assets/app.js"));
    for asset in ["/assets/app.css", "/assets/app.js"] {
        let url = html
            .split('"')
            .find(|part| part.starts_with(&format!("{asset}?v=")))
            .expect("asset URL includes a content fingerprint");
        let contents = client
            .get(server.url(url))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        use sha1::{Digest, Sha1};
        assert_eq!(url, format!("{asset}?v={:x}", Sha1::digest(contents)));
    }

    let css = client
        .get(server.url("/assets/app.css"))
        .send()
        .await
        .unwrap();
    assert_eq!(css.status(), 200);
    assert!(
        css.headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("text/css")
    );
    assert!(css.text().await.unwrap().len() > 5_000);

    let js = client
        .get(server.url("/assets/app.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(js.status(), 200);
    assert!(
        js.headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("javascript")
    );
    let js = js.text().await.unwrap();
    for name in ["api", "config", "logs", "mappings", "secret"] {
        let prefix = format!("./{name}.js?v=");
        let import = js
            .split('"')
            .find(|part| part.starts_with(&prefix))
            .unwrap();
        let module = client
            .get(server.url(&format!("/assets/{}", &import[2..])))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(
            module.headers()["cache-control"],
            "public, max-age=31536000, immutable"
        );
        let body = module.bytes().await.unwrap();
        use sha1::{Digest, Sha1};
        assert_eq!(import, format!("{prefix}{:x}", Sha1::digest(body)));
    }

    // Health reports must_change_password without auth.
    let health: Value = client
        .get(server.url("/api/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["mode"], "setup");
    assert_eq!(health["must_change_password"], true);

    // Unauthenticated requests are rejected with 401.
    assert_eq!(
        client
            .get(server.url("/api/status"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );

    // Before changing password, config save / validate / mapping mutations / restart return 403.
    let cfg_body: Value = client
        .get(server.url("/api/config"))
        .bearer_auth(&init_pwd)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let put_blocked = client
        .put(server.url("/api/config"))
        .bearer_auth(&init_pwd)
        .json(&cfg_body["config"])
        .send()
        .await
        .unwrap();
    assert_eq!(put_blocked.status(), 403);
    assert_eq!(
        put_blocked.json::<Value>().await.unwrap()["code"],
        "PASSWORD_CHANGE_REQUIRED"
    );

    let restart_blocked = client
        .post(server.url("/api/restart"))
        .bearer_auth(&init_pwd)
        .send()
        .await
        .unwrap();
    assert_eq!(restart_blocked.status(), 403);

    // Reject short or identical password.
    let too_short = client
        .post(server.url("/api/auth/change-password"))
        .bearer_auth(&init_pwd)
        .json(&json!({"new_password": "123"}))
        .send()
        .await
        .unwrap();
    assert_eq!(too_short.status(), 400);

    let same_pwd = client
        .post(server.url("/api/auth/change-password"))
        .bearer_auth(&init_pwd)
        .json(&json!({"new_password": init_pwd}))
        .send()
        .await
        .unwrap();
    assert_eq!(same_pwd.status(), 400);

    // Change password succeeds, invalidates old password, and unlocks config.
    let changed = client
        .post(server.url("/api/auth/change-password"))
        .bearer_auth(&init_pwd)
        .json(&json!({"new_password": "new-strong-password"}))
        .send()
        .await
        .unwrap();
    assert_eq!(changed.status(), 200);
    assert_eq!(
        changed.json::<Value>().await.unwrap()["must_change_password"],
        false
    );

    assert_eq!(
        client
            .get(server.url("/api/status"))
            .bearer_auth(&init_pwd)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let status: Value = client
        .get(server.url("/api/status"))
        .bearer_auth("new-strong-password")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["must_change_password"], false);

    server.stop().await;
}

#[tokio::test]
async fn config_never_leaks_secrets_and_preserves_http_post_secrets_on_removal() {
    let dir = TempDir::new("secrets");
    let config_path = dir.join("qbridge.toml");
    let mapping_path = dir.join("mappings.toml");
    let storage_path = dir.join("qbridge.sqlite");
    std::fs::write(&config_path, "[invalid").unwrap();
    let mut server = TestServer::start(
        config_path.clone(),
        "panel-secret",
        false,
        true,
        RuntimeState::Setup { last_error: None },
    )
    .await;
    let client = reqwest::Client::new();

    let listed = client
        .get(server.url("/api/mappings"))
        .bearer_auth("panel-secret")
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 500);
    let initial: Value = client
        .get(server.url("/api/config"))
        .bearer_auth("panel-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut cfg = initial["config"].clone();
    assert_eq!(cfg["qq"]["group_member_mentions"], true);
    cfg["qq"]["group_member_mentions"] = json!(false);
    assert_eq!(cfg["qq"]["prepend_self_mention_on_group_at"], false);
    cfg["qq"]["prepend_self_mention_on_group_at"] = json!(true);
    assert_eq!(cfg["image_download_proxy"], json!({"mode": "unset"}));
    cfg["image_download_proxy"] = json!({
        "mode": "literal",
        "value": "socks5h://user:proxy-secret@127.0.0.1:1080",
    });
    assert_eq!(cfg["http_enabled"], false);
    assert_eq!(cfg["forward_ws_enabled"], false);
    assert!(cfg["reverse_ws"].as_array().unwrap().is_empty());
    assert!(cfg["http_post"].as_array().unwrap().is_empty());

    cfg["access_token"] =
        json!({"mode": "literal", "value": "ob11-secret-val", "configured": false});
    cfg["qq"]["app_id"] = json!("102030405");
    cfg["qq"]["secret"] = json!({"mode": "literal", "value": "qq-secret-val", "configured": false});
    cfg["http_post"] = json!([
        {
            "url": "http://127.0.0.1:9001/a",
            "timeout_ms": 5000,
            "secret": {"mode": "literal", "value": "post-secret-1", "configured": false},
            "source_index": null
        },
        {
            "url": "http://127.0.0.1:9002/b",
            "timeout_ms": 5000,
            "secret": {"mode": "literal", "value": "post-secret-2", "configured": false},
            "source_index": null
        }
    ]);
    cfg["storage_path"] = json!(storage_path.to_string_lossy());
    cfg["identity"]["mapping_file"] = json!(mapping_path.to_string_lossy());

    let save1 = client
        .put(server.url("/api/config"))
        .bearer_auth("panel-secret")
        .json(&cfg)
        .send()
        .await
        .unwrap();
    assert_eq!(save1.status(), 200);
    assert!(server.reload_rx.try_recv().is_ok());

    let text = client
        .get(server.url("/api/config"))
        .bearer_auth("panel-secret")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for secret in [
        "ob11-secret-val",
        "qq-secret-val",
        "post-secret-1",
        "post-secret-2",
        "panel-secret",
        "proxy-secret",
    ] {
        assert!(!text.contains(secret), "plaintext secret leaked: {secret}");
    }

    // Delete first http_post item and save; second item must keep post-secret-2 via source_index.
    let mut updated = serde_json::from_str::<Value>(&text).unwrap()["config"].clone();
    assert_eq!(
        updated
            .as_object_mut()
            .unwrap()
            .remove("image_download_proxy"),
        Some(json!({"mode": "literal", "value": "", "configured": true}))
    );
    assert_eq!(
        updated["qq"]
            .as_object_mut()
            .unwrap()
            .remove("group_member_mentions"),
        Some(json!(false))
    );
    assert_eq!(
        updated["qq"]
            .as_object_mut()
            .unwrap()
            .remove("prepend_self_mention_on_group_at"),
        Some(json!(true))
    );
    let second_item = updated["http_post"][1].clone();
    updated["http_post"] = json!([second_item]);
    server.reload_rx.close();
    let save2 = client
        .put(server.url("/api/config"))
        .bearer_auth("panel-secret")
        .json(&updated)
        .send()
        .await
        .unwrap();
    assert_eq!(save2.status(), 503);
    let body = save2.json::<Value>().await.unwrap();
    assert_eq!(body["saved"], true);
    assert_eq!(body["reloading"], false);

    let on_disk = Config::load(&config_path).unwrap().resolve().unwrap();
    assert!(!on_disk.qq.group_member_mentions);
    assert!(on_disk.qq.prepend_self_mention_on_group_at);
    assert_eq!(on_disk.qq.secret, "qq-secret-val");
    assert!(on_disk.image_download_proxy.is_some());
    assert_eq!(on_disk.access_token.as_deref(), Some("ob11-secret-val"));
    assert_eq!(on_disk.http_post.len(), 1);
    assert_eq!(on_disk.http_post[0].url.as_str(), "http://127.0.0.1:9002/b");
    assert_eq!(
        on_disk.http_post[0].secret.as_deref(),
        Some("post-secret-2")
    );

    let current: Value = client
        .get(server.url("/api/config"))
        .bearer_auth("panel-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut updated = current["config"].clone();
    updated["image_download_proxy"] = json!({"mode": "unset"});
    updated["image_force_upload_domains"] = json!(["EXAMPLE.NET.", "*.cdn.example.org"]);
    updated["image_memory_budget_mib"] = json!(64);
    updated["cache"]["image_url_ttl_secs"] = json!(600);
    updated["cache"]["media_image_sync_interval_secs"] = json!(1200);
    let saved: Value = client
        .put(server.url("/api/config"))
        .bearer_auth("panel-secret")
        .json(&updated)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(saved["saved"], true);
    let on_disk = Config::load(&config_path).unwrap().resolve().unwrap();
    assert!(on_disk.image_download_proxy.is_none());
    assert_eq!(
        on_disk.image_force_upload_domains,
        ["example.net", "*.cdn.example.org"]
    );
    assert_eq!(on_disk.image_memory_budget_bytes, 64 * 1024 * 1024);
    assert_eq!(on_disk.cache.image_url_ttl_secs, 600);
    assert_eq!(on_disk.cache.media_image_sync_interval.as_secs(), 1200);

    server.stop().await;
}

#[tokio::test]
async fn first_run_init_forces_password_change_starts_without_ob11_then_enables_http() {
    let dir = TempDir::new("init-e2e");
    let config_path = dir.join("qbridge.toml");
    let db_path = dir.join("qbridge.sqlite");
    let mapping_path = dir.join("mappings.toml");
    assert!(!config_path.exists());

    let web_addr = free_addr().await;
    let ob11_addr = free_addr().await;
    let webhook_addr = free_addr().await;
    let stop = CancellationToken::new();

    let app_task = tokio::spawn(app::run_with_options(
        config_path.clone(),
        StartupOptions {
            endpoints: Some(CustomEndpoints {
                api_base: "http://127.0.0.1:9".into(),
                token_url: "http://127.0.0.1:9/token".into(),
            }),
            web_bind_override: Some(web_addr),
            web_token_override: Some("temp-init-pass".into()),
        },
        Some(stop.clone()),
    ));

    let client = reqwest::Client::new();
    let web_base = format!("http://{web_addr}");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(resp) = client.get(format!("{web_base}/api/health")).send().await
            && resp.status().is_success()
        {
            let body: Value = resp.json().await.unwrap();
            assert_eq!(body["mode"], "setup");
            assert_eq!(body["must_change_password"], true);
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Step 1: change initial password.
    let change = client
        .post(format!("{web_base}/api/auth/change-password"))
        .bearer_auth("temp-init-pass")
        .json(&json!({"new_password": "custom-admin-pass"}))
        .send()
        .await
        .unwrap();
    assert_eq!(change.status(), 200);

    // Step 2: save ONLY QQ official params (all 4 OB11 transports remain disabled).
    let fetched: Value = client
        .get(format!("{web_base}/api/config"))
        .bearer_auth("custom-admin-pass")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut cfg = fetched["config"].clone();
    assert_eq!(cfg["http_enabled"], false);
    assert_eq!(cfg["forward_ws_enabled"], false);
    cfg["self_id"] = json!("9007199254740993");
    cfg["qq"]["app_id"] = json!("102030405");
    cfg["qq"]["secret"] = json!({"mode": "literal", "value": "e2e-qq-secret", "configured": false});
    cfg["qq"]["source"] = json!("webhook");
    cfg["qq"]["webhook_bind"] = json!(webhook_addr.to_string());
    cfg["qq"]["webhook_path"] = json!("/qq/webhook");
    cfg["storage_path"] = json!(db_path.to_string_lossy());
    cfg["identity"]["mapping_file"] = json!(mapping_path.to_string_lossy());

    let save = client
        .put(format!("{web_base}/api/config"))
        .bearer_auth("custom-admin-pass")
        .json(&cfg)
        .send()
        .await
        .unwrap();
    assert_eq!(save.status(), 200);

    // Wait for running mode with all 4 OB11 transports disabled.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status: Value = client
            .get(format!("{web_base}/api/status"))
            .bearer_auth("custom-admin-pass")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if status["mode"] == "running" {
            assert_eq!(status["self_id"], "9007199254740993");
            assert_eq!(status["must_change_password"], false);
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "status: {status}");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // Saved file persisted new password and disabled all 4 OB11 transports.
    let saved_cfg = Config::load(&config_path).unwrap().resolve().unwrap();
    assert_eq!(saved_cfg.web.token.as_deref(), Some("custom-admin-pass"));
    assert!(saved_cfg.http_bind.is_none());
    assert!(saved_cfg.forward_ws_bind.is_none());
    assert!(saved_cfg.reverse_ws.is_empty());
    assert!(saved_cfg.http_post.is_empty());

    // Step 3 (Main Page): manually enable OB11 HTTP API and reload.
    let fetched2: Value = client
        .get(format!("{web_base}/api/config"))
        .bearer_auth("custom-admin-pass")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut cfg2 = fetched2["config"].clone();
    assert_eq!(cfg2["self_id"], "9007199254740993");
    cfg2["http_enabled"] = json!(true);
    cfg2["http_bind"] = json!(ob11_addr.to_string());
    let save2 = client
        .put(format!("{web_base}/api/config"))
        .bearer_auth("custom-admin-pass")
        .json(&cfg2)
        .send()
        .await
        .unwrap();
    assert_eq!(save2.status(), 200);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(resp) = client
            .post(format!("http://{ob11_addr}/get_login_info"))
            .json(&json!({}))
            .send()
            .await
            && resp.status().is_success()
        {
            let body: Value = resp.json().await.unwrap();
            assert_eq!(body["retcode"], 0);
            assert_eq!(body["data"]["user_id"], 9_007_199_254_740_993_i64);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "OB11 HTTP API did not start after enabling"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    stop.cancel();
    let result = tokio::time::timeout(Duration::from_secs(5), app_task)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_ok(), "app exited with error: {result:?}");
}

async fn running_server(
    config_path: PathBuf,
    mapping_path: PathBuf,
    store: Store,
) -> (TestServer, Arc<Hub>) {
    let qq = Arc::new(
        Client::with_endpoints(
            "102030405",
            "secret",
            "http://127.0.0.1:9",
            "http://127.0.0.1:9/token",
        )
        .unwrap(),
    );
    let online = Arc::new(AtomicBool::new(true));
    let bridge = Arc::new(Bridge::new(qq, store.clone(), 10_000, online.clone()));
    let hub = Hub::new(
        Arc::new(DummyHandler),
        HubOptions {
            online,
            heartbeat_ms: 60_000,
            rate_limit: Duration::from_millis(10),
            ..HubOptions::default()
        },
    );

    let server = TestServer::start(
        config_path,
        "map-token",
        false,
        false,
        RuntimeState::running(bridge, hub.clone(), mapping_path),
    )
    .await;
    (server, hub)
}

#[tokio::test]
async fn mappings_crud_in_running_mode() {
    let dir = TempDir::new("mappings");
    let config_path = dir.join("qbridge.toml");
    let mapping_path = dir.join("mappings.toml");
    let db_path = dir.join("qbridge.sqlite");

    let store = Store::open(&db_path, "102030405").unwrap();
    let seen_user_id = store
        .identities()
        .identity(IdentityKind::User, "USER_OPENID_SEEN")
        .await
        .unwrap();
    let (server, hub) = running_server(config_path, mapping_path, store.clone()).await;
    let client = reqwest::Client::new();

    let add = client
        .post(server.url("/api/mappings"))
        .bearer_auth("map-token")
        .json(&json!({"kind": "group", "openid": "GROUP_A", "id": 123_456}))
        .send()
        .await
        .unwrap();
    assert_eq!(add.status(), 200);
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "GROUP_A")
            .await
            .unwrap(),
        123_456
    );

    let conflict = client
        .post(server.url("/api/mappings"))
        .bearer_auth("map-token")
        .json(&json!({"kind": "group", "openid": "GROUP_B", "id": 123_456}))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), 409);

    let list: Value = client
        .get(server.url("/api/mappings"))
        .bearer_auth("map-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let seen_user_id = seen_user_id.to_string();
    assert!(
        list["known_identities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["openid"] == "USER_OPENID_SEEN" && item["entity_id"] == seen_user_id)
    );

    let del = client
        .delete(server.url("/api/mappings"))
        .bearer_auth("map-token")
        .json(&json!({"kind": "group", "openid": "GROUP_A"}))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 200);

    let missing = client
        .delete(server.url("/api/mappings"))
        .bearer_auth("map-token")
        .json(&json!({"kind": "group", "openid": "GROUP_A"}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);

    hub.shutdown();
    server.stop().await;
}

#[tokio::test]
async fn mappings_propagates_mapping_read_error() {
    let dir = TempDir::new("identity-export");
    let db_path = dir.join("store.sqlite");
    drop(Store::open(&db_path, "102030405").unwrap());
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute("DROP TABLE user_mapping", [])
        .unwrap();
    let store = Store::open(&db_path, "102030405").unwrap();
    let (server, hub) =
        running_server(dir.join("config.toml"), dir.join("mappings.toml"), store).await;
    let client = reqwest::Client::new();
    let failed = client
        .get(server.url("/api/mappings"))
        .bearer_auth("map-token")
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 500);
    assert!(failed.json::<Value>().await.unwrap()["error"].is_string());

    hub.shutdown();
    server.stop().await;
}

#[tokio::test]
async fn rate_limits_failed_auth_sets_security_headers_and_gates_mappings_read() {
    let dir = TempDir::new("web-hardening");
    let server = TestServer::start(
        dir.join("qbridge.toml"),
        "initial-password",
        true,
        true,
        RuntimeState::Setup { last_error: None },
    )
    .await;
    let client = reqwest::Client::new();

    let index = client.get(server.url("/")).send().await.unwrap();
    assert_eq!(index.headers()["x-frame-options"], "DENY");
    assert_eq!(index.headers()["x-content-type-options"], "nosniff");
    assert_eq!(index.headers()["referrer-policy"], "no-referrer");
    assert!(index.headers().contains_key("content-security-policy"));

    let gated = client
        .get(server.url("/api/mappings"))
        .bearer_auth("initial-password")
        .send()
        .await
        .unwrap();
    assert_eq!(gated.status(), 403);
    assert_eq!(gated.headers()["cache-control"], "no-store");

    for invalid_password in ["密码", "我的管理密码", "abc def", "abc\ndef"] {
        let resp = client
            .post(server.url("/api/auth/change-password"))
            .bearer_auth("initial-password")
            .json(&json!({"new_password": invalid_password}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "password={invalid_password:?}");
    }

    for _ in 0..6 {
        let resp = client
            .get(server.url("/api/status"))
            .bearer_auth("wrong-password")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }
    let throttled = client
        .get(server.url("/api/status"))
        .bearer_auth("wrong-password")
        .send()
        .await
        .unwrap();
    assert_eq!(throttled.status(), 429);
    assert!(throttled.headers().contains_key("retry-after"));

    server.stop().await;
}
