mod common;

use common::{cache_inbound, group_peer, service};
use qbridge::store::{
    CustomMappings, Error, IdentityError, IdentityIdMode, IdentityKind, IdentityOptions, Store,
};
use serde_json::json;
use std::path::{Path, PathBuf};

fn temp_dir(label: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "qbridge-mapping-test-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn memory_store() -> Store {
    Store::open(Path::new(":memory:"), "app").unwrap()
}

fn group_event(group_id: i64, time: i64, text: &str) -> serde_json::Value {
    json!({
        "time": time,
        "self_id": 10000,
        "post_type": "message",
        "message_type": "group",
        "sub_type": "normal",
        "message_id": 0,
        "group_id": group_id,
        "user_id": 2,
        "message": [{"type": "text", "data": {"text": text}}],
        "raw_message": text,
        "font": 0,
        "sender": {"user_id": 2}
    })
}

#[test]
fn custom_mappings_round_trip_and_missing_file_is_empty() {
    let dir = temp_dir("roundtrip");
    let path = dir.join("nested").join("mappings.toml");

    let empty = CustomMappings::load(&path, 10_000).unwrap();
    assert!(empty.groups.is_empty());
    assert!(empty.users.is_empty());

    let mut mappings = CustomMappings::default();
    mappings.groups.insert("GROUP_A".into(), 12345);
    mappings.users.insert("USER_A".into(), 12345);
    mappings.save(&path).unwrap();

    let reloaded = CustomMappings::load(&path, 10_000).unwrap();
    assert_eq!(reloaded, mappings);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn custom_mappings_rejects_invalid_entries_and_duplicates() {
    let cases = [
        ("[groups]\n\"GROUP_A\" = 0\n", 10_000),
        ("[groups]\n\"GROUP_A\" = -5\n", 10_000),
        ("[groups]\n\"GROUP_A\" = 10000\n", 10_000),
        ("[users]\n\"USER_A\" = 10000\n", 10_000),
        ("[groups]\n\"bad/openid\" = 12345\n", 10_000),
        ("[users]\n\"\" = 12345\n", 10_000),
        (
            "[groups]\n\"GROUP_A\" = 12345\n\"GROUP_B\" = 12345\n",
            10_000,
        ),
        ("[users]\n\"USER_A\" = 67890\n\"USER_B\" = 67890\n", 10_000),
    ];
    for (toml_text, self_id) in cases {
        let dir = temp_dir("invalid");
        let path = dir.join("mappings.toml");
        std::fs::write(&path, toml_text).unwrap();
        assert!(
            CustomMappings::load(&path, self_id).is_err(),
            "expected error for:\n{toml_text}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test]
async fn apply_custom_mappings_allows_same_numeric_id_for_group_and_user() {
    let store = memory_store();
    let mut mappings = CustomMappings::default();
    mappings.groups.insert("GROUP_SHARED".into(), 55555);
    mappings.users.insert("MEMBER_SHARED".into(), 55555);

    store
        .identities()
        .apply_custom_mappings(&mappings, 10_000)
        .await
        .unwrap();

    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "GROUP_SHARED")
            .await
            .unwrap(),
        55555
    );
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::User, "MEMBER_SHARED")
            .await
            .unwrap(),
        55555
    );
    assert_eq!(
        store
            .identities()
            .openid(IdentityKind::Group, 55555)
            .await
            .unwrap()
            .as_deref(),
        Some("GROUP_SHARED")
    );
    assert_eq!(
        store
            .identities()
            .openid(IdentityKind::User, 55555)
            .await
            .unwrap()
            .as_deref(),
        Some("MEMBER_SHARED")
    );
}

