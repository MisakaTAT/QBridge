use qbridge::store::{
    Conversation, CustomMappings, Error, IdentityIdMode, IdentityKind, IdentityOptions, Store,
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

fn group_event(time: i64, text: &str) -> serde_json::Value {
    json!({
        "time": time,
        "self_id": 10000,
        "post_type": "message",
        "message_type": "group",
        "sub_type": "normal",
        "message_id": 0,
        "group_id": 1,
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

    store.apply_custom_mappings(&mappings).await.unwrap();

    assert_eq!(
        store
            .identity(IdentityKind::Group, "GROUP_SHARED")
            .await
            .unwrap(),
        55555
    );
    assert_eq!(
        store
            .identity(IdentityKind::Member, "MEMBER_SHARED")
            .await
            .unwrap(),
        55555
    );
    assert_eq!(
        store
            .openid(IdentityKind::Group, 55555)
            .await
            .unwrap()
            .as_deref(),
        Some("GROUP_SHARED")
    );
    assert_eq!(
        store
            .openid(IdentityKind::Member, 55555)
            .await
            .unwrap()
            .as_deref(),
        Some("MEMBER_SHARED")
    );
    assert_eq!(
        store.identities(IdentityKind::Group).await.unwrap(),
        vec![(55555, "GROUP_SHARED".into())]
    );
    assert!(
        store
            .identities(IdentityKind::User)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn register_custom_mapping_migrates_existing_entity_and_persists() {
    let dir = temp_dir("migrate");
    let mapping_path = dir.join("mappings.toml");
    let store = memory_store();

    let old_group_id = store
        .identity(IdentityKind::Group, "GROUP_X")
        .await
        .unwrap();
    store
        .save_inbound(
            Conversation::Group(old_group_id),
            "OFF_1",
            10,
            1000,
            &group_event(10, "hi"),
            None,
        )
        .await
        .unwrap();

    let first = store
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
    assert_eq!(first.entity_id, 54321);
    assert!(first.changed);

    assert_eq!(
        store
            .identity(IdentityKind::Group, "GROUP_X")
            .await
            .unwrap(),
        54321
    );
    assert_eq!(
        store
            .openid(IdentityKind::Group, 54321)
            .await
            .unwrap()
            .as_deref(),
        Some("GROUP_X")
    );
    assert!(
        store
            .openid(IdentityKind::Group, old_group_id)
            .await
            .unwrap()
            .is_none()
    );

    let reply = store
        .reserve_reply(Conversation::Group(54321), None, 20)
        .await
        .unwrap();
    assert_eq!(reply.openid, "GROUP_X");
    assert_eq!(reply.official_id, "OFF_1");

    let saved = CustomMappings::load(&mapping_path, 10_000).unwrap();
    assert_eq!(saved.groups.get("GROUP_X"), Some(&54321));

    // Updating the same openid to a new ID works and updates the file.
    let updated = store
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
    assert_eq!(updated.entity_id, 65432);
    assert_eq!(
        CustomMappings::load(&mapping_path, 10_000)
            .unwrap()
            .groups
            .get("GROUP_X"),
        Some(&65432)
    );

    // Another group trying to take 65432 is rejected as a conflict.
    let conflict = store
        .register_custom_mapping(
            IdentityKind::Group,
            "GROUP_Y",
            65432,
            Some(&mapping_path),
            10_000,
        )
        .await;
    assert!(matches!(conflict, Err(Error::MappingConflict)));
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
        .identity(IdentityKind::Group, "GROUP_ROLLBACK")
        .await
        .unwrap();

    let result = store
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
            .identity(IdentityKind::Group, "GROUP_ROLLBACK")
            .await
            .unwrap(),
        old_id
    );
    assert!(
        store
            .openid(IdentityKind::Group, 88888)
            .await
            .unwrap()
            .is_none()
    );
    let _ = std::fs::remove_dir_all(dir);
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
    store.apply_custom_mappings(&mappings).await.unwrap();

    let user = store
        .identity(IdentityKind::User, "AUTO_USER")
        .await
        .unwrap();
    assert_ne!(user, 1);
    assert_eq!(
        store
            .identity(IdentityKind::User, "CUSTOM_USER")
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn register_mapping_patches_cached_message_json_and_unregister_restores_default() {
    let dir = temp_dir("unregister");
    let mapping_path = dir.join("mappings.toml");
    let store = memory_store();

    let default_group = store
        .identity(IdentityKind::Group, "GROUP_UNBIND")
        .await
        .unwrap();
    let msg_id = store
        .save_inbound(
            Conversation::Group(default_group),
            "OFF_UNBIND_1",
            10,
            1000,
            &group_event(10, "before bind"),
            None,
        )
        .await
        .unwrap()
        .unwrap();

    store
        .register_custom_mapping(
            IdentityKind::Group,
            "GROUP_UNBIND",
            77777,
            Some(&mapping_path),
            10_000,
        )
        .await
        .unwrap();

    // Cached message JSON now reflects the migrated group_id
    let cached = store.message(msg_id, 20).await.unwrap().unwrap();
    assert_eq!(cached["group_id"], 77777);

    // Unregister restores deterministic hash ID and removes entry from file
    let outcome = store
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
            new_id: Some(default_group),
        }
    );
    assert_eq!(
        store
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
    let cached_after = store.message(msg_id, 20).await.unwrap().unwrap();
    assert_eq!(cached_after["group_id"], default_group);

    // Second unregister reports NotMapped
    let again = store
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
async fn merge_entities_keeps_same_numeric_group_context_intact() {
    let store = memory_store();
    store
        .register_custom_mapping(IdentityKind::Group, "GROUP_SAME", 500, None, 10_000)
        .await
        .unwrap();
    store
        .register_custom_mapping(IdentityKind::User, "USER_OLD", 500, None, 10_000)
        .await
        .unwrap();
    let user_new = store
        .identity(IdentityKind::User, "USER_NEW")
        .await
        .unwrap();

    store.merge_entities(500, user_new).await.unwrap();

    // Group 500 must still exist in group list and resolve cleanly
    assert_eq!(
        store.identities(IdentityKind::Group).await.unwrap(),
        vec![(500, "GROUP_SAME".into())]
    );
    assert_eq!(
        store
            .openid(IdentityKind::Group, 500)
            .await
            .unwrap()
            .as_deref(),
        Some("GROUP_SAME")
    );
}

#[tokio::test]
async fn apply_custom_mappings_reconciles_swap_delete_reuse_and_clear_without_db_wipe() {
    let store = memory_store();
    let default_a = store
        .identity(IdentityKind::Group, "GROUP_A")
        .await
        .unwrap();
    let default_b = store
        .identity(IdentityKind::Group, "GROUP_B")
        .await
        .unwrap();
    let default_c = store
        .identity(IdentityKind::Group, "GROUP_C")
        .await
        .unwrap();

    // Initial custom mappings: A=100, B=200, C=300
    let mut initial = CustomMappings::default();
    initial.groups.insert("GROUP_A".into(), 100);
    initial.groups.insert("GROUP_B".into(), 200);
    initial.groups.insert("GROUP_C".into(), 300);
    store.apply_custom_mappings(&initial).await.unwrap();

    let msg_a = store
        .save_inbound(
            Conversation::Group(100),
            "OFF_A",
            10,
            1000,
            &group_event(10, "msg from A"),
            None,
        )
        .await
        .unwrap()
        .unwrap();
    let msg_b = store
        .save_inbound(
            Conversation::Group(200),
            "OFF_B",
            10,
            1000,
            &group_event(10, "msg from B"),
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
    store.apply_custom_mappings(&swapped).await.unwrap();

    assert_eq!(
        store
            .identity(IdentityKind::Group, "GROUP_A")
            .await
            .unwrap(),
        200
    );
    assert_eq!(
        store
            .identity(IdentityKind::Group, "GROUP_B")
            .await
            .unwrap(),
        100
    );
    assert_eq!(
        store.message(msg_a, 20).await.unwrap().unwrap()["group_id"],
        200
    );
    assert_eq!(
        store.message(msg_b, 20).await.unwrap().unwrap()["group_id"],
        100
    );

    // 2. Manual delete B + immediately reuse 100 for D
    let mut reused = CustomMappings::default();
    reused.groups.insert("GROUP_A".into(), 200);
    reused.groups.insert("GROUP_C".into(), 300);
    reused.groups.insert("GROUP_D".into(), 100);
    store.apply_custom_mappings(&reused).await.unwrap();

    assert_eq!(
        store
            .identity(IdentityKind::Group, "GROUP_D")
            .await
            .unwrap(),
        100
    );
    assert_eq!(
        store
            .identity(IdentityKind::Group, "GROUP_B")
            .await
            .unwrap(),
        default_b
    );
    assert_eq!(
        store.message(msg_b, 20).await.unwrap().unwrap()["group_id"],
        default_b
    );

    // 3. Manual clear (empty mappings.toml) restores all remaining entries to default IDs
    store
        .apply_custom_mappings(&CustomMappings::default())
        .await
        .unwrap();
    assert_eq!(
        store
            .identity(IdentityKind::Group, "GROUP_A")
            .await
            .unwrap(),
        default_a
    );
    assert_eq!(
        store
            .identity(IdentityKind::Group, "GROUP_B")
            .await
            .unwrap(),
        default_b
    );
    assert_eq!(
        store
            .identity(IdentityKind::Group, "GROUP_C")
            .await
            .unwrap(),
        default_c
    );
    assert_eq!(
        store.message(msg_a, 20).await.unwrap().unwrap()["group_id"],
        default_a
    );
}
