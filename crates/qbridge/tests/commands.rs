mod common;

use common::*;
use qbridge::{
    bridge::{
        IdentityCommandOptions,
        commands::{Command, CommandScene, MentionTarget, ParseCommandError, parse},
    },
    store::CustomMappings,
};
use qbridge_ob11::MessageFormat;
use qbridge_qq::Envelope;
use serde_json::{Value, json};
use std::path::PathBuf;

fn temp_mapping_path(label: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "qbridge-cmd-test-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("mappings.toml")
}

fn enabled_options() -> IdentityCommandOptions {
    IdentityCommandOptions {
        get_openid: true,
        register_mapping: true,
        admin_openids: vec![
            "ADMIN_1".into(),
            "MEM_1".into(),
            "SELF_MEMBER".into(),
            "USER_PRIVATE".into(),
            "USER_ONE".into(),
        ],
        ..IdentityCommandOptions::default()
    }
}

fn group_envelope(id: &str, group_openid: &str, member_openid: &str, content: &str) -> Envelope {
    Envelope::from_json(&json!({
        "t": "GROUP_AT_MESSAGE_CREATE",
        "d": {
            "id": id,
            "content": content,
            "timestamp": "2099-01-01T00:00:00Z",
            "group_openid": group_openid,
            "author": {"member_openid": member_openid}
        }
    }))
    .unwrap()
}

fn group_envelope_with_mentions(
    id: &str,
    group_openid: &str,
    member_openid: &str,
    content: &str,
    mentions: Value,
) -> Envelope {
    Envelope::from_json(&json!({
        "t": "GROUP_AT_MESSAGE_CREATE",
        "d": {
            "id": id,
            "content": content,
            "timestamp": "2099-01-01T00:00:00Z",
            "group_openid": group_openid,
            "author": {"member_openid": member_openid},
            "mentions": mentions
        }
    }))
    .unwrap()
}

fn c2c_envelope(id: &str, user_openid: &str, content: &str) -> Envelope {
    Envelope::from_json(&json!({
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": id,
            "content": content,
            "timestamp": "2099-01-01T00:00:00Z",
            "author": {"user_openid": user_openid}
        }
    }))
    .unwrap()
}

