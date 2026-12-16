mod common;

use common::*;
use qbridge::{
    bridge::Bridge,
    error::{ActionError, NotFoundKind, ReplyContextKind, UnsupportedKind},
    store::{CustomMappings, IdentityKind},
};
use qbridge_ob11::Call;
use serde_json::{Map, Value, json};

async fn run(bridge: &Bridge, action: &str, params: Value) -> Result<Value, ActionError> {
    let params: Map<String, Value> = params.as_object().unwrap().clone();
    let call = Call::parse(action, params).unwrap();
    bridge.execute(call.action).await
}

fn cached_event(scope: &str, target: i64, time: i64) -> Value {
    message_event(scope, target, "hi", time)
}

#[tokio::test]
async fn reports_login_status_version_and_capabilities() {
    let service = service().await;
    let bridge = service.bridge(memory_store());
    bridge.state().set_nickname("Bot").await;

    let login = run(&bridge, "get_login_info", json!({})).await.unwrap();
    assert_eq!(login["user_id"], 10_000);
    assert_eq!(login["nickname"], "Bot");

    let status = run(&bridge, "get_status", json!({})).await.unwrap();
    assert_eq!(status["online"], true);
    assert_eq!(status["good"], true);
    assert!(status["identity"]["lookups"].as_u64().is_some());

    let version = run(&bridge, "get_version_info", json!({})).await.unwrap();
    assert_eq!(version["app_name"], "qbridge");
    assert_eq!(version["app_version"], qbridge::VERSION);
    assert_eq!(version["protocol_version"], "v11");

    assert_eq!(
        run(&bridge, "can_send_image", json!({})).await.unwrap(),
        json!({"yes": true})
    );
    assert_eq!(
        run(&bridge, "can_send_record", json!({})).await.unwrap(),
        json!({"yes": true})
    );
}

#[tokio::test]
async fn reads_cached_messages_and_images() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let user = store
        .identities()
        .identity(IdentityKind::User, "USER")
        .await
        .unwrap();
    let conversation = private_peer("USER");
    let mut event = cached_event("private", user, now() - 5);
    event["message"] = json!([{
        "type": "image",
        "data": {"file": "https://example.com/a.png", "url": "https://example.com/a.png"}
    }]);
    let id = cache_inbound(
        &store,
        &conversation,
        "OFFICIAL",
        now() - 5,
        now() + 1000,
        &event,
        None,
    )
    .await
    .unwrap()
    .unwrap();

    let message = run(&bridge, "get_msg", json!({"message_id": id}))
        .await
        .unwrap();
    assert_eq!(message["message_id"], id);
    assert_eq!(message["real_id"], id);
    assert_eq!(message["group"], false);
    assert_eq!(
        message["message"][0]["data"]["url"],
        "https://example.com/a.png"
    );

    let image = run(
        &bridge,
        "get_image",
        json!({"file": "https://example.com/a.png"}),
    )
    .await
    .unwrap();
    assert_eq!(image["file"], "https://example.com/a.png");
    assert_eq!(image["url"], "https://example.com/a.png");

    assert_eq!(
        run(&bridge, "get_image", json!({"file": "missing"}))
            .await
            .unwrap_err(),
        ActionError::NotFound(NotFoundKind::MediaNotFound)
    );
    assert_eq!(
        run(&bridge, "get_msg", json!({"message_id": 999}))
            .await
            .unwrap_err(),
        ActionError::NotFound(NotFoundKind::MessageNotCached)
    );
    let damaged = store
        .messages()
        .save_outbound(
            &conversation,
            "DAMAGED",
            now(),
            now() + 60,
            &json!([{"type":"avatar","data":{"user_id":{"openid":"MISSING","as_string":false}}}]),
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        run(&bridge, "get_msg", json!({"message_id":damaged})).await,
        Err(ActionError::Storage(_))
    ));
    assert!(service.fake.requests().is_empty());
}

