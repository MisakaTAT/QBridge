use super::*;
use axum::{Router, body::Bytes, extract::State, routing::get};
use qbridge_qq::limits::{IMAGE_DOWNLOAD_MAX_BYTES, MARKDOWN_IMAGE_MAX_BYTES};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

const PNG: &[u8] = include_bytes!("../../examples/assets/test.png");
const PLACEHOLDER: &str = "&#91;图片过大&#93;";

fn image(url: &str) -> Value {
    json!({"type": "image", "data": {"file": url}})
}

fn text(value: &str) -> Value {
    json!({"type": "text", "data": {"text": value}})
}

#[tokio::test]
async fn puts_markdown_images_on_separate_lines() {
    let service = service().await;
    let store = memory_store();
    let user = store
        .identities()
        .identity(IdentityKind::User, "USER")
        .await
        .unwrap();
    let bridge = service.bridge(store);
    let url = service.image_url();
    let rendered = format!("![图片 #64px #64px]({url})");

    for (index, (message, expected)) in [
        (vec![text("123"), image(&url)], format!("123\n{rendered}")),
        (
            vec![text("123\n"), image(&url)],
            format!("123  \n{rendered}"),
        ),
        (
            vec![text("123\n"), image(&url), text("456")],
            format!("123  \n{rendered}\n456"),
        ),
        (
            vec![text("123\r"), text("\n"), image(&url), text("\r\n\r456")],
            format!("123  \n{rendered}  \n\u{200B}  \n456"),
        ),
        (
            vec![image(&url), text(""), image(&url)],
            format!("{rendered}\n{rendered}"),
        ),
        (
            vec![text("123\n "), image(&url), text("\t\n456")],
            format!("123  \n&nbsp;\n{rendered}\n&nbsp;&nbsp;&nbsp;&nbsp;  \n456"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        service
            .fake
            .respond(200, json!({"id": format!("OUT{index}")}));
        run(
            &bridge,
            "send_private_msg",
            json!({"user_id": user, "active": true, "message": message}),
        )
        .await
        .unwrap();

        let requests = service.fake.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].body,
            json!({"msg_type": 2, "markdown": {"content": expected}}),
            "case {index}"
        );
    }
}

#[tokio::test]
async fn separates_markdown_images_from_expanded_content() {
    let service = service().await;
    let store = memory_store();
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let user = store
        .identities()
        .identity(IdentityKind::User, "USER")
        .await
        .unwrap();
    let bridge = service.bridge(store);
    let url = service.image_url();
    let avatar = json!({"type": "avatar", "data": {"user_id": user}});
    let brief = json!({"type": "group_info", "data": {"group_id": group, "field": "group_brief"}});
    service
        .fake
        .respond_to("/v2/groups/GROUP/info", 200, json!({"group_name": "群名"}));
    service.fake.respond(200, json!({"id": "OUT"}));

    run(
        &bridge,
        "send_group_msg",
        json!({"group_id": group, "active": true, "message": [
            avatar,
            image(&url),
            {"type": "group_info", "data": {"group_id": group}},
            image(&url),
            {"type": "face", "data": {"id": "1", "raw": {"faceText": "/微笑"}}},
            image(&url),
            brief,
            text("\0\r继续"),
            image(&url),
            avatar,
            image(&url),
            brief,
            {"type": "face", "data": {"id": "2"}},
            text("\0")
        ]}),
    )
    .await
    .unwrap();

    let requests = service.fake.requests();
    assert_eq!(
        requests.last().unwrap().body["markdown"]["content"],
        format!(
            "{avatar}\n{image}\n群名\n{image}\n/微笑\n{image}  \n继续\n{image}\n{avatar}\n{image}",
            avatar = "[https://q&#46;qlogo&#46;cn/qqapp/1234/USER/640](https://q.qlogo.cn/qqapp/1234/USER/640)",
            image = format_args!("![图片 #64px #64px]({url})")
        )
    );
}

