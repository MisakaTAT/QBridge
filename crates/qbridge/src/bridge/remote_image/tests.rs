use super::*;
use axum::{
    Router,
    body::{Body, Bytes},
    response::Redirect,
    routing::get,
};
use futures_util::stream;

#[tokio::test]
async fn enforces_download_bounds_and_removes_the_temporary_file() {
    let bytes = &include_bytes!("../../../examples/assets/test.png")[..];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/image", get(move || async move { bytes }))
        .route("/bad", get(|| async { "not an image" }))
        .route(
            "/chunks",
            get(move || async move {
                Body::from_stream(stream::iter([
                    Ok::<_, io::Error>(Bytes::from_static(bytes)),
                    Ok(Bytes::from_static(bytes)),
                ]))
            }),
        )
        .route("/redirect", get(|| async { Redirect::temporary("/image") }))
        .route(
            "/local",
            get(|| async { Redirect::temporary("http://127.0.0.1/private") }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = client_builder()
        .resolve("images.test", addr)
        .build()
        .unwrap();
    let base = format!("http://images.test:{}", addr.port());
    let image = download(&client, &format!("{base}/redirect"), bytes.len())
        .await
        .unwrap();
    let path = image.path.to_path_buf();
    assert_eq!(image.dimensions, (64, 64));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    drop(image);
    assert!(!path.exists());
    for (route, limit, reason) in [
        ("chunks", bytes.len(), "upload limit"),
        ("image", 1, "upload limit"),
        ("bad", 100, "dimensions"),
        ("absent", 100, "404"),
        ("local", 100, "public HTTP(S)"),
    ] {
        let result = download(&client, &format!("{base}/{route}"), limit).await;
        assert!(
            matches!(result, Err(ActionError::BadParam(ref e)) if e.contains(reason)),
            "{route}"
        );
    }
    server.abort();
}
