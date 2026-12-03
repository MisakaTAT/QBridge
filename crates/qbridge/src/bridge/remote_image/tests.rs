use super::*;
use axum::{
    Router,
    body::{Body, Bytes},
    extract::Request,
    http::header::{AUTHORIZATION, PROXY_AUTHORIZATION},
    response::Redirect,
    routing::get,
};
use futures_util::stream;
use tokio::io::AsyncReadExt;

const PNG: &[u8] = include_bytes!("../../../examples/assets/test.png");

#[tokio::test]
async fn downloads_via_an_authenticated_http_proxy() {
    const IMAGE_URL: &str = "http://images.example.test/image";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/image",
        get(|request: Request| async move {
            assert_eq!(request.uri(), IMAGE_URL);
            assert_eq!(request.headers()[PROXY_AUTHORIZATION], "Basic dXNlcjpwQHNz");
            assert!(!request.headers().contains_key(AUTHORIZATION));
            PNG
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let proxy = reqwest::Proxy::all(format!("http://user:p%40ss@{address}")).unwrap();
    let client = client_builder(Some(proxy)).build().unwrap();

    let image = download(&client, IMAGE_URL, PNG.len()).await.unwrap();
    assert_eq!(image.dimensions, (64, 64));
    assert_eq!(tokio::fs::read(&image.path).await.unwrap(), PNG);
    server.abort();
}

#[tokio::test]
async fn downloads_via_authenticated_socks5h_with_proxy_side_dns() {
    const HOST: &[u8] = b"images.example.test";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut greeting = [0; 3];
        stream.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 1, 2]);
        stream.write_all(&[5, 2]).await.unwrap();

        let mut auth = [0; 11];
        stream.read_exact(&mut auth).await.unwrap();
        assert_eq!(&auth, b"\x01\x04user\x04p@ss");
        stream.write_all(&[1, 0]).await.unwrap();

        let mut connect = [0; 5];
        stream.read_exact(&mut connect).await.unwrap();
        assert_eq!(connect, [5, 1, 0, 3, HOST.len() as u8]);
        let mut host = [0; HOST.len()];
        stream.read_exact(&mut host).await.unwrap();
        assert_eq!(host, HOST);
        assert_eq!(stream.read_u16().await.unwrap(), 80);
        stream
            .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 80])
            .await
            .unwrap();

        let mut request = Vec::new();
        let mut stream = tokio::io::BufReader::new(stream);
        use tokio::io::AsyncBufReadExt;
        while stream.read_until(b'\n', &mut request).await.unwrap() > 0 {
            if request.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        assert!(request.starts_with(b"GET /image HTTP/1.1\r\n"));
        let mut stream = stream.into_inner();
        let headers = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", PNG.len());
        stream.write_all(headers.as_bytes()).await.unwrap();
        stream.write_all(PNG).await.unwrap();
    });
    let proxy = reqwest::Proxy::all(format!("socks5h://user:p%40ss@{address}")).unwrap();
    let client = client_builder(Some(proxy)).build().unwrap();

    let image = download(&client, "http://images.example.test/image", PNG.len())
        .await
        .unwrap();
    assert_eq!(image.dimensions, (64, 64));
    server.await.unwrap();
}

#[tokio::test]
async fn enforces_download_bounds_and_removes_the_temporary_file() {
    let bytes = PNG;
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
    let client = client_builder(None)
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
