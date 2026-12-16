mod common;

use common::{cache_inbound, group_peer, memory_store, now, service};
use qbridge::bridge::{Bridge, CachePolicy, forward, query, send};
use qbridge::error::{ActionError, NotFoundKind, UnsupportedKind};
use qbridge::store::{CachedContent, CustomMappings, IdentityKind, Store};
use qbridge_ob11::{
    AtTarget, Media, Message, Node, Segment, Target,
    action::{MessageRef, SendMsg},
};
use qbridge_qq::Envelope;
use serde_json::{Map, json};
use std::sync::{Arc, atomic::AtomicBool};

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
    store
        .identities()
        .identity(IdentityKind::Group, "CACHE")
        .await
        .unwrap();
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
async fn ignores_replies_inside_cached_and_nested_forward_nodes() {
    let service = service().await;
    let bridge = service.bridge(memory_store());
    let time = now();
    let event = |id: &str, content: &str, index: &str| {
        Envelope::parse(
            None,
            "C2C_MESSAGE_CREATE",
            json!({
                "id": id, "timestamp": time, "author": {"user_openid": "USER"},
                "content": content, "message_scene": {"ext": [index]},
            }),
        )
    };
    bridge
        .translate(event("A", "original", "msg_idx=REFIDX_A"))
        .await
        .unwrap();
    let quoted = bridge
        .translate(event("B", " cached", "ref_msg_idx=REFIDX_A"))
        .await
        .unwrap();
    let qbridge_ob11::EventKind::Message(quoted) = quoted.kind else {
        panic!("expected a message event");
    };
    let reply_only = custom("A", "1", Message(vec![Segment::Reply(999)]));
    let nested = custom("B", "2", Message(vec![Segment::Node(reply_only.clone())]));
    let link = custom(
        "C",
        "3",
        Message(vec![
            Segment::Text("https://exa".into()),
            Segment::Reply(999),
            Segment::Text("mp".into()),
            Segment::Node(nested.clone()),
            Segment::Text("le.com/".into()),
        ]),
    );
    let nodes = [
        reply_only.clone(),
        Node::Reference(quoted.message_id),
        link,
        nested.clone(),
    ];
    assert_eq!(
        forward::render(&bridge, &nodes, time).await.unwrap(),
        "cached\n\n-----\n\n[https://example&#46;com/](https://example.com/)"
    );
    assert!(matches!(
        forward::render(&bridge, &[reply_only, nested], time).await,
        Err(ActionError::BadParam(_))
    ));
}

#[tokio::test]
async fn sending_a_forward_keeps_its_outer_reply() {
    let service = service().await;
    let store = memory_store();
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let time = now();
    let original_id = cache_inbound(
        &store,
        &group_peer("GROUP"),
        "ORIGINAL",
        time,
        time + 300,
        &common::message_event("group", group, "original", time),
        Some("REFIDX_OUTER"),
    )
    .await
    .unwrap()
    .unwrap();
    let bridge = service.bridge(store);
    service.fake.respond(200, json!({"id": "FORWARDED"}));
    send::send(
        &bridge,
        SendMsg {
            target: Target::Group(group),
            message: Message(vec![
                Segment::Reply(original_id),
                Segment::Node(custom(
                    "A",
                    "1",
                    Message(vec![Segment::Reply(999), Segment::Text("forwarded".into())]),
                )),
            ]),
            extra: Map::new(),
        },
        time,
    )
    .await
    .unwrap();

    let body = &service.fake.requests()[0].body;
    assert_eq!(body["message_reference"]["message_id"], "REFIDX_OUTER");
    assert_eq!(body["markdown"]["content"], "forwarded");
}