#[test]
fn parses_default_and_custom_commands_across_scenes() {
    let options = enabled_options();
    assert_eq!(
        parse(" /getopenid ", CommandScene::Group, None, &options),
        Some(Ok(Command::GetOpenId {
            target: MentionTarget::Default,
        }))
    );
    assert_eq!(
        parse(" /getopenid me ", CommandScene::Group, None, &options),
        Some(Ok(Command::GetOpenId {
            target: MentionTarget::SelfMember,
        }))
    );
    assert!(matches!(
        parse(" /getopenid 我 ", CommandScene::Group, None, &options),
        Some(Err(ParseCommandError::Usage(_)))
    ));
    // Supports <@!openid>, <@openid>, and <qqbot-at-user id="..." />
    assert_eq!(
        parse(
            "\t\u{3000}<@!BOT_1>\r\n /getopenid <@!MEM_1>",
            CommandScene::Group,
            Some("BOT_1"),
            &options
        ),
        Some(Ok(Command::GetOpenId {
            target: MentionTarget::Member("MEM_1".into()),
        }))
    );
    assert_eq!(
        parse(" /getopenid<@MEM_2> ", CommandScene::Group, None, &options),
        Some(Ok(Command::GetOpenId {
            target: MentionTarget::Member("MEM_2".into()),
        }))
    );
    assert_eq!(
        parse(
            r#" /getopenid <qqbot-at-user id="MEM_3" /> "#,
            CommandScene::Group,
            None,
            &options
        ),
        Some(Ok(Command::GetOpenId {
            target: MentionTarget::Member("MEM_3".into()),
        }))
    );
    assert_eq!(
        parse("/getopenid", CommandScene::Private, None, &options),
        Some(Ok(Command::GetOpenId {
            target: MentionTarget::Default,
        }))
    );
    assert_eq!(
        parse(
            " /registermapping 12345 ",
            CommandScene::Group,
            None,
            &options
        ),
        Some(Ok(Command::RegisterMapping {
            target: MentionTarget::Default,
            target_id: 12345,
        }))
    );
    assert_eq!(
        parse(
            " /registermapping me 54321 ",
            CommandScene::Group,
            None,
            &options
        ),
        Some(Ok(Command::RegisterMapping {
            target: MentionTarget::SelfMember,
            target_id: 54321,
        }))
    );
    assert_eq!(
        parse(
            " /registermapping <@MEM_2> 67890 ",
            CommandScene::Group,
            None,
            &options
        ),
        Some(Ok(Command::RegisterMapping {
            target: MentionTarget::Member("MEM_2".into()),
            target_id: 67890,
        }))
    );
    assert_eq!(
        parse(
            " /registermapping 67890 <@!MEM_2> ",
            CommandScene::Group,
            None,
            &options
        ),
        Some(Ok(Command::RegisterMapping {
            target: MentionTarget::Member("MEM_2".into()),
            target_id: 67890,
        }))
    );
    assert_eq!(
        parse(
            "/registermapping 12345",
            CommandScene::Private,
            None,
            &options
        ),
        Some(Ok(Command::RegisterMapping {
            target: MentionTarget::Default,
            target_id: 12345,
        }))
    );
    assert_eq!(
        parse(
            "/registermapping unbind",
            CommandScene::Private,
            None,
            &options
        ),
        Some(Ok(Command::UnregisterMapping {
            target: MentionTarget::Default,
        }))
    );
    assert_eq!(
        parse(
            "/registermapping unbind",
            CommandScene::Group,
            None,
            &options
        ),
        Some(Ok(Command::UnregisterMapping {
            target: MentionTarget::Default,
        }))
    );
    assert_eq!(
        parse(
            "/registermapping unbind me",
            CommandScene::Group,
            None,
            &options
        ),
        Some(Ok(Command::UnregisterMapping {
            target: MentionTarget::SelfMember,
        }))
    );
    assert_eq!(
        parse(
            "/registermapping unbind <@MEM_2>",
            CommandScene::Group,
            None,
            &options
        ),
        Some(Ok(Command::UnregisterMapping {
            target: MentionTarget::Member("MEM_2".into()),
        }))
    );
    assert!(matches!(
        parse(
            "/getopenid @Zero Two",
            CommandScene::Group,
            None,
            &options
        ),
        Some(Err(ParseCommandError::Usage(msg))) if msg.contains("请在 QQ 中选择要提及的成员") && msg.contains("/getopenid me")
    ));
    assert!(matches!(
        parse(
            "/registermapping @plain 12345",
            CommandScene::Group,
            None,
            &options
        ),
        Some(Err(ParseCommandError::Usage(msg))) if msg.contains("请在 QQ 中选择要提及的成员")
    ));
    assert!(matches!(
        parse("/registermapping 0", CommandScene::Group, None, &options),
        Some(Err(ParseCommandError::Usage(_)))
    ));
    assert!(matches!(
        parse(
            "/getopenid <@!A> <@!B>",
            CommandScene::Group,
            None,
            &options
        ),
        Some(Err(ParseCommandError::Usage(_)))
    ));
    assert_eq!(
        parse("/getopenid2", CommandScene::Group, None, &options),
        None
    );
    assert_eq!(
        parse("hello /getopenid", CommandScene::Group, None, &options),
        None
    );

    let disabled = IdentityCommandOptions::default();
    assert_eq!(
        parse("/getopenid", CommandScene::Group, None, &disabled),
        None
    );
    assert_eq!(
        parse(
            "/registermapping 12345",
            CommandScene::Group,
            None,
            &disabled
        ),
        None
    );

    let custom = IdentityCommandOptions {
        get_openid: true,
        get_openid_command: "/oid".into(),
        register_mapping: true,
        register_mapping_command: "/map".into(),
        allow_self_mapping: false,
        admin_openids: Vec::new(),
    };
    assert_eq!(
        parse("/getopenid", CommandScene::Group, None, &custom),
        None
    );
    assert_eq!(
        parse("<@BOT_1>/oid", CommandScene::Group, Some("BOT_1"), &custom),
        Some(Ok(Command::GetOpenId {
            target: MentionTarget::Default,
        }))
    );
    assert_eq!(
        parse(
            "<@BOT_1> /map <@MEM_3> 999",
            CommandScene::Group,
            Some("BOT_1"),
            &custom
        ),
        Some(Ok(Command::RegisterMapping {
            target: MentionTarget::Member("MEM_3".into()),
            target_id: 999,
        }))
    );
}