#[tokio::test]
async fn reconstructed_messages_are_readable_and_only_forwarded_as_content() {
    let service = service().await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("messages.sqlite");
    let store = qbridge::store::Store::open(&path, "app").unwrap();
    let bridge = service.bridge(store.clone());
    let time = now();
    let incoming = qbridge_qq::Envelope::parse(
        None,
        "GROUP_MESSAGE_CREATE",
        json!({
            "id": "IN", "group_openid": "GROUP", "timestamp": time,
            "author": {"member_openid": "SENDER"}, "content": " answer",
            "message_scene": {"ext": ["ref_msg_idx=REFIDX_A"]},
            "msg_elements": [{"msg_idx": "REFIDX_A", "content": "snapshot"}],
        }),
    );
    let pushed = bridge
        .translate(incoming)
        .await
        .unwrap()
        .to_value(qbridge_ob11::MessageFormat::Array);
    let snapshot_id = pushed["message"][0]["data"]["id"]
        .as_str()
        .unwrap()
        .parse::<i32>()
        .unwrap();
    let group_id = &pushed["group_id"];
    let snapshot = run(&bridge, "get_msg", json!({"message_id": snapshot_id}))
        .await
        .unwrap();
    assert_eq!(&snapshot["group_id"], group_id);
    assert_eq!(snapshot["user_id"], 0);
    assert!(matches!(
        store
            .messages()
            .reserve_reply(&group_peer("GROUP"), Some(snapshot_id), time)
            .await,
        Err(qbridge::store::ReplyError::Unavailable)
    ));

    for (action, params, expected) in [
        (
            "delete_msg",
            json!({"message_id": snapshot_id}),
            ActionError::NotOwned,
        ),
        (
            "delete_group_msg",
            json!({"message_id": snapshot_id, "group_id": group_id}),
            ActionError::NotOwned,
        ),
        (
            "send_group_msg",
            json!({"group_id": group_id, "message": [
                {"type": "set_group", "data": {"action": "ban", "duration": 60, "user_id": pushed["user_id"]}},
                {"type": "reply", "data": {"id": snapshot_id}},
                {"type": "text", "data": {"text": "reply"}},
            ]}),
            ActionError::ReplyContext(ReplyContextKind::QuoteReferenceUnavailable),
        ),
        (
            ".handle_quick_operation",
            json!({"context": snapshot, "operation": {"reply": "reply", "at_sender": false}}),
            ActionError::ReplyContext(ReplyContextKind::Unavailable),
        ),
    ] {
        assert_eq!(
            run(&bridge, action, params).await,
            Err(expected),
            "{action}"
        );
    }
    assert!(service.fake.requests().is_empty());

    service.fake.respond(200, json!({"id": "OUT"}));
    let forwarded = run(
        &bridge,
        "send_group_forward_msg",
        json!({
            "group_id": group_id, "active": true,
            "messages": [{"type": "node", "data": {"id": snapshot_id}}],
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        service.fake.requests()[0].body["markdown"]["content"],
        "snapshot"
    );

    drop(bridge);
    drop(store);
    let connection = rusqlite::Connection::open(&path).unwrap();
    for (message_id, source, official_id) in [
        (pushed["message_id"].as_i64().unwrap(), 0, Some("IN")),
        (forwarded["message_id"].as_i64().unwrap(), 1, Some("OUT")),
        (i64::from(snapshot_id), 2, None),
    ] {
        let actual: (i64, Option<String>) = connection
            .query_row(
                "SELECT source_type, official_id FROM message WHERE id=?1",
                [message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(actual, (source, official_id.map(str::to_owned)));
    }
}

#[tokio::test]
async fn deletes_only_bot_messages_and_clears_the_cache() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let user = store
        .identities()
        .identity(IdentityKind::User, "USER")
        .await
        .unwrap();
    let conversation = private_peer("USER");
    let outbound = store
        .messages()
        .save_outbound(
            &conversation,
            "OFFICIAL",
            now() - 5,
            now() + 1000,
            &cached_event("private", user, now() - 5)["message"],
            None,
        )
        .await
        .unwrap();
    service.fake.respond(200, json!({}));
    run(&bridge, "delete_msg", json!({"message_id": outbound}))
        .await
        .unwrap();
    let requests = service.fake.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "DELETE");
    assert_eq!(requests[0].path, "/v2/users/USER/messages/OFFICIAL");
    assert!(
        store
            .messages()
            .message(outbound, now())
            .await
            .unwrap()
            .is_none()
    );

    let inbound = cache_inbound(
        &store,
        &conversation,
        "IN",
        now() - 5,
        now() + 1000,
        &cached_event("private", user, now() - 5),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        run(&bridge, "delete_msg", json!({"message_id": inbound}))
            .await
            .unwrap_err(),
        ActionError::NotOwned
    );
}

#[tokio::test]
async fn deletes_cached_group_member_messages() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let conversation = group_peer("GROUP");
    let inbound = cache_inbound(
        &store,
        &conversation,
        "IN",
        now() - 5,
        now() + 1000,
        &message_event("group", group, "hi", now() - 5),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    store
        .identities()
        .register_custom_mapping(IdentityKind::Group, "GROUP", 42, None, 10_000)
        .await
        .unwrap();
    service.fake.respond(200, json!({}));
    run(&bridge, "delete_msg", json!({"message_id": inbound}))
        .await
        .unwrap();
    let requests = service.fake.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "DELETE");
    assert_eq!(requests[0].path, "/v2/groups/GROUP/messages/IN");
    assert_eq!(requests[0].query, "hidetip=true");
    assert!(
        store
            .messages()
            .message(inbound, now())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn queries_group_information_members_and_bans() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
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
    service
        .fake
        .respond(200, json!({"group_name": "G", "group_member_num": 3}));
    service.fake.respond(
        200,
        json!({"member_openid": "MEMBER", "username": "u", "member_role": "admin"}),
    );
    service.fake.respond(
        200,
        json!({"members": [{"member_openid": "M1", "username": "a"}], "next_cursor": "NEXT"}),
    );
    service.fake.respond(
        200,
        json!({"members": [{"member_openid": "M2", "username": "b"}], "next_cursor": ""}),
    );
    service.fake.respond(200, json!({}));

    let info = run(&bridge, "get_group_info", json!({"group_id": group}))
        .await
        .unwrap();
    assert_eq!(info["group_name"], "G");
    assert_eq!(info["member_count"], 3);
    let member_info = run(
        &bridge,
        "get_group_member_info",
        json!({"group_id": group, "user_id": member}),
    )
    .await
    .unwrap();
    assert_eq!(member_info, member_data(group, member, "u", "admin"));
    let members = run(&bridge, "get_group_member_list", json!({"group_id": group}))
        .await
        .unwrap();
    let m1 = store
        .identities()
        .identity(IdentityKind::User, "M1")
        .await
        .unwrap();
    let m2 = store
        .identities()
        .identity(IdentityKind::User, "M2")
        .await
        .unwrap();
    assert_eq!(
        members,
        json!([
            member_data(group, m1, "a", "member"),
            member_data(group, m2, "b", "member")
        ])
    );

    run(
        &bridge,
        "set_group_ban",
        json!({"group_id": group, "user_id": member, "duration": 60}),
    )
    .await
    .unwrap();
    let requests = service.fake.requests();
    assert_eq!(requests[4].path, "/v2/groups/GROUP/restrict_chat_setting");
    assert_eq!(requests[4].body["members"][0]["op"], "add");
    assert_eq!(requests[4].body["members"][0]["member_openid"], "MEMBER");
    assert!(requests[4].body["members"][0]["mute_expire_at"].is_string());
    assert_eq!(requests[3].query, "cursor=NEXT");
}

fn member_data(group_id: i64, user_id: i64, nickname: &str, role: &str) -> Value {
    json!({
        "group_id": group_id, "user_id": user_id, "nickname": nickname, "role": role,
        "card": "", "join_time": 0, "last_sent_time": 0, "sex": "unknown", "age": 0,
        "area": "", "level": "", "title": "", "title_expire_time": 0,
        "unfriendly": false, "card_changeable": false,
    })
}

async fn observe_member(bridge: &Bridge, user: &str, time: i64, nickname: &str) {
    let event = qbridge_qq::Envelope::parse(
        None,
        "GROUP_MESSAGE_CREATE",
        json!({
            "id": format!("{user}-{time}"), "group_openid":"GROUP", "timestamp":time,
            "author":{"member_openid":user, "username":nickname, "member_nickname":"卡片", "member_role":"owner"},
        }),
    );
    assert!(bridge.translate(event).await.is_some());
}

#[tokio::test]
async fn member_detail_reads_freshness_and_falls_back_once_on_platform_errors() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let timestamp = now();
    observe_member(&bridge, "FRESH", timestamp, "fresh").await;
    observe_member(&bridge, "EXPIRED", timestamp - 1200, "expired").await;
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let fresh = store
        .identities()
        .identity(IdentityKind::User, "FRESH")
        .await
        .unwrap();
    let expired = store
        .identities()
        .identity(IdentityKind::User, "EXPIRED")
        .await
        .unwrap();
    let missing = store
        .identities()
        .identity(IdentityKind::User, "MISSING")
        .await
        .unwrap();
    let detail = |user, force| {
        run(
            &bridge,
            "get_group_member_info",
            json!({"group_id":group, "user_id":user, "no_cache":force}),
        )
    };
    let mut expected = member_data(group, fresh, "fresh", "owner");
    expected["card"] = json!("卡片");
    expected["last_sent_time"] = json!(timestamp);
    assert_eq!(detail(fresh, false).await.unwrap(), expected);
    assert!(service.fake.requests().is_empty());

    for (user, force, name) in [
        (fresh, true, "fresh"),
        (expired, false, "expired"),
        (expired, true, "expired"),
    ] {
        service.fake.respond(403, json!({"code":11253}));
        assert_eq!(detail(user, force).await.unwrap()["nickname"], name);
        assert_eq!(service.fake.take_requests().len(), 1);
    }
    for force in [false, true] {
        service.fake.respond(403, json!({"code":11253}));
        assert!(
            matches!(detail(missing, force).await, Err(ActionError::Platform(error)) if error.code() == Some(11253))
        );
        assert_eq!(service.fake.take_requests().len(), 1);
    }
    service.fake.respond(200, json!({"member_openid":"FRESH", "username":"new", "member_role":"unknown", "joined_at":"2020-01-01T00:00:00Z"}));
    expected["nickname"] = json!("new");
    expected["join_time"] = json!(1_577_836_800);
    assert_eq!(detail(fresh, true).await.unwrap(), expected);
    service.fake.respond(
        200,
        json!({"member_openid":"FRESH", "username":"", "joined_at":"bad"}),
    );
    assert_eq!(detail(fresh, true).await.unwrap(), expected);

    let fake = service.fake.clone();
    assert_eq!(fake.take_requests().len(), 2);
    drop(service);
    assert_eq!(detail(fresh, true).await.unwrap(), expected);
    assert!(fake.requests().is_empty());
}

#[tokio::test]
async fn member_list_merges_only_valid_pages_and_reconciles_complete_rosters() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    observe_member(&bridge, "A", now() - 5, "Alice").await;
    observe_member(&bridge, "B", now() - 1200, "Bob").await;
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let a = store
        .identities()
        .identity(IdentityKind::User, "A")
        .await
        .unwrap();
    let b = store
        .identities()
        .identity(IdentityKind::User, "B")
        .await
        .unwrap();
    let list = || run(&bridge, "get_group_member_list", json!({"group_id":group}));
    let ids = |data: &Value| {
        data.as_array()
            .unwrap()
            .iter()
            .map(|item| item["user_id"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    let mut initial = [a, b];
    initial.sort_unstable();
    service.fake.respond(403, json!({"code":11253}));
    let cached = list().await.unwrap();
    assert_eq!(ids(&cached), initial);

    service.fake.respond(200, json!({"members":[{"member_openid":"A","username":"Alice2"},{"member_openid":"C","username":"Carol"}],"next_cursor":"X"}));
    service.fake.respond(403, json!({"code":11253}));
    let joined = list().await.unwrap();
    let c = store
        .identities()
        .identity(IdentityKind::User, "C")
        .await
        .unwrap();
    let mut all = [a, b, c];
    all.sort_unstable();
    assert_eq!(ids(&joined), all);
    let updated = &joined[all.iter().position(|&id| id == a).unwrap()];
    assert_eq!(updated["nickname"], "Alice2");
    assert_eq!(updated["card"], "卡片");
    assert_eq!(updated["role"], "owner");

    for bad_page in [
        json!({}),
        json!({"members":[{"member_openid":"D"},{"member_openid":"invalid/id"}], "next_cursor":""}),
    ] {
        service.fake.respond(200, bad_page);
        assert_eq!(list().await.unwrap(), joined);
    }
    for (cursor, name) in [("X", "First"), ("Y", "Second"), ("X", "Loop")] {
        service.fake.respond(
            200,
            json!({"members":[{"member_openid":"A", "username":name}], "next_cursor":cursor}),
        );
    }
    let partial = list().await.unwrap();
    assert_eq!(ids(&partial), all);
    assert_eq!(
        partial[all.iter().position(|&id| id == a).unwrap()]["nickname"],
        "First"
    );

    service.fake.respond(200, json!({"members":[{"member_openid":"C"},{"member_openid":"A"},{"member_openid":"C"}], "next_cursor":""}));
    let complete = list().await.unwrap();
    assert_eq!(ids(&complete), [c, a]);
    assert_eq!(complete[0]["nickname"], "Carol");
    service.fake.respond(403, json!({"code":11253}));
    let mut remaining = [a, c];
    remaining.sort_unstable();
    assert_eq!(ids(&list().await.unwrap()), remaining);

    service
        .fake
        .respond(200, json!({"members":[], "next_cursor":""}));
    assert_eq!(list().await.unwrap(), json!([]));
    service.fake.respond(403, json!({"code":11253}));
    assert_eq!(list().await.unwrap(), json!([]));
}

#[tokio::test]
async fn kicks_members_and_approves_join_requests() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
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
    service.fake.respond(200, json!({}));
    service.fake.respond(200, json!({}));
    run(
        &bridge,
        "set_group_kick",
        json!({"group_id": group, "user_id": member}),
    )
    .await
    .unwrap();
    let flag = qbridge::bridge::group::join_flag(group, member, "JOIN");
    run(
        &bridge,
        "set_group_add_request",
        json!({
            "flag": flag,
            "sub_type": "add",
            "approve": false,
            "reason": "no thanks"
        }),
    )
    .await
    .unwrap();
    let requests = service.fake.requests();
    assert_eq!(requests[0].path, "/v2/groups/GROUP/batch_remove_members");
    assert_eq!(requests[0].body["member_openids"], json!(["MEMBER"]));
    assert_eq!(
        requests[1].path,
        "/v2/groups/GROUP/approval_join_request/MEMBER"
    );
    assert_eq!(requests[1].body["op"], "decline");
    assert_eq!(requests[1].body["join_request_id"], "JOIN");
    assert_eq!(requests[1].body["reject_reason"], "no thanks");
}

#[tokio::test]
async fn acknowledges_interactions_through_the_extension_action() {
    let service = service().await;
    let bridge = service.bridge(memory_store());
    service.fake.respond(200, json!({}));
    run(
        &bridge,
        "put_interaction",
        json!({"interaction_id": "I1", "code": 0}),
    )
    .await
    .unwrap();
    let request = service.fake.requests().remove(0);
    assert_eq!(request.method, "PUT");
    assert_eq!(request.path, "/interactions/I1");
    assert_eq!(request.body, json!({"code": 0}));
}

#[tokio::test]
async fn sends_forward_extension_actions() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let conversation = group_peer("GROUP");
    cache_inbound(
        &store,
        &conversation,
        "IN",
        now() - 5,
        now() + 1000,
        &cached_event("group", group, now() - 5),
        None,
    )
    .await
    .unwrap();
    service.fake.respond(200, json!({"id": "OUT"}));
    let result = run(
        &bridge,
        "send_group_forward_msg",
        json!({
            "group_id": group,
            "messages": [
                {"type": "node", "data": {"user_id": "1", "nickname": "A", "content": "hi"}},
                {"content": [{"type": "node", "data": {"uin": 2, "name": "B", "content": "bye"}}]},
                {"user_id": null, "nickname": {}, "content": "访问 Miku 的网站 https://mikuac.com"}
            ],
            "source": "来源", "prompt": "提示", "news": [{"text":"预览"}], "summary": "end"
        }),
    )
    .await
    .unwrap();
    assert_eq!(result["message_id"], 2);
    let request = service.fake.requests().remove(0);
    assert_eq!(request.body["msg_type"], 2);
    let content = request.body["markdown"]["content"].as_str().unwrap();
    assert_eq!(
        content,
        "hi\n\n-----\n\nbye\n\n-----\n\n访问 Miku 的网站 [https://mikuac&#46;com](https://mikuac.com)"
    );
    let sent = run(
        &bridge,
        "get_msg",
        json!({"message_id": result["message_id"]}),
    )
    .await
    .unwrap();
    assert_eq!(
        sent["message"],
        json!([
            {"type": "node", "data": {"content": [{"type": "text", "data": {"text": "hi"}}]}},
            {"type": "node", "data": {"content": [{"type": "node", "data": {
                "content": [{"type": "text", "data": {"text": "bye"}}]
            }}]}},
            {"type": "node", "data": {"content": [{"type": "text", "data": {"text": "访问 Miku 的网站 https://mikuac.com"}}]}}
        ])
    );
}

#[tokio::test]
async fn unknown_extensions_are_rejected() {
    let service = service().await;
    let bridge = service.bridge(memory_store());
    assert_eq!(
        run(&bridge, "qbridge.unknown", json!({}))
            .await
            .unwrap_err(),
        ActionError::UnknownAction
    );
}

#[tokio::test]
async fn cleans_expired_cache() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let user = store
        .identities()
        .identity(IdentityKind::User, "USER")
        .await
        .unwrap();
    let id = cache_inbound(
        &store,
        &private_peer("USER"),
        "OLD",
        now() - 10,
        now() - 1,
        &cached_event("private", user, now() - 10),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    run(&bridge, "clean_cache", json!({})).await.unwrap();
    assert!(store.messages().message(id, now()).await.unwrap().is_none());
}

#[tokio::test]
async fn exposes_group_requests_blacklist_lists_and_profile_links() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let applicant = store
        .identities()
        .identity(IdentityKind::User, "APPLICANT")
        .await
        .unwrap();
    let user = store
        .identities()
        .identity(IdentityKind::User, "USER")
        .await
        .unwrap();
    service.fake.respond(
        200,
        json!({
            "list": [{
                "join_request_id": "JOIN",
                "member_openid": "APPLICANT",
                "username": "Applicant",
                "apply_at": "2099-01-01T00:00:00Z",
                "risk_tips": "risk"
            }],
            "next_cursor": ""
        }),
    );
    service.fake.respond(
        200,
        json!({
            "member_openid": "BOT",
            "joined_at": "2099-01-01T00:00:00Z",
            "allow_proactive_msg": true,
            "recv_msg_setting": "all",
            "member_role": "admin"
        }),
    );
    service.fake.respond(
        200,
        json!({"users": [{"member_openid": "APPLICANT", "username": "Applicant"}], "next_cursor": ""}),
    );
    service.fake.respond(200, json!({"fail_openids": []}));
    service.fake.respond(200, json!({}));
    service
        .fake
        .respond(200, json!({"group_name": "Group", "group_member_num": 2}));
    service
        .fake
        .respond(200, json!({"data": {"url": "https://example.com/share"}}));

    let requests = run(
        &bridge,
        "get_group_join_request_list",
        json!({"group_id": group, "limit": 20}),
    )
    .await
    .unwrap();
    assert_eq!(requests["list"][0]["group_id"], group);
    assert_eq!(requests["list"][0]["user_id"], applicant);
    assert_eq!(
        requests["list"][0]["flag"],
        format!("qq_group:{group}:{applicant}:JOIN")
    );
    let state = run(&bridge, "get_group_bot_state", json!({"group_id": group}))
        .await
        .unwrap();
    assert_eq!(state["group_id"], group);
    assert_eq!(state["member_role"], "admin");
    let blacklist = run(
        &bridge,
        "get_group_member_blacklist",
        json!({"group_id": group}),
    )
    .await
    .unwrap();
    assert_eq!(blacklist["users"][0]["user_id"], applicant);
    run(
        &bridge,
        "set_group_member_blacklist",
        json!({"group_id": group, "op": "add", "user_ids": [applicant]}),
    )
    .await
    .unwrap();
    run(
        &bridge,
        "set_group_kick",
        json!({"group_id": group, "user_id": applicant, "add_blacklist": true}),
    )
    .await
    .unwrap();
    let groups = run(&bridge, "get_group_list", json!({})).await.unwrap();
    assert_eq!(groups[0]["group_id"], group);
    assert_eq!(groups[0]["group_name"], "Group");
    let message = qbridge_qq::Envelope::parse(
        None,
        "C2C_MESSAGE_CREATE",
        json!({"id":"C2C-USER", "timestamp":now(), "author":{"user_openid":"USER","username":"User Name"}}),
    );
    assert!(bridge.translate(message).await.is_some());
    let friends = run(&bridge, "get_friend_list", json!({})).await.unwrap();
    assert_eq!(
        friends,
        json!([{"user_id": user, "nickname":"User Name", "remark":""}])
    );
    assert_eq!(
        run(&bridge, "get_online_clients", json!({})).await,
        Err(ActionError::Unsupported(UnsupportedKind::Action))
    );
    let avatar = run(&bridge, "get_avatar", json!({"user_id": user}))
        .await
        .unwrap();
    assert!(avatar["url"].as_str().unwrap().contains("/USER/640"));
    let member = store
        .identities()
        .identity(IdentityKind::User, "GROUP-MEMBER")
        .await
        .unwrap();
    let member_avatar = run(&bridge, "get_avatar", json!({"user_id": member}))
        .await
        .unwrap();
    assert!(
        member_avatar["url"]
            .as_str()
            .unwrap()
            .contains("/GROUP-MEMBER/640")
    );
    let share = run(
        &bridge,
        "get_robot_share_link",
        json!({"callback_data": "cb"}),
    )
    .await
    .unwrap();
    assert_eq!(share["url"], "https://example.com/share");

    let requests = service.fake.requests();
    assert_eq!(requests[0].path, "/v2/groups/GROUP/join_request_list");
    assert_eq!(requests[0].query, "limit=20");
    assert_eq!(requests[1].path, "/v2/groups/GROUP/bot_state");
    assert_eq!(requests[2].path, "/v2/groups/GROUP/member_blacklist");
    assert_eq!(requests[3].body["op"], "add");
    assert_eq!(requests[4].body["add_to_member_blacklist"], true);
    assert_eq!(requests[5].path, "/v2/groups/GROUP/info");
    assert_eq!(requests[6].body["callback_data"], "cb");
    for (action, key) in [
        ("get_group_join_request_list", "list"),
        ("get_group_member_blacklist", "users"),
    ] {
        for malformed in [json!({}), json!({(key): [{}]})] {
            service.fake.respond(200, malformed);
            assert!(matches!(
                run(&bridge, action, json!({"group_id":group})).await,
                Err(ActionError::Platform(qbridge_qq::Error::Decode(_)))
            ));
        }
        service.fake.respond(200, json!({(key): []}));
        assert_eq!(
            run(&bridge, action, json!({"group_id":group}))
                .await
                .unwrap()[key],
            json!([])
        );
    }
    service
        .fake
        .respond(200, json!({"list":[{"member_openid":"APPLICANT"}]}));
    assert!(matches!(
        run(
            &bridge,
            "get_group_join_request_list",
            json!({"group_id":group})
        )
        .await,
        Err(ActionError::Platform(qbridge_qq::Error::Decode(_)))
    ));
}