async fn image_origin(size: usize) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let requests = Arc::new(AtomicUsize::new(0));
    let mut data = PNG.to_vec();
    data.resize(size, 0);
    let app = Router::new()
        .route(
            "/image",
            get(
                |State((data, count)): State<(Bytes, Arc<AtomicUsize>)>| async move {
                    count.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    data
                },
            ),
        )
        .with_state((data.into(), requests.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/image", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, requests, task)
}

#[tokio::test]
async fn shares_group_image_credentials_across_groups_and_keeps_private_separate() {
    let service = service().await;
    let store = memory_store();
    let g1 = store
        .identities()
        .identity(IdentityKind::Group, "G1")
        .await
        .unwrap();
    let g2 = store
        .identities()
        .identity(IdentityKind::Group, "G2")
        .await
        .unwrap();
    let user = store
        .identities()
        .identity(IdentityKind::User, "U")
        .await
        .unwrap();
    let bridge = service.bridge(store);
    let (url, downloads, origin) = image_origin(PNG.len()).await;
    for (path, info, ttl) in [
        ("/v2/groups/G1", "GROUP_IMAGE", 0),
        ("/v2/groups/G2", "GROUP_IMAGE", 0),
        ("/v2/users/U", "PRIVATE_IMAGE", 120),
    ] {
        service.fake.respond_to(
            &format!("{path}/files"),
            200,
            json!({"file_info": info, "ttl": ttl}),
        );
    }
    for id in ["OUT1", "OUT2", "OUT3", "OUT4"] {
        service.fake.respond(200, json!({"id": id}));
    }
    let group = |id| json!({"group_id": id, "active": true, "message": [text(""), image(&url), text("一"), text("\n二")]});
    let (a, b, c) = tokio::join!(
        run(&bridge, "send_group_msg", group(g1)),
        run(&bridge, "send_group_msg", group(g2)),
        run(
            &bridge,
            "send_private_msg",
            json!({"user_id": user, "active": true, "message": image(&url)})
        ),
    );
    for result in [a, b, c] {
        result.unwrap();
    }
    run(&bridge, "send_group_msg", group(g2)).await.unwrap();
    assert_eq!(downloads.load(Ordering::Relaxed), 1);
    let requests = service.fake.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|req| req.path.ends_with("/files"))
            .count(),
        2
    );
    for msg in requests
        .iter()
        .filter(|req| req.path.ends_with("/messages"))
    {
        if msg.path.contains("/groups/") {
            assert_eq!(
                msg.body,
                json!({"msg_type": 7, "media": {"file_info":"GROUP_IMAGE"}, "content": "一\n二"})
            );
        } else {
            assert_eq!(
                msg.body,
                json!({"msg_type": 7, "media": {"file_info":"PRIVATE_IMAGE"}})
            );
        }
    }
    origin.abort();
}

#[tokio::test]
async fn rich_image_caption_removes_exactly_one_leading_line_feed() {
    let service = service().await;
    let store = memory_store();
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let bridge = service.bridge(store);
    let url = service.image_url();
    service.fake.respond_to(
        "/v2/groups/GROUP/files",
        200,
        json!({"file_info": "IMAGE", "ttl": 120}),
    );

    for (index, (first, second, expected)) in [
        ("配文", "\n第二行", Some("配文\n第二行")),
        ("\n", "配文", Some("配文")),
        ("\n", "\n配文", Some("\n配文")),
        ("\n", "", None),
        (" \n", "配文", Some(" \n配文")),
        ("\r\n", "配文", Some("\r\n配文")),
    ]
    .into_iter()
    .enumerate()
    {
        service
            .fake
            .respond(200, json!({"id": format!("OUT{index}")}));
        run(
            &bridge,
            "send_group_msg",
            json!({
                "group_id": group,
                "active": true,
                "message": [image(&url), text(first), text(second)]
            }),
        )
        .await
        .unwrap();

        let requests = service.fake.take_requests();
        let sent = &requests.last().unwrap().body;
        assert_eq!(sent["msg_type"], 7);
        assert_eq!(sent.get("content"), expected.map(Value::from).as_ref());
    }
}

#[tokio::test]
async fn rejects_oversized_single_image_and_keeps_caption_and_reply() {
    let service = service().await;
    let store = memory_store();
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let reply = cached_inbound(&store, group, "IN", Some("REF"), now()).await;
    let bridge = service.bridge(store);
    let (url, _, origin) = image_origin(IMAGE_DOWNLOAD_MAX_BYTES + 1).await;
    let reply = json!({"type": "reply", "data": {"id": reply}});
    let error = run(
        &bridge,
        "send_group_msg",
        json!({"group_id": group, "message": [reply, image(&url), text("")]}),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        ActionError::ImageTooLarge {
            limit_bytes: IMAGE_DOWNLOAD_MAX_BYTES,
            ..
        }
    ));
    assert_eq!(error.retcode(), 1400);
    assert!(service.fake.requests().is_empty());
    service.fake.respond(200, json!({"id": "OUT"}));
    run(
        &bridge,
        "send_group_msg",
        json!({"group_id": group, "message": [reply, image(&url), text("配文")]}),
    )
    .await
    .unwrap();
    let requests = service.fake.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].body,
        json!({
            "msg_type": 0, "content": "[图片过大]\n配文", "msg_id": "IN", "msg_seq": 1,
            "message_reference": {"message_id": "REF"}
        })
    );
    origin.abort();
}

