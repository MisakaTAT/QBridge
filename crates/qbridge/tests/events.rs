mod common;

use common::*;
use qbridge::store::{Conversation, IdentityKind};
use qbridge_ob11::{Event, EventKind, MessageFormat};
use qbridge_qq::Envelope;
use serde_json::{Value, json};

fn event_value(event: &Event) -> Value {
    event.to_value(MessageFormat::Array)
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
    let cached = store.message(id, 0).await.unwrap().unwrap();
    assert_eq!(cached["message_id"], id);
    assert_eq!(cached["message"][0]["data"]["text"], "hello");
    let user = store.identity(IdentityKind::User, "USER").await.unwrap();
    assert_eq!(value["user_id"], user);
    let quote = store
        .quote(Conversation::Private(user), id, 0)
        .await
        .unwrap();
    assert_eq!(quote.reference.as_deref(), Some("REF"));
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
    let group = store.identity(IdentityKind::Group, "GROUP").await.unwrap();
    let member = store
        .identity(IdentityKind::Member, "MEMBER")
        .await
        .unwrap();
    assert_eq!(value["group_id"], group);
    assert_eq!(value["user_id"], member);
    let id = value["message_id"].as_i64().unwrap() as i32;
    let quote = store
        .quote(Conversation::Group(group), id, 0)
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
    let group = store.identity(IdentityKind::Group, "GROUP").await.unwrap();
    assert_eq!(value["group_id"], group);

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
    let add = Envelope::from_json(&json!({
        "t": "GROUP_MEMBER_ADD",
        "d": {
            "group_openid": "GROUP",
            "member_openid": "MEMBER",
            "timestamp": "2099-01-01T00:00:00Z"
        }
    }))
    .unwrap();
    let value = event_value(&bridge.translate(add).await.unwrap());
    assert_eq!(value["notice_type"], "group_increase");
    assert_eq!(value["sub_type"], "approve");
    assert_eq!(value["qq"]["event_type"], "GROUP_MEMBER_ADD");
    let group = store.identity(IdentityKind::Group, "GROUP").await.unwrap();
    let member = store
        .identity(IdentityKind::Member, "MEMBER")
        .await
        .unwrap();
    assert_eq!(value["group_id"], group);
    assert_eq!(value["user_id"], member);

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
        .identity(IdentityKind::Member, "APPLICANT")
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
        .quote(
            Conversation::Group(message.scene_group_id()),
            message.message_id,
            0,
        )
        .await
        .unwrap();
    assert_eq!(quote.reference.as_deref(), Some("REF"));
}