#[tokio::test]
async fn group_list_omits_missing_groups_and_propagates_permission_errors() {
    let service = service().await;
    let store = memory_store();
    let first = store
        .identities()
        .identity(IdentityKind::Group, "FIRST")
        .await
        .unwrap();
    store
        .identities()
        .identity(IdentityKind::Group, "MISSING")
        .await
        .unwrap();
    store
        .identities()
        .identity(IdentityKind::Group, "DISBANDED")
        .await
        .unwrap();
    let last = store
        .identities()
        .identity(IdentityKind::Group, "LAST")
        .await
        .unwrap();
    let bridge = service.bridge(store);
    service
        .fake
        .respond_to("/v2/groups/FIRST/info", 200, json!({"group_name": "First"}));
    service
        .fake
        .respond_to("/v2/groups/MISSING/info", 404, json!({"code": 404}));
    service
        .fake
        .respond_to("/v2/groups/DISBANDED/info", 400, json!({"code": 40011028}));
    service
        .fake
        .respond_to("/v2/groups/LAST/info", 200, json!({"group_name": "Last"}));
    let list = run(&bridge, "get_group_list", json!({})).await.unwrap();
    assert_eq!(list[0]["group_id"], first);
    assert_eq!(list[0]["group_name"], "First");
    assert_eq!(list[1]["group_id"], last);
    assert_eq!(list[1]["group_name"], "Last");
    assert_eq!(list.as_array().unwrap().len(), 2);

    service
        .fake
        .respond_to("/v2/groups/LAST/info", 403, json!({}));
    assert!(matches!(
        run(&bridge, "get_group_list", json!({})).await,
        Err(ActionError::Platform(qbridge_qq::Error::Auth(_)))
    ));

    service
        .fake
        .respond_to("/v2/groups/LAST/info", 404, json!({"code": 11253}));
    assert!(matches!(
        run(&bridge, "get_group_list", json!({})).await,
        Err(ActionError::Platform(qbridge_qq::Error::Api {
            http_status: 404,
            code: Some(11253),
            ..
        }))
    ));
}

