mod common;
#[path = "events/faces.rs"]
mod faces;

use common::*;
use qbridge::{
    bridge::Bridge,
    store::{IdentityKind, Store},
};
use qbridge_ob11::{
    Action, Event, EventKind, MessageFormat,
    action::{GetGroupMemberInfo, MessageRef},
};
use qbridge_qq::Envelope;
use serde_json::{Value, json};

fn event_value(event: &Event) -> Value {
    event.to_value(MessageFormat::Array)
}

#[tokio::test]
async fn rereads_inbound_numbers_after_reopen_and_old_number_reuse() {
    let service = service().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("messages.sqlite");
    let store = Store::open(&path, "app").unwrap();
    let mut mappings = qbridge::store::CustomMappings::default();
    mappings.groups.insert("GROUP".into(), 300);
    mappings.users.insert("AUTHOR".into(), 31);
    mappings.users.insert("MENTION".into(), 32);
    store
        .identities()
        .apply_custom_mappings(&mappings, 10_000)
        .await
        .unwrap();
    let bridge = service.bridge(store.clone());
    bridge.state().set_bot_id("BOT_AT_RECEIVE").await;
    let incoming = Envelope::parse(
        Some("OUTER-EVENT".into()),
        "GROUP_MESSAGE_CREATE",
        json!({
            "id":"QQ-MESSAGE", "group_openid":"GROUP", "timestamp":now(),
            "author":{"member_openid":"AUTHOR","username":"Alice","member_nickname":"名片"},
            "content":"<@BOT_AT_RECEIVE> <@FLAGGED_BOT> hello <@MENTION>",
            "mentions":[{"member_openid":"FLAGGED_BOT","is_you":true}],
        }),
    );
    let pushed = event_value(&bridge.translate(incoming).await.unwrap());
    let message_id = i32::try_from(pushed["message_id"].as_i64().unwrap()).unwrap();
    assert_eq!(pushed["user_id"], 31);
    assert_eq!(pushed["group_id"], 300);
    assert_eq!(
        pushed["raw_message"],
        "[CQ:at,qq=10000] [CQ:at,qq=10000] hello [CQ:at,qq=32]"
    );

    mappings
        .groups
        .extend([("GROUP".into(), 301), ("OTHER_GROUP".into(), 300)]);
    mappings.users.extend([
        ("AUTHOR".into(), 41),
        ("MENTION".into(), 42),
        ("OTHER".into(), 32),
    ]);
    store
        .identities()
        .apply_custom_mappings(&mappings, 10_000)
        .await
        .unwrap();
    drop(bridge);
    drop(store);

    let reopened = service.bridge(Store::open(&path, "app").unwrap());
    let cached = qbridge::bridge::query::get_msg(
        &reopened,
        qbridge_ob11::action::MessageRef { message_id },
        now(),
    )
    .await
    .unwrap();
    assert_eq!(cached["message_id"], message_id);
    assert_eq!(cached["group_id"], 301);
    assert_eq!(cached["user_id"], 41);
    assert_eq!(cached["sender"]["user_id"], 41);
    assert_eq!(cached["sender"]["card"], "名片");
    assert_eq!(
        cached["raw_message"],
        "[CQ:at,qq=10000] [CQ:at,qq=10000] hello [CQ:at,qq=42]"
    );
    assert_eq!(cached["to_me"], true);
    assert_eq!(cached["qq"]["event_id"], "OUTER-EVENT");
    assert!(cached["qq"]["data"]["mentions"][0].get("is_you").is_none());
    assert!(service.fake.requests().is_empty());
}

#[tokio::test]
async fn translates_c2c_messages_and_caches_content() {
    let service = service().await;
    let store = memory_store();
    service.fake.respond(200, json!({}));
    let bridge = service.bridge(store.clone());
    let envelope = Envelope::from_json(&json!({
        "id": "EVENT",
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": "OFFICIAL",
            "content": "hello",
            "timestamp": "2099-01-01T00:00:00Z",
            "author": {"user_openid": "USER", "username": "Alice"},
            "message_scene": {"ext": ["msg_idx=REF"]},
            "attachments": [{
                "content_type": "image/png",
                "url": "https://example.com/a.png",
                "filename": "a.png"
            }]
        }
    }))
    .unwrap();
    let event = bridge.translate(envelope).await.unwrap();
    let value = event_value(&event);
    assert_eq!(value["post_type"], "message");
    assert_eq!(value["message_type"], "private");
    assert_eq!(value["sub_type"], "friend");
    assert!(value["message_id"].as_i64().unwrap() > 0);
    assert_eq!(value["message"][0]["type"], "text");
    assert_eq!(value["message"][0]["data"]["text"], "hello");
    assert_eq!(value["message"][1]["type"], "image");
    assert_eq!(
        value["message"][1]["data"]["url"],
        "https://example.com/a.png"
    );
    assert_eq!(value["sender"]["nickname"], "Alice");
    assert_eq!(value["to_me"], true);
    assert_eq!(value["qq"]["message_id"], "OFFICIAL");
    assert_eq!(value["qq"]["event_type"], "C2C_MESSAGE_CREATE");
    assert_eq!(value["qq"]["author"]["user_openid"], "USER");

    let id = value["message_id"].as_i64().unwrap() as i32;
    let cached = qbridge::bridge::query::get_msg(
        &bridge,
        qbridge_ob11::action::MessageRef { message_id: id },
        0,
    )
    .await
    .unwrap();
    assert_eq!(cached["message_id"], id);
    assert_eq!(cached["message"][0]["data"]["text"], "hello");
    let user = store
        .identities()
        .identity(IdentityKind::User, "USER")
        .await
        .unwrap();
    assert_eq!(value["user_id"], user);
    let quote = store
        .messages()
        .quote(&private_peer("USER"), id, 0)
        .await
        .unwrap();
    assert_eq!(quote.reference.as_deref(), Some("REF"));
}

