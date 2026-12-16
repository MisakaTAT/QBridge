mod common;

use common::{StubHandler, hub_options, memory_store, sample_event, service, start_http};
use qbridge::{
    error::ActionError,
    server::{Hub, PostTargetConfig, reverse, session::Role},
    store::{Error, IdentityKind, Store},
};
use qbridge_ob11::Call;
use qbridge_qq::{Envelope, gateway::SessionStore};
use serde_json::json;
use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Logs {
    fn capture(&self) -> tracing::subscriber::DefaultGuard {
        self.capture_at(tracing::Level::WARN)
    }

    fn capture_at(&self, level: tracing::Level) -> tracing::subscriber::DefaultGuard {
        let writer = self.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(level)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::set_default(subscriber)
    }
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

#[test]
fn storage_action_preserves_its_cause() {
    let error = ActionError::from(Error::SchemaVersion(123));
    assert_eq!(error.reason(), "STORAGE_ERROR");
    assert!(error.message().contains("123"), "{}", error.message());
}

#[tokio::test]
async fn warns_once_for_dropped_faces_and_keeps_raw_parse_warnings_separate() {
    let service = service().await;
    let store = memory_store();
    let user = store
        .identities()
        .identity(IdentityKind::User, "USER")
        .await
        .unwrap();
    let bridge = service.bridge(store);
    let send = |message: &str| {
        let params = json!({"user_id":user, "message":message, "active":true});
        let call = Call::parse("send_private_msg", params.as_object().unwrap().clone()).unwrap();
        bridge.execute(call.action)
    };
    let logs = Logs::default();
    let _capture = logs.capture();
    let face = r#"[CQ:face,id=212,raw={"faceText":"/托腮"}]"#;

    service.fake.respond(200, json!({"id":"NAMED"}));
    send(face).await.unwrap();
    assert!(logs.text().is_empty());

    service.fake.respond(200, json!({"id":"MIXED"}));
    send(&format!("{face}[CQ:face,id=1][CQ:face,id=2,raw=broken]"))
        .await
        .unwrap();
    let log = logs.text();
    assert_eq!(
        log.lines()
            .filter(|line| line.contains("dropped_faces=2"))
            .count(),
        1
    );
    assert_eq!(
        log.lines()
            .filter(|line| line.contains("qbridge_ob11::message"))
            .count(),
        1
    );
}

#[tokio::test]
async fn checkpoint_and_skipped_event_report_the_sqlite_error_without_row_content() {
    let file = std::env::temp_dir().join(format!("qbridge-diag-{}.sqlite", std::process::id()));
    drop(Store::open(&file, "app").unwrap());
    let db = rusqlite::Connection::open(&file).unwrap();
    db.execute_batch("INSERT INTO gateway_session VALUES (0,'private-session',-1,1,1)")
        .unwrap();
    db.execute_batch("CREATE TRIGGER deny_message BEFORE INSERT ON message WHEN NEW.source_type=0 BEGIN SELECT RAISE(ABORT, 'private-content'); END").unwrap();
    db.execute_batch("CREATE TRIGGER deny_clear BEFORE DELETE ON gateway_session BEGIN SELECT RAISE(ABORT, 'private-content'); END").unwrap();
    drop(db);
    let store = Store::open(&file, "app").unwrap();
    let corrupt = SessionStore::load(&store, 0).await;
    let overflow = qbridge_qq::Session {
        session_id: "session".into(),
        seq: u64::MAX,
        intents: 1,
        shard_count: 1,
    };
    assert!(SessionStore::save(&store, 1, &overflow).await.is_err());
    let checkpoint = SessionStore::clear(&store, 0)
        .await
        .unwrap_err()
        .to_string();
    let recorder = Logs::default();
    let _capture = recorder.capture();
    let bridge = service().await.bridge(store);
    let event = Envelope::parse(
        None,
        "C2C_MESSAGE_CREATE",
        json!({
            "id": "m", "timestamp": "1000", "content": " text", "author": {"user_openid": "USER"},
            "message_scene": {"ext": ["ref_msg_idx=REFIDX_A"]},
            "msg_elements": [{"msg_idx": "REFIDX_A", "attachments": [
                {"content_type": "image/png", "url": "https://example.com/quote.png"},
            ]}],
        }),
    );
    assert!(bridge.translate(event).await.is_none());
    let log = recorder.text();
    drop(bridge);
    let db = rusqlite::Connection::open(&file).unwrap();
    let rows: (i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM message), (SELECT count(*) FROM message_image)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(rows, (0, 0));
    drop(db);
    std::fs::remove_file(file).unwrap();
    assert!(corrupt.is_err(), "corrupt session was treated as missing");
    assert!(checkpoint.contains("1811"), "{checkpoint}");
    assert!(
        log.contains("cannot cache") && log.contains("1811"),
        "{log}"
    );
    assert!(!log.contains("private-content"));
}

#[tokio::test]
async fn transport_warnings_include_the_actual_http_status() {
    let logs = Logs::default();
    let _capture = logs.capture();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let app = axum::Router::new()
            .fallback(|| async { (axum::http::StatusCode::FORBIDDEN, "private-content") });
        axum::serve(listener, app).await.unwrap();
    });
    let mut options = hub_options();
    options.http_posts.push(PostTargetConfig {
        url: format!("http://{addr}/private-path").parse().unwrap(),
        secret: None,
        timeout: Duration::from_secs(1),
    });
    let hub = Hub::new(Arc::new(StubHandler::new(1)), options);
    let task = reverse::spawn(
        hub.clone(),
        reverse::ReverseConfig {
            url: format!("ws://{addr}/private-path").parse().unwrap(),
            role: Role::Api,
            reconnect: Duration::from_secs(60),
        },
    );
    hub.publish(sample_event());
    tokio::time::timeout(Duration::from_secs(15), async {
        while !logs.text().contains("was dropped") {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    hub.shutdown();
    task.await.unwrap();
    server.abort();
    let text = logs.text();
    for message in [
        "reverse WebSocket connection failed",
        "HTTP POST delivery failed and was dropped",
    ] {
        assert!(
            text.lines()
                .any(|line| line.contains(message) && line.contains("403")),
            "{text}"
        );
    }
    assert!(!text.contains("private-"));
}

#[tokio::test]
async fn http_action_logs_include_only_supplied_numeric_ids() {
    let logs = Logs::default();
    let _capture = logs.capture_at(tracing::Level::INFO);
    let hub = Hub::new(Arc::new(StubHandler::new(1)), hub_options());
    let server = start_http(hub.clone()).await;
    let client = reqwest::Client::new();
    for (name, params) in [
        (
            "send_msg",
            json!({"group_id":"9007199254740993", "user_id":42, "message":"private-content"}),
        ),
        (
            "send_private_msg",
            json!({"user_id":"43", "message":"private-content"}),
        ),
        ("get_status", json!({})),
        (
            "get_group_member_info",
            json!({"group_id":44, "user_id":"private-content"}),
        ),
    ] {
        client
            .post(format!("http://{}/{name}", server.addr))
            .json(&params)
            .send()
            .await
            .unwrap();
    }
    hub.shutdown();
    let text = logs.text();
    let mut completed = text
        .lines()
        .filter(|line| line.contains("OB11 action completed"));
    let group = completed.next().unwrap();
    assert!(group.contains("user_id=42"), "{text}");
    assert!(group.contains("group_id=9007199254740993"), "{text}");
    let private = completed.next().unwrap();
    assert!(private.contains("user_id=43"), "{text}");
    assert!(!private.contains("group_id="), "{text}");
    let status = completed.next().unwrap();
    assert!(!status.contains("user_id="), "{text}");
    assert!(!status.contains("group_id="), "{text}");
    let rejected = text
        .lines()
        .find(|line| line.contains("OB11 inbound request rejected"))
        .unwrap();
    assert!(rejected.contains("group_id=44"), "{text}");
    assert!(!rejected.contains("user_id="), "{text}");
    assert!(!text.contains("private-content"), "{text}");
}

struct Rejected;

#[async_trait::async_trait]
impl qbridge::server::Handler for Rejected {
    fn self_id(&self) -> i64 {
        1
    }
    async fn call(
        &self,
        _: qbridge_ob11::Call,
        _: qbridge::server::CallContext,
    ) -> Result<qbridge::server::ActionOutcome, ActionError> {
        Err(ActionError::from(qbridge_qq::Error::Api {
            http_status: 403,
            code: Some(11253),
            message: "permission denied for this action".into(),
            trace_id: Some("action-123".into()),
        }))
    }
}

#[tokio::test]
async fn async_action_failure_is_diagnosable_in_warn() {
    let logs = Logs::default();
    let _capture = logs.capture();
    let hub = Hub::new(Arc::new(Rejected), hub_options());
    let params = json!({"group_id":12345,"message":"private-content"});
    let call = Call::parse("send_group_msg_async", params.as_object().unwrap().clone()).unwrap();
    let response = hub.dispatch(call).await;
    assert_eq!(response.status, qbridge_ob11::response::Status::Async);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !logs.text().contains("OB11 action failed") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    hub.shutdown();
    let text = logs.text();
    assert!(text.contains("group_id=12345"), "{text}");
    assert!(!text.contains("user_id="), "{text}");
    assert!(!text.contains("private-content"), "{text}");
    assert!(text.contains("403") && text.contains("11253"), "{text}");
    assert!(
        text.contains("permission denied for this action") && text.contains("action-123"),
        "{text}"
    );
}

#[tokio::test]
async fn writing_to_a_closing_websocket_reports_the_protocol_error() {
    let logs = Logs::default();
    let _capture = logs.capture();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(socket).await.unwrap()
    });
    let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .unwrap();
    let _peer = peer.await.unwrap();
    let mut ws = qbridge::server::ws::Ws::Reverse(Box::new(socket));
    ws.close().await;
    assert!(!ws.send_text("private-content").await);
    let text = logs.text();
    assert!(
        text.contains("WebSocket write failed") && text.to_lowercase().contains("closing"),
        "{text}"
    );
    assert!(!text.contains("private-content"));
}