#[tokio::test]
async fn manages_join_approval_strategies_with_local_group_ids() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    service.fake.respond(200, json!({"strategy_id": "S"}));
    service
        .fake
        .respond(200, json!({"strategies": [], "next_cursor": ""}));
    service.fake.respond(200, json!({"is_enable": "on"}));
    service.fake.respond(200, json!({}));
    service
        .fake
        .respond(200, json!({"strategy_id": "S", "whitelist_user_count": 1}));
    service.fake.respond(200, json!({}));

    run(
        &bridge,
        "join_approval_strategy_create",
        json!({"group_ids": [group], "remark": "test"}),
    )
    .await
    .unwrap();
    run(&bridge, "join_approval_strategy_list", json!({"limit": 10}))
        .await
        .unwrap();
    run(
        &bridge,
        "join_approval_strategy_update",
        json!({
            "strategy_id": "S",
            "group_action": {"op": "add", "group_ids": [group]}
        }),
    )
    .await
    .unwrap();
    run(
        &bridge,
        "join_approval_strategy_execute",
        json!({"strategy_id": "S"}),
    )
    .await
    .unwrap();
    run(
        &bridge,
        "join_approval_strategy_whitelist",
        json!({"strategy_id": "S", "op": "add", "whitelist_users": ["123"]}),
    )
    .await
    .unwrap();
    run(
        &bridge,
        "join_approval_strategy_delete",
        json!({"strategy_id": "S"}),
    )
    .await
    .unwrap();

    let requests = service.fake.requests();
    assert_eq!(requests[0].path, "/v2/groups/join_approval_strategy");
    assert_eq!(requests[0].body["group_openids"], json!(["GROUP"]));
    assert_eq!(requests[0].body["remark"], "test");
    assert_eq!(requests[0].query, "");
    assert_eq!(requests[1].query, "limit=10");
    assert_eq!(requests[2].path, "/v2/groups/join_approval_strategy/S");
    assert_eq!(
        requests[2].body["group_action"]["group_openids"],
        json!(["GROUP"])
    );
    assert_eq!(
        requests[3].path,
        "/v2/groups/join_approval_strategy/S/execute"
    );
    assert_eq!(
        requests[4].path,
        "/v2/groups/join_approval_strategy/S/whitelist_users"
    );
    assert_eq!(requests[4].body["whitelist_users"], json!(["123"]));
    assert_eq!(requests[5].path, "/v2/groups/join_approval_strategy/S");
}