#[tokio::test]
async fn c2c_replies_use_local_ids_in_events_and_get_msg() {
    let service = service().await;
    let bridge = service.bridge(memory_store());
    let time = now();
    let incoming = |id: &str, content: &str, ext: &[&str]| {
        Envelope::parse(
            None,
            "C2C_MESSAGE_CREATE",
            json!({
                "id": id, "timestamp": time, "author": {"user_openid": "USER"},
                "content": content, "message_scene": {"ext": ext},
            }),
        )
    };
    let a = event_value(
        &bridge
            .translate(incoming("A", "original", &["msg_idx=REFIDX_A=x"]))
            .await
            .unwrap(),
    );
    let a_id = a["message_id"].to_string();
    let b = bridge
        .translate(incoming(
            "B",
            "  answer",
            &["ref_msg_idx=REFIDX_A=x", "msg_idx=REFIDX_B"],
        ))
        .await
        .unwrap();
    let b_event = event_value(&b);
    assert_eq!(
        b_event["message"],
        json!([
            {"type": "reply", "data": {"id": a_id}},
            {"type": "text", "data": {"text": " answer"}},
        ])
    );
    assert_eq!(
        b_event["raw_message"],
        format!("[CQ:reply,id={a_id}] answer")
    );
    assert_eq!(
        b.to_value(MessageFormat::String)["message"],
        b_event["raw_message"]
    );
    assert_eq!(b_event["qq"]["data"]["content"], "  answer");
    assert_eq!(
        b_event["qq"]["message_scene"]["ext"][0],
        "ref_msg_idx=REFIDX_A=x"
    );

    let c = event_value(
        &bridge
            .translate(incoming(
                "C",
                " ",
                &["ref_msg_idx=REFIDX_B", "msg_idx=REFIDX_B"],
            ))
            .await
            .unwrap(),
    );
    assert_eq!(
        c["message"],
        json!([
            {"type": "reply", "data": {"id": b_event["message_id"].to_string()}},
        ])
    );

    for pushed in [b_event, c] {
        let message_id = i32::try_from(pushed["message_id"].as_i64().unwrap()).unwrap();
        let cached = qbridge::bridge::query::get_msg(&bridge, MessageRef { message_id }, time)
            .await
            .unwrap();
        assert_eq!(cached["message"], pushed["message"]);
        assert_eq!(cached["raw_message"], pushed["raw_message"]);
        assert_eq!(cached["qq"]["data"], pushed["qq"]["data"]);
    }
}

#[tokio::test]
async fn missing_private_quotes_use_the_first_usable_snapshot_and_reuse_its_id() {
    let service = service().await;
    let bridge = service.bridge(memory_store());
    let time = now();
    let incoming = |id: &str, user: &str, elements: Value| {
        Envelope::parse(
            None,
            "C2C_MESSAGE_CREATE",
            json!({
                "id": id, "timestamp": time - 10, "author": {"user_openid": user},
                "content": "  reply", "message_scene": {"ext": ["ref_msg_idx=REFIDX_A=x"]},
                "msg_elements": elements,
            }),
        )
    };
    let first = "https://example.com/first.png";
    let second = "https://example.com/second.jpg";
    let literal = " [CQ:at,qq=10000]";
    let pushed = bridge
        .translate(incoming(
            "B",
            "USER",
            json!([
                {"msg_idx": "REFIDX_A", "content": "wrong index"},
                {"msg_idx": "REFIDX_A=x", "attachments": [{"content_type": "audio/mpeg", "url": first}]},
                {"msg_idx": "REFIDX_A=x", "content": literal, "attachments": [
                    {"content_type": "image/png", "url": first},
                    {"content_type": "image/png", "url": ""},
                    {"content_type": "image/jpeg", "url": second},
                ]},
                {"msg_idx": "REFIDX_A=x", "content": "later match"},
            ]),
        ))
        .await
        .unwrap();
    let pushed = event_value(&pushed);
    assert_eq!(pushed["message"][0]["type"], "reply");
    let reply_id = pushed["message"][0]["data"]["id"].as_str().unwrap();
    assert_eq!(
        pushed["raw_message"],
        format!("[CQ:reply,id={reply_id}] reply")
    );

    let message_id = reply_id.parse().unwrap();
    let snapshot = qbridge::bridge::query::get_msg(&bridge, MessageRef { message_id }, now())
        .await
        .unwrap();
    assert_eq!(snapshot["message_id"], message_id);
    assert_eq!(snapshot["real_id"], message_id);
    assert_eq!(snapshot["user_id"], 0);
    assert_eq!(snapshot["sender"]["user_id"], 0);
    assert_eq!(snapshot["message_type"], "private");
    assert!(snapshot["time"].as_i64().unwrap() >= time);
    assert_eq!(
        snapshot["message"],
        json!([
            {"type": "image", "data": {"url": first, "file": first}},
            {"type": "image", "data": {"url": second, "file": second}},
            {"type": "text", "data": {"text": literal}},
        ])
    );
    assert!(
        snapshot["raw_message"]
            .as_str()
            .unwrap()
            .ends_with(" &#91;CQ:at,qq=10000&#93;")
    );
    assert_eq!(
        qbridge::bridge::query::get_image(&bridge, second, now())
            .await
            .unwrap()["url"],
        second
    );

    let same = event_value(
        &bridge
            .translate(incoming("C", "USER", json!([])))
            .await
            .unwrap(),
    );
    assert_eq!(same["message"][0], pushed["message"][0]);
    let other = event_value(
        &bridge
            .translate(incoming("X", "OTHER", json!([])))
            .await
            .unwrap(),
    );
    assert_eq!(
        other["message"],
        json!([{"type": "text", "data": {"text": " reply"}}])
    );
    let duplicate = incoming(
        "X",
        "OTHER",
        json!([{"msg_idx": "REFIDX_A=x", "content": "duplicate"}]),
    );
    assert!(bridge.translate(duplicate).await.is_none());
    let empty = incoming(
        "Y",
        "OTHER",
        json!([
            null,
            {"msg_idx": "REFIDX_A=x", "content": "", "attachments": [null, {"content_type":"image/png"}]},
        ]),
    );
    let empty = event_value(&bridge.translate(empty).await.unwrap());
    assert_eq!(empty["message"], other["message"]);
}

