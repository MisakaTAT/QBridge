use super::*;
use crate::infra::unix_now;
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Request},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use serde_json::{Value, json};
use std::{
    io,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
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
            .images()
            .save_material(material(id, now + ttl), "same".into())
            .await
            .unwrap();
    }
    assert!(materials.refresh_once().await.is_err());
    assert_eq!(
        materials.store.images().oldest_materials().await.unwrap(),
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
        materials.store.images().oldest_materials().await.unwrap(),
        expected.map(|(_, id)| id)
    );
    assert_eq!(
        materials
            .store
            .images()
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
            .images()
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
    materials
        .store
        .images()
        .sync_materials(images)
        .await
        .unwrap();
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
        materials.store.images().oldest_materials().await.unwrap(),
        ["31"]
    );
    let deletes = deletes.lock().unwrap();
    assert_eq!(deletes.len(), 31);
    assert_eq!(deletes["00"], 3);
    assert_eq!(deletes["01"], 1);
    server.abort();
}

#[tokio::test]
async fn keeps_material_records_when_remote_deletion_is_unconfirmed() {
    let app = Router::new().route(
        "/v2/media-images/{id}/delete",
        delete(|Path(id): Path<String>| async move {
            let (status, body) = match id.as_str() {
                "deleted" => return StatusCode::NO_CONTENT.into_response(),
                "missing" => (StatusCode::NOT_FOUND, Some(json!({"code": 40035008}))),
                "missing_bare" => (StatusCode::NOT_FOUND, None),
                "not_found_other" => (StatusCode::NOT_FOUND, Some(json!({"code": 123}))),
                "timeout" => (StatusCode::REQUEST_TIMEOUT, Some(json!({"code": 123}))),
                "business" => (StatusCode::OK, Some(json!({"code": 123}))),
                _ => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Some(json!({"code": 123})),
                ),
            };
            match body {
                Some(body) => (status, Json(body)).into_response(),
                None => status.into_response(),
            }
        }),
    );
    let (materials, server) = setup(app).await;
    let remaining = ["business", "failed", "not_found_other", "timeout"];
    let order = [
        "deleted",
        "business",
        "failed",
        "not_found_other",
        "missing",
        "missing_bare",
        "timeout",
    ];
    materials
        .store
        .images()
        .sync_materials(
            order
                .into_iter()
                .enumerate()
                .map(|(idx, id)| (id.to_owned(), material(id, (idx + 1) as i64)))
                .collect(),
        )
        .await
        .unwrap();
    materials.delete_oldest().await.unwrap();
    let mut kept = materials.store.images().oldest_materials().await.unwrap();
    kept.sort();
    assert_eq!(kept, remaining);
    server.abort();
}

#[tokio::test]
async fn aborts_cleanup_early_on_systemic_or_all_transient_wave_errors() {
    for (status, code) in [
        (StatusCode::TOO_MANY_REQUESTS, 123),
        (StatusCode::FORBIDDEN, 11253),
        (StatusCode::INTERNAL_SERVER_ERROR, 123),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/v2/media-images/{id}/delete",
            delete({
                let calls = calls.clone();
                move |Path(_id): Path<String>| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async move { (status, Json(json!({"code": code}))).into_response() }
                }
            }),
        );
        let (materials, server) = setup(app).await;
        let images = (0..12)
            .map(|n| {
                let id = format!("{n:02}");
                (id.clone(), material(&id, n + 1))
            })
            .collect();
        materials
            .store
            .images()
            .sync_materials(images)
            .await
            .unwrap();
        materials.delete_oldest().await.unwrap();
        assert_eq!(materials.store.images().material_count().await.unwrap(), 12);
        assert_eq!(calls.load(Ordering::SeqCst), DELETE_CONCURRENCY);
        server.abort();
    }
}