#[tokio::test]
async fn manages_custom_menu_and_panels() {
    let service = service().await;
    let bridge = service.bridge(memory_store());
    for body in [
        json!({"menu": {"items": []}}),
        json!({"version": 1}),
        json!({"panels": [], "next_cursor": ""}),
        json!({"panel_id": "P"}),
        json!({"panel_id": "P", "items": []}),
        json!({"panel_id": "P", "version": 2}),
        json!({}),
        json!({}),
    ] {
        service.fake.respond(200, body);
    }
    run(&bridge, "get_custom_menu", json!({})).await.unwrap();
    run(&bridge, "set_custom_menu", json!({"menu": {"items": []}}))
        .await
        .unwrap();
    run(
        &bridge,
        "get_panel_list",
        json!({"scope": "c2c", "limit": 10}),
    )
    .await
    .unwrap();
    run(
        &bridge,
        "create_panel",
        json!({"scope": "c2c", "panel": {"items": []}}),
    )
    .await
    .unwrap();
    run(&bridge, "get_panel", json!({"panel_id": "P"}))
        .await
        .unwrap();
    run(
        &bridge,
        "set_panel",
        json!({"panel_id": "P", "panel": {"items": []}}),
    )
    .await
    .unwrap();
    run(&bridge, "delete_panel", json!({"panel_id": "P"}))
        .await
        .unwrap();
    run(
        &bridge,
        "set_panel_target",
        json!({"panel_id": "P", "op": "add", "group_openids": ["G"]}),
    )
    .await
    .unwrap();

    let requests = service.fake.requests();
    assert_eq!(requests[0].path, "/v2/menu");
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[1].method, "PUT");
    assert_eq!(requests[2].path, "/v2/panels");
    assert_eq!(requests[2].query, "scope=c2c&limit=10");
    assert_eq!(requests[3].method, "POST");
    assert_eq!(requests[4].path, "/v2/panels/P");
    assert_eq!(requests[5].method, "PUT");
    assert_eq!(requests[6].method, "DELETE");
    assert_eq!(requests[7].path, "/v2/panels/P/target");
    assert_eq!(requests[7].body["op"], "add");
}

