mod common;

use common::{cache_inbound, group_peer, memory_store, service};
use qbridge::bridge::{forward, send};
use qbridge::error::{ActionError, NotFoundKind, UnsupportedKind};
use qbridge::store::{CachedContent, IdentityKind, Store};
use qbridge_ob11::{Media, Message, Node, Segment, Target, action::SendMsg};
use serde_json::{Map, json};

fn media(file: &str) -> Media {
    Media {
        file: file.into(),
        url: None,
        extra: Map::new(),
    }
}

fn custom(name: &str, id: &str, content: Message) -> Node {
    Node::Custom {
        user_id: Some(id.into()),
        nickname: Some(name.into()),
        content,
        extra: Map::new(),
    }
}

async fn cached(store: &Store, value: serde_json::Value) -> i32 {
    store.identity(IdentityKind::Group, "CACHE").await.unwrap();
    cache_inbound(
        store,
        &group_peer("CACHE"),
        "official",
        10,
        1000,
        &value,
        None,
    )
    .await
    .unwrap()
    .unwrap()
}

#[tokio::test]
async fn renders_custom_and_cached_nodes_with_markdown() {
    let store = memory_store();
    let service = service().await;
    let bridge = service.bridge(store.clone());
    let event = json!({
        "time": 10,
        "self_id": 1,
        "post_type": "message",
        "message_type": "group",
        "group_id": 1,
        "sub_type": "normal",
        "anonymous": null,
        "message_id": 0,
        "user_id": 42,
        "message": [{"type": "text", "data": {"text": "cached [text]"}}],
        "raw_message": "cached [text]",
        "font": 0,
        "sender": {"user_id": 42, "nickname": "Alice"}
    });
    let id = cached(&store, event).await;
    let nodes = vec![
        Node::Reference(id),
        custom(
            "Bob",
            "7",
            Message(vec![
                Segment::Text("hello *world*".into()),
                Segment::Node(custom("Carol", "8", Message::text("nested"))),
                Segment::Text("Bob 7\n> end".into()),
            ]),
        ),
    ];
    let output = forward::render(&bridge, &nodes, 20).await.unwrap();
    assert_eq!(
        output,
        concat!(
            "cached&nbsp;&#91;text&#93;\n\n-----\n\n",
            "hello&nbsp;&#42;world&#42;\n\n-----\n\nnested\n\n-----\n\nBob 7  \n&gt;&nbsp;end"
        )
    );
}

#[tokio::test]
async fn only_links_http_urls_and_preserves_surrounding_text() {
    let node = custom(
        "A",
        "1",
        Message(vec![
            Segment::Text("*详情* https://mikuac".into()),
            Segment::Text(
                ".com/好abc，http://example.com/wiki/A_\\(B)?x=$1&y=%28#part，结束。$\r".into(),
            ),
            Segment::Text(
                concat!(
                    "\n邮箱 user@example.com，域名 www.example.com，其他协议 ftp://example.com\n",
                    "书签（HTTPS://mikuac.com#目录），",
                    "重音 https://example.com/café42，编码 https://example.com/%E5%A5%BD"
                )
                .into(),
            ),
        ]),
    );
    let service = service().await;
    let bridge = service.bridge(memory_store());
    let output = forward::render(&bridge, &[node], 20).await.unwrap();
    assert_eq!(
        output,
        concat!(
            "&#42;详情&#42;&nbsp;[https://mikuac&#46;com/](https://mikuac.com/)好abc，",
            "[http://example&#46;com/wiki/A&#95;&#92;&#40;B&#41;?x&#61;&#36;1&amp;y&#61;%28&#35;part]",
            "(http://example.com/wiki/A_%5C%28B%29?x=$1&y=%28#part)，结束。&#36;  \n",
            "邮箱 user@example&#46;com，域名 www&#46;example&#46;com，其他协议 ftp://example&#46;com  \n",
            "书签（[HTTPS://mikuac&#46;com](HTTPS://mikuac.com)&#35;目录），",
            "重音 [https://example&#46;com/caf](https://example.com/caf)é42，",
            "编码 [https://example&#46;com/%E5%A5%BD](https://example.com/%E5%A5%BD)"
        )
    );
}

