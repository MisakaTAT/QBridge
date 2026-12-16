mod common;

use common::{cache_inbound, group_peer, private_peer};
use qbridge::store::*;
use qbridge_qq::{Session, limits::GROUP_PASSIVE_WINDOW_SECS};
use serde_json::{Value, json};
use std::path::PathBuf;

#[path = "store/images.rs"]
mod images;

fn event(time: i64, message: Value) -> Value {
    json!({
        "time": time,
        "self_id": 1,
        "post_type": "message",
        "message_type": "private",
        "sub_type": "friend",
        "message_id": 0,
        "user_id": 100,
        "message": message,
        "raw_message": "raw",
        "font": 0,
        "sender": {"user_id": 100}
    })
}

fn text_event(time: i64, text: &str) -> Value {
    event(time, json!([{"type": "text", "data": {"text": text}}]))
}

fn memory_store() -> Store {
    Store::open(std::path::Path::new(":memory:"), "app").unwrap()
}

fn temp_db() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "qbridge-store-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("state.sqlite")
}

#[tokio::test]
async fn allocates_stable_numeric_ids() {
    let store = memory_store();
    let user = store
        .identities()
        .identity(IdentityKind::User, "user-openid")
        .await
        .unwrap();
    let group = store
        .identities()
        .identity(IdentityKind::Group, "group-openid")
        .await
        .unwrap();
    let member = store
        .identities()
        .identity(IdentityKind::User, "member-openid")
        .await
        .unwrap();
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::User, "user-openid")
            .await
            .unwrap(),
        user
    );
    assert_ne!(user, group);
    assert_ne!(group, member);
    assert_eq!(
        store
            .identities()
            .openid(IdentityKind::User, user)
            .await
            .unwrap()
            .as_deref(),
        Some("user-openid")
    );
    assert!(
        store
            .identities()
            .openid(IdentityKind::Group, user)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn database_is_bound_to_its_app_id_and_schema_version() {
    let path = temp_db();
    let store = Store::open(&path, "app").unwrap();
    drop(store);
    assert!(Store::open(&path, "app").is_ok());
    assert!(matches!(
        Store::open(&path, "other-app"),
        Err(Error::AppMismatch)
    ));

    let connection = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 20261212);
    connection.execute_batch("PRAGMA user_version=99;").unwrap();
    drop(connection);
    let Err(error) = Store::open(&path, "app") else {
        panic!("an unsupported schema must be rejected");
    };
    assert!(matches!(error, Error::SchemaVersion(99)));
    assert!(error.to_string().contains("delete the database"));
    let connection = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 99);
    connection
        .execute_batch("PRAGMA user_version=20261213;")
        .unwrap();
    drop(connection);
    let Err(error) = Store::open(&path, "app") else {
        panic!("a newer schema must be rejected");
    };
    assert!(matches!(
        error,
        Error::SchemaVersionTooNew {
            found: 20261213,
            supported: 20261212
        }
    ));
    assert!(error.to_string().contains("upgrade QBridge"));
    let connection = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 20261213);
    drop(connection);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn deduplicates_inbound_messages_without_writing_a_local_id_into_qq_payload() {
    let store = memory_store();
    store
        .identities()
        .identity(IdentityKind::User, "user")
        .await
        .unwrap();
    let conversation = private_peer("user");
    let id = cache_inbound(
        &store,
        &conversation,
        "official-1",
        10,
        100,
        &text_event(10, "hi"),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(id, 1);
    assert!(
        cache_inbound(
            &store,
            &conversation,
            "official-1",
            10,
            100,
            &text_event(10, "hi"),
            None
        )
        .await
        .unwrap()
        .is_none()
    );
    let message = store.messages().message(id, 10).await.unwrap().unwrap();
    let CachedContent::Inbound { data, .. } = message.content else {
        panic!("expected inbound body")
    };
    assert_eq!(id, 1);
    assert_eq!(data["id"], "official-1");
    assert_eq!(data["content"], "hi");
    assert!(data.get("message_id").is_none());
    assert!(store.messages().message(id, 100).await.unwrap().is_none());
}

#[tokio::test]
async fn reserves_the_latest_passive_context_and_enforces_limits() {
    let store = memory_store();
    store
        .identities()
        .identity(IdentityKind::User, "private-user")
        .await
        .unwrap();
    store
        .identities()
        .identity(IdentityKind::Group, "group")
        .await
        .unwrap();
    store
        .identities()
        .identity(IdentityKind::User, "expired-user")
        .await
        .unwrap();
    for (conversation, limit) in [(private_peer("private-user"), 4), (group_peer("group"), 50)] {
        let id = cache_inbound(
            &store,
            &conversation,
            "official",
            10,
            1000,
            &text_event(10, "hi"),
            None,
        )
        .await
        .unwrap()
        .unwrap();
        for expected in 1..=limit {
            let context = store
                .messages()
                .reserve_reply(&conversation, None, 20)
                .await
                .unwrap();
            assert_eq!(context.sequence, expected);
            assert_eq!(context.official_id, "official");
        }
        assert!(matches!(
            store
                .messages()
                .reserve_reply(&conversation, None, 20)
                .await,
            Err(ReplyError::LimitExceeded)
        ));
        let _ = id;
    }
    assert!(matches!(
        store
            .messages()
            .reserve_reply(&private_peer("unknown"), None, 20)
            .await,
        Err(ReplyError::Unavailable)
    ));
    let expired = private_peer("expired-user");
    cache_inbound(
        &store,
        &expired,
        "old",
        10,
        15,
        &text_event(10, "old"),
        None,
    )
    .await
    .unwrap();
    assert!(matches!(
        store.messages().reserve_reply(&expired, None, 20).await,
        Err(ReplyError::Unavailable)
    ));
}

#[tokio::test]
async fn explicit_reply_must_belong_to_the_same_conversation() {
    let store = memory_store();
    store
        .identities()
        .identity(IdentityKind::User, "one")
        .await
        .unwrap();
    store
        .identities()
        .identity(IdentityKind::User, "two")
        .await
        .unwrap();
    let first = private_peer("one");
    let second = private_peer("two");
    let id = cache_inbound(
        &store,
        &first,
        "one",
        10,
        1000,
        &text_event(10, "one"),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    cache_inbound(
        &store,
        &second,
        "two",
        10,
        1000,
        &text_event(10, "two"),
        None,
    )
    .await
    .unwrap();
    let context = store
        .messages()
        .reserve_reply(&first, Some(id), 20)
        .await
        .unwrap();
    assert_eq!(context.official_id, "one");
    assert!(matches!(
        store.messages().reserve_reply(&second, Some(id), 20).await,
        Err(ReplyError::Unavailable)
    ));
}

#[tokio::test]
async fn a_group_sender_does_not_supply_private_reply_context() {
    let store = memory_store();
    store
        .identities()
        .identity(IdentityKind::Group, "ROOM")
        .await
        .unwrap();
    let group = group_peer("ROOM");
    let private = private_peer("FIXTURE_SENDER");
    let event = text_event(10, "hi");
    let group_message = cache_inbound(&store, &group, "SAME", 10, 100, &event, None)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        store.messages().reserve_reply(&private, None, 20).await,
        Err(ReplyError::Unavailable)
    ));
    assert!(matches!(
        store.messages().quote(&private, group_message, 20).await,
        Err(Error::ReplyContextUnavailable)
    ));
    let private_message = cache_inbound(&store, &private, "SAME", 10, 100, &event, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .messages()
            .reserve_reply(&private, None, 20)
            .await
            .unwrap()
            .message_id,
        private_message
    );
    assert_eq!(
        store
            .messages()
            .reserve_reply(&group, None, 20)
            .await
            .unwrap()
            .message_id,
        group_message
    );
}