#[tokio::test]
async fn supports_compatible_send_recall_and_group_ban_query_extensions() {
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
    let member = store
        .identities()
        .identity(IdentityKind::User, "MEMBER")
        .await
        .unwrap();
    let private_msg = store
        .messages()
        .save_outbound(
            &private_peer("USER"),
            "P-OUT",
            now(),
            now() + 1000,
            &message_event("private", user, "priv", now())["message"],
            None,
        )
        .await
        .unwrap();
    let group_msg = cache_inbound(
        &store,
        &group_peer("GROUP"),
        "G-IN",
        now(),
        now() + 1000,
        &message_event("group", group, "grp", now()),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let bridge = service.bridge(store.clone());

    service.fake.respond(200, json!({"id": "SENT-G"}));
    let sent_group = run(
        &bridge,
        "send_to_group",
        json!({"group_id": group, "message": "[CQ:active]hello group"}),
    )
    .await
    .unwrap();
    assert!(sent_group["message_id"].as_i64().unwrap() > 0);

    service.fake.respond(200, json!({"id": "SENT-W"}));
    let sent_wakeup = run(
        &bridge,
        "send_private_msg_wakeup",
        json!({"user_id": user, "message": "wake up"}),
    )
    .await
    .unwrap();
    assert!(sent_wakeup["message_id"].as_i64().unwrap() > 0);

    service.fake.respond(200, json!({}));
    run(
        &bridge,
        "delete_group_msg",
        json!({"group_id": group, "message_id": group_msg}),
    )
    .await
    .unwrap();

    assert!(matches!(
        run(
            &bridge,
            "delete_group_msg",
            json!({"message_id": private_msg})
        )
        .await,
        Err(ActionError::BadParam(_))
    ));

    service.fake.respond(
        200,
        json!({
            "members": [{"member_openid": "MEMBER", "mute_end_timestamp": "2099-01-01T00:00:00Z"}]
        }),
    );
    let ban = run(&bridge, "get_group_ban", json!({"group_id": group}))
        .await
        .unwrap();
    assert_eq!(ban["group_id"], group);
    assert_eq!(ban["members"][0]["user_id"], member);

    let requests = service.fake.requests();
    assert_eq!(requests[0].path, "/v2/groups/GROUP/messages");
    assert_eq!(requests[0].body["content"], "hello group");
    assert!(requests[0].body.get("msg_id").is_none());

    assert_eq!(requests[1].path, "/v2/users/USER/messages");
    assert_eq!(requests[1].body["content"], "wake up");
    assert_eq!(requests[1].body["is_wakeup"], true);

    assert_eq!(requests[2].method, "DELETE");
    assert_eq!(requests[2].path, "/v2/groups/GROUP/messages/G-IN");
    assert_eq!(requests[2].query, "hidetip=true");

    assert_eq!(requests[3].method, "GET");
    assert_eq!(requests[3].path, "/v2/groups/GROUP/restrict_chat_setting");
}

#[tokio::test]
async fn fetches_bot_profile_lazily_and_serves_stranger_info() {
    let service = service().await;
    let store = memory_store();
    let user = store
        .identities()
        .identity(IdentityKind::User, "USER")
        .await
        .unwrap();
    let bridge = service.bridge(store.clone());

    service
        .fake
        .respond(200, json!({"id": "BOT-99", "username": "WebhookBot"}));
    let login = run(&bridge, "get_login_info", json!({})).await.unwrap();
    assert_eq!(login["nickname"], "WebhookBot");
    assert_eq!(bridge.state().bot_id().await.as_deref(), Some("BOT-99"));

    service.fake.respond(
        200,
        json!({"username": "Alice", "nickname":"Old", "avatar": "https://example.com/alice.png", "allow_proactive_msg": false}),
    );
    let stranger = run(&bridge, "get_stranger_info", json!({"user_id": user}))
        .await
        .unwrap();
    assert_eq!(
        stranger,
        json!({"user_id":user, "nickname":"Alice", "sex":"unknown", "age":0})
    );

    let cached = run(&bridge, "get_stranger_info", json!({"user_id": user}))
        .await
        .unwrap();
    assert_eq!(cached, stranger);

    service.fake.respond(
        200,
        json!({"nickname": "Alice2", "avatar": "https://example.com/alice2.png"}),
    );
    let refreshed = run(
        &bridge,
        "get_stranger_info",
        json!({"user_id": user, "no_cache": true}),
    )
    .await
    .unwrap();
    assert_eq!(refreshed["nickname"], "Alice2");

    service.fake.respond(403, json!({"code":11253}));
    let failed = run(
        &bridge,
        "get_stranger_info",
        json!({"user_id":user,"no_cache":true}),
    )
    .await;
    assert!(matches!(failed, Err(ActionError::Platform(error)) if error.code() == Some(11253)));

    let requests = service.fake.requests();
    assert_eq!(requests[0].path, "/users/@me");
    assert_eq!(requests[1].path, "/v2/users/USER/info");
    assert_eq!(requests[2].path, "/v2/users/USER/info");
    assert_eq!(requests[3].path, "/v2/users/USER/info");
}

#[tokio::test]
async fn friends_are_observed_private_users_even_without_fresh_nicknames() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let mut mappings = CustomMappings::default();
    mappings.users.insert("PRESET".into(), 10);
    mappings.users.insert("AVATAR".into(), 11);
    mappings.users.insert("OLD".into(), 12);
    store
        .identities()
        .apply_custom_mappings(&mappings, 10_000)
        .await
        .unwrap();
    observe_member(&bridge, "GROUP_ONLY", now(), "Group name").await;
    for (user, time, data) in [
        (
            "AVATAR",
            now(),
            json!({"user_openid":"AVATAR", "avatar":"avatar"}),
        ),
        (
            "OLD",
            now() - 1200,
            json!({"user_openid":"OLD", "username":"old"}),
        ),
        ("ID_ONLY", now(), json!({"user_openid":"ID_ONLY"})),
    ] {
        let event = qbridge_qq::Envelope::parse(
            None,
            "C2C_MESSAGE_CREATE",
            json!({"id":user, "timestamp":time, "author":data}),
        );
        assert!(bridge.translate(event).await.is_some());
    }
    let id_only = store
        .identities()
        .identity(IdentityKind::User, "ID_ONLY")
        .await
        .unwrap();
    assert_eq!(
        run(&bridge, "get_friend_list", json!({})).await.unwrap(),
        json!([
            {"user_id":11, "nickname":"", "remark":""},
            {"user_id":12, "nickname":"", "remark":""},
            {"user_id":id_only, "nickname":"", "remark":""},
        ])
    );
    assert!(service.fake.requests().is_empty());
    service.fake.respond(200, json!({"username":"fresh"}));
    assert_eq!(
        run(&bridge, "get_stranger_info", json!({"user_id":11}))
            .await
            .unwrap()["nickname"],
        "fresh"
    );
    service.fake.respond(403, json!({"code":11253}));
    assert!(
        matches!(run(&bridge, "get_stranger_info", json!({"user_id":12})).await, Err(ActionError::Platform(error)) if error.code() == Some(11253))
    );
    assert_eq!(service.fake.requests().len(), 2);
}