#[tokio::test]
async fn disabled_commands_pass_through_to_ob11_events() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store);

    let event = bridge
        .translate(group_envelope("M1", "GROUP_1", "MEM_1", " /getopenid"))
        .await;
    assert!(event.is_some());
    assert!(service.fake.take_requests().is_empty());

    let event = bridge
        .translate(group_envelope(
            "M2",
            "GROUP_1",
            "MEM_1",
            " /registermapping 12345",
        ))
        .await;
    assert!(event.is_some());
    assert!(service.fake.take_requests().is_empty());
}

#[tokio::test]
async fn unverified_command_prefixes_pass_through_to_ob11_events() {
    let service = service().await;
    let bridge = service
        .bridge(memory_store())
        .with_identity_commands(enabled_options(), None);

    for (id, content) in [
        ("P1", "<@OTHER_BOT> hello /getopenid"),
        ("P2", "<@OTHER_BOT>/getopenid2"),
        ("P3", "<@all> /registermapping 12345"),
        ("P4", "<@OTHER_BOT><@OTHER_BOT>/getopenid"),
        ("P5", "<@OTHER_BOT> <@all> /registermapping 12345"),
    ] {
        assert!(
            bridge
                .translate(group_envelope(id, "GROUP_1", "MEM_1", content))
                .await
                .is_some(),
            "{content}"
        );
    }
    assert!(
        bridge
            .translate(group_envelope_with_mentions(
                "P6",
                "GROUP_1",
                "MEM_1",
                "<@OTHER_BOT> /getopenid",
                json!([{"member_openid": "GROUP_BOT", "is_you": true}])
            ))
            .await
            .is_some()
    );
    assert!(service.fake.take_requests().is_empty());

    for (id, status, profile) in [
        ("FORBIDDEN", 403, json!({"code": 403})),
        ("NO_ID", 200, json!({"username": "Bot"})),
        ("OTHER_ID", 200, json!({"id": "PROFILE_BOT"})),
    ] {
        service.fake.respond(status, profile);
        assert!(
            bridge
                .translate(group_envelope_with_mentions(
                    id,
                    "GROUP_1",
                    "MEM_1",
                    "<@OTHER_BOT> /getopenid",
                    json!([{"member_openid": "OTHER_BOT", "bot": true}])
                ))
                .await
                .is_some(),
            "{id}"
        );
        let requests = service.fake.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, "/users/@me");
    }

    for (id, content) in [
        ("WRONG_CASE", "<@profile_bot>/getopenid"),
        ("REPEATED", "<@PROFILE_BOT><@PROFILE_BOT>/getopenid"),
    ] {
        assert!(
            bridge
                .translate(c2c_envelope(id, "USER_PRIVATE", content))
                .await
                .is_some(),
            "{content}"
        );
    }
    assert!(service.fake.take_requests().is_empty());
}