#[tokio::test]
async fn expired_quotes_rebuild_once_for_concurrent_reads_without_extending_the_snapshot_ttl() {
    let service = service().await;
    let store = memory_store();
    let bridge = service
        .bridge_with_cache(
            store.clone(),
            qbridge::bridge::CachePolicy {
                inbound_ttl_secs: 30,
                ..Default::default()
            },
        )
        .with_prepend_self_mention_on_group_at(true);
    let time = now();
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let original = json!([{"type": "text", "data": {"text": "original"}}]);
    let real_id = store
        .messages()
        .save_outbound(
            &group_peer("GROUP"),
            "A",
            time - 1,
            time + 10,
            &original,
            Some("REFIDX_A"),
        )
        .await
        .unwrap();
    let incoming = Envelope::parse(
        None,
        "GROUP_AT_MESSAGE_CREATE",
        json!({
            "id": "B", "group_openid": "GROUP", "timestamp": time,
            "author": {"member_openid": "SENDER"}, "content": " ",
            "message_scene": {"ext": ["ref_msg_idx=REFIDX_A"]},
            "msg_elements": [{"msg_idx": "REFIDX_A", "content": "preview"}],
        }),
    );
    let pushed = event_value(&bridge.translate(incoming).await.unwrap());
    assert_eq!(pushed["message"][0]["data"]["id"], real_id.to_string());
    let message_id = i32::try_from(pushed["message_id"].as_i64().unwrap()).unwrap();
    let read = |at| qbridge::bridge::query::get_msg(&bridge, MessageRef { message_id }, at);
    let (left, right) = tokio::join!(read(time + 10), read(time + 10));
    let rebuilt = left.unwrap();
    assert_eq!(right.unwrap()["message"], rebuilt["message"]);
    let id = rebuilt["message"][0]["data"]["id"].as_str().unwrap();
    let snapshot_id = id.parse::<i32>().unwrap();
    assert_ne!(snapshot_id, real_id);
    assert_eq!(
        rebuilt["raw_message"],
        format!("[CQ:reply,id={id}][CQ:at,qq=10000] ")
    );
    assert_eq!(rebuilt["message"][1], pushed["message"][1]);
    assert_eq!(rebuilt["message"][2], pushed["message"][2]);
    let snapshot = qbridge::bridge::query::get_msg(
        &bridge,
        MessageRef {
            message_id: snapshot_id,
        },
        time + 39,
    )
    .await
    .unwrap();
    assert_eq!(snapshot["time"], time + 10);
    assert_eq!(snapshot["group_id"], group);
    assert_eq!(snapshot["raw_message"], "preview");

    // An existing outbound message can acquire a fresh expiry on stream updates.
    store
        .messages()
        .update_outbound(real_id, time + 11, time + 20, &original, None)
        .await
        .unwrap();
    assert_eq!(
        read(time + 11).await.unwrap()["message"][0]["data"]["id"],
        real_id.to_string()
    );
    assert_eq!(
        read(time + 39).await.unwrap()["message"][0]["data"]["id"],
        id
    );
    assert_eq!(
        qbridge::bridge::query::get_msg(
            &bridge,
            MessageRef {
                message_id: snapshot_id
            },
            time + 40
        )
        .await,
        Err(qbridge::error::ActionError::NotFound(
            qbridge::error::NotFoundKind::MessageNotCached
        ))
    );
    let fresh = read(time + 40).await.unwrap();
    assert_ne!(fresh["message"][0]["data"]["id"], id);
}

#[tokio::test]
async fn group_replies_select_the_latest_unexpired_message_in_the_same_conversation() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let time = now();
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let peer = group_peer("GROUP");
    let reference = Some("REFIDX_SHARED");
    let original = message_event("group", group, "original", time);
    let older_id = cache_inbound(
        &store,
        &peer,
        "OLDER",
        time,
        time + 120,
        &original,
        reference,
    )
    .await
    .unwrap()
    .unwrap();
    let bot_id = store
        .messages()
        .save_outbound(
            &peer,
            "BOT",
            time,
            time + 60,
            &original["message"],
            reference,
        )
        .await
        .unwrap();

    for (scope, kind, id, expires) in [
        (peer, IdentityKind::Group, "EXPIRED", time - 1),
        (
            group_peer("OTHER"),
            IdentityKind::Group,
            "OTHER-GROUP",
            time + 300,
        ),
        (
            private_peer("GROUP"),
            IdentityKind::User,
            "PRIVATE",
            time + 300,
        ),
    ] {
        store
            .identities()
            .identity(kind, scope.openid())
            .await
            .unwrap();
        store
            .messages()
            .save_outbound(
                &scope,
                id,
                time - 10,
                expires,
                &original["message"],
                reference,
            )
            .await
            .unwrap();
    }

    let incoming = Envelope::parse(
        None,
        "GROUP_MESSAGE_CREATE",
        json!({
            "id": "ANSWER", "timestamp": time, "group_openid": "GROUP",
            "author": {"member_openid": "SENDER"}, "content": " \tanswer\n",
            "message_scene": {"ext": ["ref_msg_idx=REFIDX_SHARED"]},
        }),
    );
    let pushed = event_value(&bridge.translate(incoming).await.unwrap());
    let reply = |id: i32| json!({"type": "reply", "data": {"id": id.to_string()}});
    let text = json!({"type": "text", "data": {"text": "\tanswer\n"}});
    assert_eq!(pushed["message"], json!([reply(bot_id), text]));

    let message_id = i32::try_from(pushed["message_id"].as_i64().unwrap()).unwrap();
    for (at, expected) in [
        (time + 60, json!([reply(older_id), text])),
        (time + 120, json!([text])),
    ] {
        let cached = qbridge::bridge::query::get_msg(&bridge, MessageRef { message_id }, at)
            .await
            .unwrap();
        assert_eq!(cached["message"], expected);
    }
}