#[tokio::test]
async fn uploads_a_remote_image_once_across_nested_and_cached_nodes() {
    let store = memory_store();
    let service = service().await;
    let bridge = service.bridge(store.clone());
    let image_url = format!("{}/image", service.base).replacen("http://", "hTtP://", 1);
    service.fake.respond_to(
        "/v2/media-images/prepare",
        200,
        json!({
            "upload_id": "U", "presigned_url": format!("{}/media", service.base), "expires_in": 3600
        }),
    );
    service.fake.respond_to("/media", 200, json!({}));
    service.fake.respond_to(
        "/v2/media-images/complete",
        200,
        json!({"url": "qqbot-media://image/v1/T"}),
    );
    service
        .fake
        .respond_to("/v2/groups/GROUP/messages", 200, json!({"id": "OUT"}));
    let id = cached(
        &store,
        json!({"message": [{"type": "image", "data": {
            "file": "opaque-attachment-id", "url": image_url, "width": 12, "height": 34
        }}]}),
    )
    .await;
    let node = custom(
        "A",
        "1",
        Message(vec![
            Segment::Node(Node::Reference(id)),
            Segment::Image(media(&image_url)),
        ]),
    );
    let group = store.identity(IdentityKind::Group, "GROUP").await.unwrap();
    let result = send::send(
        &bridge,
        SendMsg {
            target: Target::Group(group),
            message: Message(vec![Segment::Node(node)]),
            extra: Map::from_iter([("active".into(), true.into())]),
        },
        20,
    )
    .await
    .unwrap();
    let requests = service.fake.requests();
    let output = &requests.last().unwrap().body["markdown"]["content"];
    let expected = "![图片 #64px #64px](qqbot-media://image/v1/T)\n";
    assert_eq!(output, &format!("{expected}\n-----\n\n{expected}"));
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.path == "/v2/media-images/prepare")
            .count(),
        1
    );
    let sent_id = result["message_id"].as_i64().unwrap() as i32;
    let CachedContent::Outbound(sent) = store.message(sent_id, 20).await.unwrap().unwrap().content
    else {
        panic!("expected outbound segments")
    };
    assert_eq!(sent[0]["data"]["content"][1]["data"]["file"], image_url);
}

#[tokio::test]
async fn rejects_local_images_from_nested_cached_nodes() {
    let store = memory_store();
    let service = service().await;
    let bridge = service.bridge(store.clone());
    store.identity(IdentityKind::Group, "CACHE").await.unwrap();
    let id = store
        .save_outbound(
            &group_peer("CACHE"),
            "official",
            10,
            1000,
            &json!([{"type": "node", "data": {"content": [
                {"type": "image", "data": {"file": "file:///tmp/should-never-be-read.png"}}
            ]}}]),
            None,
        )
        .await
        .unwrap();
    let error = forward::render(&bridge, &[Node::Reference(id)], 20)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ActionError::Unsupported(UnsupportedKind::ForwardMedia)
    );
}

#[tokio::test]
async fn rejects_missing_cache_and_unsupported_segments() {
    let service = service().await;
    let bridge = service.bridge(memory_store());
    let error = forward::render(&bridge, &[Node::Reference(999)], 20)
        .await
        .unwrap_err();
    assert_eq!(error, ActionError::NotFound(NotFoundKind::MessageNotCached));

    let node = custom(
        "A",
        "1",
        Message(vec![Segment::Record(media("https://example.com/a.silk"))]),
    );
    let error = forward::render(&bridge, &[node], 20).await.unwrap_err();
    assert_eq!(error, ActionError::Unsupported(UnsupportedKind::Segment));
}

#[tokio::test]
async fn empty_node_lists_are_rejected() {
    let service = service().await;
    let bridge = service.bridge(memory_store());
    let error = forward::render(&bridge, &[], 20).await.unwrap_err();
    assert!(matches!(error, ActionError::BadParam(_)));
}