#[tokio::test]
async fn syncs_remote_list_before_full_cleanup_and_frees_ten_real_materials() {
    let deletes = Arc::new(Mutex::new(Vec::<String>::new()));
    let prepare_calls = Arc::new(AtomicUsize::new(0));
    let now = unix_now();
    let app = Router::new()
        .route(
            "/v2/media-images",
            get(move || async move {
                let images: Vec<_> = (0..15)
                    .map(|n| {
                        let id = format!("remote-{n:02}");
                        json!({
                            "image_id": id,
                            "url": format!("qqbot-media://image/v1/{id}"),
                            "expires_at": now + 100 + n as i64
                        })
                    })
                    .collect();
                Json(json!({"images": images, "next_cursor": "", "total": 15}))
            }),
        )
        .route(
            "/v2/media-images/prepare",
            post({
                let prepare_calls = prepare_calls.clone();
                move |request: Request| {
                    let attempt = prepare_calls.fetch_add(1, Ordering::SeqCst);
                    let host = request
                        .headers()
                        .get("host")
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_owned();
                    async move {
                        if attempt == 0 {
                            return (StatusCode::BAD_REQUEST, Json(json!({"code": 40035007})))
                                .into_response();
                        }
                        Json(json!({
                            "upload_id": "up-1",
                            "presigned_url": format!("http://{host}/upload/up-1")
                        }))
                        .into_response()
                    }
                }
            }),
        )
        .route("/upload/up-1", put(|| async { StatusCode::OK }))
        .route(
            "/v2/media-images/complete",
            post(|| async {
                Json(json!({
                    "image_id": "fresh-new",
                    "url": "qqbot-media://image/v1/fresh-new",
                    "ttl": 3600
                }))
            }),
        )
        .route(
            "/v2/media-images/{id}/delete",
            delete({
                let deletes = deletes.clone();
                move |Path(id): Path<String>| {
                    deletes.lock().unwrap().push(id);
                    async { StatusCode::NO_CONTENT }
                }
            }),
        );
    let (materials, server) = setup(app).await;
    // 本地全是被其他端删掉的过期记录
    let stale = (0..20)
        .map(|n| {
            let id = format!("stale-{n:02}");
            (id.clone(), material(&id, n + 1))
        })
        .collect();
    materials
        .store
        .images()
        .sync_materials(stale)
        .await
        .unwrap();

    let image = ImageBytes::new(Bytes::from_static(b"new-image"));
    let uploaded = materials.upload_explicit(&image, "new.png").await.unwrap();
    assert_eq!(uploaded.image_id, "fresh-new");

    let mut deleted = deletes.lock().unwrap().clone();
    deleted.sort();
    let expected_deleted: Vec<String> = (0..10).map(|n| format!("remote-{n:02}")).collect();
    assert_eq!(deleted, expected_deleted);
    assert_eq!(
        materials.store.images().oldest_materials().await.unwrap(),
        [
            "remote-10",
            "remote-11",
            "remote-12",
            "remote-13",
            "remote-14",
            "fresh-new"
        ]
    );
    server.abort();
}

