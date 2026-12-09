use qbridge::{
    config::Config,
    logging::Logging,
    web::{RuntimeState, WebState, router},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::mpsc};

#[tokio::test]
async fn web_changes_log_level_without_restarting_and_reads_recent_logs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("qbridge.toml");
    let log_dir = dir.path().join("logs");
    let config = Config::parse(&format!(
        "self_id = 1\n[qq]\napp_id = '1'\nsecret = 'test'\n[logging.file]\nenabled = false\ndirectory = '{}'\n",
        log_dir.display()
    ))
    .unwrap();
    config.save(&path).unwrap();

    let (logging, subscriber) = Logging::new();
    logging.configure(&config.logging).unwrap();
    let emit = || tracing::debug!(target: "qbridge::test", "test debug entry");
    tracing::dispatcher::with_default(&subscriber, emit);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/logs", listener.local_addr().unwrap());
    let (reload, mut reload_rx) = mpsc::channel(1);
    let state = WebState::new(
        path.clone(),
        listener.local_addr().unwrap(),
        "test-password".into(),
        false,
        false,
        RuntimeState::Setup { last_error: None },
        reload,
    )
    .with_logging(logging);
    let server = tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    let client = reqwest::Client::new();
    assert_eq!(client.get(&url).send().await.unwrap().status(), 401);
    let recent = || async {
        client
            .get(&url)
            .bearer_auth("test-password")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    let before = recent().await;
    assert_eq!(before["level"], "info");
    assert_eq!(before["lines"], json!([]));
    client
        .put(format!("{url}/level"))
        .bearer_auth("test-password")
        .json(&json!({"level": "debug"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    tracing::dispatcher::with_default(&subscriber, emit);
    let after = recent().await;
    assert_eq!(after["level"], "debug");
    assert_eq!(after["lines"].as_array().unwrap().len(), 1);
    let line = after["lines"][0].as_str().unwrap();
    assert!(line.contains("test debug entry"));
    assert_local_timestamp(line);
    assert!(std::fs::read_to_string(&path).unwrap().contains("debug"));
    assert_eq!(reload_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    let long = "日志".repeat(1000);
    tracing::dispatcher::with_default(&subscriber, || {
        tracing::debug!(target: "qbridge::test", "{long}");
    });
    let after = recent().await;
    assert!(after["lines"][1].as_str().unwrap().ends_with(&long));
    assert!(!Config::load(&path).unwrap().logging.file.enabled);
    assert!(!log_dir.exists());
    server.abort();
}

#[test]
fn writes_file_logs_with_rotation_and_retention() {
    let dir = tempfile::tempdir().unwrap();
    for hour in ["00", "01", "02"] {
        let old = dir.path().join(format!("qbridge.2000-01-01-{hour}.log"));
        std::fs::write(old, "old log").unwrap();
    }
    let config = Config::parse(&format!(
        "self_id = 1\n[qq]\napp_id = '1'\nsecret = 'test'\n[logging]\nlevel = 'info'\n[logging.file]\ndirectory = '{}'\nrotation = 'hourly'\nmax_files = 2\n",
        dir.path().display()
    )).unwrap();
    let (logging, subscriber) = Logging::new();
    logging.configure(&config.logging).unwrap();
    tracing::dispatcher::with_default(&subscriber, || {
        tracing::info!(target: "qbridge::test", "expected file entry");
    });
    drop(logging);
    let mut files: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    assert_eq!(files.len(), 2);
    let log = std::fs::read_to_string(files.last().unwrap()).unwrap();
    assert!(log.contains("expected file entry"));
    assert!(!log.contains('\x1b'));
    assert_local_timestamp(&log);
}

#[test]
fn logging_layer_globally_redacts_unfiltered_base64_in_file_logs() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::parse(&format!(
        "self_id = 1\n[qq]\napp_id = '1'\nsecret = 'test'\n[logging]\nlevel = 'info'\n[logging.file]\ndirectory = '{}'\nrotation = 'hourly'\nmax_files = 2\n",
        dir.path().display()
    ))
    .unwrap();
    let (logging, subscriber) = Logging::new();
    logging.configure(&config.logging).unwrap();

    let line = "QUJD".repeat(19);
    let multiline = format!("{line}\n{line}\n{line}==");
    let expected = format!("{}{}… [Base64: 230 characters]", line, &line[..52]);
    let raw_field = "QUJD".repeat(100);
    let expected_field = format!("{}… [Base64: 400 characters]", "QUJD".repeat(32));

    tracing::dispatcher::with_default(&subscriber, || {
        tracing::info!(
            target: "qbridge::test",
            debug_uri = format!("base64://{multiline}"),
            display_uri = %format!("base64://{multiline}"),
            file_data = %raw_field,
            "unredacted base64 fallback"
        );
    });
    drop(logging);

    let mut files: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    let log = std::fs::read_to_string(files.last().unwrap()).unwrap();
    assert_eq!(
        log.matches(&format!("base64://{expected}")).count(),
        2,
        "log was: {log}"
    );
    assert!(log.contains(&expected_field), "log was: {log}");
    assert!(!log.contains(&raw_field), "raw base64 leaked into file log");
}

fn assert_local_timestamp(line: &str) {
    let (timestamp, _) = line.split_at(19);
    let parsed = chrono::NaiveDateTime::parse_from_str(timestamp, "%Y-%m-%d %H:%M:%S").unwrap();
    assert_eq!(parsed.format("%Y-%m-%d %H:%M:%S").to_string(), timestamp);
    assert_eq!(line.as_bytes()[19], b' ');
}