#[tokio::test]
async fn translates_group_messages_with_member_identity_and_reference() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let envelope = Envelope::from_json(&json!({
        "t": "GROUP_AT_MESSAGE_CREATE",
        "d": {
            "id": "OFFICIAL",
            "content": "hello",
            "timestamp": "2099-01-01T00:00:00Z",
            "group_openid": "GROUP",
            "author": {"member_openid": "MEMBER", "username": "Bob", "member_role": "admin"},
            "message_scene": {"ext": ["msg_idx=REF-G"]}
        }
    }))
    .unwrap();
    let event = bridge.translate(envelope).await.unwrap();
    let value = event_value(&event);
    assert_eq!(value["message_type"], "group");
    assert_eq!(value["sub_type"], "normal");
    assert_eq!(value["anonymous"], Value::Null);
    assert_eq!(value["sender"]["role"], "admin");
    assert_eq!(value["to_me"], true);
    assert_eq!(value["qq"]["event_type"], "GROUP_AT_MESSAGE_CREATE");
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
    assert_eq!(value["group_id"], group);
    assert_eq!(value["user_id"], member);
    let id = value["message_id"].as_i64().unwrap() as i32;
    let quote = store
        .messages()
        .quote(&group_peer("GROUP"), id, 0)
        .await
        .unwrap();
    assert_eq!(quote.reference.as_deref(), Some("REF-G"));
}

#[tokio::test]
async fn duplicate_official_messages_are_dropped() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store);
    let json = json!({
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": "OFFICIAL",
            "content": "hello",
            "timestamp": "2099-01-01T00:00:00Z",
            "author": {"user_openid": "USER"}
        }
    });
    assert!(
        bridge
            .translate(Envelope::from_json(&json).unwrap())
            .await
            .is_some()
    );
    assert!(
        bridge
            .translate(Envelope::from_json(&json).unwrap())
            .await
            .is_none()
    );
}

#[tokio::test]
async fn translates_group_and_friend_notices() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let group_event = Envelope::from_json(&json!({
        "id": "E1",
        "t": "GROUP_ADD_ROBOT",
        "d": {"group_openid": "GROUP", "op_member_openid": "MEMBER", "timestamp": "2099-01-01T00:00:00Z"}
    }))
    .unwrap();
    let event = bridge.translate(group_event).await.unwrap();
    let value = event_value(&event);
    assert_eq!(value["post_type"], "notice");
    assert_eq!(value["notice_type"], "group_increase");
    assert_eq!(value["sub_type"], "invite");
    assert_eq!(value["qq"]["event_type"], "GROUP_ADD_ROBOT");
    assert_eq!(value["qq"]["event_id"], "E1");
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
    assert_eq!(value["group_id"], group);
    assert_eq!(value["user_id"], value["self_id"]);
    assert_eq!(value["operator_id"], member);

    let friend_event = Envelope::from_json(&json!({
        "t": "FRIEND_ADD",
        "d": {"openid": "USER", "timestamp": "2099-01-01T00:00:00Z"}
    }))
    .unwrap();
    let event = bridge.translate(friend_event).await.unwrap();
    let value = event_value(&event);
    assert_eq!(value["notice_type"], "friend_add");
    assert!(value["group_id"].is_null());
}

#[tokio::test]
async fn translates_interaction_notices() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store);
    let envelope = Envelope::from_json(&json!({
        "t": "INTERACTION_CREATE",
        "d": {
            "id": "I1",
            "type": 11,
            "chat_type": 1,
            "group_openid": "GROUP",
            "group_member_openid": "MEMBER",
            "timestamp": "2099-01-01T00:00:00Z"
        }
    }))
    .unwrap();
    let event = bridge.translate(envelope).await.unwrap();
    let value = event_value(&event);
    assert_eq!(value["notice_type"], "interaction");
    assert_eq!(value["sub_type"], "button");
    assert_eq!(value["interaction_id"], "I1");
    assert_eq!(value["qq"]["event_type"], "INTERACTION_CREATE");
}

#[tokio::test]
async fn translates_remaining_group_and_c2c_notices() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store);
    let cases = [
        (
            "GROUP_DEL_ROBOT",
            json!({"group_openid": "GROUP", "op_member_openid": "MEMBER", "timestamp": "2099-01-01T00:00:00Z"}),
            "group_decrease",
        ),
        (
            "GROUP_MSG_RECEIVE",
            json!({"group_openid": "GROUP", "op_member_openid": "MEMBER", "timestamp": "2099-01-01T00:00:00Z"}),
            "group_receive",
        ),
        (
            "GROUP_MSG_REJECT",
            json!({"group_openid": "GROUP", "op_member_openid": "MEMBER", "timestamp": "2099-01-01T00:00:00Z"}),
            "group_reject",
        ),
        (
            "C2C_MSG_RECEIVE",
            json!({"openid": "USER", "timestamp": "2099-01-01T00:00:00Z"}),
            "c2c_msg_receive",
        ),
        (
            "C2C_MSG_REJECT",
            json!({"openid": "USER", "timestamp": "2099-01-01T00:00:00Z"}),
            "c2c_msg_reject",
        ),
        (
            "FRIEND_DEL",
            json!({"openid": "USER", "timestamp": "2099-01-01T00:00:00Z"}),
            "friend_decrease",
        ),
    ];
    for (event_type, data, expected) in cases {
        let envelope = Envelope::from_json(&json!({"t": event_type, "d": data})).unwrap();
        let event = bridge.translate(envelope).await.unwrap();
        let value = event_value(&event);
        assert_eq!(value["notice_type"], expected, "{event_type}");
        assert_eq!(value["qq"]["event_type"], event_type);
    }
}

