use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

#[tokio::test]
async fn sends_cq_mentions_and_multiple_images_in_order_with_native_reply() {
    let service = service().await;
    let store = memory_store();
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let member = store
        .identities()
        .identity(IdentityKind::User, "MEMBER")
        .await
        .unwrap();
    let reply = cached_inbound(&store, group, "IN", Some("REF"), now()).await;
    let bridge = service.bridge(store);
    let image = format!("{}/image", service.base);
    service.fake.respond_to("/v2/media-images/prepare", 200, json!({"upload_id":"U", "presigned_url":format!("{}/media", service.base), "expires_in":3600}));
    service.fake.respond_to("/media", 200, json!({}));
    service.fake.respond_to(
        "/v2/media-images/complete",
        200,
        json!({"url":"qqbot-media://image/v1/T"}),
    );
    service.fake.respond(200, json!({"id": "OUT"}));
    let message = format!(
        "[CQ:reply,id={reply}][CQ:at,qq={member}][标题] *前* a_b 1.50 \\path\r\n===\r\n    空格缩进\n\tTab 缩进\n\n[CQ:image,file={image}]中[CQ:image,file={image}][CQ:at,qq=all][CQ:image,file={image}][CQ:at,qq={member}][CQ:image,file={image}]后"
    );
    run(
        &bridge,
        "send_group_msg",
        json!({"group_id": group, "message": message}),
    )
    .await
    .unwrap();

    let requests = service.fake.requests();
    let request = requests.last().unwrap();
    assert_eq!(request.path, "/v2/groups/GROUP/messages");
    let image = "![图片 #64px #64px](qqbot-media://image/v1/T)";
    assert_eq!(
        request.body,
        json!({
            "msg_type": 2,
            "markdown": {"content": format!(concat!(
                "<qqbot-at-user id=\"MEMBER\" />&#91;标题&#93;&nbsp;&#42;前&#42;&nbsp;a&#95;b 1&#46;50&nbsp;&#92;path  \n",
                "&#61;&#61;&#61;  \n&nbsp;&nbsp;&nbsp;&nbsp;空格缩进  \n&nbsp;&nbsp;&nbsp;&nbsp;Tab 缩进  \n\u{200B}  \n",
                "{image}\n中\n{image}\n<qqbot-at-everyone />\n",
                "{image}\n<qqbot-at-user id=\"MEMBER\" />\n{image}\n后"
            ), image = image)},
            "msg_id": "IN", "msg_seq": 1,
            "message_reference": {"message_id": "REF"}
        })
    );
    assert_eq!(requests.iter().filter(|r| r.path == "/media").count(), 1);
}

#[tokio::test]
async fn uploads_file_and_base64_before_sending_markdown_with_at_all() {
    let service = service().await;
    let store = memory_store();
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let bridge = service.bridge(store).with_group_member_mentions(false);
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/assets/test.png");
    let bytes = include_bytes!("../../examples/assets/test.png");
    let gif = "R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==";
    for (id, file, content_type, size) in [
        (
            "FILE",
            url::Url::from_file_path(path).unwrap().to_string(),
            "image/png",
            64,
        ),
        (
            "BASE64",
            format!("base64://{}", STANDARD.encode(bytes)),
            "image/png",
            64,
        ),
        ("GIF", format!("base64://{gif}"), "image/gif", 1),
    ] {
        service.fake.respond(200, json!({"upload_id":"U", "presigned_url":format!("{}/media", service.base), "expires_in":3600}));
        service.fake.respond(200, json!({}));
        service
            .fake
            .respond(200, json!({"url":"qqbot-media://image/v1/T"}));
        service.fake.respond(200, json!({"id":id}));
        run(
            &bridge,
            "send_group_msg",
            json!({"group_id":group, "active":true, "message":[
                {"type":"image", "data":{"file":file}}, {"type":"at", "data":{"qq":"all"}}
            ]}),
        )
        .await
        .unwrap();
        let requests = service.fake.take_requests();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[0].path, "/v2/media-images/prepare");
        assert_eq!(requests[0].body["content_type"], content_type);
        assert_eq!(requests[1].method, "PUT");
        assert_eq!(requests[2].path, "/v2/media-images/complete");
        assert_eq!(requests[3].path, "/v2/groups/GROUP/messages");
        assert_eq!(
            requests[3].body,
            json!({"msg_type":2,"markdown":{
                "content":format!("![图片 #{size}px #{size}px](qqbot-media://image/v1/T)\n<qqbot-at-everyone />")
            }})
        );
    }
}