#[tokio::test]
async fn getopenid_replies_with_group_member_self_mentions_and_private_openids() {
    let mapping_path = temp_mapping_path("getopenid");
    let service = service().await;
    let store = memory_store();
    let bridge = service
        .bridge(store)
        .with_identity_commands(enabled_options(), Some(mapping_path.clone()));

    // Unmapped group openid: only group_openid, no group_id line
    service.fake.respond(200, json!({"id": "R1"}));
    assert!(
        bridge
            .translate(group_envelope("M1", "GROUP_ABC", "MEM_1", " /getopenid"))
            .await
            .is_none()
    );
    let requests = service.fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v2/groups/GROUP_ABC/messages");
    assert_eq!(requests[0].body["msg_id"], "M1");
    assert_eq!(requests[0].body["content"], "群 OpenID：GROUP_ABC");

    // Mapped group openid: outputs both group_openid and mapped group_id
    service.fake.respond(200, json!({"id": "R1M"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M1M",
                "GROUP_ABC",
                "MEM_1",
                " /registermapping 24680"
            ))
            .await
            .is_none()
    );
    service.fake.take_requests();
    service.fake.respond(200, json!({"id": "R1Q"}));
    assert!(
        bridge
            .translate(group_envelope("M1Q", "GROUP_ABC", "MEM_1", " /getopenid"))
            .await
            .is_none()
    );
    let requests = service.fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].body["content"],
        "群 OpenID：GROUP_ABC\n群号：24680"
    );

    // Mentioned group member via <@openid> (without '!')
    service.fake.respond(200, json!({"id": "R2"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M2",
                "GROUP_ABC",
                "MEM_1",
                " /getopenid <@MEM_TARGET>"
            ))
            .await
            .is_none()
    );
    let requests = service.fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["content"], "成员 OpenID：MEM_TARGET");

    // The event can identify the bot with a different OpenID from the profile.
    bridge.state().set_bot_id("PROFILE_BOT").await;
    service.fake.respond(200, json!({"id": "R2B"}));
    assert!(
        bridge
            .translate(group_envelope_with_mentions(
                "M2B",
                "GROUP_ABC",
                "MEM_1",
                " \t<@BOT_ID>\n/getopenid @Zero",
                json!([
                    {"member_openid": "BOT_ID", "is_you": true},
                    {"id": "OTHER_BOT", "bot": true},
                    {"member_openid": "ZERO_OPENID", "username": "Zero", "bot": false}
                ])
            ))
            .await
            .is_none()
    );
    let requests = service.fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["content"], "成员 OpenID：ZERO_OPENID");

    // Self member openid via `/getopenid me`, then bind and verify mapped user_id is shown
    service.fake.respond(200, json!({"id": "R2C"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M2C",
                "GROUP_ABC",
                "SELF_MEMBER",
                " /getopenid me"
            ))
            .await
            .is_none()
    );
    let requests = service.fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["content"], "成员 OpenID：SELF_MEMBER");

    service.fake.respond(200, json!({"id": "R2D"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M2D",
                "GROUP_ABC",
                "SELF_MEMBER",
                " /registermapping me 13579"
            ))
            .await
            .is_none()
    );
    service.fake.take_requests();
    service.fake.respond(200, json!({"id": "R2E"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M2E",
                "GROUP_ABC",
                "SELF_MEMBER",
                " /getopenid me"
            ))
            .await
            .is_none()
    );
    let requests = service.fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].body["content"],
        "成员 OpenID：SELF_MEMBER\nQQ 号：13579"
    );

    // Private user openid (unmapped)
    service.fake.respond(200, json!({"id": "R3"}));
    assert!(
        bridge
            .translate(c2c_envelope("M3", "USER_PRIVATE", "/getopenid"))
            .await
            .is_none()
    );
    let requests = service.fake.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v2/users/USER_PRIVATE/messages");
    assert_eq!(requests[0].body["content"], "用户 OpenID：USER_PRIVATE");
    let friends = bridge
        .execute(qbridge_ob11::Action::GetFriendList)
        .await
        .unwrap();
    assert_eq!(friends.as_array().unwrap().len(), 1);
    assert_eq!(friends[0]["nickname"], "");

    std::fs::write(&mapping_path, "invalid private contents").unwrap();
    service.fake.respond(200, json!({"id": "ERR"}));
    bridge
        .translate(group_envelope("M4", "GROUP_ABC", "MEM_1", "/getopenid"))
        .await;
    let reply = service.fake.take_requests();
    assert_eq!(
        reply[0].body["content"],
        "群 OpenID：GROUP_ABC\n群号：24680"
    );

    let _ = std::fs::remove_dir_all(mapping_path.parent().unwrap());
}
#[tokio::test]
async fn registermapping_binds_group_and_member_persists_and_takes_effect_immediately() {
    let mapping_path = temp_mapping_path("register");
    let service = service().await;
    let store = memory_store();
    let bridge = service
        .bridge(store)
        .with_identity_commands(enabled_options(), Some(mapping_path.clone()));

    // Bind current group to 12345
    service.fake.respond(200, json!({"id": "R1"}));
    assert!(
        bridge
            .translate(group_envelope_with_mentions(
                "M1",
                "GROUP_ONE",
                "ADMIN_1",
                "<@GROUP_BOT>/registermapping 12345",
                json!([{"member_openid": "GROUP_BOT", "is_you": true}])
            ))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert_eq!(reply.len(), 1);
    assert_eq!(reply[0].body["content"], "已将本群绑定到群号 12345。");

    // Bind mentioned member via <@openid> to 67890
    service.fake.respond(200, json!({"id": "R2"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M2",
                "GROUP_ONE",
                "ADMIN_1",
                " /registermapping <@MEMBER_ONE> 67890"
            ))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert_eq!(reply.len(), 1);
    assert!(reply[0].body["content"].as_str().unwrap().contains("67890"));

    // Bind mentioned member via event mentions array + plain @Zero Two 77777
    service.fake.respond(200, json!({"id": "R2B"}));
    assert!(
        bridge
            .translate(group_envelope_with_mentions(
                "M2B",
                "GROUP_ONE",
                "ADMIN_1",
                " /registermapping @Zero Two 77777",
                json!([{"member_openid": "MEMBER_TWO", "bot": false}])
            ))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert_eq!(reply.len(), 1);
    assert!(reply[0].body["content"].as_str().unwrap().contains("77777"));

    // Bind sender self via `/registermapping me 88888`
    service.fake.respond(200, json!({"id": "R2C"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M2C",
                "GROUP_ONE",
                "ADMIN_1",
                " /registermapping me 88888"
            ))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert_eq!(reply.len(), 1);
    assert!(reply[0].body["content"].as_str().unwrap().contains("88888"));

    // Verify mapping file persistence
    let persisted = CustomMappings::load(&mapping_path, 10_000).unwrap();
    assert_eq!(persisted.groups.get("GROUP_ONE"), Some(&12345));
    assert_eq!(persisted.users.get("MEMBER_ONE"), Some(&67890));
    assert_eq!(persisted.users.get("MEMBER_TWO"), Some(&77777));
    assert_eq!(persisted.users.get("ADMIN_1"), Some(&88888));

    // Next normal group message uses custom group_id and user_id immediately
    let event = bridge
        .translate(group_envelope("M3", "GROUP_ONE", "MEMBER_ONE", "hello"))
        .await
        .unwrap();
    let value: Value = event.to_value(MessageFormat::Array);
    assert_eq!(value["group_id"], 12345);
    assert_eq!(value["user_id"], 67890);

    // Resolve the private-chat prefix from QQ, then reuse the result for the query.
    service.fake.respond(200, json!({"id": "PROFILE_BOT"}));
    service.fake.respond(200, json!({"id": "R3"}));
    assert!(
        bridge
            .translate(c2c_envelope(
                "M4",
                "USER_ONE",
                "<@PROFILE_BOT> /registermapping 99999"
            ))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert_eq!(reply.len(), 2);
    assert_eq!(reply[0].method, "GET");
    assert_eq!(reply[0].path, "/users/@me");
    assert_eq!(reply[1].path, "/v2/users/USER_ONE/messages");
    assert_eq!(reply[1].body["content"], "已将该用户绑定到QQ 号 99999。");
    let persisted = CustomMappings::load(&mapping_path, 10_000).unwrap();
    assert_eq!(persisted.users.get("USER_ONE"), Some(&99999));

    service.fake.respond(200, json!({"id": "R3G"}));
    assert!(
        bridge
            .translate(c2c_envelope("M4G", "USER_ONE", "<@!PROFILE_BOT>/getopenid"))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert_eq!(reply.len(), 1);
    assert_eq!(
        reply[0].body["content"],
        "用户 OpenID：USER_ONE\nQQ 号：99999"
    );

    service.fake.respond(200, json!({"id": "R3U"}));
    assert!(
        bridge
            .translate(c2c_envelope("M4U", "USER_ONE", "/registermapping unbind"))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert_eq!(reply.len(), 1);
    assert!(
        reply[0].body["content"]
            .as_str()
            .unwrap()
            .contains("已解除")
    );
    assert!(
        !CustomMappings::load(&mapping_path, 10_000)
            .unwrap()
            .users
            .contains_key("USER_ONE")
    );

    // Group unbind removes group mapping and /getopenid no longer displays group_id
    service.fake.respond(200, json!({"id": "R3UG"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M4UG",
                "GROUP_ONE",
                "ADMIN_1",
                " /registermapping unbind"
            ))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert!(
        reply[0].body["content"]
            .as_str()
            .unwrap()
            .contains("已解除")
    );
    service.fake.respond(200, json!({"id": "R3UG2"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M4UG2",
                "GROUP_ONE",
                "ADMIN_1",
                " /getopenid"
            ))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert_eq!(reply[0].body["content"], "群 OpenID：GROUP_ONE");

    // Re-bind GROUP_ONE to 12345 so conflict check below tests live conflict
    service.fake.respond(200, json!({"id": "R3RB"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M4RB",
                "GROUP_ONE",
                "ADMIN_1",
                " /registermapping 12345"
            ))
            .await
            .is_none()
    );
    service.fake.take_requests();

    // Unbinding an unmapped group reports no custom mapping found
    service.fake.respond(200, json!({"id": "R3NM"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M4NM",
                "GROUP_TWO",
                "ADMIN_1",
                " /registermapping unbind"
            ))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert!(
        reply[0].body["content"]
            .as_str()
            .unwrap()
            .contains("没有自定义映射")
    );

    // Conflicting group registration is rejected
    service.fake.respond(200, json!({"id": "R4"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M5",
                "GROUP_TWO",
                "ADMIN_1",
                " /registermapping 12345"
            ))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert_eq!(reply.len(), 1);
    assert!(
        reply[0].body["content"]
            .as_str()
            .unwrap()
            .contains("已被其他群绑定")
    );
    let persisted = CustomMappings::load(&mapping_path, 10_000).unwrap();
    assert_eq!(persisted.groups.get("GROUP_ONE"), Some(&12345));
    assert!(!persisted.groups.contains_key("GROUP_TWO"));

    let _ = std::fs::remove_dir_all(mapping_path.parent().unwrap());
}
#[tokio::test]
async fn admin_openids_restricts_commands_to_listed_admins() {
    let mapping_path = temp_mapping_path("admin");
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store).with_identity_commands(
        IdentityCommandOptions {
            get_openid: true,
            get_openid_command: "/oid".into(),
            register_mapping: true,
            register_mapping_command: "/map".into(),
            allow_self_mapping: false,
            admin_openids: vec!["ADMIN_MEMBER".into()],
        },
        Some(mapping_path.clone()),
    );
    bridge.state().set_bot_id("PROFILE_BOT").await;

    // Non-admin is blocked on both commands
    service.fake.respond(200, json!({"id": "R1"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M1",
                "GROUP_1",
                "STRANGER",
                "<@PROFILE_BOT>/oid"
            ))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert_eq!(reply.len(), 1);
    assert_eq!(reply[0].body["content"], "权限不足。");

    service.fake.respond(200, json!({"id": "R2"}));
    assert!(
        bridge
            .translate(group_envelope("M2", "GROUP_1", "STRANGER", " /map 22222"))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert_eq!(reply.len(), 1);
    assert_eq!(reply[0].body["content"], "权限不足。");
    assert!(
        CustomMappings::load(&mapping_path, 10_000)
            .unwrap()
            .groups
            .is_empty()
    );

    // Admin succeeds
    service.fake.respond(200, json!({"id": "R3"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M3",
                "GROUP_1",
                "ADMIN_MEMBER",
                " /map 22222"
            ))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert_eq!(reply.len(), 1);
    assert!(reply[0].body["content"].as_str().unwrap().contains("22222"));
    assert_eq!(
        CustomMappings::load(&mapping_path, 10_000)
            .unwrap()
            .groups
            .get("GROUP_1"),
        Some(&22222)
    );

    let _ = std::fs::remove_dir_all(mapping_path.parent().unwrap());
}

#[tokio::test]
async fn allow_self_mapping_lets_non_admins_manage_only_themselves() {
    let mapping_path = temp_mapping_path("self-mapping");
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store).with_identity_commands(
        IdentityCommandOptions {
            get_openid: true,
            get_openid_command: "/oid".into(),
            register_mapping: true,
            register_mapping_command: "/map".into(),
            allow_self_mapping: true,
            admin_openids: vec!["ADMIN_MEMBER".into()],
        },
        Some(mapping_path.clone()),
    );

    // Non-admin is denied for group and other members.
    for (i, cmd) in [
        " /map 22222",
        " /map <@OTHER_MEMBER> 33333",
        " /map unbind",
        " /map unbind <@OTHER_MEMBER>",
        " /oid",
        " /oid <@OTHER_MEMBER>",
    ]
    .into_iter()
    .enumerate()
    {
        service.fake.respond(200, json!({"id": "R_DENY"}));
        let msg_id = format!("M_DENY_{i}");
        assert!(
            bridge
                .translate(group_envelope(&msg_id, "GROUP_1", "STRANGER", cmd))
                .await
                .is_none()
        );
        let reply = service.fake.take_requests();
        assert_eq!(reply.len(), 1);
        assert!(
            reply[0].body["content"]
                .as_str()
                .unwrap()
                .starts_with("权限不足"),
            "expected permission denied for {cmd}, got {:?}",
            reply[0].body["content"]
        );
    }

    // Non-admin can bind, query, and unbind themselves in group (`me` and `@self`).
    service.fake.respond(200, json!({"id": "R_ME"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M_ME",
                "GROUP_1",
                "STRANGER",
                " /map me 44444"
            ))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert!(reply[0].body["content"].as_str().unwrap().contains("44444"));
    assert_eq!(
        CustomMappings::load(&mapping_path, 10_000)
            .unwrap()
            .users
            .get("STRANGER"),
        Some(&44444)
    );

    service.fake.respond(200, json!({"id": "R_SELF_AT"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M_SELF_AT",
                "GROUP_1",
                "STRANGER",
                " /map <@STRANGER> 44445"
            ))
            .await
            .is_none()
    );
    service.fake.take_requests();
    assert_eq!(
        CustomMappings::load(&mapping_path, 10_000)
            .unwrap()
            .users
            .get("STRANGER"),
        Some(&44445)
    );

    service.fake.respond(200, json!({"id": "R_OID_ME"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M_OID_ME", "GROUP_1", "STRANGER", " /oid me"
            ))
            .await
            .is_none()
    );
    let reply = service.fake.take_requests();
    assert_eq!(
        reply[0].body["content"],
        "成员 OpenID：STRANGER\nQQ 号：44445"
    );

    service.fake.respond(200, json!({"id": "R_UNBIND_ME"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M_UNBIND_ME",
                "GROUP_1",
                "STRANGER",
                " /map unbind me"
            ))
            .await
            .is_none()
    );
    service.fake.take_requests();
    assert!(
        !CustomMappings::load(&mapping_path, 10_000)
            .unwrap()
            .users
            .contains_key("STRANGER")
    );

    // Non-admin can bind and unbind themselves in private chat.
    service.fake.respond(200, json!({"id": "R_PRIV"}));
    assert!(
        bridge
            .translate(c2c_envelope("M_PRIV", "STRANGER_PRIV", "/map 55555"))
            .await
            .is_none()
    );
    service.fake.take_requests();
    assert_eq!(
        CustomMappings::load(&mapping_path, 10_000)
            .unwrap()
            .users
            .get("STRANGER_PRIV"),
        Some(&55555)
    );

    // Admin still has full permissions on groups and other members.
    service.fake.respond(200, json!({"id": "R_ADMIN"}));
    assert!(
        bridge
            .translate(group_envelope(
                "M_ADMIN",
                "GROUP_1",
                "ADMIN_MEMBER",
                " /map 22222"
            ))
            .await
            .is_none()
    );
    service.fake.take_requests();
    assert_eq!(
        CustomMappings::load(&mapping_path, 10_000)
            .unwrap()
            .groups
            .get("GROUP_1"),
        Some(&22222)
    );

    let _ = std::fs::remove_dir_all(mapping_path.parent().unwrap());
}

#[tokio::test]
async fn empty_admin_openids_denies_all_unless_allow_self_mapping_enabled() {
    let mapping_path = temp_mapping_path("empty-admins");
    let service = service().await;
    let store = memory_store();

    // admin_openids = [] and allow_self_mapping = false => deny everything (including self).
    let locked_bridge = service.bridge(store.clone()).with_identity_commands(
        IdentityCommandOptions {
            get_openid: true,
            register_mapping: true,
            allow_self_mapping: false,
            admin_openids: Vec::new(),
            ..IdentityCommandOptions::default()
        },
        Some(mapping_path.clone()),
    );
    for env in [
        group_envelope("M1", "GROUP_1", "USER_A", " /registermapping 11111"),
        group_envelope("M2", "GROUP_1", "USER_A", " /registermapping me 22222"),
        group_envelope("M3", "GROUP_1", "USER_A", " /getopenid me"),
        c2c_envelope("M4", "USER_A", "/registermapping 22222"),
    ] {
        service.fake.respond(200, json!({"id": "R_LOCK"}));
        assert!(locked_bridge.translate(env).await.is_none());
        let reply = service.fake.take_requests();
        assert_eq!(reply[0].body["content"], "权限不足。");
    }
    assert!(
        CustomMappings::load(&mapping_path, 10_000)
            .unwrap()
            .users
            .is_empty()
    );

    // admin_openids = [] and allow_self_mapping = true => self allowed, group & others denied.
    let self_bridge = service.bridge(store).with_identity_commands(
        IdentityCommandOptions {
            get_openid: true,
            register_mapping: true,
            allow_self_mapping: true,
            admin_openids: Vec::new(),
            ..IdentityCommandOptions::default()
        },
        Some(mapping_path.clone()),
    );
    for (i, cmd) in [
        " /registermapping 11111",
        " /registermapping <@OTHER> 33333",
    ]
    .into_iter()
    .enumerate()
    {
        service.fake.respond(200, json!({"id": "R_NO"}));
        let msg_id = format!("M_NO_{i}");
        assert!(
            self_bridge
                .translate(group_envelope(&msg_id, "GROUP_1", "USER_A", cmd))
                .await
                .is_none()
        );
        let reply = service.fake.take_requests();
        assert!(
            reply[0].body["content"]
                .as_str()
                .unwrap()
                .starts_with("权限不足")
        );
    }

    service.fake.respond(200, json!({"id": "R_OK"}));
    assert!(
        self_bridge
            .translate(group_envelope(
                "M_OK",
                "GROUP_1",
                "USER_A",
                " /registermapping me 22222"
            ))
            .await
            .is_none()
    );
    service.fake.take_requests();
    assert_eq!(
        CustomMappings::load(&mapping_path, 10_000)
            .unwrap()
            .users
            .get("USER_A"),
        Some(&22222)
    );

    let _ = std::fs::remove_dir_all(mapping_path.parent().unwrap());
}

#[tokio::test]
async fn duplicate_command_msg_id_is_ignored() {
    let service = service().await;
    let store = memory_store();
    let bridge = service.bridge(store).with_identity_commands(
        IdentityCommandOptions {
            get_openid: true,
            admin_openids: vec!["ADMIN".into()],
            ..IdentityCommandOptions::default()
        },
        None,
    );

    service.fake.respond(200, json!({"id": "R1"}));
    assert!(
        bridge
            .translate(group_envelope("M_DUP", "GROUP_1", "ADMIN", " /getopenid"))
            .await
            .is_none()
    );
    assert_eq!(service.fake.take_requests().len(), 1);

    // 同一 (peer, msg_id) 重放时应直接忽略，不再发送第二次被动回复。
    assert!(
        bridge
            .translate(group_envelope("M_DUP", "GROUP_1", "ADMIN", " /getopenid"))
            .await
            .is_none()
    );
    assert!(service.fake.take_requests().is_empty());
}