#[tokio::test]
async fn translates_group_member_and_join_request_events() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let joined = now() - 30;
    let add = Envelope::from_json(&json!({
        "t": "GROUP_MEMBER_ADD",
        "d": {
            "group_openid": "GROUP",
            "member_openid": "MEMBER",
            "timestamp": joined
        }
    }))
    .unwrap();
    let value = event_value(&bridge.translate(add).await.unwrap());
    assert_eq!(value["notice_type"], "group_increase");
    assert_eq!(value["sub_type"], "approve");
    assert_eq!(value["qq"]["event_type"], "GROUP_MEMBER_ADD");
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
    assert_eq!(value["group_id"], group);
    assert_eq!(value["user_id"], member);
    assert_eq!(
        member_profile(&bridge, group, member).await["join_time"],
        joined
    );

    let remove = Envelope::from_json(&json!({
        "t": "GROUP_MEMBER_REMOVE",
        "d": {
            "group_openid": "GROUP",
            "member_openid": "MEMBER",
            "timestamp": 1795140226
        }
    }))
    .unwrap();
    let value = event_value(&bridge.translate(remove).await.unwrap());
    assert_eq!(value["notice_type"], "group_decrease");
    assert_eq!(value["sub_type"], "leave");
    assert_eq!(value["time"], 1795140226);
    assert!(value["operator_id"].is_null());
    assert_eq!(
        bridge
            .execute(Action::GetGroupMemberList(
                qbridge_ob11::action::GetGroupMemberList { group_id: group }
            ))
            .await
            .unwrap(),
        json!([])
    );

    let join = Envelope::from_json(&json!({
        "t": "GROUP_JOIN_REQUEST",
        "d": {
            "group_openid": "GROUP",
            "join_request_id": "JOIN",
            "member_openid": "APPLICANT",
            "apply_at": "2099-01-01T00:00:00Z",
            "risk_tips": "注意安全"
        }
    }))
    .unwrap();
    let value = event_value(&bridge.translate(join).await.unwrap());
    assert_eq!(value["post_type"], "request");
    assert_eq!(value["request_type"], "group");
    assert_eq!(value["sub_type"], "add");
    assert_eq!(value["comment"], "注意安全");
    let applicant = store
        .identities()
        .identity(IdentityKind::User, "APPLICANT")
        .await
        .unwrap();
    assert_eq!(value["user_id"], applicant);
    let flag = value["flag"].as_str().unwrap();
    assert!(flag.starts_with(&format!("qq_group:{group}:{applicant}:JOIN")));
}

#[tokio::test]
async fn maps_optional_group_operator_when_qq_includes_it() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store);
    let remove = Envelope::from_json(&json!({
        "t": "GROUP_MEMBER_REMOVE",
        "d": {
            "group_openid": "GROUP",
            "member_openid": "MEMBER",
            "op_member_openid": "OPERATOR",
            "timestamp": 1795140226
        }
    }))
    .unwrap();
    let value = event_value(&bridge.translate(remove).await.unwrap());
    assert_eq!(value["notice_type"], "group_decrease");
    assert_eq!(value["sub_type"], "kick");
    assert!(!value["operator_id"].is_null());
}

#[tokio::test]
async fn maps_audio_and_video_attachments() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store);
    let envelope = Envelope::from_json(&json!({
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": "OFFICIAL",
            "content": "",
            "timestamp": "2099-01-01T00:00:00Z",
            "author": {"user_openid": "USER"},
            "attachments": [
                {"content_type": "audio/mpeg", "url": "https://example.com/a.mp3"},
                {"content_type": "video/mp4", "url": "https://example.com/a.mp4"}
            ]
        }
    }))
    .unwrap();
    let event = bridge.translate(envelope).await.unwrap();
    let value = event_value(&event);
    assert_eq!(value["message"][0]["type"], "record");
    assert_eq!(value["message"][1]["type"], "video");
}

#[tokio::test]
async fn maps_unknown_attachments_to_a_custom_segment() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store);
    let envelope = Envelope::from_json(&json!({
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": "OFFICIAL",
            "content": "",
            "timestamp": "2099-01-01T00:00:00Z",
            "author": {"user_openid": "USER"},
            "attachments": [{
                "content_type": "application/zip",
                "url": "https://example.com/a.zip",
                "filename": "a.zip"
            }]
        }
    }))
    .unwrap();
    let event = bridge.translate(envelope).await.unwrap();
    let value = event_value(&event);
    assert_eq!(value["message"][0]["type"], "qq_attachment");
    assert_eq!(
        value["message"][0]["data"]["url"],
        "https://example.com/a.zip"
    );
}

#[tokio::test]
async fn ready_updates_the_bot_nickname_and_unknown_events_are_ignored() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store);
    let ready = Envelope::from_json(&json!({
        "t": "READY",
        "d": {"session_id": "S", "user": {"username": "Bot Name"}}
    }))
    .unwrap();
    assert!(bridge.translate(ready).await.is_none());
    assert_eq!(bridge.state().nickname().await, "Bot Name");

    let unknown = Envelope::from_json(&json!({"t": "SOMETHING_NEW", "d": {}})).unwrap();
    assert!(bridge.translate(unknown).await.is_none());
}

#[tokio::test]
async fn malformed_events_are_skipped() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let malformed = Envelope::from_json(&json!({
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": "OFFICIAL",
            "content": "hello",
            "timestamp": "not-a-timestamp",
            "author": {"user_openid": "USER"}
        }
    }))
    .unwrap();
    assert!(bridge.translate(malformed).await.is_none());
    assert_eq!(store.clean_expired(0).await.unwrap(), 0);
}

#[tokio::test]
async fn group_message_scene_reference_is_stored_for_quotes() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let envelope = Envelope::from_json(&json!({
        "t": "GROUP_MESSAGE_CREATE",
        "d": {
            "id": "OFFICIAL",
            "content": "hello",
            "timestamp": "2099-01-01T00:00:00Z",
            "group_openid": "GROUP",
            "author": {"member_openid": "MEMBER"},
            "message_scene": {"ext": ["msg_idx=REF"]}
        }
    }))
    .unwrap();
    let event = bridge.translate(envelope).await.unwrap();
    let EventKind::Message(message) = &event.kind else {
        panic!("unexpected event")
    };
    let quote = store
        .messages()
        .quote(&group_peer("GROUP"), message.message_id, 0)
        .await
        .unwrap();
    assert_eq!(quote.reference.as_deref(), Some("REF"));
}