#[tokio::test]
async fn quote_uses_cached_references_and_requires_them_for_bot_messages() {
    let store = memory_store();
    store
        .identities()
        .identity(IdentityKind::Group, "group")
        .await
        .unwrap();
    let conversation = group_peer("group");
    let inbound = cache_inbound(
        &store,
        &conversation,
        "in",
        10,
        1000,
        &text_event(10, "hi"),
        Some("REF-IN"),
    )
    .await
    .unwrap()
    .unwrap();
    let quote = store
        .messages()
        .quote(&conversation, inbound, 20)
        .await
        .unwrap();
    assert_eq!(quote.reference.as_deref(), Some("REF-IN"));
    assert!(quote.inbound);

    let outbound = store
        .messages()
        .save_outbound(
            &conversation,
            "out",
            10,
            1000,
            &text_event(10, "bot")["message"],
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        store.messages().quote(&conversation, outbound, 20).await,
        Err(Error::QuoteReferenceUnavailable)
    ));
    let outbound = store
        .messages()
        .save_outbound(
            &conversation,
            "out2",
            10,
            1000,
            &text_event(10, "bot")["message"],
            Some("REF-OUT"),
        )
        .await
        .unwrap();
    let quote = store
        .messages()
        .quote(&conversation, outbound, 20)
        .await
        .unwrap();
    assert_eq!(quote.reference.as_deref(), Some("REF-OUT"));
    assert!(!quote.inbound);

    assert!(matches!(
        store
            .messages()
            .quote(&group_peer("other"), outbound, 20)
            .await,
        Err(Error::ReplyContextUnavailable)
    ));
}

