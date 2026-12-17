use super::*;
use crate::infra::unix_now;
use axum::{
    Router,
    body::{Body, Bytes},
    extract::Request,
    http::header::{AUTHORIZATION, PROXY_AUTHORIZATION},
    response::Redirect,
    routing::get,
};
use futures_util::stream;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PNG: &[u8] = include_bytes!("../../../../examples/assets/test.png");

fn downloader(proxy: Option<reqwest::Proxy>) -> RemoteImages {
    let store = Store::open(std::path::Path::new(":memory:"), "app").unwrap();
    let mut images = RemoteImages::new(store, ImageTasks::default());
    images.configure(
        proxy,
        vec!["*.example.test".into()],
        64 * 1024 * 1024,
        604_800,
    );
    images
}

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
    let images = downloader(Some(proxy));

    let image = images.download(IMAGE_URL).await.unwrap();
    assert_eq!(image.dimensions, Some((64, 64)));
    assert_eq!(image.bytes, PNG);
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
    let images = downloader(Some(proxy));

    let image = images
        .download("http://images.example.test/image")
        .await
        .unwrap();
    assert_eq!(image.dimensions, Some((64, 64)));
    server.await.unwrap();
}

#[tokio::test]
async fn enforces_download_limits_for_known_and_streamed_lengths() {
    let app = Router::new()
        .route(
            "/exact",
            get(|| async { Bytes::from(vec![0; IMAGE_DOWNLOAD_MAX_BYTES]) }),
        )
        .route(
            "/large",
            get(|| async { Bytes::from(vec![0; IMAGE_DOWNLOAD_MAX_BYTES + 1]) }),
        )
        .route(
            "/chunks",
            get(|| async {
                Body::from_stream(stream::iter([
                    Ok::<_, io::Error>(Bytes::from(vec![0; IMAGE_DOWNLOAD_MAX_BYTES])),
                    Ok(Bytes::from_static(b"x")),
                ]))
            }),
        );
    let (base, server) = serve(app).await;
    let images = downloader(None);
    let image = images.download(&format!("{base}/exact")).await.unwrap();
    assert_eq!(image.bytes.len(), IMAGE_DOWNLOAD_MAX_BYTES);
    drop(image);
    for route in ["large", "chunks"] {
        let url = format!("{base}/{route}");
        let result = images.download(&url).await;
        assert!(
            matches!(result, Err(ActionError::ImageTooLarge { bytes, limit_bytes: IMAGE_DOWNLOAD_MAX_BYTES }) if bytes == IMAGE_DOWNLOAD_MAX_BYTES as u64 + 1)
        );
        assert!(
            images
                .store
                .images()
                .image_md5(&url, unix_now())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            images
                .store
                .images()
                .image_dimensions(&url, unix_now())
                .await
                .unwrap()
                .is_none()
        );
    }
    server.abort();
}

#[tokio::test]
async fn blocks_public_redirect_to_local_and_recognizes_local_ranges() {
    let origin_hits = Arc::new(AtomicUsize::new(0));
    let origin = Router::new()
        .route(
            "/image",
            get({
                let origin_hits = origin_hits.clone();
                move |request: Request| {
                    let origin_hits = origin_hits.clone();
                    async move {
                        origin_hits.fetch_add(1, Ordering::Relaxed);
                        assert!(!request.headers().contains_key(PROXY_AUTHORIZATION));
                        PNG
                    }
                }
            }),
        )
        .route(
            "/local-redirect",
            get(|| async { Redirect::temporary("/image") }),
        );
    let (local_base, direct) = serve(origin).await;
    let target = format!("{local_base}/image");
    let proxy = Router::new().route(
        "/image",
        get(move |request: Request| {
            let target = target.clone();
            async move {
                assert_eq!(request.headers()[PROXY_AUTHORIZATION], "Basic dXNlcjpwQHNz");
                Redirect::temporary(&target)
            }
        }),
    );
    let (proxy_base, proxy_task) = serve(proxy).await;
    let proxy = reqwest::Proxy::all(proxy_base.replace("http://", "http://user:p%40ss@")).unwrap();
    let images = downloader(Some(proxy));

    // 公网 URL 重定向到回环/内网地址必须被拦截，且不会触发对本地目标的请求。
    let err = images
        .download("http://images.example.test/image")
        .await
        .err()
        .expect("public redirect to loopback must fail");
    assert!(matches!(err, ActionError::BadParam(msg) if msg.contains("local or private")));
    assert_eq!(origin_hits.load(Ordering::Relaxed), 0);

    // 调用方直接传入本地 URL 时仍走直连，且允许本地到局部路径的重定向且不携带代理凭据。
    assert_eq!(
        images
            .download(&format!("{local_base}/local-redirect"))
            .await
            .unwrap()
            .bytes,
        PNG
    );
    assert_eq!(origin_hits.load(Ordering::Relaxed), 1);

    for (url, expected) in [
        ("http://192.168.1.20:8080/image", true),
        ("http://169.254.169.254/latest/meta-data", true),
        ("http://0.0.0.0/image", true),
        ("http://100.64.0.1/image", true),
        ("http://localhost:8080/image", true),
        ("http://foo.localhost:8080/image", true),
        ("http://[::1]/image", true),
        ("http://[::]/image", true),
        ("http://[fd00::1]/image", true),
        ("http://[fe80::1]/image", true),
        ("http://[::ffff:169.254.169.254]/image", true),
        ("http://sub.example.test./image", true),
        ("http://example.test/image", false),
        ("http://example.test.other/image", false),
    ] {
        assert_eq!(images.uses_material(url).unwrap(), expected, "url={url}");
    }
    direct.abort();
    proxy_task.abort();
}

#[tokio::test]
async fn reuses_the_complete_response_when_a_probe_needs_more_than_the_prefix() {
    let mut jpeg = vec![0xff, 0xd8];
    for marker in [0xe0, 0xe1] {
        jpeg.extend([0xff, marker, 0x9c, 0x42]);
        jpeg.resize(jpeg.len() + 40_000, 0);
    }
    jpeg.extend([
        0xff, 0xc0, 0, 0x0b, 8, 0, 32, 0, 48, 1, 1, 0x11, 0, 0xff, 0xd9,
    ]);
    assert_eq!(dimensions(&jpeg[..PREFIX_BYTES]), None);
    let count = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route(
        "/image",
        get({
            let count = count.clone();
            let jpeg = Bytes::from(jpeg);
            move |request: Request| {
                let count = count.clone();
                let jpeg = jpeg.clone();
                async move {
                    count.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(request.headers()[RANGE], "bytes=0-65535");
                    jpeg
                }
            }
        }),
    );
    let (base, server) = serve(app).await;
    let images = downloader(None);
    let url = format!("{base}/image");
    assert_eq!(images.probe(&url).await.unwrap(), Some((48, 32)));
    assert_eq!(images.probe(&url).await.unwrap(), Some((48, 32)));
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert!(
        images
            .store
            .images()
            .image_md5(&url, unix_now())
            .await
            .unwrap()
            .is_some()
    );
    server.abort();
}

async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, server)
}