#[tokio::test]
async fn group_messages_preserve_explicit_mentions_and_whitespace() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());

    let ready = Envelope::from_json(&json!({
        "t": "READY",
        "d": {"user": {"id": "BOT_OPENID_1", "username": "QBot"}}
    }))
    .unwrap();
    assert!(bridge.translate(ready).await.is_none());

    let at_msg = Envelope::from_json(&json!({
        "t": "GROUP_AT_MESSAGE_CREATE",
        "d": {
            "id": "G-AT-1",
            "content": "  <@!BOT_OPENID_1>   /ping <@!OTHER_MEMBER> <qqbot-at-everyone />",
            "timestamp": "2099-01-01T00:00:00Z",
            "group_openid": "GROUP",
            "author": {"member_openid": "SENDER"}
        }
    }))
    .unwrap();
    let value = event_value(&bridge.translate(at_msg).await.unwrap());
    let other_id = store
        .identities()
        .identity(IdentityKind::User, "OTHER_MEMBER")
        .await
        .unwrap();
    assert_eq!(value["to_me"], true);
    assert_eq!(
        value["message"],
        json!([
            {"type": "text", "data": {"text": "  "}},
            {"type": "at", "data": {"qq": "10000"}},
            {"type": "text", "data": {"text": "   /ping "}},
            {"type": "at", "data": {"qq": other_id.to_string()}},
            {"type": "text", "data": {"text": " "}},
            {"type": "at", "data": {"qq": "all"}},
        ])
    );

    let plain_msg = Envelope::from_json(&json!({
        "t": "GROUP_MESSAGE_CREATE",
        "d": {
            "id": "G-PLAIN-1",
            "content": "hi <@!OTHER_MEMBER>",
            "mentions": [{"member_openid": "OTHER_MEMBER", "bot": true}],
            "timestamp": "2099-01-01T00:00:00Z",
            "group_openid": "GROUP",
            "author": {"member_openid": "SENDER"}
        }
    }))
    .unwrap();
    let plain_value = event_value(&bridge.translate(plain_msg).await.unwrap());
    assert_eq!(plain_value["to_me"], false);
    assert_eq!(
        plain_value["message"],
        json!([
            {"type": "text", "data": {"text": "hi "}},
            {"type": "at", "data": {"qq": other_id.to_string()}},
        ])
    );

    let group_msg_mentioning_bot = Envelope::from_json(&json!({
        "t": "GROUP_MESSAGE_CREATE",
        "d": {
            "id": "G-PLAIN-2",
            "content": "<@BOT_OPENID_1> 111",
            "mentions": [{"member_openid": "BOT_OPENID_1", "bot": true}],
            "timestamp": "2099-01-01T00:00:00Z",
            "group_openid": "GROUP",
            "author": {"member_openid": "SENDER"}
        }
    }))
    .unwrap();
    let bot_mention_value = event_value(&bridge.translate(group_msg_mentioning_bot).await.unwrap());
    assert_eq!(bot_mention_value["to_me"], true);
    assert_eq!(bot_mention_value["raw_message"], "[CQ:at,qq=10000] 111");
    assert_eq!(
        bot_mention_value["message"],
        json!([
            {"type": "at", "data": {"qq": "10000"}},
            {"type": "text", "data": {"text": " 111"}},
        ])
    );
}

#[tokio::test]
async fn group_at_prefix_adds_one_space_and_keeps_existing_segments() {
    let service = service().await;
    let bridge = service
        .bridge(memory_store())
        .with_prepend_self_mention_on_group_at(true);
    let at = json!({"type": "at", "data": {"qq": "10000"}});
    let text = |value: &str| json!({"type": "text", "data": {"text": value}});

    for (id, event_type, content, segments, cq) in [
        (
            "1",
            "GROUP_AT_MESSAGE_CREATE",
            "111",
            json!([at, text(" 111")]),
            "[CQ:at,qq=10000] 111",
        ),
        (
            "2",
            "GROUP_AT_MESSAGE_CREATE",
            " 111\n",
            json!([at, text("  111\n")]),
            "[CQ:at,qq=10000]  111\n",
        ),
        (
            "3",
            "GROUP_AT_MESSAGE_CREATE",
            "<@BOT> 111",
            json!([at, text(" "), at, text(" 111")]),
            "[CQ:at,qq=10000] [CQ:at,qq=10000] 111",
        ),
        (
            "4",
            "GROUP_AT_MESSAGE_CREATE",
            "",
            json!([at, text(" ")]),
            "[CQ:at,qq=10000] ",
        ),
        (
            "5",
            "GROUP_MESSAGE_CREATE",
            "<@BOT> 111",
            json!([at, text(" 111")]),
            "[CQ:at,qq=10000] 111",
        ),
    ] {
        let incoming = Envelope::parse(
            None,
            event_type,
            json!({
                "id": id, "group_openid": "GROUP", "timestamp": now(),
                "author": {"member_openid": "SENDER"},
                "content": content, "mentions": [{"member_openid": "BOT", "is_you": true}],
            }),
        );
        let event = bridge.translate(incoming).await.unwrap();
        let array = event_value(&event);
        let string = event.to_value(MessageFormat::String);
        assert_eq!(array["to_me"], true, "{id}");
        assert_eq!(array["message"], segments, "{id}");
        assert_eq!(array["raw_message"], cq, "{id}");
        assert_eq!(string["message"], cq, "{id}");
    }
}