#[tokio::test]
async fn recall_target_exposes_conversation_and_only_removes_bot_messages() {
    let store = memory_store();
    store
        .identities()
        .identity(IdentityKind::User, "user-openid")
        .await
        .unwrap();
    let conversation = private_peer("user-openid");
    let outbound = store
        .messages()
        .save_outbound(
            &conversation,
            "official",
            10,
            1000,
            &text_event(10, "bot")["message"],
            None,
        )
        .await
        .unwrap();
    let target = store.messages().recall_target(outbound).await.unwrap();
    assert_eq!(target.peer, conversation);
    assert_eq!(target.official_id, "official");
    assert_eq!(target.peer.openid(), "user-openid");
    assert!(!target.inbound);
    store.messages().remove_outbound(outbound).await.unwrap();
    assert!(matches!(
        store.messages().recall_target(outbound).await,
        Err(Error::MessageNotCached)
    ));

    let inbound = cache_inbound(
        &store,
        &conversation,
        "in",
        10,
        1000,
        &text_event(10, "hi"),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(
        store.messages().remove_outbound(inbound).await,
        Err(Error::NotOwned)
    ));
    store.messages().remove_recalled(inbound).await.unwrap();
    assert!(matches!(
        store.messages().recall_target(inbound).await,
        Err(Error::MessageNotCached)
    ));
}