#[tokio::test]
async fn register_custom_mapping_keeps_the_conversation_and_persists() {
    let dir = temp_dir("migrate");
    let mapping_path = dir.join("mappings.toml");
    let store = memory_store();

    let old_group_id = store
        .identities()
        .identity(IdentityKind::Group, "GROUP_X")
        .await
        .unwrap();
    cache_inbound(
        &store,
        &group_peer("GROUP_X"),
        "OFF_1",
        10,
        1000,
        &group_event(old_group_id, 10, "hi"),
        None,
    )
    .await
    .unwrap();

    let first = store
        .identities()
        .register_custom_mapping(
            IdentityKind::Group,
            "GROUP_X",
            54321,
            Some(&mapping_path),
            10_000,
        )
        .await
        .unwrap();
    assert_eq!(first.previous_id, Some(old_group_id));
    assert_eq!(first.onebot_id, 54321);
    assert!(first.changed);

    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "GROUP_X")
            .await
            .unwrap(),
        54321
    );
    assert_eq!(
        store
            .identities()
            .openid(IdentityKind::Group, 54321)
            .await
            .unwrap()
            .as_deref(),
        Some("GROUP_X")
    );
    assert!(
        store
            .identities()
            .openid(IdentityKind::Group, old_group_id)
            .await
            .unwrap()
            .is_none()
    );

    let reply = store
        .messages()
        .reserve_reply(&group_peer("GROUP_X"), None, 20)
        .await
        .unwrap();
    assert_eq!(reply.official_id, "OFF_1");

    let saved = CustomMappings::load(&mapping_path, 10_000).unwrap();
    assert_eq!(saved.groups.get("GROUP_X"), Some(&54321));

    // Updating the same openid to a new ID works and updates the file.
    let updated = store
        .identities()
        .register_custom_mapping(
            IdentityKind::Group,
            "GROUP_X",
            65432,
            Some(&mapping_path),
            10_000,
        )
        .await
        .unwrap();
    assert_eq!(updated.previous_id, Some(54321));
    assert_eq!(updated.onebot_id, 65432);
    assert_eq!(
        CustomMappings::load(&mapping_path, 10_000)
            .unwrap()
            .groups
            .get("GROUP_X"),
        Some(&65432)
    );

    // Another group trying to take 65432 is rejected as a conflict.
    let conflict = store
        .identities()
        .register_custom_mapping(
            IdentityKind::Group,
            "GROUP_Y",
            65432,
            Some(&mapping_path),
            10_000,
        )
        .await;
    assert!(matches!(conflict, Err(IdentityError::Conflict)));
    assert_eq!(
        CustomMappings::load(&mapping_path, 10_000)
            .unwrap()
            .groups
            .len(),
        1
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn register_custom_mapping_rolls_back_db_when_file_save_fails() {
    let dir = temp_dir("rollback");
    let blocker = dir.join("blocker");
    std::fs::write(&blocker, "not a directory").unwrap();
    let bad_path = blocker.join("mappings.toml");
    let store = memory_store();
    let old_id = store
        .identities()
        .identity(IdentityKind::Group, "GROUP_ROLLBACK")
        .await
        .unwrap();

    let result = store
        .identities()
        .register_custom_mapping(
            IdentityKind::Group,
            "GROUP_ROLLBACK",
            88888,
            Some(&bad_path),
            10_000,
        )
        .await;
    assert!(result.is_err());
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "GROUP_ROLLBACK")
            .await
            .unwrap(),
        old_id
    );
    assert!(
        store
            .identities()
            .openid(IdentityKind::Group, 88888)
            .await
            .unwrap()
            .is_none()
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn concurrent_single_edits_keep_both_changes_and_preserve_unapplied_file_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mappings.toml");
    std::fs::write(&path, "[users]\nSTAGED = 111\n").unwrap();
    let store = memory_store();
    let identities = store.identities();
    let (user, group) = tokio::join!(
        identities.register_custom_mapping(IdentityKind::User, "USER", 222, Some(&path), 10000),
        identities.register_custom_mapping(IdentityKind::Group, "GROUP", 333, Some(&path), 10000),
    );
    user.unwrap();
    group.unwrap();
    let file = CustomMappings::load(&path, 10000).unwrap();
    assert_eq!(file.users["STAGED"], 111);
    assert_eq!(file.users["USER"], 222);
    assert_eq!(file.groups["GROUP"], 333);
    assert_eq!(
        store
            .identities()
            .openid(IdentityKind::User, 111)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::User, "USER")
            .await
            .unwrap(),
        222
    );
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "GROUP")
            .await
            .unwrap(),
        333
    );
}

#[tokio::test]
async fn application_reserves_self_id_on_allocation_reconciliation_and_unbind() {
    let store = Store::open_with_identity(
        Path::new(":memory:"),
        "app",
        IdentityOptions {
            mode: IdentityIdMode::Sequence,
            ..Default::default()
        },
    )
    .unwrap();
    let mut mappings = CustomMappings::default();
    mappings.groups.insert("CUSTOM".into(), 30);
    store
        .identities()
        .apply_custom_mappings(&mappings, 1)
        .await
        .unwrap();
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::User, "USER")
            .await
            .unwrap(),
        2
    );
    assert!(matches!(
        store.identities().apply_custom_mappings(&mappings, 2).await,
        Err(Error::SelfIdConflict(2))
    ));
    store
        .identities()
        .apply_custom_mappings(&mappings, 3)
        .await
        .unwrap();
    store
        .identities()
        .unregister_custom_mapping(IdentityKind::Group, "CUSTOM", None, 3)
        .await
        .unwrap();
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "CUSTOM")
            .await
            .unwrap(),
        4
    );

    let hashed = memory_store();
    let reserved = memory_store()
        .identities()
        .identity(IdentityKind::User, "USER")
        .await
        .unwrap();
    hashed
        .identities()
        .apply_custom_mappings(&CustomMappings::default(), reserved)
        .await
        .unwrap();
    assert!(matches!(
        hashed
            .identities()
            .identity(IdentityKind::User, "USER")
            .await,
        Err(Error::SelfIdConflict(_))
    ));
}