#[tokio::test]
async fn cached_group_at_reply_and_attachment_use_current_prefix_option_and_preserve_qq_body() {
    let service = service().await;
    let store = memory_store();
    let disabled = service.bridge(store.clone());
    let enabled = service
        .bridge(store.clone())
        .with_prepend_self_mention_on_group_at(true);
    let time = now();
    let original = Envelope::parse(
        None,
        "GROUP_MESSAGE_CREATE",
        json!({
            "id": "ORIGINAL", "group_openid": "GROUP", "timestamp": time,
            "author": {"member_openid": "OTHER"}, "content": "original",
            "message_scene": {"ext": ["msg_idx=REFIDX_PICTURE"]},
        }),
    );
    let original = event_value(&disabled.translate(original).await.unwrap());
    let original_id = original["message_id"].to_string();
    let data = json!({
        "id": "PIC", "group_openid": "GROUP", "timestamp": time,
        "author": {"member_openid": "SENDER"},
        "content": " ", "message_scene": {"ext": ["ref_msg_idx=REFIDX_PICTURE"]},
        "attachments": [{"content_type": "image/png", "url": "https://example.com/a.png"}],
        "mentions": [{"member_openid": "BOT", "is_you": true}], "unknown": [1, null],
    });
    let incoming = Envelope::parse(None, "GROUP_AT_MESSAGE_CREATE", data.clone());
    let pushed = event_value(&disabled.translate(incoming).await.unwrap());
    let message_id = i32::try_from(pushed["message_id"].as_i64().unwrap()).unwrap();
    assert_eq!(pushed["message"].as_array().unwrap().len(), 2);
    assert_eq!(
        pushed["message"][0],
        json!({"type": "reply", "data": {"id": original_id}})
    );
    assert_eq!(pushed["message"][1]["type"], "image");
    let cached = qbridge::bridge::query::get_msg(
        &enabled,
        qbridge_ob11::action::MessageRef { message_id },
        time,
    )
    .await
    .unwrap();
    assert_eq!(
        cached["message"],
        json!([
            pushed["message"][0],
            {"type": "at", "data": {"qq": "10000"}},
            {"type": "text", "data": {"text": " "}},
            pushed["message"][1],
        ])
    );
    let cq_reply = format!("[CQ:reply,id={original_id}]");
    let cq_attachment = pushed["raw_message"]
        .as_str()
        .unwrap()
        .strip_prefix(&cq_reply)
        .unwrap();
    assert_eq!(
        cached["raw_message"],
        format!("{cq_reply}[CQ:at,qq=10000] {cq_attachment}")
    );
    let record = store
        .messages()
        .message(message_id, time)
        .await
        .unwrap()
        .unwrap();
    let qbridge::store::CachedContent::Inbound { data: stored, .. } = record.content else {
        panic!("expected inbound message");
    };
    assert_eq!(stored, data);
}

#[tokio::test]
async fn inbound_messages_capture_member_nickname_avatar_and_union_group_openid() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());

    let group_msg = Envelope::from_json(&json!({
        "t": "GROUP_AT_MESSAGE_CREATE",
        "d": {
            "id": "G-PROF-1",
            "content": "hi",
            "timestamp": "2099-01-01T00:00:00Z",
            "group_openid": "GROUP",
            "union_group_openid": "UNION-GROUP-1",
            "author": {
                "member_openid": "MEMBER",
                "username": "Bob",
                "member_nickname": "群主Bob",
                "avatar": "https://example.com/bob.png",
                "member_role": "owner"
            }
        }
    }))
    .unwrap();
    let group_value = event_value(&bridge.translate(group_msg).await.unwrap());
    assert_eq!(group_value["sender"]["nickname"], "Bob");
    assert_eq!(group_value["sender"]["card"], "群主Bob");
    assert_eq!(
        group_value["qq"]["data"]["union_group_openid"],
        "UNION-GROUP-1"
    );
    let member_id = group_value["user_id"].as_i64().unwrap();
    let group_id = group_value["group_id"].as_i64().unwrap();
    let profile = member_profile(&bridge, group_id, member_id).await;
    assert_eq!(profile["nickname"], "Bob");
    assert_eq!(profile["card"], "群主Bob");
    assert_eq!(profile["role"], "owner");

    let other_group = Envelope::parse(
        None,
        "GROUP_MESSAGE_CREATE",
        json!({
            "id": "G-PROF-2", "timestamp": "2099-01-01T00:00:00Z",
            "group_openid": "OTHER", "author": {"member_openid": "MEMBER", "member_nickname": "新人", "member_role": "admin"}
        }),
    );
    let other = event_value(&bridge.translate(other_group).await.unwrap());
    assert_eq!(other["user_id"], member_id);
    let other_profile =
        member_profile(&bridge, other["group_id"].as_i64().unwrap(), member_id).await;
    assert_eq!(other_profile["nickname"], "");
    assert_eq!(other_profile["card"], "新人");
    assert_eq!(other_profile["role"], "admin");

    let c2c_msg = Envelope::from_json(&json!({
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": "C-PROF-1",
            "content": "hello",
            "timestamp": "2099-01-01T00:00:00Z",
            "author": {
                "user_openid": "MEMBER",
                "nickname": "Alice",
                "avatar": "https://example.com/alice.png"
            }
        }
    }))
    .unwrap();
    let c2c_value = event_value(&bridge.translate(c2c_msg).await.unwrap());
    assert_eq!(c2c_value["sender"]["nickname"], "Alice");
    assert_eq!(c2c_value["user_id"], member_id);
    let friends = bridge.execute(Action::GetFriendList).await.unwrap();
    assert_eq!(
        friends,
        json!([{"user_id": member_id, "nickname": "Alice", "remark": ""}])
    );
    assert_eq!(member_profile(&bridge, group_id, member_id).await, profile);

    store
        .identities()
        .register_custom_mapping(IdentityKind::Group, "GROUP", 25, None, 10_000)
        .await
        .unwrap();
    store
        .identities()
        .register_custom_mapping(IdentityKind::User, "MEMBER", 25, None, 10_000)
        .await
        .unwrap();
    let mut expected = profile;
    expected["group_id"] = json!(25);
    expected["user_id"] = json!(25);
    assert_eq!(member_profile(&bridge, 25, 25).await, expected);
    assert_eq!(
        bridge.execute(Action::GetFriendList).await.unwrap(),
        json!([{"user_id":25,"nickname":"Alice","remark":""}])
    );
}

#[tokio::test]
async fn group_messages_map_angle_bracket_and_qqbot_at_user_mentions() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let envelope = Envelope::from_json(&json!({
        "t": "GROUP_AT_MESSAGE_CREATE",
        "d": {
            "id": "G-AT-FMT-1",
            "content": r#" hi <@MEM_A> and <qqbot-at-user id="MEM_B" /> <@all>"#,
            "timestamp": "2099-01-01T00:00:00Z",
            "group_openid": "GROUP",
            "author": {"member_openid": "SENDER"}
        }
    }))
    .unwrap();
    let value = event_value(&bridge.translate(envelope).await.unwrap());
    let mem_a = store
        .identities()
        .identity(IdentityKind::User, "MEM_A")
        .await
        .unwrap();
    let mem_b = store
        .identities()
        .identity(IdentityKind::User, "MEM_B")
        .await
        .unwrap();
    assert_eq!(
        value["message"],
        json!([
            {"type": "text", "data": {"text": " hi "}},
            {"type": "at", "data": {"qq": mem_a.to_string()}},
            {"type": "text", "data": {"text": " and "}},
            {"type": "at", "data": {"qq": mem_b.to_string()}},
            {"type": "text", "data": {"text": " "}},
            {"type": "at", "data": {"qq": "all"}},
        ])
    );
}