#[tokio::test]
async fn forward_renders_face_names_and_prunes_empty_custom_and_reference_nodes() {
    let service = service().await;
    let store = memory_store();
    let target = store
        .identities()
        .identity(IdentityKind::User, "USER")
        .await
        .unwrap();
    let bridge = service.bridge(store);
    let time = now();
    let incoming = |id: &str, content: &str| {
        Envelope::parse(
            None,
            "C2C_MESSAGE_CREATE",
            json!({
                "id":id, "timestamp":time, "author":{"user_openid":"USER"}, "content":content
            }),
        )
    };
    let skipped = bridge
        .translate(incoming("BARE", r#"<faceType=1,faceId="2",ext="A">"#))
        .await
        .unwrap();
    let named = bridge
        .translate(incoming(
            "NAMED",
            r#"<faceType=1,faceId="212",ext="eyJ0ZXh0Ijoi5omY6IWuIn0=">"#,
        ))
        .await
        .unwrap();
    let message_id = |event: qbridge_ob11::Event| match event.kind {
        qbridge_ob11::EventKind::Message(message) => message.message_id,
        _ => panic!("expected a message"),
    };
    let skipped_id = message_id(skipped);
    let named_id = message_id(named);
    let reference = |id: i32| json!({"type":"node","data":{"id":id.to_string()}});
    let empty_custom = json!({"type":"node","data":{"content":"[CQ:face,id=2]"}});
    let nested = json!({"type":"node","data":{"content":[
        reference(skipped_id),
        empty_custom,
        {"type":"node","data":{"nickname":"A","content":r#"前[CQ:face,id=3,raw={"faceText":"/文字"}]后"#}},
    ]}});
    let request = |segments| SendMsg {
        target: Target::Private(target),
        message: Message::from_value(segments, false).unwrap(),
        extra: Map::from_iter([("active".into(), json!(true))]),
    };

    let dropped = send::send(
        &bridge,
        request(json!([reference(skipped_id), empty_custom])),
        time,
    )
    .await
    .unwrap_err();
    assert_eq!(dropped.reason(), "UNSUPPORTED_SEGMENT");
    assert!(service.fake.requests().is_empty());

    service.fake.respond(200, json!({"id":"FORWARD"}));
    let sent = send::send(
        &bridge,
        request(json!([reference(skipped_id), nested, reference(named_id)])),
        time,
    )
    .await
    .unwrap();
    let requests = service.fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].body["markdown"]["content"],
        "前/文字后\n\n-----\n\n/托腮"
    );
    let message_id = sent["message_id"].as_i64().unwrap().try_into().unwrap();
    let cached = query::get_msg(&bridge, MessageRef { message_id }, time)
        .await
        .unwrap();
    assert_eq!(
        cached["message"],
        json!([
            {"type":"node","data":{"content":[
                {"type":"node","data":{"content":[{"type":"text","data":{"text":"前/文字后"}}]}},
            ]}},
            reference(named_id),
        ])
    );
    let original = query::get_msg(
        &bridge,
        MessageRef {
            message_id: named_id,
        },
        time,
    )
    .await
    .unwrap();
    assert_eq!(original["message"][0]["data"]["raw"]["faceText"], "/托腮");
}

#[tokio::test]
async fn forward_mentions_use_the_original_group_and_only_local_profiles() {
    let service = service().await;
    let store = memory_store();
    let bridge = service
        .bridge_with_cache(
            store.clone(),
            CachePolicy {
                profile_ttl_secs: 1,
                ..CachePolicy::default()
            },
        )
        .with_group_member_mentions(false)
        .with_prepend_self_mention_on_group_at(true);
    let time = now();
    for (group, card) in [("A", "甲*<qqbot-at-everyone />"), ("B", "目标群名片")] {
        let profiles = Envelope::parse(
            None,
            "GROUP_MESSAGE_CREATE",
            json!({
                "id": "PROFILES", "group_openid": group, "timestamp": time - 10,
                "author": {"member_openid": "AUTHOR"},
                "mentions": [
                    {"member_openid": "MEMBER", "member_nickname": card, "username": "成员昵称"},
                    {"member_openid": "NICK_ONLY", "member_nickname": " ", "username": "源群昵称"},
                    {"member_openid": "BOT", "member_nickname": "源群机器人", "bot": true},
                ],
            }),
        );
        bridge.translate(profiles).await.unwrap();
    }
    bridge.state().set_bot_id("BOT").await;
    let source = Envelope::parse(
        None,
        "GROUP_AT_MESSAGE_CREATE",
        json!({
            "id": "ORIGINAL", "group_openid": "A", "timestamp": time,
            "author": {"member_openid": "AUTHOR"},
            "content": "<@MEMBER> <@NICK_ONLY> <@UNNAMED> <@all>",
        }),
    );
    let event = bridge
        .translate(source)
        .await
        .unwrap()
        .to_value(qbridge_ob11::MessageFormat::Array);
    let source_id = i32::try_from(event["message_id"].as_i64().unwrap()).unwrap();
    let group_b = store
        .identities()
        .identity(IdentityKind::Group, "B")
        .await
        .unwrap();
    let member = store
        .identities()
        .identity(IdentityKind::User, "MEMBER")
        .await
        .unwrap();
    let unnamed = store
        .identities()
        .identity(IdentityKind::User, "UNNAMED")
        .await
        .unwrap();
    let at = Segment::At(AtTarget::User(member));
    let node = custom(
        "ignored",
        "0",
        Message(vec![
            at.clone(),
            Segment::Node(Node::Reference(source_id)),
            at,
        ]),
    );
    service.fake.respond(200, json!({"id": "FORWARDED"}));
    send::send(
        &bridge,
        SendMsg {
            target: Target::Group(group_b),
            message: Message(vec![Segment::Node(node)]),
            extra: Map::from_iter([("active".into(), json!(true))]),
        },
        time,
    )
    .await
    .unwrap();
    let requests = service.fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v2/groups/B/messages");
    assert_eq!(
        requests[0].body["markdown"]["content"],
        format!(
            "@目标群名片\n\n-----\n\n@源群机器人 @甲&#42;&lt;qqbot&#45;at&#45;everyone /&gt;&nbsp;@源群昵称 @{unnamed} @全体成员\n\n-----\n\n@目标群名片"
        ),
    );
}

#[tokio::test]
async fn private_forward_keeps_structured_mentions_and_literal_unmapped_numbers() {
    let service = service().await;
    let store = memory_store();
    let mut mappings = CustomMappings::default();
    mappings.users.insert("MEMBER".into(), 31);
    store
        .identities()
        .apply_custom_mappings(&mappings, 10_000)
        .await
        .unwrap();
    let bridge = service.bridge_with_cache(
        store.clone(),
        CachePolicy {
            profile_ttl_secs: 1,
            ..CachePolicy::default()
        },
    );
    let time = now();
    let profile = Envelope::parse(
        None,
        "C2C_MESSAGE_CREATE",
        json!({
            "id": "PRIVATE_PROFILE", "timestamp": time - 10,
            "author": {"user_openid": "MEMBER", "username": "私聊昵称"},
        }),
    );
    bridge.translate(profile).await.unwrap();
    let nested = custom(
        "ignored",
        "0",
        Message(vec![
            Segment::At(AtTarget::User(10_000)),
            Segment::Text(" ".into()),
            Segment::At(AtTarget::User(98_765)),
        ]),
    );
    let node = custom(
        "ignored",
        "0",
        Message(vec![Segment::At(AtTarget::User(31)), Segment::Node(nested)]),
    );
    service
        .fake
        .respond(200, json!({"id": "FORWARDED_PRIVATE"}));
    let sent = send::send(
        &bridge,
        SendMsg {
            target: Target::Private(31),
            message: Message(vec![Segment::Node(node)]),
            extra: Map::from_iter([("active".into(), json!(true))]),
        },
        time,
    )
    .await
    .unwrap();
    let requests = service.fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v2/users/MEMBER/messages");
    assert_eq!(
        requests[0].body["markdown"]["content"],
        "@私聊昵称\n\n-----\n\n@10000 @98765"
    );
    assert!(
        store
            .identities()
            .openid(IdentityKind::User, 98_765)
            .await
            .unwrap()
            .is_none()
    );

    mappings
        .users
        .extend([("MEMBER".into(), 41), ("NEW".into(), 98_765)]);
    store
        .identities()
        .apply_custom_mappings(&mappings, 20_000)
        .await
        .unwrap();
    let rereader = Bridge::new(
        Arc::new(service.client()),
        store,
        20_000,
        Arc::new(AtomicBool::new(true)),
    );
    let new_profile = Envelope::parse(
        None,
        "C2C_MESSAGE_CREATE",
        json!({
            "id": "NEW_PROFILE", "timestamp": time,
            "author": {"user_openid": "NEW", "username": "另一个用户"},
        }),
    );
    rereader.translate(new_profile).await.unwrap();
    let message_id = i32::try_from(sent["message_id"].as_i64().unwrap()).unwrap();
    let cached = query::get_msg(&rereader, MessageRef { message_id }, time)
        .await
        .unwrap();
    let content = &cached["message"][0]["data"]["content"];
    assert_eq!(content[0], json!({"type": "at", "data": {"qq": "41"}}));
    assert_eq!(
        content[1]["data"]["content"],
        json!([
            {"type": "at", "data": {"qq": "20000"}},
            {"type": "text", "data": {"text": " "}},
            {"type": "at", "data": {"qq": "98765"}},
        ]),
    );
    let forwarded = forward::render(&rereader, &[Node::Reference(message_id)], time)
        .await
        .unwrap();
    assert_eq!(forwarded, "@私聊昵称\n\n-----\n\n@20000 @98765");
    assert!(service.fake.requests().is_empty());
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
            Segment::Text("\n图后".into()),
            Segment::Image(media(&image_url)),
            Segment::At(AtTarget::All),
            Segment::Image(media(&image_url)),
        ]),
    );
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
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
    let image = "![图片 #64px #64px](qqbot-media://image/v1/T)";
    assert_eq!(
        output,
        &format!("{image}\n\n-----\n\n{image}  \n图后\n{image}\n@全体成员\n{image}")
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.path == "/v2/media-images/prepare")
            .count(),
        1
    );
    let sent_id = result["message_id"].as_i64().unwrap() as i32;
    let CachedContent::Outbound(sent) = store
        .messages()
        .message(sent_id, 20)
        .await
        .unwrap()
        .unwrap()
        .content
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
    store
        .identities()
        .identity(IdentityKind::Group, "CACHE")
        .await
        .unwrap();
    let id = store
        .messages()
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