#[tokio::test]
async fn finds_cached_inbound_image_urls() {
    let store = memory_store();
    store
        .identities()
        .identity(IdentityKind::Group, "group")
        .await
        .unwrap();
    let conversation = group_peer("group");
    let content = event(
        10,
        json!([
            {"type": "text", "data": {"text": "look"}},
            {"type": "image", "data": {"file": "https://example.com/a.png", "url": "https://example.com/a.png"}}
        ]),
    );
    cache_inbound(&store, &conversation, "img", 10, 1000, &content, None)
        .await
        .unwrap();
    assert_eq!(
        store
            .messages()
            .image_url("https://example.com/a.png", 20)
            .await
            .unwrap()
            .as_deref(),
        Some("https://example.com/a.png")
    );
    assert!(
        store
            .messages()
            .image_url("missing", 20)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .messages()
            .image_url("https://example.com/a.png", 1000)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn cleans_expired_messages_but_keeps_identities() {
    let store = memory_store();
    let user = store
        .identities()
        .identity(IdentityKind::User, "user")
        .await
        .unwrap();
    let conversation = private_peer("user");
    let id = cache_inbound(
        &store,
        &conversation,
        "old",
        10,
        100,
        &text_event(10, "old"),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(store.clean_expired(100).await.unwrap(), 1);
    assert!(store.messages().message(id, 100).await.unwrap().is_none());
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::User, "user")
            .await
            .unwrap(),
        user
    );
}

#[tokio::test]
async fn gateway_session_round_trips() {
    let store = memory_store();
    assert!(store.gateway_session(0).await.unwrap().is_none());
    store
        .save_gateway_session(
            0,
            &Session {
                session_id: "S0".into(),
                seq: 7,
                intents: 123,
                shard_count: 2,
            },
        )
        .await
        .unwrap();
    store
        .save_gateway_session(
            1,
            &Session {
                session_id: "S1".into(),
                seq: 11,
                intents: 123,
                shard_count: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        store.gateway_session(0).await.unwrap(),
        Some(Session {
            session_id: "S0".into(),
            seq: 7,
            intents: 123,
            shard_count: 2,
        })
    );
    assert_eq!(
        store.gateway_session(1).await.unwrap(),
        Some(Session {
            session_id: "S1".into(),
            seq: 11,
            intents: 123,
            shard_count: 2,
        })
    );
    store.clear_gateway_session(0).await.unwrap();
    assert!(store.gateway_session(0).await.unwrap().is_none());
    assert!(store.gateway_session(1).await.unwrap().is_some());
}

#[tokio::test]
async fn updates_outbound_content_expiry_and_reference() {
    let store = memory_store();
    store
        .identities()
        .identity(IdentityKind::User, "user")
        .await
        .unwrap();
    let conversation = private_peer("user");
    let id = store
        .messages()
        .save_outbound(
            &conversation,
            "S1",
            100,
            200,
            &text_event(100, "part1")["message"],
            Some("REF-1"),
        )
        .await
        .unwrap();
    store
        .messages()
        .update_outbound(
            id,
            120,
            400,
            &text_event(120, "part1+part2")["message"],
            None,
        )
        .await
        .unwrap();
    let cached = store.messages().message(id, 250).await.unwrap().unwrap();
    assert_eq!(cached.created, 120);
    let CachedContent::Outbound(segments) = cached.content else {
        panic!("expected outbound segments")
    };
    assert_eq!(segments[0]["data"]["text"], "part1+part2");
    let quote = store
        .messages()
        .quote(&conversation, id, 250)
        .await
        .unwrap();
    assert_eq!(quote.reference.as_deref(), Some("REF-1"));

    store
        .messages()
        .update_outbound(
            id,
            130,
            500,
            &text_event(130, "done")["message"],
            Some("REF-2"),
        )
        .await
        .unwrap();
    let quote = store
        .messages()
        .quote(&conversation, id, 450)
        .await
        .unwrap();
    assert_eq!(quote.reference.as_deref(), Some("REF-2"));
}

#[tokio::test]
async fn passive_reply_enforces_passive_window_even_when_cache_lives_longer() {
    let store = memory_store();
    store
        .identities()
        .identity(IdentityKind::Group, "group-window")
        .await
        .unwrap();
    let conversation = group_peer("group-window");
    let id = cache_inbound(
        &store,
        &conversation,
        "in-1",
        1000,
        1000 + GROUP_PASSIVE_WINDOW_SECS + 3600,
        &text_event(1000, "hi"),
        Some("REF-IN"),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        store
            .messages()
            .reserve_reply(
                &conversation,
                Some(id),
                1000 + GROUP_PASSIVE_WINDOW_SECS - 1
            )
            .await
            .is_ok()
    );
    assert!(matches!(
        store
            .messages()
            .reserve_reply(&conversation, Some(id), 1000 + GROUP_PASSIVE_WINDOW_SECS)
            .await,
        Err(ReplyError::Unavailable)
    ));
    assert!(
        store
            .messages()
            .message(id, 1000 + GROUP_PASSIVE_WINDOW_SECS + 10)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .messages()
            .quote(&conversation, id, 1000 + GROUP_PASSIVE_WINDOW_SECS + 10)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn concurrent_reservations_are_atomic() {
    let store = std::sync::Arc::new(memory_store());
    store
        .identities()
        .identity(IdentityKind::User, "user")
        .await
        .unwrap();
    let conversation = private_peer("user");
    cache_inbound(
        &store,
        &conversation,
        "official",
        10,
        1000,
        &text_event(10, "hi"),
        None,
    )
    .await
    .unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..4 {
        let store = store.clone();
        let conversation = conversation.clone();
        tasks.spawn(async move {
            store
                .messages()
                .reserve_reply(&conversation, None, 20)
                .await
                .unwrap()
                .sequence
        });
    }
    let mut sequences = Vec::new();
    while let Some(result) = tasks.join_next().await {
        sequences.push(result.unwrap());
    }
    sequences.sort();
    assert_eq!(sequences, vec![1, 2, 3, 4]);
    assert!(matches!(
        store
            .messages()
            .reserve_reply(&conversation, None, 20)
            .await,
        Err(ReplyError::LimitExceeded)
    ));
}

#[tokio::test]
async fn resolves_new_openids_concurrently() {
    let store = memory_store();
    let identities = store.identities();
    let (a, b, again) = tokio::join!(
        identities.identity(IdentityKind::User, "a"),
        identities.identity(IdentityKind::User, "b"),
        identities.identity(IdentityKind::User, "a"),
    );
    let a = a.unwrap();
    assert_ne!(a, b.unwrap());
    assert_eq!(a, again.unwrap());
    assert_eq!(
        store
            .identities()
            .openid(IdentityKind::User, a)
            .await
            .unwrap()
            .as_deref(),
        Some("a")
    );
}

fn hash_options(bits: u8) -> IdentityOptions {
    IdentityOptions {
        mode: IdentityIdMode::Hash,
        salt: "test-salt".into(),
        bits,
    }
}

#[tokio::test]
async fn hash_ids_are_stable_across_databases() {
    let first =
        Store::open_with_identity(std::path::Path::new(":memory:"), "app", hash_options(52))
            .unwrap();
    let second =
        Store::open_with_identity(std::path::Path::new(":memory:"), "app", hash_options(52))
            .unwrap();
    let one = first
        .identities()
        .identity(IdentityKind::User, "stable-openid")
        .await
        .unwrap();
    let two = second
        .identities()
        .identity(IdentityKind::User, "stable-openid")
        .await
        .unwrap();
    assert_eq!(one, two);
    assert!(one > 0);
    assert!(one < (1_i64 << 52));
    assert_ne!(
        one,
        first
            .identities()
            .identity(IdentityKind::User, "other-openid")
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn default_store_uses_deterministic_hash_ids() {
    assert_eq!(IdentityOptions::default().mode, IdentityIdMode::Hash);
    let first = memory_store();
    let second = memory_store();
    let one = first
        .identities()
        .identity(IdentityKind::User, "default-openid")
        .await
        .unwrap();
    let two = second
        .identities()
        .identity(IdentityKind::User, "default-openid")
        .await
        .unwrap();
    assert_eq!(one, two);
    assert!(one > 0);
    assert!(one < (1_i64 << 52));
}

#[tokio::test]
async fn sequence_mode_allocates_incremental_ids() {
    let store = Store::open_with_identity(
        std::path::Path::new(":memory:"),
        "app",
        IdentityOptions {
            mode: IdentityIdMode::Sequence,
            ..IdentityOptions::default()
        },
    )
    .unwrap();
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::User, "u1")
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "g1")
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::User, "m1")
            .await
            .unwrap(),
        3
    );
}

#[tokio::test]
async fn hash_mode_reports_collisions_instead_of_reordering() {
    let store = Store::open_with_identity(std::path::Path::new(":memory:"), "app", hash_options(1))
        .unwrap();
    let mut collision = false;
    for openid in ["a", "b", "c", "d"] {
        if matches!(
            store
                .identities()
                .identity(IdentityKind::User, openid)
                .await,
            Err(qbridge::store::Error::IdentityCollision)
        ) {
            collision = true;
            break;
        }
    }
    assert!(collision);
}

#[tokio::test]
async fn ammo_pool_uses_earliest_unexpired_messages_and_rotates_group_tiers() {
    let store = memory_store();
    store
        .identities()
        .identity(IdentityKind::User, "ammo-user")
        .await
        .unwrap();
    let private = private_peer("ammo-user");
    cache_inbound(
        &store,
        &private,
        "P-OLD",
        10,
        50,
        &text_event(10, "expired"),
        None,
    )
    .await
    .unwrap();
    cache_inbound(
        &store,
        &private,
        "P-1",
        100,
        5000,
        &text_event(100, "p1"),
        None,
    )
    .await
    .unwrap();
    cache_inbound(
        &store,
        &private,
        "P-2",
        200,
        5000,
        &text_event(200, "p2"),
        None,
    )
    .await
    .unwrap();

    for expected_seq in 1..=4 {
        let ctx = store
            .messages()
            .reserve_reply(&private, None, 250)
            .await
            .unwrap();
        assert_eq!(ctx.official_id, "P-1");
        assert_eq!(ctx.sequence, expected_seq);
    }
    for expected_seq in 1..=4 {
        let ctx = store
            .messages()
            .reserve_reply(&private, None, 250)
            .await
            .unwrap();
        assert_eq!(ctx.official_id, "P-2");
        assert_eq!(ctx.sequence, expected_seq);
    }
    assert!(matches!(
        store.messages().reserve_reply(&private, None, 250).await,
        Err(ReplyError::LimitExceeded)
    ));

    store
        .identities()
        .identity(IdentityKind::Group, "ammo-group")
        .await
        .unwrap();
    let group = group_peer("ammo-group");
    let g1 = cache_inbound(
        &store,
        &group,
        "G-1",
        100,
        5000,
        &text_event(100, "g1"),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let g2 = cache_inbound(
        &store,
        &group,
        "G-2",
        200,
        5000,
        &text_event(200, "g2"),
        None,
    )
    .await
    .unwrap()
    .unwrap();

    // Tier 0: use each message's first 5 guaranteed replies earliest-first.
    for expected_seq in 1..=5 {
        let ctx = store
            .messages()
            .reserve_reply(&group, None, 250)
            .await
            .unwrap();
        assert_eq!(ctx.message_id, g1);
        assert_eq!(ctx.official_id, "G-1");
        assert_eq!(ctx.sequence, expected_seq);
    }
    for expected_seq in 1..=5 {
        let ctx = store
            .messages()
            .reserve_reply(&group, None, 250)
            .await
            .unwrap();
        assert_eq!(ctx.message_id, g2);
        assert_eq!(ctx.official_id, "G-2");
        assert_eq!(ctx.sequence, expected_seq);
    }

    // Tier 1: all messages exhausted their first 5 replies; resume earliest-first up to 50.
    let ctx = store
        .messages()
        .reserve_reply(&group, None, 250)
        .await
        .unwrap();
    assert_eq!(ctx.message_id, g1);
    assert_eq!(ctx.official_id, "G-1");
    assert_eq!(ctx.sequence, 6);

    // Exhausting G-1 explicitly skips it and moves to G-2.
    store
        .messages()
        .mark_reply_exhausted(g1, &group)
        .await
        .unwrap();
    let ctx = store
        .messages()
        .reserve_reply(&group, None, 250)
        .await
        .unwrap();
    assert_eq!(ctx.message_id, g2);
    assert_eq!(ctx.official_id, "G-2");
    assert_eq!(ctx.sequence, 6);
}