#[tokio::test]
async fn translates_group_add_robot_with_integer_unix_timestamp() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    let envelope = Envelope::from_json(&json!({
        "t": "GROUP_ADD_ROBOT",
        "d": {
            "group_openid": "GROUP_REAL",
            "op_member_openid": "OP_REAL",
            "timestamp": 1_796_194_008
        }
    }))
    .unwrap();
    let value = event_value(&bridge.translate(envelope).await.unwrap());
    assert_eq!(value["post_type"], "notice");
    assert_eq!(value["notice_type"], "group_increase");
    assert_eq!(value["time"], 1_796_194_008);
    assert_eq!(value["qq"]["event_type"], "GROUP_ADD_ROBOT");
}

async fn member_profile(bridge: &Bridge, group_id: i64, user_id: i64) -> Value {
    bridge
        .execute(Action::GetGroupMemberInfo(GetGroupMemberInfo {
            group_id,
            user_id,
            no_cache: false,
        }))
        .await
        .unwrap()
}

#[tokio::test]
async fn group_message_caches_all_group_user_fields_for_author_and_mentions() {
    let service = service().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let store = Store::open(&path, "app").unwrap();
    let bridge = service.bridge(store.clone());
    let time = now();

    let envelope = Envelope::from_json(&json!({
        "t": "GROUP_MESSAGE_CREATE",
        "d": {
            "id": "G-FULL-1",
            "content": "<@BOT_OPENID> <@MENTION_MEMBER> <@ID_ONLY> hi <@all>",
            "timestamp": time,
            "group_openid": "GROUP_FULL",
            "author": {
                "id": "AUTHOR_ID",
                "username": "Alice",
                "avatar": "https://example.com/alice.png",
                "bot": false,
                "union_openid": "AUTHOR_UNION",
                "member_openid": "AUTHOR_MEMBER",
                "member_role": "owner",
                "member_nickname": "群主Alice"
            },
            "mentions": [
                {
                    "id": "BOT_OPENID",
                    "username": "QBridgeBot",
                    "bot": true,
                    "member_openid": "BOT_OPENID",
                    "is_you": true,
                    "scope": "single"
                },
                {"scope": "all"},
                {"member_openid": "ID_ONLY", "is_you": false, "scope": "single"},
                {
                    "id": "MENTION_ID",
                    "username": "Bob",
                    "avatar": "https://example.com/bob.png",
                    "bot": false,
                    "union_openid": "MENTION_UNION",
                    "member_openid": "MENTION_MEMBER",
                    "member_role": "admin",
                    "member_nickname": "管理Bob",
                    "is_you": false,
                    "scope": "single"
                }
            ]
        }
    }))
    .unwrap();
    let event = event_value(&bridge.translate(envelope).await.unwrap());
    assert_eq!(event["to_me"], true);
    assert!(event["qq"]["data"]["mentions"][0].get("is_you").is_none());
    let group_id = event["group_id"].as_i64().unwrap();
    let author_id = event["user_id"].as_i64().unwrap();
    let mention_id = store
        .identities()
        .identity(IdentityKind::User, "MENTION_MEMBER")
        .await
        .unwrap();
    let id_only = store
        .identities()
        .identity(IdentityKind::User, "ID_ONLY")
        .await
        .unwrap()
        .to_string();
    assert!(
        event["message"]
            .as_array()
            .unwrap()
            .iter()
            .any(|part| { part["type"] == "at" && part["data"]["qq"] == id_only.as_str() })
    );
    let author = member_profile(&bridge, group_id, author_id).await;
    assert_eq!(author["nickname"], "Alice");
    assert_eq!(author["card"], "群主Alice");
    assert_eq!(author["role"], "owner");
    assert_eq!(author["last_sent_time"], time);
    assert_eq!(author["join_time"], 0);
    let mention = member_profile(&bridge, group_id, mention_id).await;
    assert_eq!(mention["nickname"], "Bob");
    assert_eq!(mention["card"], "管理Bob");
    assert_eq!(mention["role"], "admin");
    assert_eq!(mention["last_sent_time"], 0);

    for (id, timestamp, nickname, card) in [
        ("G-2", time + 60, "Alice2", "新名片"),
        ("G-OLD", time + 30, "旧昵称", ""),
    ] {
        let message = Envelope::parse(
            None,
            "GROUP_MESSAGE_CREATE",
            json!({
                "id": id, "timestamp": timestamp, "group_openid": "GROUP_FULL",
                "author": {"member_openid": "AUTHOR_MEMBER", "username": nickname, "member_nickname": card}
            }),
        );
        assert!(bridge.translate(message).await.is_some());
    }
    store.clean_expired(time + 10_000).await.unwrap();
    let author = member_profile(&bridge, group_id, author_id).await;
    assert_eq!(author["nickname"], "Alice2");
    assert_eq!(author["card"], "新名片");
    assert_eq!(author["role"], "owner");
    assert_eq!(author["last_sent_time"], time + 60);
    assert!(service.fake.requests().is_empty());

    drop(bridge);
    drop(store);
    let db = rusqlite::Connection::open(path).unwrap();
    let mut statement = db.prepare("SELECT user_openid, avatar_url, union_openid, is_bot FROM group_profile_cache ORDER BY user_openid").unwrap();
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            (
                "AUTHOR_MEMBER".into(),
                "https://example.com/alice.png".into(),
                "AUTHOR_UNION".into(),
                false
            ),
            (
                "MENTION_MEMBER".into(),
                "https://example.com/bob.png".into(),
                "MENTION_UNION".into(),
                false
            ),
        ]
    );
}
