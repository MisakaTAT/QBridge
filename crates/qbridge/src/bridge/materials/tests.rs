use super::*;
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Request},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde_json::{Value, json};
use std::{
    io,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

#[tokio::test]
async fn replaces_only_a_complete_snapshot_and_preserves_known_duplicate_md5s() {
    const REPORTED_EXPIRY: i64 = 1_804_148_626;
    let allow_last_page = Arc::new(AtomicBool::new(false));
    let now = unix_now();
    let app = Router::new().route("/v2/media-images", get({
        let allow_last_page = allow_last_page.clone();
        move |request: Request| {
            let last = request.uri().query() == Some("cursor=next");
            let allow = allow_last_page.load(Ordering::Relaxed);
            async move {
                if last && !allow {
                    return (StatusCode::BAD_GATEWAY, Json(json!({"code": 40035006}))).into_response();
                }
                let (id, expiry, next) = if last {
                    ("unknown", json!(REPORTED_EXPIRY.to_string()), "")
                } else {
                    ("known-a", json!(now + 400), "next")
                };
                let mut images = vec![json!({"image_id": id, "url": format!("qqbot-media://image/v1/{id}"), "expires_at": expiry })];
                if last {
                    images.push(json!({"image_id": "known-b", "url": "qqbot-media://image/v1/known-b", "expires_at": now + 300 }));
                }
                Json(json!({"images": images, "next_cursor": next, "total": "3"})).into_response()
            }
        }
    }));
    let (materials, server) = setup(app).await;
    for (id, ttl) in [("known-a", 30), ("known-b", 40), ("missing", 20)] {
        materials
            .store
            .save_material(material(id, now + ttl), "same".into())
            .await
            .unwrap();
    }
    assert!(materials.refresh_once().await.is_err());
    assert_eq!(
        materials.store.oldest_materials().await.unwrap(),
        ["missing", "known-a", "known-b"]
    );
    allow_last_page.store(true, Ordering::Relaxed);
    materials.refresh().await.unwrap();
    let mut expected = [
        (REPORTED_EXPIRY, "unknown"),
        (now + 300, "known-b"),
        (now + 400, "known-a"),
    ];
    expected.sort_unstable();
    assert_eq!(
        materials.store.oldest_materials().await.unwrap(),
        expected.map(|(_, id)| id)
    );
    assert_eq!(
        materials
            .store
            .material_url("same", now)
            .await
            .unwrap()
            .unwrap(),
        "qqbot-media://image/v1/known-a"
    );
    materials
        .used(vec!["qqbot-media://image/v1/known-b".into()])
        .await;
    assert_eq!(
        materials
            .store
            .material_url("same", now)
            .await
            .unwrap()
            .unwrap(),
        "qqbot-media://image/v1/known-b"
    );
    server.abort();
}

#[tokio::test]
async fn shares_full_library_cleanup_batches_and_retries_only_network_deletes() {
    let deletes = Arc::new(Mutex::new(BTreeMap::<String, usize>::new()));
    let prepare = Arc::new(tokio::sync::Barrier::new(2));
    let app = Router::new()
        .route(
            "/v2/media-images/prepare",
            post(move || {
                let prepare = prepare.clone();
                async move {
                    prepare.wait().await;
                    (StatusCode::BAD_REQUEST, Json(json!({"code": 40035007})))
                }
            }),
        )
        .route(
            "/v2/media-images/{id}/delete",
            delete({
                let deletes = deletes.clone();
                move |Path(id): Path<String>| {
                    let attempt = {
                        let mut deletes = deletes.lock().unwrap();
                        let attempt = deletes.entry(id.clone()).or_default();
                        *attempt += 1;
                        *attempt
                    };
                    async move {
                        if id == "00" && attempt <= 2 {
                            return Response::new(Body::from_stream(futures_util::stream::once(
                                async {
                                    tokio::time::sleep(Duration::from_millis(5)).await;
                                    Err::<Bytes, _>(io::Error::other("interrupted response"))
                                },
                            )));
                        }
                        if id == "01" {
                            return (StatusCode::NOT_FOUND, Json(json!({"code": 40035008})))
                                .into_response();
                        }
                        StatusCode::NO_CONTENT.into_response()
                    }
                }
            }),
        );
    let (materials, server) = setup(app).await;
    let images = (0..32)
        .map(|n| {
            let id = format!("{n:02}");
            (id.clone(), material(&id, n + 1))
        })
        .collect();
    materials.store.sync_materials(images).await.unwrap();
    let first = ImageBytes::new(Bytes::from_static(b"first"));
    let second = ImageBytes::new(Bytes::from_static(b"second"));
    let (a, b) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            materials.upload_explicit(&first, "a.png"),
            materials.upload_explicit(&second, "b.png")
        )
    })
    .await
    .unwrap();
    for error in [a.unwrap_err(), b.unwrap_err()] {
        assert!(matches!(error, ActionError::Platform(qq) if qq.code() == Some(LIBRARY_FULL)));
    }
    assert_eq!(
        materials.store.oldest_materials().await.unwrap(),
        ["30", "31"]
    );
    let deletes = deletes.lock().unwrap();
    assert_eq!(deletes.len(), 30);
    assert_eq!(deletes["00"], 3);
    assert_eq!(deletes["01"], 1);
    server.abort();
}

#[tokio::test]
async fn keeps_material_records_when_remote_deletion_is_unconfirmed() {
    let app = Router::new().route(
        "/v2/media-images/{id}/delete",
        delete(|Path(id): Path<String>| async move {
            let (status, code) = match id.as_str() {
                "deleted" => return StatusCode::NO_CONTENT.into_response(),
                "missing" => (StatusCode::NOT_FOUND, 40035008),
                "forbidden" => (StatusCode::FORBIDDEN, 11253),
                "timeout" => (StatusCode::REQUEST_TIMEOUT, 123),
                "limited" => (StatusCode::TOO_MANY_REQUESTS, 123),
                "business" => (StatusCode::OK, 123),
                _ => (StatusCode::INTERNAL_SERVER_ERROR, 123),
            };
            (status, Json(json!({"code": code}))).into_response()
        }),
    );
    let (materials, server) = setup(app).await;
    let remaining = ["business", "failed", "forbidden", "limited", "timeout"];
    materials
        .store
        .sync_materials(
            remaining
                .into_iter()
                .chain(["deleted", "missing"])
                .map(|id| (id.to_owned(), material(id, 1)))
                .collect(),
        )
        .await
        .unwrap();
    materials.delete_oldest().await.unwrap();
    assert_eq!(materials.store.oldest_materials().await.unwrap(), remaining);
    server.abort();
}

fn material(id: &str, expires_at: i64) -> MaterialImage {
    MaterialImage {
        image_id: id.into(),
        url: format!("qqbot-media://image/v1/{id}"),
        expires_at,
    }
}

async fn setup(app: Router) -> (Arc<Materials>, tokio::task::JoinHandle<()>) {
    let app = app.route(
        "/token",
        post(|| async { Json::<Value>(json!({"access_token": "test", "expires_in": 7200})) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let qq = Client::with_endpoints("app", "secret", &base, &format!("{base}/token")).unwrap();
    let store = Store::open(std::path::Path::new(":memory:"), "app").unwrap();
    (
        Arc::new(Materials::new(store, Arc::new(qq), ImageTasks::default())),
        server,
    )
}