#[tokio::test]
async fn identity_policy_is_bound_to_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.sqlite");
    let original = Store::open(&path, "app").unwrap();
    let id = original
        .identities()
        .identity(IdentityKind::User, "ONE")
        .await
        .unwrap();
    drop(original);
    for options in [
        IdentityOptions {
            mode: IdentityIdMode::Sequence,
            ..Default::default()
        },
        IdentityOptions {
            bits: 55,
            ..Default::default()
        },
        IdentityOptions {
            salt: "changed".into(),
            ..Default::default()
        },
    ] {
        assert!(matches!(
            Store::open_with_identity(&path, "app", options),
            Err(Error::IdentityPolicyMismatch)
        ));
    }
    let reopened = Store::open(&path, "app").unwrap();
    assert_eq!(
        reopened
            .identities()
            .identity(IdentityKind::User, "ONE")
            .await
            .unwrap(),
        id
    );
}

#[tokio::test]
async fn sequence_mode_skips_ids_occupied_by_custom_mappings() {
    let store = Store::open_with_identity(
        Path::new(":memory:"),
        "app",
        IdentityOptions {
            mode: IdentityIdMode::Sequence,
            ..IdentityOptions::default()
        },
    )
    .unwrap();
    let mut mappings = CustomMappings::default();
    mappings.users.insert("CUSTOM_USER".into(), 1);
    mappings.groups.insert("CUSTOM_GROUP".into(), 3);
    store
        .identities()
        .apply_custom_mappings(&mappings, 10_000)
        .await
        .unwrap();

    let user = store
        .identities()
        .identity(IdentityKind::User, "AUTO_USER")
        .await
        .unwrap();
    assert_eq!(user, 2);
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "AUTO_GROUP")
            .await
            .unwrap(),
        4
    );
    store
        .identities()
        .register_custom_mapping(IdentityKind::User, "AUTO_USER", 90, None, 10_000)
        .await
        .unwrap();
    assert_eq!(
        store
            .identities()
            .unregister_custom_mapping(IdentityKind::User, "AUTO_USER", None, 10_000)
            .await
            .unwrap(),
        qbridge::store::UnregisterOutcome::Unbound {
            previous_id: 90,
            new_id: 2
        }
    );
    assert_eq!(
        store
            .identities()
            .unregister_custom_mapping(IdentityKind::User, "CUSTOM_USER", None, 10_000)
            .await
            .unwrap(),
        qbridge::store::UnregisterOutcome::Unbound {
            previous_id: 1,
            new_id: 5
        }
    );
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "CUSTOM_GROUP")
            .await
            .unwrap(),
        3
    );
}

#[tokio::test]
async fn get_msg_uses_the_bound_group_number_and_unregister_restores_default() {
    let dir = temp_dir("unregister");
    let mapping_path = dir.join("mappings.toml");
    let store = memory_store();
    let service = service().await;
    let bridge = service.bridge(store.clone());
    let get_msg = |message_id| {
        qbridge::bridge::query::get_msg(
            &bridge,
            qbridge_ob11::action::MessageRef { message_id },
            20,
        )
    };

    let default_group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP_UNBIND")
        .await
        .unwrap();
    let msg_id = cache_inbound(
        &store,
        &group_peer("GROUP_UNBIND"),
        "OFF_UNBIND_1",
        10,
        1000,
        &group_event(default_group, 10, "before bind"),
        None,
    )
    .await
    .unwrap()
    .unwrap();

    store
        .identities()
        .register_custom_mapping(
            IdentityKind::Group,
            "GROUP_UNBIND",
            77777,
            Some(&mapping_path),
            10_000,
        )
        .await
        .unwrap();

    let cached = get_msg(msg_id).await.unwrap();
    assert_eq!(cached["group_id"], 77777);

    // Unregister restores deterministic hash ID and removes entry from file
    let outcome = store
        .identities()
        .unregister_custom_mapping(
            IdentityKind::Group,
            "GROUP_UNBIND",
            Some(&mapping_path),
            10_000,
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        qbridge::store::UnregisterOutcome::Unbound {
            previous_id: 77777,
            new_id: default_group,
        }
    );
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "GROUP_UNBIND")
            .await
            .unwrap(),
        default_group
    );
    assert!(
        CustomMappings::load(&mapping_path, 10_000)
            .unwrap()
            .groups
            .is_empty()
    );
    let cached_after = get_msg(msg_id).await.unwrap();
    assert_eq!(cached_after["group_id"], default_group);

    // Second unregister reports NotMapped
    let again = store
        .identities()
        .unregister_custom_mapping(
            IdentityKind::Group,
            "GROUP_UNBIND",
            Some(&mapping_path),
            10_000,
        )
        .await
        .unwrap();
    assert_eq!(again, qbridge::store::UnregisterOutcome::NotMapped);

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_final_conflict_rolls_back_changes_in_both_number_spaces() {
    let store = memory_store();
    let user = store
        .identities()
        .identity(IdentityKind::User, "AUTO_USER")
        .await
        .unwrap();
    store
        .identities()
        .register_custom_mapping(IdentityKind::Group, "GROUP", 500, None, 10_000)
        .await
        .unwrap();
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "GROUP")
            .await
            .unwrap(),
        500
    );
    let mut mappings = CustomMappings::default();
    mappings.groups.insert("GROUP".into(), 600);
    mappings.users.insert("OTHER_USER".into(), user);
    assert!(matches!(
        store
            .identities()
            .apply_custom_mappings(&mappings, 10_000)
            .await,
        Err(Error::MappingConflict)
    ));
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "GROUP")
            .await
            .unwrap(),
        500
    );
    assert_eq!(
        store
            .identities()
            .openid(IdentityKind::Group, 600)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .identities()
            .openid(IdentityKind::User, user)
            .await
            .unwrap()
            .as_deref(),
        Some("AUTO_USER")
    );
}

