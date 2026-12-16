use axum::{
    Json, Router,
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt};
use qbridge::app::{self, CustomEndpoints};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Semaphore, mpsc},
    time::timeout,
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
use tokio_util::sync::CancellationToken;

const DEADLINE: Duration = Duration::from_secs(3);
type Socket = WebSocketStream<TcpStream>;

async fn handshake(listener: &TcpListener) -> (Socket, Value) {
    let (tcp, _) = timeout(DEADLINE, listener.accept()).await.unwrap().unwrap();
    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
    send(&mut ws, json!({"op":10,"d":{"heartbeat_interval":60000}})).await;
    let message = timeout(DEADLINE, ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let auth = serde_json::from_str(message.to_text().unwrap()).unwrap();
    (ws, auth)
}

async fn send(ws: &mut Socket, value: Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

fn group(seq: u64, peer: &str, content: &str) -> Value {
    json!({"op":0,"s":seq,"t":"GROUP_AT_MESSAGE_CREATE","d":{
        "id":format!("msg-{seq}"),"group_openid":peer,"content":content,
        "timestamp":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
        "author":{"member_openid":"MEMBER"}
    }})
}

fn checkpoint(db: &rusqlite::Connection) -> Option<i64> {
    use rusqlite::OptionalExtension;
    db.query_row(
        "SELECT seq FROM gateway_session WHERE shard_id = 0",
        [],
        |row| row.get(0),
    )
    .optional()
    .unwrap()
}

async fn wait_checkpoint(db: &rusqlite::Connection, seq: i64) {
    timeout(DEADLINE, async {
        while checkpoint(db) != Some(seq) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn failed_delivery_write_blocks_checkpoint_and_retries_in_order() {
    use qbridge::config::{Config, HttpConfig, HttpPostConfig, Secret};

    let gateway = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", gateway.local_addr().unwrap());
    let (sender, mut received) = mpsc::unbounded_channel();
    let permits = Arc::new(Semaphore::new(0));
    let hold = permits.clone();
    let router = Router::new()
        .route(
            "/gateway/bot",
            get(move || async move { Json(json!({"url":url,"shards":1})) }),
        )
        .route(
            "/token",
            post(|| async { Json(json!({"access_token":"test","expires_in":7200})) }),
        )
        .route(
            "/events",
            post(move |Json(body): Json<Value>| async move {
                if body["post_type"] == "message" {
                    sender.send(body["raw_message"].clone()).unwrap();
                    if body["raw_message"] == "first" {
                        hold.acquire().await.unwrap().forget();
                    }
                } else if body["post_type"] == "notice" {
                    sender.send(body["notice_type"].clone()).unwrap();
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let api = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let mut config = Config::starter_template(api);
    config.web.as_mut().unwrap().enabled = false;
    config.qq.app_id = "1234".into();
    config.qq.secret = Secret::Literal("test".into());
    config.heartbeat_ms = 0;
    config.storage.path = dir.path().join("gateway.sqlite");
    config.identity.mapping_file = dir.path().join("mappings.toml");
    config.http = Some(HttpConfig { bind: api });
    config.http_post.push(HttpPostConfig {
        url: format!("http://{addr}/events"),
        secret: None,
        timeout_ms: 10000,
    });
    let path = dir.path().join("test.toml");
    config.save(&path).unwrap();
    let stop = CancellationToken::new();
    let task = tokio::spawn(app::run_until(
        path,
        Some(CustomEndpoints {
            api_base: format!("http://{addr}"),
            token_url: format!("http://{addr}/token"),
        }),
        stop.clone(),
    ));
    let (mut socket, _) = handshake(&gateway).await;
    send(
        &mut socket,
        json!({"op":0,"s":1,"t":"READY","d":{"session_id":"session"}}),
    )
    .await;
    let db = rusqlite::Connection::open(&config.storage.path).unwrap();
    wait_checkpoint(&db, 1).await;
    db.execute_batch(
        "CREATE TRIGGER refuse BEFORE INSERT ON message_destination
        BEGIN SELECT RAISE(ABORT,'delivery unavailable'); END;",
    )
    .unwrap();
    send(&mut socket, group(2, "A", "first")).await;
    send(&mut socket, group(3, "A", "second")).await;
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert_eq!(checkpoint(&db), Some(1));
    db.execute_batch("DROP TRIGGER refuse").unwrap();
    wait_checkpoint(&db, 3).await;
    assert_eq!(
        timeout(DEADLINE, received.recv()).await.unwrap().unwrap(),
        "first"
    );
    send(
        &mut socket,
        json!({"op":0,"s":4,"t":"FRIEND_ADD","d":{
            "openid":"FRIEND", "timestamp":"2026-01-01T00:00:00Z"
        }}),
    )
    .await;
    for seq in 5..=14 {
        send(&mut socket, group(seq, "A", &format!("msg{seq}"))).await;
    }
    let mut expired = group(15, "A", "expired");
    expired["d"]["timestamp"] = json!(expired["d"]["timestamp"].as_i64().unwrap() - 172800);
    send(&mut socket, expired).await;
    wait_checkpoint(&db, 15).await;
    db.execute("UPDATE message_delivery SET enqueued_at=unixepoch()-10", [])
        .unwrap();
    let status: Value = reqwest::get(format!("http://{api}/get_status"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let post = &status["data"]["event_delivery"]["http_post"];
    assert_eq!(post["queued"], 1);
    assert_eq!(post["persistent_pending"], 12);
    assert!(post["oldest_wait_secs"].as_u64().unwrap() >= 10);
    assert_eq!(post["targets"][0]["persistent_pending"], 12);
    permits.add_permits(1);
    let mut next = vec![
        timeout(DEADLINE, received.recv()).await.unwrap().unwrap(),
        timeout(DEADLINE, received.recv()).await.unwrap().unwrap(),
    ];
    let notice = next
        .iter()
        .position(|value| value == "friend_add")
        .expect("notice delayed beyond first batch");
    next.remove(notice);
    assert_eq!(next, ["second"]);
    for seq in 5..=14 {
        assert_eq!(
            timeout(DEADLINE, received.recv()).await.unwrap().unwrap(),
            format!("msg{seq}")
        );
    }
    assert!(
        timeout(Duration::from_millis(150), received.recv())
            .await
            .is_err()
    );
    let mut invalid = group(16, "A", "invalid");
    invalid["d"]["timestamp"] = json!("not a time");
    send(&mut socket, invalid).await;
    wait_checkpoint(&db, 16).await;
    db.execute_batch(
        "CREATE TRIGGER refuse BEFORE INSERT ON message_destination
        BEGIN SELECT RAISE(ABORT,'delivery unavailable'); END;",
    )
    .unwrap();
    send(&mut socket, group(17, "A", "failed")).await;
    send(&mut socket, group(18, "B", "after failure")).await;
    let outcome = timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(outcome.unwrap_err().to_string().contains("cannot cache"));
    assert_eq!(checkpoint(&db), Some(16));
    server.abort();
}

#[tokio::test]
async fn slow_command_preserves_peer_order_and_contiguous_resume_checkpoint() {
    let gateway_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_url = format!("ws://{}", gateway_listener.local_addr().unwrap());
    let (out_tx, mut out_rx) = mpsc::channel(16);
    let (reply_tx, mut reply_rx) = mpsc::channel(16);
    let permits = Arc::new(Semaphore::new(0));
    let qq = Router::new()
        .route(
            "/gateway/bot",
            get(move || async move { Json(json!({"url":gateway_url,"shards":1})) }),
        )
        .route(
            "/token",
            post(|| async { Json(json!({"access_token":"test","expires_in":7200})) }),
        )
        .route(
            "/v2/groups/{id}/messages",
            post({
                let permits = permits.clone();
                move |Json(body): Json<Value>| async move {
                    reply_tx.send(body).await.unwrap();
                    permits.acquire().await.unwrap().forget();
                    Json(json!({"id":"reply"}))
                }
            }),
        )
        .route(
            "/events",
            post(move |Json(body): Json<Value>| async move {
                if body["post_type"] == "message" {
                    out_tx.send(body).await.unwrap();
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, qq).await.unwrap() });
    let dir = std::env::temp_dir().join(format!(
        "qbridge-pump-{}-{}",
        std::process::id(),
        addr.port()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let web_bind = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let config = dir.join("test.toml");
    let db = dir.join("test.sqlite");
    std::fs::write(
        &config,
        format!(
            r#"
self_id = 10000
heartbeat_ms = 0
[qq]
app_id = "1234"
secret = "test"
source = "gateway"
[storage]
path = {db:?}
[identity]
mapping_file = {mappings:?}
[identity.commands]
register_mapping = true
get_openid = true
allow_self_mapping = true
[[http_post]]
url = "http://{addr}/events"
[web]
enabled = true
bind = "{web_bind}"
token = "test-web"
[limits]
queue_capacity = 4
"#,
            mappings = dir.join("mappings.toml")
        ),
    )
    .unwrap();
    let stop = CancellationToken::new();
    let task = tokio::spawn(app::run_until(
        config,
        Some(CustomEndpoints {
            api_base: format!("http://{addr}"),
            token_url: format!("http://{addr}/token"),
        }),
        stop.clone(),
    ));
    let (mut ws, auth) = handshake(&gateway_listener).await;
    assert_eq!(auth["op"], 2);
    send(
        &mut ws,
        json!({"op":0,"s":1,"t":"READY","d":{"session_id":"session","user":{"id":"BOT"}}}),
    )
    .await;
    send(&mut ws, group(2, "A", "/registermapping me 54321")).await;
    assert_eq!(
        timeout(DEADLINE, reply_rx.recv()).await.unwrap().unwrap()["msg_id"],
        "msg-2"
    );
    let mut earlier = group(3, "A", "same group");
    earlier["d"]["timestamp"] = json!(earlier["d"]["timestamp"].as_i64().unwrap() - 20);
    earlier["d"]["author"]["nickname"] = json!("Earlier");
    let mut later = group(4, "B", "<@BOT> <@BOT_FLAG> other group");
    later["id"] = json!("gateway-event-4");
    later["d"]["author"]["nickname"] = json!("Latest");
    later["d"]["mentions"] = json!([{"member_openid":"BOT_FLAG","is_you":true}]);
    later["d"]["future_field"] = json!([true, null, {"number":42}]);
    let raw_group_message = later["d"].clone();
    send(&mut ws, earlier).await;
    let other_started = std::time::Instant::now();
    send(&mut ws, later).await;
    let other = timeout(DEADLINE, out_rx.recv())
        .await
        .expect("other group waited for the held QQ reply")
        .unwrap();
    eprintln!(
        "other group delivered with QQ reply held: {:?}",
        other_started.elapsed()
    );
    assert_eq!(
        other["raw_message"],
        "[CQ:at,qq=10000] [CQ:at,qq=10000] other group"
    );
    assert_eq!(other["user_id"], 54321);
    assert!(other["qq"]["data"]["mentions"][0].get("is_you").is_none());
    send(&mut ws, group(5, "C", "last in window")).await;
    assert_eq!(
        timeout(DEADLINE, out_rx.recv()).await.unwrap().unwrap()["raw_message"],
        "last in window"
    );
    send(&mut ws, group(6, "D", "after window")).await;
    send(&mut ws, json!({"op":7})).await;
    let (mut ws, resume) = handshake(&gateway_listener).await;
    assert_eq!(resume["op"], 6);
    assert_eq!(resume["d"]["seq"], 6);
    assert!(
        out_rx.try_recv().is_err(),
        "the unconfirmed window exceeded queue_capacity"
    );
    send(&mut ws, json!({"op":0,"s":7,"t":"RESUMED","d":{}})).await;
    reqwest::Client::new()
        .post(format!("http://{web_bind}/api/mappings"))
        .bearer_auth("test-web")
        .json(&json!({"kind":"group","openid":"A","id":87654}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    permits.add_permits(1);
    let mut released = Vec::new();
    for _ in 0..2 {
        let event = timeout(DEADLINE, out_rx.recv()).await.unwrap().unwrap();
        if event["raw_message"] == "same group" {
            assert_eq!(
                event["group_id"], 87654,
                "the delayed message used a stale group mapping"
            );
        }
        released.push(event["raw_message"].as_str().unwrap().to_owned());
    }
    released.sort();
    assert_eq!(released, ["after window", "same group"]);
    send(&mut ws, group(8, "A", "/getopenid me")).await;
    assert_eq!(
        timeout(DEADLINE, reply_rx.recv()).await.unwrap().unwrap()["msg_id"],
        "msg-8"
    );
    send(&mut ws, group(9, "A", "still waiting at stop")).await;
    send(&mut ws, group(10, "B", "before stop")).await;
    assert_eq!(
        timeout(DEADLINE, out_rx.recv()).await.unwrap().unwrap()["raw_message"],
        "before stop"
    );
    stop.cancel();
    timeout(DEADLINE, task).await.unwrap().unwrap().unwrap();
    let store =
        rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    assert_eq!(checkpoint(&store).unwrap(), 7);
    let (raw, event_type, event_id, bot_id, author): (String, String, String, String, String) = store.query_row(
        "SELECT content,event_type,event_id,bot_mention_id,user_openid FROM message
         WHERE type='group' AND group_openid='B' AND official_id='msg-4' AND onebot_content IS NULL",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    ).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&raw).unwrap(),
        raw_group_message
    );
    assert_eq!(event_type, "GROUP_AT_MESSAGE_CREATE");
    assert_eq!(event_id, "gateway-event-4");
    assert_eq!(bot_id, "BOT");
    assert_eq!(author, "MEMBER");
    let nickname: String = store
        .query_row(
            "SELECT p.nickname FROM group_profile_cache p JOIN user_mapping u ON p.user_openid=u.openid
             WHERE p.group_openid='B' AND u.onebot_id=54321",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        nickname, "Latest",
        "a message from another group overwrote the group's profile"
    );
    let already_cached: bool = store
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM message WHERE official_id = 'msg-9')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !already_cached,
        "an unpublished message must remain eligible for replay"
    );
    server.abort();
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}
