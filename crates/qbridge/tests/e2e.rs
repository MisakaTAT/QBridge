mod common;

use axum::{Router, body::Bytes, extract::State, http::StatusCode, routing::any};
use common::*;
use ed25519_dalek::{Signer, SigningKey};
use qbridge::app::{self, Endpoints};
use reqwest::{
    Client,
    header::{HeaderMap, HeaderValue},
};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use tokio_util::sync::CancellationToken;

const SECRET: &str = "E2E-WEBHOOK-SECRET";

#[derive(Clone)]
struct PostReceiver(Arc<Mutex<Vec<Value>>>);

async fn post_handler(State(state): State<PostReceiver>, body: Bytes) -> StatusCode {
    if let Ok(value) = serde_json::from_slice::<Value>(&body) {
        state.0.lock().unwrap().push(value);
    }
    StatusCode::NO_CONTENT
}

async fn start_post_receiver() -> (PostReceiver, SocketAddr, tokio::task::JoinHandle<()>) {
    let state = PostReceiver(Arc::new(Mutex::new(Vec::new())));
    let app = Router::new()
        .fallback(any(post_handler))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (state, address, task)
}

#[tokio::test]
async fn webhook_opens_other_groups_while_a_command_reply_is_pending() {
    use axum::{
        Json,
        response::IntoResponse,
        routing::{get, post},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::{Semaphore, mpsc};

    let (reply_tx, mut replies) = mpsc::channel(1);
    let (event_tx, mut events) = mpsc::channel(8);
    let (profile_tx, mut profiles) = mpsc::channel(1);
    let release = Arc::new(Semaphore::new(0));
    let router = Router::new()
        .route(
            "/token",
            post(|| async { Json(json!({"access_token":"test","expires_in":7200})) }),
        )
        .route(
            "/users/@me",
            get({
                let attempts = Arc::new(AtomicUsize::new(0));
                move || async move {
                    if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    let _ = profile_tx.try_send(());
                    Json(json!({"id":"BOT","username":"Webhook Bot"})).into_response()
                }
            }),
        )
        .route(
            "/v2/groups/{id}/messages",
            post({
                let release = release.clone();
                move |Json(body): Json<Value>| async move {
                    reply_tx.send(body).await.unwrap();
                    release.acquire().await.unwrap().forget();
                    Json(json!({"id":"command-reply"}))
                }
            }),
        )
        .route(
            "/events",
            post(move |Json(body): Json<Value>| async move {
                if body["post_type"] == "message" {
                    event_tx.send(body).await.unwrap();
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let qq = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let webhook = free_address().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let mapping = dir.path().join("mappings.toml");
    let config = dir.path().join("qbridge.toml");
    std::fs::write(
        &config,
        format!(
            r#"
self_id = 10000
heartbeat_ms = 0
[qq]
app_id = "1234"
secret = "{SECRET}"
source = "webhook"
intents = ["group_and_c2c"]
[qq.webhook]
bind = "{webhook}"
path = "/qq/webhook"
[storage]
path = {db:?}
[identity]
mapping_file = {mapping:?}
[identity.commands]
get_openid = true
allow_self_mapping = true
[[http_post]]
url = "{qq}/events"
"#
        ),
    )
    .unwrap();
    let stop = CancellationToken::new();
    let task = tokio::spawn(app::run_until(
        config,
        Endpoints {
            token_url: Some(format!("{qq}/token")),
            api_base: Some(qq),
        },
        stop.clone(),
    ));
    let deadline = Duration::from_secs(5);
    tokio::time::timeout(deadline, profiles.recv())
        .await
        .unwrap()
        .unwrap();

    let client = Client::new();
    let send = |id, group, content| {
        let client = &client;
        async move {
            let body = json!({"op":0,"id":id,"t":"GROUP_AT_MESSAGE_CREATE","d":{
                "id":id, "group_openid":group, "content":content, "timestamp":now(),
                "author":{"member_openid":"MEMBER"}
            }})
            .to_string();
            client
                .post(format!("http://{webhook}/qq/webhook"))
                .headers(signature(SECRET, body.as_bytes()))
                .body(body)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
        }
    };
    send("cmd", "A", "/getopenid me").await;
    assert_eq!(
        tokio::time::timeout(deadline, replies.recv())
            .await
            .unwrap()
            .unwrap()["msg_id"],
        "cmd"
    );
    send("one", "A", "first in A").await;
    send("two", "A", "second in A").await;
    send("three", "B", "independent B").await;
    assert_eq!(
        tokio::time::timeout(deadline, events.recv())
            .await
            .unwrap()
            .unwrap()["raw_message"],
        "independent B"
    );
    release.add_permits(1);
    for expected in ["first in A", "second in A"] {
        assert_eq!(
            tokio::time::timeout(deadline, events.recv())
                .await
                .unwrap()
                .unwrap()["raw_message"],
            expected
        );
    }
    stop.cancel();
    task.await.unwrap().unwrap();
    server.abort();
}

async fn free_address() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap()
}

fn signature(secret: &str, body: &[u8]) -> HeaderMap {
    let timestamp = now().to_string();
    let mut seed = secret.as_bytes().to_vec();
    while seed.len() < 32 {
        seed.extend_from_slice(secret.as_bytes());
    }
    seed.truncate(32);
    let key = SigningKey::from_bytes(&seed.try_into().unwrap());
    let mut message = timestamp.as_bytes().to_vec();
    message.extend_from_slice(body);
    let hex = key
        .sign(&message)
        .to_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let mut headers = HeaderMap::new();
    headers.insert("X-Signature-Ed25519", HeaderValue::from_str(&hex).unwrap());
    headers.insert(
        "X-Signature-Timestamp",
        HeaderValue::from_str(&timestamp).unwrap(),
    );
    headers
}

async fn wait_for_post_notice(receiver: &PostReceiver, event_type: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(event) = receiver
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|event| {
                event.get("post_type").and_then(Value::as_str) == Some("notice")
                    && event
                        .get("qq")
                        .and_then(|qq| qq.get("event_type"))
                        .and_then(Value::as_str)
                        == Some(event_type)
            })
            .cloned()
        {
            return event;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no {event_type} notice was delivered"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_post_event(receiver: &PostReceiver, official_id: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(event) = receiver
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|event| {
                event.get("post_type").and_then(Value::as_str) == Some("message")
                    && event
                        .get("qq")
                        .and_then(|qq| qq.get("message_id"))
                        .and_then(Value::as_str)
                        == Some(official_id)
            })
            .cloned()
        {
            return event;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no message event was delivered"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn timestamp() -> String {
    chrono::DateTime::<chrono::Utc>::from(SystemTime::now())
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[tokio::test]
async fn runs_with_only_http_post_as_the_ob11_transport() {
    let (receiver, post_address, post_task) = start_post_receiver().await;
    let webhook_address = free_address().await;
    let config_path = std::env::temp_dir().join(format!(
        "qbridge-post-only-{}-{}.toml",
        std::process::id(),
        webhook_address.port()
    ));
    let config = format!(
        r#"
self_id = 10000
heartbeat_ms = 0
[qq]
app_id = "1234"
secret = "{SECRET}"
source = "webhook"
[qq.webhook]
bind = "{webhook_address}"
path = "/qq/webhook"
[storage]
path = ":memory:"
[[http_post]]
url = "http://{post_address}/"
"#
    );
    std::fs::write(&config_path, config).unwrap();
    let cancel = CancellationToken::new();
    let mut app_task = tokio::spawn(app::run_until(
        config_path.clone(),
        Endpoints::default(),
        cancel.clone(),
    ));
    let lifecycle = async {
        loop {
            if receiver
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|event| event["sub_type"] == "enable")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        outcome = &mut app_task => panic!("the app stopped before publishing lifecycle: {outcome:?}"),
        result = tokio::time::timeout(Duration::from_secs(3), lifecycle) => result.unwrap(),
    }
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(3), app_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    post_task.abort();
    std::fs::remove_file(config_path).unwrap();
}

#[tokio::test]
async fn webhook_ack_requires_durable_write_and_pending_events_replay_after_restart() {
    use qbridge::config::{Config, HttpConfig, HttpPostConfig, QqSource, Secret};

    let dir = tempfile::tempdir().unwrap();
    let qq = service().await;
    let (receiver, address, server) = start_post_receiver().await;
    let api = free_address().await;
    let webhook = free_address().await;
    let mut config = Config::starter_template(api);
    config.web.as_mut().unwrap().enabled = false;
    config.qq.source = QqSource::Webhook;
    config.qq.app_id = "1234".into();
    config.qq.secret = Secret::Literal(SECRET.into());
    config.qq.webhook.as_mut().unwrap().bind = webhook;
    config.storage.path = dir.path().join("test.sqlite");
    config.identity.mapping_file = dir.path().join("mappings.toml");
    config.http = Some(HttpConfig { bind: api });
    config.http_post.push(HttpPostConfig {
        url: format!("http://{address}/"),
        secret: None,
        timeout_ms: 2000,
    });
    let path = dir.path().join("test.toml");
    config.save(&path).unwrap();
    let start = |stop| {
        tokio::spawn(app::run_until(
            path.clone(),
            Endpoints {
                api_base: Some(qq.base.clone()),
                token_url: Some(format!("{}/token", qq.base)),
            },
            stop,
        ))
    };
    let stop = CancellationToken::new();
    let task = start(stop.clone());
    let client = Client::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while client
            .get(format!("http://{api}/get_status"))
            .send()
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let db = rusqlite::Connection::open(&config.storage.path).unwrap();
    let body = json!({"op":0,"id":"event","t":"C2C_MESSAGE_CREATE","d":{
        "id":"inbox-msg","author":{"user_openid":"USER"},"content":"inbox","timestamp":now()
    }})
    .to_string();
    let send = || {
        client
            .post(format!("http://{webhook}/qq/webhook"))
            .headers(signature(SECRET, body.as_bytes()))
            .body(body.clone())
            .send()
    };
    db.execute_batch(
        "CREATE TRIGGER refuse BEFORE INSERT ON webhook_inbox
        BEGIN SELECT RAISE(ABORT,'unavailable'); END;",
    )
    .unwrap();
    assert_eq!(
        send().await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    db.execute_batch(
        "DROP TRIGGER refuse;
        CREATE TRIGGER refuse BEFORE INSERT ON message_destination
        BEGIN SELECT RAISE(ABORT,'unavailable'); END;",
    )
    .unwrap();
    assert_eq!(send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(send().await.unwrap().status(), StatusCode::OK);
    stop.cancel();
    task.await.unwrap().unwrap();
    let pending = || {
        db.query_row(
            "SELECT count(*) FROM webhook_inbox WHERE payload IS NOT NULL",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(pending(), 1);
    db.execute_batch("DROP TRIGGER refuse").unwrap();
    let stop = CancellationToken::new();
    let task = start(stop.clone());
    let event = wait_for_post_event(&receiver, "inbox-msg").await;
    assert_eq!(event["raw_message"], "inbox");
    assert_eq!(send().await.unwrap().status(), StatusCode::OK);
    stop.cancel();
    task.await.unwrap().unwrap();
    assert_eq!(pending(), 0);
    server.abort();
}

#[tokio::test]
async fn pending_post_survives_restart_and_replies_to_the_original_peer() {
    use qbridge::store::CustomMappings;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::mpsc;

    let (deliveries, mut received) = mpsc::unbounded_channel();
    let accept = Arc::new(AtomicBool::new(false));
    let posts = Router::new().fallback(any({
        let accept = accept.clone();
        move |body: Bytes| {
            let accept = accept.clone();
            let deliveries = deliveries.clone();
            async move {
                let event: Value = serde_json::from_slice(&body).unwrap();
                let message = event["post_type"] == "message";
                deliveries.send(event).unwrap();
                if message {
                    if !accept.load(Ordering::Acquire) {
                        std::future::pending::<()>().await;
                    }
                    axum::Json(json!({"reply": "pong"}))
                } else {
                    axum::Json(json!({}))
                }
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let post_address = listener.local_addr().unwrap();
    let post_task = tokio::spawn(async move { axum::serve(listener, posts).await.unwrap() });

    let qq = service().await;
    qq.fake.respond_to(
        "/v2/media-images",
        200,
        json!({"images": [], "next_cursor": "", "total": 0}),
    );
    qq.fake
        .respond_to("/v2/users/ORIGINAL/messages", 200, json!({"id": "OUT"}));
    let endpoints = Endpoints {
        api_base: Some(qq.base.clone()),
        token_url: Some(format!("{}/token", qq.base)),
    };
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("qbridge.toml");
    let mappings_path = dir.path().join("mappings.toml");
    let mut mappings = CustomMappings::default();
    mappings.users.insert("ORIGINAL".into(), 42);
    mappings.save(&mappings_path).unwrap();
    let webhook = free_address().await;
    let storage = dir.path().join("qbridge.sqlite");
    std::fs::write(
        &config_path,
        format!(
            r#"
self_id = 10000
heartbeat_ms = 0
[qq]
app_id = "1234"
secret = "{SECRET}"
source = "webhook"
[qq.webhook]
bind = "{webhook}"
path = "/qq/webhook"
[storage]
path = '{}'
[identity]
mapping_file = '{}'
[[http_post]]
url = 'http://{post_address}/'
timeout_ms = 10000
"#,
            storage.display(),
            mappings_path.display()
        ),
    )
    .unwrap();

    async fn receive_kind(
        received: &mut mpsc::UnboundedReceiver<Value>,
        key: &str,
        value: &str,
    ) -> Value {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = received.recv().await.unwrap();
                if event[key] == value {
                    return event;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing event with {key}={value}"))
    }

    let first_stop = CancellationToken::new();
    let mut first = tokio::spawn(app::run_until(
        config_path.clone(),
        endpoints.clone(),
        first_stop.clone(),
    ));
    tokio::select! {
        outcome = &mut first => panic!("application stopped before enabling: {outcome:?}"),
        _ = receive_kind(&mut received, "sub_type", "enable") => {},
    }
    let body = json!({
        "id": "PENDING-POST",
        "op": 0,
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": "PENDING-INBOUND", "content": "ping", "timestamp": now(),
            "author": {"user_openid": "ORIGINAL"}
        }
    })
    .to_string();
    let response = Client::new()
        .post(format!("http://{webhook}/qq/webhook"))
        .headers(signature(SECRET, body.as_bytes()))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let before = receive_kind(&mut received, "post_type", "message").await;
    assert_eq!(before["user_id"], 42);
    first_stop.cancel();
    tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    let db = rusqlite::Connection::open(&storage).unwrap();
    db.execute(
        "INSERT INTO user_mapping(openid,auto_id) VALUES('EXISTING',999)",
        [],
    )
    .unwrap();
    mappings.users.insert("CONFLICT".into(), 999);
    mappings.save(&mappings_path).unwrap();
    let failed = tokio::time::timeout(
        Duration::from_secs(5),
        app::run_until(
            config_path.clone(),
            endpoints.clone(),
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap();
    assert!(failed.unwrap_err().to_string().contains("already bound"));
    assert!(tokio::net::TcpStream::connect(webhook).await.is_err());
    while let Ok(event) = received.try_recv() {
        assert_ne!(event["post_type"], "message");
    }
    assert_eq!(
        db.query_row("SELECT count(*) FROM message_destination", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    drop(db);
    mappings.users.remove("CONFLICT");
    mappings.users.insert("ORIGINAL".into(), 43);
    mappings.users.insert("REUSED".into(), 42);
    mappings.save(&mappings_path).unwrap();
    accept.store(true, Ordering::Release);
    let second_stop = CancellationToken::new();
    let second = tokio::spawn(app::run_until(config_path, endpoints, second_stop.clone()));
    let after = receive_kind(&mut received, "post_type", "message").await;
    assert_eq!(before, after);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(request) = qq
                .fake
                .requests()
                .into_iter()
                .find(|request| request.path.ends_with("/messages"))
            {
                assert_eq!(request.path, "/v2/users/ORIGINAL/messages");
                assert_eq!(request.body["content"], "pong");
                assert_eq!(request.body["msg_id"], "PENDING-INBOUND");
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    second_stop.cancel();
    second.await.unwrap().unwrap();
    post_task.abort();
}

#[tokio::test]
async fn end_to_end_webhook_receive_reply_quote_recall_and_group_member_events() {
    let (post_receiver, post_address, post_task) = start_post_receiver().await;
    let qq = service().await;
    qq.fake.respond_to(
        "/v2/media-images",
        200,
        json!({"images": [], "next_cursor": "", "total": 0}),
    );
    let webhook_address = free_address().await;
    let http_address = free_address().await;
    let storage = std::env::temp_dir().join(format!(
        "qbridge-e2e-{}-{}.sqlite",
        std::process::id(),
        webhook_address.port()
    ));
    let config_path = std::env::temp_dir().join(format!(
        "qbridge-e2e-{}-{}.toml",
        std::process::id(),
        webhook_address.port()
    ));
    let config = format!(
        r#"
self_id = 10000
access_token = "OB11TOKEN"
message_format = "array"
heartbeat_ms = 0

[qq]
app_id = "1234"
secret = "{SECRET}"
source = "webhook"
intents = ["group_and_c2c", "group_member", "interaction"]
group_member_mentions = false
prepend_self_mention_on_group_at = false

[qq.webhook]
bind = "{webhook_address}"
path = "/qq/webhook"

[storage]
path = "{storage}"

[http]
bind = "{http_address}"

[[http_post]]
url = "http://{post_address}/"
timeout_ms = 2000

[limits]
max_body_bytes = 1048576
max_ws_bytes = 1048576
queue_capacity = 64
rate_limit_ms = 10
"#,
        storage = storage.display().to_string().replace('\\', "\\\\"),
    );
    std::fs::write(&config_path, &config).unwrap();

    let endpoints = Endpoints {
        api_base: Some(qq.base.clone()),
        token_url: Some(format!("{}/token", qq.base)),
    };
    let cancel = CancellationToken::new();
    let app_task = tokio::spawn(app::run_until(
        config_path.clone(),
        endpoints,
        cancel.clone(),
    ));
    let http = Client::new();
    let api_url = format!("http://{http_address}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let ready = http
            .get(format!("{api_url}/get_version_info"))
            .query(&[("access_token", "OB11TOKEN")])
            .send()
            .await
            .is_ok_and(|response| response.status() == 200);
        if ready {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the application did not start"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let payload = json!({
        "id": "EVENT-1",
        "op": 0,
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": "IN-1",
            "content": "hello",
            "timestamp": now(),
            "author": {"user_openid": "USER", "username": "Alice"},
            "message_scene": {"ext": ["msg_idx=REF-IN"]},
            "future_field": {"enabled": false, "number": 17}
        }
    });
    let body = payload.to_string();
    let response = http
        .post(format!("http://{webhook_address}/qq/webhook"))
        .headers(signature(SECRET, body.as_bytes()))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    let event = wait_for_post_event(&post_receiver, "IN-1").await;
    let user_id = event["user_id"].as_i64().unwrap();
    let message_id = event["message_id"].as_i64().unwrap();
    assert_eq!(event["message"][0]["data"]["text"], "hello");

    qq.fake.respond(
        200,
        json!({"id": "OUT-1", "ext_info": {"ref_idx": "REF-OUT"}}),
    );
    let reply: Value = http
        .post(format!("{api_url}/send_private_msg"))
        .query(&[("access_token", "OB11TOKEN")])
        .json(&json!({
            "user_id": user_id,
            "message": [
                {"type": "reply", "data": {"id": message_id}},
                {"type": "text", "data": {"text": "pong"}}
            ]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply["status"], "ok");
    let outbound = reply["data"]["message_id"].as_i64().unwrap();
    let requests = qq.fake.requests();
    let sent = requests
        .iter()
        .find(|request| request.path == "/v2/users/USER/messages")
        .expect("the QQ send request was not observed");
    assert_eq!(sent.body["content"], "pong");
    assert_eq!(sent.body["msg_id"], "IN-1");
    assert_eq!(sent.body["msg_seq"], 1);
    assert_eq!(sent.body["message_reference"]["message_id"], "REF-IN");

    qq.fake.respond(200, json!({}));
    let recalled: Value = http
        .post(format!("{api_url}/delete_msg"))
        .query(&[("access_token", "OB11TOKEN")])
        .json(&json!({"message_id": outbound}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(recalled["status"], "ok");
    assert!(qq.fake.requests().iter().any(
        |request| request.method == "DELETE" && request.path == "/v2/users/USER/messages/OUT-1"
    ));

    let add = json!({
        "id": "EVENT-ADD",
        "op": 0,
        "t": "GROUP_MEMBER_ADD",
        "d": {
            "group_openid": "GROUP-MEMBERS",
            "member_openid": "NEW-MEMBER",
            "timestamp": timestamp()
        }
    })
    .to_string();
    let response = http
        .post(format!("http://{webhook_address}/qq/webhook"))
        .headers(signature(SECRET, add.as_bytes()))
        .body(add)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let added = wait_for_post_notice(&post_receiver, "GROUP_MEMBER_ADD").await;
    assert_eq!(added["notice_type"], "group_increase");
    assert_eq!(added["sub_type"], "approve");
    let group_id = added["group_id"].as_i64().unwrap();
    let member_id = added["user_id"].as_i64().unwrap();
    assert!(added["operator_id"].is_null());
    assert_eq!(added["qq"]["event_type"], "GROUP_MEMBER_ADD");

    let before_mentions = qq.fake.requests().len();
    let disabled: Value = http
        .post(format!("{api_url}/send_group_msg"))
        .bearer_auth("OB11TOKEN")
        .json(&json!({"group_id": group_id, "message": format!("[CQ:at,qq={member_id}] hello")}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(disabled["reason"], "UNSUPPORTED_SEGMENT");
    assert_eq!(qq.fake.requests().len(), before_mentions);

    qq.fake.respond(200, json!({"id": "OUT-ALL"}));
    let all: Value = http
        .post(format!("{api_url}/send_group_msg"))
        .bearer_auth("OB11TOKEN")
        .json(&json!({"group_id": group_id, "message": "[CQ:at,qq=all] 公告", "active": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all["status"], "ok");
    assert_eq!(
        qq.fake.requests().last().unwrap().body,
        json!({"msg_type": 0, "content": "<qqbot-at-everyone /> 公告"})
    );

    let remove = json!({
        "id": "EVENT-REMOVE",
        "op": 0,
        "t": "GROUP_MEMBER_REMOVE",
        "d": {
            "group_openid": "GROUP-MEMBERS",
            "member_openid": "NEW-MEMBER",
            "timestamp": timestamp()
        }
    })
    .to_string();
    let response = http
        .post(format!("http://{webhook_address}/qq/webhook"))
        .headers(signature(SECRET, remove.as_bytes()))
        .body(remove)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let removed = wait_for_post_notice(&post_receiver, "GROUP_MEMBER_REMOVE").await;
    assert_eq!(removed["notice_type"], "group_decrease");
    assert_eq!(removed["sub_type"], "leave");
    assert_eq!(removed["group_id"], group_id);
    assert_eq!(removed["user_id"], member_id);
    assert!(removed["operator_id"].is_null());

    let group_at = json!({
        "id": "GROUP-AT",
        "op": 0,
        "t": "GROUP_AT_MESSAGE_CREATE",
        "d": {
            "id": "GROUP-IN-1", "group_openid": "GROUP-MEMBERS", "timestamp": now(),
            "author": {"member_openid": "ANOTHER-MEMBER"}, "content": " 111",
        }
    });
    let body = group_at.to_string();
    let response = http
        .post(format!("http://{webhook_address}/qq/webhook"))
        .headers(signature(SECRET, body.as_bytes()))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let group_event = wait_for_post_event(&post_receiver, "GROUP-IN-1").await;
    assert_eq!(group_event["raw_message"], " 111");
    let group_message_id = group_event["message_id"].as_i64().unwrap();

    let status: Value = http
        .get(format!("{api_url}/get_status"))
        .query(&[("access_token", "OB11TOKEN")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["retcode"], 0);
    assert_eq!(status["data"]["online"], true);
    assert!(status["data"]["event_delivery"]["http_post"]["queued"].is_u64());

    let restart: Value = http
        .post(format!("{api_url}/set_restart"))
        .query(&[("access_token", "OB11TOKEN")])
        .json(&json!({"delay": 100}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(restart["status"], "async");
    assert_eq!(restart["retcode"], 1);
    let restarted_config = config
        .replace("message_format = \"array\"", "message_format = \"string\"")
        .replace(
            "prepend_self_mention_on_group_at = false",
            "prepend_self_mention_on_group_at = true",
        );
    assert_ne!(restarted_config, config);
    std::fs::write(&config_path, restarted_config).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let ready = http
            .get(format!("{api_url}/get_version_info"))
            .query(&[("access_token", "OB11TOKEN")])
            .send()
            .await
            .is_ok_and(|response| response.status() == 200);
        if ready {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the application did not restart"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let second = json!({
        "id": "EVENT-2",
        "op": 0,
        "t": "GROUP_AT_MESSAGE_CREATE",
        "d": {
            "id": "GROUP-IN-2",
            "group_openid": "GROUP-MEMBERS",
            "content": "after restart",
            "timestamp": timestamp(),
            "author": {"member_openid": "ANOTHER-MEMBER"}
        }
    })
    .to_string();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let response = http
            .post(format!("http://{webhook_address}/qq/webhook"))
            .headers(signature(SECRET, second.as_bytes()))
            .body(second.clone())
            .send()
            .await;
        if response.is_ok_and(|response| response.status() == 200) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the restarted webhook did not accept an event"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let after_restart = wait_for_post_event(&post_receiver, "GROUP-IN-2").await;
    assert_eq!(after_restart["message"], "[CQ:at,qq=10000] after restart");
    let cached: Value = http
        .get(format!("{api_url}/get_msg"))
        .query(&[
            ("access_token", "OB11TOKEN".to_owned()),
            ("message_id", message_id.to_string()),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cached["retcode"], 0);
    assert_eq!(cached["data"]["user_id"], user_id);
    assert_eq!(cached["data"]["message"][0]["data"]["text"], "hello");
    assert_eq!(cached["data"]["qq"]["event_id"], "EVENT-1");

    let group_cached: Value = http
        .get(format!("{api_url}/get_msg"))
        .bearer_auth("OB11TOKEN")
        .query(&[("message_id", group_message_id)])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(group_cached["retcode"], 0);
    assert_eq!(group_cached["data"]["raw_message"], "[CQ:at,qq=10000]  111");

    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(5), app_task)
        .await
        .expect("the application did not stop")
        .expect("the application task panicked");
    result.expect("the application returned an error");
    post_task.abort();
    let db = rusqlite::Connection::open(&storage).unwrap();
    let raw: String = db
        .query_row(
            "SELECT content FROM message WHERE id=?1 AND type='private' AND user_openid='USER'
         AND group_openid IS NULL AND onebot_content IS NULL",
            [message_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&raw).unwrap(), payload["d"]);
    let raw_group: String = db
        .query_row(
            "SELECT content FROM message WHERE id=?1",
            [group_message_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&raw_group).unwrap(),
        group_at["d"]
    );
    drop(db);
    let _ = std::fs::remove_file(&config_path);
    let _ = std::fs::remove_file(&storage);
}

#[tokio::test]
async fn end_to_end_custom_mapping_persists_across_database_recreation() {
    let (post_receiver, post_address, post_task) = start_post_receiver().await;
    let qq = service().await;
    qq.fake.respond_to(
        "/v2/media-images",
        200,
        json!({"images": [], "next_cursor": "", "total": 0}),
    );
    let webhook_address = free_address().await;
    let http_address = free_address().await;
    let dir = std::env::temp_dir().join(format!(
        "qbridge-e2e-map-{}-{}",
        std::process::id(),
        webhook_address.port()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let storage = dir.join("state.sqlite");
    let mapping_file = dir.join("mappings.toml");
    let config_path = dir.join("qbridge.toml");
    let config = format!(
        r#"
self_id = 10000
access_token = "OB11TOKEN"
message_format = "array"
heartbeat_ms = 0

[qq]
app_id = "1234"
secret = "{SECRET}"
source = "webhook"
intents = ["group_and_c2c"]

[qq.webhook]
bind = "{webhook_address}"
path = "/qq/webhook"

[storage]
path = "{storage}"

[identity]
mapping_file = "{mapping_file}"

[identity.commands]
get_openid = true
register_mapping = true
admin_openids = ["ADMIN_E2E"]

[http]
bind = "{http_address}"

[[http_post]]
url = "http://{post_address}/"
timeout_ms = 2000

[limits]
max_body_bytes = 1048576
max_ws_bytes = 1048576
queue_capacity = 64
rate_limit_ms = 10
"#,
        storage = storage.display().to_string().replace('\\', "\\\\"),
        mapping_file = mapping_file.display().to_string().replace('\\', "\\\\"),
    );
    std::fs::write(&config_path, &config).unwrap();

    let endpoints = Endpoints {
        api_base: Some(qq.base.clone()),
        token_url: Some(format!("{}/token", qq.base)),
    };
    let http = Client::new();
    let api_url = format!("http://{http_address}");

    // First run: register group and member mappings via chat command
    let cancel = CancellationToken::new();
    let app_task = tokio::spawn(app::run_until(
        config_path.clone(),
        endpoints.clone(),
        cancel.clone(),
    ));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if http
            .get(format!("{api_url}/get_version_info"))
            .query(&[("access_token", "OB11TOKEN")])
            .send()
            .await
            .is_ok_and(|response| response.status() == 200)
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    qq.fake.respond(200, json!({"id": "R1"}));
    qq.fake.respond(200, json!({"id": "R2"}));
    for (event_id, msg_id, content) in [
        ("EV-1", "CMD-1", " /registermapping 778899"),
        ("EV-2", "CMD-2", " /registermapping <@!MEM_E2E> 556677"),
    ] {
        let payload = json!({
            "id": event_id,
            "op": 0,
            "t": "GROUP_AT_MESSAGE_CREATE",
            "d": {
                "id": msg_id,
                "content": content,
                "timestamp": timestamp(),
                "group_openid": "GROUP_E2E",
                "author": {"member_openid": "ADMIN_E2E"}
            }
        })
        .to_string();
        let response = http
            .post(format!("http://{webhook_address}/qq/webhook"))
            .headers(signature(SECRET, payload.as_bytes()))
            .body(payload)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if qq
            .fake
            .requests()
            .iter()
            .filter(|request| request.path.ends_with("/messages"))
            .count()
            >= 2
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), app_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    // Delete SQLite database and restart: custom mappings must reload from mappings.toml
    let _ = std::fs::remove_file(&storage);
    let _ = std::fs::remove_file(storage.with_extension("sqlite-wal"));
    let _ = std::fs::remove_file(storage.with_extension("sqlite-shm"));

    let cancel = CancellationToken::new();
    let app_task = tokio::spawn(app::run_until(
        config_path.clone(),
        endpoints,
        cancel.clone(),
    ));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if http
            .get(format!("{api_url}/get_version_info"))
            .query(&[("access_token", "OB11TOKEN")])
            .send()
            .await
            .is_ok_and(|response| response.status() == 200)
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let normal = json!({
        "id": "EV-3",
        "op": 0,
        "t": "GROUP_AT_MESSAGE_CREATE",
        "d": {
            "id": "MSG-AFTER-WIPE",
            "content": "hello",
            "timestamp": timestamp(),
            "group_openid": "GROUP_E2E",
            "author": {"member_openid": "MEM_E2E"}
        }
    })
    .to_string();
    let response = http
        .post(format!("http://{webhook_address}/qq/webhook"))
        .headers(signature(SECRET, normal.as_bytes()))
        .body(normal)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    let delivered = wait_for_post_event(&post_receiver, "MSG-AFTER-WIPE").await;
    assert_eq!(delivered["group_id"], 778899);
    assert_eq!(delivered["user_id"], 556677);

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), app_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    post_task.abort();
    let _ = std::fs::remove_dir_all(dir);
}