#[tokio::test]
async fn changing_mapping_leaves_corrupt_cached_message_untouched() {
    use qbridge::store::IdentityKind;
    let path = std::env::temp_dir().join(format!(
        "qbridge-migration-diag-{}.sqlite",
        std::process::id()
    ));
    let store = Store::open(&path, "app").unwrap();
    store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let id = store
        .messages()
        .save_outbound(
            &common::group_peer("GROUP"),
            "official",
            1,
            10,
            &json!([]),
            None,
        )
        .await
        .unwrap();
    drop(store);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute(
        "UPDATE message SET onebot_content='broken' WHERE id=?1",
        [id],
    )
    .unwrap();
    drop(db);
    let store = Store::open(&path, "app").unwrap();
    store
        .identities()
        .register_custom_mapping(IdentityKind::Group, "GROUP", 999, None, 1)
        .await
        .unwrap();
    let current = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let error = store
        .messages()
        .message(id, 1)
        .await
        .unwrap_err()
        .to_string();
    drop(store);
    std::fs::remove_file(path).unwrap();
    assert!(
        error.contains("expected value at line 1 column 1"),
        "{error}"
    );
    assert_eq!(current, 999);
}

#[test]
fn mapping_parse_error_never_includes_source_lines_in_display() {
    let path =
        std::env::temp_dir().join(format!("qbridge-mapping-diag-{}.toml", std::process::id()));
    std::fs::write(&path, "[users]\nPRIVATE_OPENID='private-value'\n").unwrap();
    let error = qbridge::store::CustomMappings::load(&path, 1)
        .unwrap_err()
        .to_string();
    std::fs::remove_file(path).unwrap();
    assert!(
        error.contains("TOML")
            && error.contains("expected i64")
            && !error.contains("PRIVATE_OPENID")
            && !error.contains("private-value"),
        "{error}"
    );
}

#[tokio::test]
async fn checkpoint_propagates_sqlites_missing_table_message() {
    let file =
        std::env::temp_dir().join(format!("qbridge-schema-diag-{}.sqlite", std::process::id()));
    drop(Store::open(&file, "app").unwrap());
    rusqlite::Connection::open(&file)
        .unwrap()
        .execute_batch("DROP TABLE gateway_session")
        .unwrap();
    let store = Store::open(&file, "app").unwrap();
    let error = SessionStore::load(&store, 0).await.unwrap_err().to_string();
    drop(store);
    std::fs::remove_file(file).unwrap();
    assert!(error.contains("no such table: gateway_session"), "{error}");
}
