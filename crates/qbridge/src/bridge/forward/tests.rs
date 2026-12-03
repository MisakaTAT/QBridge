use super::response_dimensions;
use futures_util::stream;

#[tokio::test]
async fn reads_dimensions_as_soon_as_the_header_arrives() {
    let png = include_bytes!("../../../examples/assets/test.png");
    let chunks = [
        Ok(&png[..64]),
        Err(std::io::Error::other(
            "body was read beyond the image header",
        )),
    ];
    let response = axum::http::Response::new(reqwest::Body::wrap_stream(stream::iter(chunks)));
    assert_eq!(response_dimensions(response.into()).await, Some((64, 64)));
}

#[tokio::test]
async fn keeps_a_complete_header_if_the_stream_ends_between_checks() {
    let png = include_bytes!("../../../examples/assets/test.png");
    let end = (1..=64)
        .find(|&len| super::dimensions(&png[..len]).is_some())
        .unwrap();
    let chunks = [
        Ok(&png[..end - 1]),
        Ok(&png[end - 1..end]),
        Err(std::io::Error::other("connection closed")),
    ];
    let response = axum::http::Response::new(reqwest::Body::wrap_stream(stream::iter(chunks)));
    assert_eq!(response_dimensions(response.into()).await, Some((64, 64)));
}

#[tokio::test]
async fn stops_reading_unknown_size_responses_at_the_probe_limit() {
    let chunk = &[0; 16 * 1024][..];
    let chunks = (0..).map(move |i| {
        assert!(i < 16, "read past the 256 KiB probe limit");
        Ok::<_, std::io::Error>(chunk)
    });
    let response = axum::http::Response::new(reqwest::Body::wrap_stream(stream::iter(chunks)));
    assert_eq!(response_dimensions(response.into()).await, None);
}

#[tokio::test]
async fn slow_images_share_one_budget_and_request_only_the_header() {
    use axum::{Router, http::HeaderMap, routing::get};

    let (headers, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/{image}",
        get(move |request: HeaderMap| async move {
            headers.send(request).unwrap();
            std::future::pending::<()>().await;
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut deadline = None;
    for image in ["first.png", "second.png"] {
        let url = format!("http://{address}/{image}").parse().unwrap();
        assert_eq!(
            super::probe_dimensions(&client, url, &mut deadline).await,
            None
        );
    }
    assert_eq!(requests.try_recv().unwrap()["range"], "bytes=0-262143");
    assert!(
        requests.try_recv().is_err(),
        "started a second probe after the deadline"
    );
    server.abort();
}