#[tokio::test]
async fn skips_unconfirmed_head_items_and_deletes_concurrently_until_ten_freed() {
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route(
        "/v2/media-images/{id}/delete",
        delete({
            let in_flight = in_flight.clone();
            let max_in_flight = max_in_flight.clone();
            move |Path(id): Path<String>| {
                let in_flight = in_flight.clone();
                let max_in_flight = max_in_flight.clone();
                async move {
                    let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_in_flight.fetch_max(current, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    if id.starts_with("stuck-") {
                        return (StatusCode::OK, Json(json!({"code": 123}))).into_response();
                    }
                    if id.starts_with("gone-") {
                        return (StatusCode::NOT_FOUND, Json(json!({"code": 40035008})))
                            .into_response();
                    }
                    StatusCode::NO_CONTENT.into_response()
                }
            }
        }),
    );
    let (materials, server) = setup(app).await;
    let mut images = BTreeMap::new();
    images.insert("stuck-0".into(), material("stuck-0", 1));
    images.insert("stuck-1".into(), material("stuck-1", 2));
    images.insert("gone-0".into(), material("gone-0", 3));
    images.insert("gone-1".into(), material("gone-1", 4));
    for n in 0..12 {
        let id = format!("ok-{n:02}");
        images.insert(id.clone(), material(&id, 10 + n));
    }
    materials
        .store
        .images()
        .sync_materials(images)
        .await
        .unwrap();

    materials.delete_oldest().await.unwrap();
    let max = max_in_flight.load(Ordering::SeqCst);
    assert!(max > 1 && max <= DELETE_CONCURRENCY, "max_in_flight={max}");
    assert_eq!(
        materials.store.images().oldest_materials().await.unwrap(),
        ["stuck-0", "stuck-1", "ok-10", "ok-11"]
    );
    server.abort();
}

#[tokio::test]
async fn proactively_evicts_oldest_materials_at_high_watermark() {
    let deleted = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(tokio::sync::Notify::new());
    let app = Router::new()
        .route(
            "/v2/media-images/prepare",
            post(|request: Request| {
                let host = request
                    .headers()
                    .get("host")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned();
                async move {
                    Json(json!({
                        "upload_id": "up-hw",
                        "presigned_url": format!("http://{host}/upload/up-hw")
                    }))
                }
            }),
        )
        .route("/upload/up-hw", put(|| async { StatusCode::OK }))
        .route(
            "/v2/media-images/complete",
            post(|| async {
                Json(json!({
                    "image_id": "img-94",
                    "url": "qqbot-media://image/v1/img-94",
                    "ttl": 3600
                }))
            }),
        )
        .route(
            "/v2/media-images/{id}/delete",
            delete({
                let deleted = deleted.clone();
                let done = done.clone();
                move |Path(_id): Path<String>| {
                    let deleted = deleted.clone();
                    let done = done.clone();
                    async move {
                        if deleted.fetch_add(1, Ordering::SeqCst) + 1 == EVICT_BATCH_SIZE {
                            done.notify_one();
                        }
                        StatusCode::NO_CONTENT
                    }
                }
            }),
        );
    let (materials, server) = setup(app).await;
    let images = (0..94)
        .map(|n| {
            let id = format!("img-{n:02}");
            (id.clone(), material(&id, n + 1))
        })
        .collect();
    materials
        .store
        .images()
        .sync_materials(images)
        .await
        .unwrap();

    let image = ImageBytes::new(Bytes::from_static(b"watermark-trigger"));
    materials.upload_explicit(&image, "hw.png").await.unwrap();

    tokio::time::timeout(Duration::from_secs(3), done.notified())
        .await
        .expect("proactive cleanup should delete 10 oldest materials");
    tokio::time::timeout(Duration::from_secs(3), async {
        while materials.proactive_cleanup.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("proactive cleanup task should finish updating local cache");
    assert_eq!(materials.store.images().material_count().await.unwrap(), 85);
    assert_eq!(
        materials.store.images().oldest_materials().await.unwrap()[0],
        "img-10"
    );
    materials.tasks.stop().await;
    server.abort();
}

#[tokio::test]
async fn delete_explicit_removes_local_row_only_when_deleted_or_missing() {
    let app = Router::new().route(
        "/v2/media-images/{id}/delete",
        delete(|Path(id): Path<String>| async move {
            match id.as_str() {
                "missing" => {
                    (StatusCode::NOT_FOUND, Json(json!({"code": 40035008}))).into_response()
                }
                _ => (StatusCode::FORBIDDEN, Json(json!({"code": 11253}))).into_response(),
            }
        }),
    );
    let (materials, server) = setup(app).await;
    let mut images = BTreeMap::new();
    images.insert("missing".into(), material("missing", 1));
    images.insert("forbidden".into(), material("forbidden", 2));
    materials
        .store
        .images()
        .sync_materials(images)
        .await
        .unwrap();

    assert!(materials.delete_explicit("missing").await.is_err());
    assert!(materials.delete_explicit("forbidden").await.is_err());
    assert_eq!(
        materials.store.images().oldest_materials().await.unwrap(),
        ["forbidden"]
    );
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