#[tokio::test]
async fn apply_custom_mappings_reconciles_swap_delete_reuse_and_clear_without_db_wipe() {
    let store = memory_store();
    let service = service().await;
    let bridge = service.bridge(store.clone());
    let get_msg = |message_id| {
        qbridge::bridge::query::get_msg(
            &bridge,
            qbridge_ob11::action::MessageRef { message_id },
            20,
        )
    };

    let default_a = store
        .identities()
        .identity(IdentityKind::Group, "GROUP_A")
        .await
        .unwrap();
    let default_b = store
        .identities()
        .identity(IdentityKind::Group, "GROUP_B")
        .await
        .unwrap();
    let default_c = store
        .identities()
        .identity(IdentityKind::Group, "GROUP_C")
        .await
        .unwrap();

    // Initial custom mappings: A=100, B=200, C=300
    let mut initial = CustomMappings::default();
    initial.groups.insert("GROUP_A".into(), 100);
    initial.groups.insert("GROUP_B".into(), 200);
    initial.groups.insert("GROUP_C".into(), 300);
    store
        .identities()
        .apply_custom_mappings(&initial, 10_000)
        .await
        .unwrap();

    let msg_a = cache_inbound(
        &store,
        &group_peer("GROUP_A"),
        "OFF_A",
        10,
        1000,
        &group_event(100, 10, "msg from A"),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let msg_b = cache_inbound(
        &store,
        &group_peer("GROUP_B"),
        "OFF_B",
        10,
        1000,
        &group_event(200, 10, "msg from B"),
        None,
    )
    .await
    .unwrap()
    .unwrap();

    // 1. Manual swap: A=200, B=100, C=300
    let mut swapped = CustomMappings::default();
    swapped.groups.insert("GROUP_A".into(), 200);
    swapped.groups.insert("GROUP_B".into(), 100);
    swapped.groups.insert("GROUP_C".into(), 300);
    store
        .identities()
        .apply_custom_mappings(&swapped, 10_000)
        .await
        .unwrap();

    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "GROUP_A")
            .await
            .unwrap(),
        200
    );
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "GROUP_B")
            .await
            .unwrap(),
        100
    );
    assert_eq!(get_msg(msg_a).await.unwrap()["group_id"], 200);
    assert_eq!(get_msg(msg_b).await.unwrap()["group_id"], 100);

    // 2. Manual delete B + immediately reuse 100 for D
    let mut reused = CustomMappings::default();
    reused.groups.insert("GROUP_A".into(), 200);
    reused.groups.insert("GROUP_C".into(), 300);
    reused.groups.insert("GROUP_D".into(), 100);
    store
        .identities()
        .apply_custom_mappings(&reused, 10_000)
        .await
        .unwrap();

    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "GROUP_D")
            .await
            .unwrap(),
        100
    );
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "GROUP_B")
            .await
            .unwrap(),
        default_b
    );
    assert_eq!(get_msg(msg_b).await.unwrap()["group_id"], default_b);

    // 3. Manual clear (empty mappings.toml) restores all remaining entries to default IDs
    store
        .identities()
        .apply_custom_mappings(&CustomMappings::default(), 10_000)
        .await
        .unwrap();
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "GROUP_A")
            .await
            .unwrap(),
        default_a
    );
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "GROUP_B")
            .await
            .unwrap(),
        default_b
    );
    assert_eq!(
        store
            .identities()
            .identity(IdentityKind::Group, "GROUP_C")
            .await
            .unwrap(),
        default_c
    );
    assert_eq!(get_msg(msg_a).await.unwrap()["group_id"], default_a);
}