#[tokio::test]
async fn manages_media_images() {
    let service = service().await;
    let bridge = service.bridge(memory_store());

    let upload_url = format!("{}/upload-media", service.base);
    service
        .fake
        .respond(200, json!({"upload_id": "U1", "presigned_url": upload_url}));
    service.fake.respond(200, json!({}));
    service.fake.respond(
        200,
        json!({"image_id": "IMG-1", "url": "qqbot-media://image/v1/abc"}),
    );
    let uploaded = run(
        &bridge,
        "upload_media_image",
        json!({"file": "base64://QUJD", "name": "test.png"}),
    )
    .await
    .unwrap();
    assert_eq!(uploaded["image_id"], "IMG-1");
    assert_eq!(uploaded["url"], "qqbot-media://image/v1/abc");

    service.fake.respond(
        200,
        json!({"images": [{"image_id": "IMG-1"}], "next_cursor": "", "total": 1}),
    );
    let list = run(&bridge, "get_media_image_list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["total"], 1);

    service.fake.respond(200, json!({}));
    run(&bridge, "delete_media_image", json!({"image_id": "IMG-1"}))
        .await
        .unwrap();

    let requests = service.fake.requests();
    assert_eq!(requests[0].path, "/v2/media-images/prepare");
    assert_eq!(requests[1].path, "/upload-media");
    assert_eq!(requests[2].path, "/v2/media-images/complete");
    assert_eq!(requests[3].path, "/v2/media-images");
    assert_eq!(requests[4].method, "DELETE");
    assert_eq!(requests[4].path, "/v2/media-images/IMG-1/delete");
}

#[tokio::test]
async fn uploads_a_url_image_to_the_media_library() {
    let service = service().await;
    let bridge = service.bridge(memory_store());
    service.fake.respond(
        200,
        json!({"upload_id":"U", "presigned_url":format!("{}/put", service.base)}),
    );
    service.fake.respond(200, json!({}));
    service.fake.respond(
        200,
        json!({"image_id":"I", "url":"qqbot-media://image/v1/T"}),
    );
    let result = run(
        &bridge,
        "upload_media_image",
        json!({"file":service.image_url()}),
    )
    .await
    .unwrap();
    assert_eq!(result["image_id"], "I");
    let requests = service.fake.requests();
    assert_eq!(
        requests[0].body["file_size"],
        include_bytes!("../examples/assets/test.png").len()
    );
    assert_eq!(requests[0].body["content_type"], "image/png");
}