#[tokio::test]
async fn shares_a_twelve_mb_download_then_applies_the_markdown_limit() {
    let service = service().await;
    let store = memory_store();
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let bridge = service.bridge(store);
    let size = 12_000_000;
    let (url, count, origin) = image_origin(size).await;
    let upload = format!("{}/part", service.base);
    service.fake.respond_to(
        "/v2/groups/GROUP/upload_prepare",
        200,
        json!({
            "upload_id": "U", "parts": [{"index": 1, "presigned_url": upload, "block_size": size}]
        }),
    );
    service.fake.respond_to("/part", 200, json!({}));
    service
        .fake
        .respond_to("/v2/groups/GROUP/upload_part_finish", 200, json!({}));
    service.fake.respond_to(
        "/v2/groups/GROUP/files",
        200,
        json!({"file_info": "F", "ttl": 120}),
    );
    for id in ["RICH", "MARKDOWN"] {
        service.fake.respond(200, json!({"id": id}));
    }
    let (rich, markdown) = tokio::join!(
        run(
            &bridge,
            "send_group_msg",
            json!({"group_id": group, "active": true, "message": image(&url)})
        ),
        run(
            &bridge,
            "send_group_msg",
            json!({"group_id": group, "active": true, "message": [text("前"), image(&url), image(&url), text("")]})
        ),
    );
    rich.unwrap();
    markdown.unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 1);
    let error = run(&bridge, "upload_media_image", json!({"file": url}))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ActionError::ImageTooLarge {
            bytes: 12_000_000,
            limit_bytes: MARKDOWN_IMAGE_MAX_BYTES
        }
    ));
    let requests = service.fake.requests();
    assert_eq!(requests.iter().filter(|req| req.path == "/part").count(), 1);
    assert!(
        requests
            .iter()
            .all(|req| !req.path.starts_with("/v2/media-images/"))
    );
    let markdown = requests
        .iter()
        .find(|req| req.body["msg_type"] == 2)
        .unwrap();
    assert_eq!(
        markdown.body["markdown"]["content"],
        format!("前\n{PLACEHOLDER}\n{PLACEHOLDER}")
    );
    origin.abort();
}

#[tokio::test]
async fn preserves_only_existing_terminal_newlines_in_handwritten_markdown_and_forward() {
    let service = service().await;
    let store = memory_store();
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let bridge = service.bridge(store);
    let (url, _, origin) = image_origin(MARKDOWN_IMAGE_MAX_BYTES + 1).await;
    let inline = format!("![图]({url})");
    for id in ["TERMINAL", "INLINE", "FORWARD"] {
        service.fake.respond(200, json!({"id": id}));
    }
    let forward_node = json!({"type": "node", "data": {
        "content": [image(&url), text("\n后文"), image(&url), text("")]
    }});
    for (message, expected) in [
        (
            json!({"type": "markdown", "data": {"content": format!("**{inline}**\n")}}),
            format!("**{PLACEHOLDER}**\n"),
        ),
        (
            json!({"type": "markdown", "data": {"content": format!("**{inline}** 后文{inline}")}}),
            format!("**{PLACEHOLDER}**  \n 后文{PLACEHOLDER}"),
        ),
        (
            json!([forward_node]),
            format!("{PLACEHOLDER}  \n后文\n{PLACEHOLDER}"),
        ),
    ] {
        run(
            &bridge,
            "send_group_msg",
            json!({"group_id": group, "active": true, "message": message}),
        )
        .await
        .unwrap();
        let requests = service.fake.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].body["markdown"]["content"], expected);
    }
    origin.abort();
}

#[tokio::test]
async fn uploads_an_exactly_ten_mb_material_and_reuses_it_by_content() {
    let service = service().await;
    let store = memory_store();
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let bridge = service.bridge(store);
    let (url, _, origin) = image_origin(MARKDOWN_IMAGE_MAX_BYTES).await;
    service.fake.respond_to(
        "/v2/media-images/prepare",
        200,
        json!({
            "upload_id": "U", "presigned_url": format!("{}/put", service.base)
        }),
    );
    service.fake.respond_to("/put", 200, json!({}));
    service.fake.respond_to(
        "/v2/media-images/complete",
        200,
        json!({
            "image_id": "ID", "url": "qqbot-media://image/v1/T", "ttl": 7_776_000
        }),
    );
    for id in ["FIRST", "SECOND"] {
        service.fake.respond(200, json!({"id": id}));
        run(
            &bridge,
            "send_group_msg",
            json!({
                "group_id": group, "active": true, "message": [text("图片"), image(&url)]
            }),
        )
        .await
        .unwrap();
    }
    let requests = service.fake.requests();
    assert_eq!(requests[0].body["file_size"], MARKDOWN_IMAGE_MAX_BYTES);
    assert_eq!(
        requests
            .iter()
            .filter(|req| req.path == "/v2/media-images/prepare")
            .count(),
        1
    );
    for send in requests
        .iter()
        .filter(|req| req.path.ends_with("/messages"))
    {
        assert_eq!(
            send.body["markdown"]["content"],
            "图片\n![图片 #64px #64px](qqbot-media://image/v1/T)"
        );
    }
    origin.abort();
}