#[tokio::test]
async fn group_messages_set_to_me_strip_bot_mention_and_map_member_mentions() {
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
        .identity(IdentityKind::Member, "OTHER_MEMBER")
        .await
        .unwrap();
    assert_eq!(value["to_me"], true);
    assert_eq!(
        value["message"],
        json!([
            {"type": "text", "data": {"text": "/ping "}},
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
            "content": "<@!BOT_OPENID_1> status",
            "timestamp": "2099-01-01T00:00:00Z",
            "group_openid": "GROUP",
            "author": {"member_openid": "SENDER"}
        }
    }))
    .unwrap();
    let bot_mention_value = event_value(&bridge.translate(group_msg_mentioning_bot).await.unwrap());
    assert_eq!(bot_mention_value["to_me"], true);
    assert_eq!(
        bot_mention_value["message"],
        json!([
            {"type": "text", "data": {"text": "status"}},
        ])
    );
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
    let member_id = store
        .identity(IdentityKind::Member, "MEMBER")
        .await
        .unwrap();
    let group_profile = store
        .profile(member_id, 4_070_908_800)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(group_profile.display_name, "Bob");
    assert_eq!(group_profile.card, "群主Bob");
    assert_eq!(group_profile.avatar_url, "https://example.com/bob.png");

    let c2c_msg = Envelope::from_json(&json!({
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": "C-PROF-1",
            "content": "hello",
            "timestamp": "2099-01-01T00:00:00Z",
            "author": {
                "user_openid": "USER",
                "nickname": "Alice",
                "avatar": "https://example.com/alice.png"
            }
        }
    }))
    .unwrap();
    let c2c_value = event_value(&bridge.translate(c2c_msg).await.unwrap());
    assert_eq!(c2c_value["sender"]["nickname"], "Alice");
    let user_id = store.identity(IdentityKind::User, "USER").await.unwrap();
    let user_profile = store
        .profile(user_id, 4_070_908_800)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user_profile.display_name, "Alice");
    assert_eq!(user_profile.avatar_url, "https://example.com/alice.png");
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
    let mem_a = store.identity(IdentityKind::Member, "MEM_A").await.unwrap();
    let mem_b = store.identity(IdentityKind::Member, "MEM_B").await.unwrap();
    assert_eq!(
        value["message"],
        json!([
            {"type": "text", "data": {"text": "hi "}},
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

#[tokio::test]
async fn group_message_caches_all_group_user_fields_for_author_and_mentions() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store.clone());
    bridge.state().set_bot_id("BOT_OPENID").await;

    let envelope = Envelope::from_json(&json!({
        "t": "GROUP_MESSAGE_CREATE",
        "d": {
            "id": "G-FULL-1",
            "content": "<@MENTION_MEMBER> hi <@all>",
            "timestamp": "2099-01-01T00:00:00Z",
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
                {
                    "scope": "all"
                },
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
    let _ = bridge.translate(envelope).await.unwrap();

    let author_id = store
        .identity(IdentityKind::Member, "AUTHOR_MEMBER")
        .await
        .unwrap();
    let author_profile = store
        .profile(author_id, 4_070_908_800)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(author_profile.display_name, "Alice");
    assert_eq!(author_profile.card, "群主Alice");
    assert_eq!(author_profile.avatar_url, "https://example.com/alice.png");
    assert_eq!(author_profile.qq_id.as_deref(), Some("AUTHOR_ID"));
    assert_eq!(
        author_profile.member_openid.as_deref(),
        Some("AUTHOR_MEMBER")
    );
    assert_eq!(author_profile.union_openid.as_deref(), Some("AUTHOR_UNION"));
    assert_eq!(author_profile.member_role.as_deref(), Some("owner"));
    assert_eq!(author_profile.is_bot, Some(false));

    let mention_id = store
        .identity(IdentityKind::Member, "MENTION_MEMBER")
        .await
        .unwrap();
    let mention_profile = store
        .profile(mention_id, 4_070_908_800)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mention_profile.display_name, "Bob");
    assert_eq!(mention_profile.card, "管理Bob");
    assert_eq!(mention_profile.avatar_url, "https://example.com/bob.png");
    assert_eq!(mention_profile.qq_id.as_deref(), Some("MENTION_ID"));
    assert_eq!(
        mention_profile.member_openid.as_deref(),
        Some("MENTION_MEMBER")
    );
    assert_eq!(
        mention_profile.union_openid.as_deref(),
        Some("MENTION_UNION")
    );
    assert_eq!(mention_profile.member_role.as_deref(), Some("admin"));
    assert_eq!(mention_profile.is_bot, Some(false));

    // 确认机器人自己与 @all 没有被写入 identity。
    let exported = store.export_identities().await.unwrap();
    assert!(!exported.iter().any(|item| item.external_id == "BOT_OPENID"));
    assert!(!exported.iter().any(|item| item.external_id == "all"));

    // 后续新消息立即覆盖更新字段并保留未返回的字段。
    let followup = Envelope::from_json(&json!({
        "t": "GROUP_MESSAGE_CREATE",
        "d": {
            "id": "G-FULL-2",
            "content": "renamed",
            "timestamp": "2099-01-01T00:01:00Z",
            "group_openid": "GROUP_FULL",
            "author": {
                "member_openid": "AUTHOR_MEMBER",
                "username": "Alice2",
                "member_nickname": "新名片"
            }
        }
    }))
    .unwrap();
    let _ = bridge.translate(followup).await.unwrap();
    let updated = store
        .profile(author_id, 4_070_908_860)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.display_name, "Alice2");
    assert_eq!(updated.card, "新名片");
    assert_eq!(updated.avatar_url, "https://example.com/alice.png");
    assert_eq!(updated.qq_id.as_deref(), Some("AUTHOR_ID"));
    assert_eq!(updated.union_openid.as_deref(), Some("AUTHOR_UNION"));
    assert_eq!(updated.member_role.as_deref(), Some("owner"));
    assert_eq!(updated.is_bot, Some(false));
}

trait SceneGroup {
    fn scene_group_id(&self) -> i64;
}

impl SceneGroup for qbridge_ob11::event::MessageEvent {
    fn scene_group_id(&self) -> i64 {
        match self.scene {
            qbridge_ob11::event::MessageScene::Group { group_id, .. } => group_id,
            _ => panic!("not a group message"),
        }
    }
}
