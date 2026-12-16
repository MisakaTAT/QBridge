use super::*;

const NAMED: &str = r#"[CQ:face,id=212,raw={"faceText":"/托腮"}]"#;
const BARE: &str = "[CQ:face,id=2]";

#[tokio::test]
async fn sends_and_caches_face_names_as_merged_text() {
    let service = service().await;
    let store = memory_store();
    let user = store
        .identities()
        .identity(IdentityKind::User, "USER")
        .await
        .unwrap();
    let bridge = service.bridge(store);
    let cases = [
        (
            json!([
                {"type":"text","data":{"text":"前"}},
                {"type":"face","data":{"id":"212","raw":{"faceIndex":212,"faceText":"/托腮","faceType":1}}},
                {"type":"text","data":{"text":"后"}},
            ]),
            false,
            "前/托腮后",
        ),
        (
            json!(format!("前{NAMED}{BARE}[CQ:face,id=3,raw=broken]后")),
            false,
            "前/托腮后",
        ),
        (json!(BARE), true, BARE),
    ];
    for (index, (message, auto_escape, expected)) in cases.into_iter().enumerate() {
        service
            .fake
            .respond(200, json!({"id": format!("SENT-{index}")}));
        let sent = run(
            &bridge,
            "send_private_msg",
            json!({
                "user_id":user, "active":true, "auto_escape":auto_escape, "message":message
            }),
        )
        .await
        .unwrap();
        let requests = service.fake.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].body["msg_type"], 0);
        assert_eq!(requests[0].body["content"], expected);
        let cached = run(&bridge, "get_msg", json!({"message_id":sent["message_id"]}))
            .await
            .unwrap();
        assert_eq!(
            cached["message"],
            json!([{"type":"text","data":{"text":expected}}])
        );
    }
}

#[tokio::test]
async fn pure_face_fails_but_set_group_can_execute_without_sending_a_message() {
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
    let bridge = service.bridge(store);
    for message in [
        json!(BARE),
        json!(format!("[CQ:reply,id=999]{BARE}")),
        json!({"type":"face","data":{"id":"2","raw":{"faceText":""}}}),
        json!([
            {"type":"face","data":{"id":"2","raw":{"faceText":1}}},
            {"type":"text","data":{"text":""}},
        ]),
    ] {
        let error = run(
            &bridge,
            "send_group_msg",
            json!({"group_id":group,"message":message}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            (error.retcode(), error.reason()),
            (100, "UNSUPPORTED_SEGMENT")
        );
    }
    assert!(service.fake.requests().is_empty());

    service.fake.respond(200, json!({}));
    let result = run(&bridge, "send_group_msg", json!({
        "group_id":group, "message":format!("{BARE}[CQ:set_group,action=ban,user_id={member},duration=60]")
    })).await.unwrap();
    assert_eq!(result["message_id"], 0);
    let requests = service.fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v2/groups/GROUP/restrict_chat_setting");
}

#[tokio::test]
async fn quick_reply_requires_content_besides_the_automatic_mention() {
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
    let id = cached_inbound(&store, group, "IN", None, now()).await;
    let bridge = service.bridge(store);
    let quick = |reply: Value| {
        json!({
            "context":{"self_id":10000,"post_type":"message","message_type":"group",
                "group_id":group,"user_id":member,"message_id":id},
            "operation":{"reply":reply}
        })
    };
    let error = run(&bridge, ".handle_quick_operation", quick(json!(BARE)))
        .await
        .unwrap_err();
    assert_eq!(error.reason(), "UNSUPPORTED_SEGMENT");
    assert!(service.fake.requests().is_empty());

    service.fake.respond(200, json!({"id":"NAMED"}));
    run(&bridge, ".handle_quick_operation", quick(json!(NAMED)))
        .await
        .unwrap();
    let requests = service.fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].body["markdown"]["content"],
        r#"<qqbot-at-user id="MEMBER" />/托腮"#
    );

    service.fake.respond(200, json!({"id":"EXPLICIT"}));
    let mut operation = quick(json!(format!("{BARE}[CQ:at,qq=all]")));
    operation["operation"]["at_sender"] = json!(false);
    run(&bridge, ".handle_quick_operation", operation)
        .await
        .unwrap();
    let requests = service.fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["content"], "<qqbot-at-everyone />");
}
