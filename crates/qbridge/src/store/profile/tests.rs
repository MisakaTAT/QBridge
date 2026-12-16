use super::*;
use std::path::Path;

fn store() -> Store {
    Store::open(Path::new(":memory:"), "app").unwrap()
}

fn member(openid: &str, nickname: &str) -> (MemberOpenId, GroupProfileUpdate) {
    (
        MemberOpenId::new(openid).unwrap(),
        GroupProfileUpdate {
            nickname: Some(nickname.into()),
            ..GroupProfileUpdate::default()
        },
    )
}

#[tokio::test]
async fn private_merge_drops_expired_fields_and_never_extends_an_empty_observation() {
    let store = store();
    let user = UserOpenId::new("USER").unwrap();
    let time = unix_now();
    store
        .profiles()
        .observe_private(
            user.clone(),
            PrivateProfileUpdate {
                nickname: Some("old".into()),
                ..PrivateProfileUpdate::default()
            },
            30,
            time - 60,
        )
        .await
        .unwrap();
    store
        .profiles()
        .observe_private(
            user.clone(),
            PrivateProfileUpdate {
                avatar_url: Some("url".into()),
                is_bot: Some(false),
                allow_proactive_msg: Some(false),
                ..PrivateProfileUpdate::default()
            },
            30,
            time,
        )
        .await
        .unwrap();
    store
        .profiles()
        .observe_private(
            user.clone(),
            PrivateProfileUpdate {
                nickname: Some("".into()),
                ..PrivateProfileUpdate::default()
            },
            30,
            time + 5,
        )
        .await
        .unwrap();
    assert!(
        store
            .profiles()
            .private_nickname(&user, time)
            .await
            .unwrap()
            .is_none()
    );
    let values = store.call(|db| db.query_row(
        "SELECT avatar_url, is_bot, allow_proactive_msg, updated_at, expires_at FROM private_profile_cache",
        [], |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?, row.get::<_, bool>(2)?, row.get::<_, i64>(3)?, row.get::<_, i64>(4)?)),
    ).map_err(database)).await.unwrap();
    assert_eq!(values, ("url".into(), false, false, time, time + 30));

    let group = GroupOpenId::new("GROUP").unwrap();
    store
        .profiles()
        .observe_group(group.clone(), vec![member("USER", "group")], 30, time - 60)
        .await
        .unwrap();
    store.clean_expired(time + 30).await.unwrap();
    assert_eq!(store.identity_stats().cleaned_profiles, 1);
    let query = store
        .profiles()
        .start_profile_query(Peer::Group(group))
        .await
        .unwrap();
    let profiles = store
        .profiles()
        .finish_group_members_query(query, Vec::new(), 30, false)
        .await
        .unwrap();
    assert_eq!(profiles[0].nickname.as_deref(), Some("group"));
    assert_eq!(profiles[0].expires_at, time - 30);
}

#[tokio::test]
async fn in_flight_queries_keep_new_observations_and_do_not_restore_departures() {
    let store = store();
    let group = GroupOpenId::new("GROUP").unwrap();
    let now = unix_now();
    store
        .profiles()
        .observe_group(
            group.clone(),
            vec![member("LEFT", "original")],
            30,
            now - 60,
        )
        .await
        .unwrap();
    let older = store
        .profiles()
        .start_profile_query(Peer::Group(group.clone()))
        .await
        .unwrap();
    let left = MemberOpenId::new("LEFT").unwrap();
    let (detail, candidate) = store
        .profiles()
        .start_group_member_query(group.clone(), left.clone(), true)
        .await
        .unwrap();
    assert!(candidate.is_some());
    store
        .profiles()
        .remove_group_profiles(group.clone(), Some(left))
        .await
        .unwrap();
    store
        .profiles()
        .remove_group_profiles(group.clone(), Some(MemberOpenId::new("UNCACHED").unwrap()))
        .await
        .unwrap();
    store
        .profiles()
        .observe_group(
            group.clone(),
            vec![member("JOINED", "new")],
            30,
            older.started_at,
        )
        .await
        .unwrap();

    let results = store
        .profiles()
        .finish_group_members_query(
            older,
            vec![member("LEFT", "old"), member("UNCACHED", "absent")],
            30,
            true,
        )
        .await
        .unwrap();
    assert!(results.is_empty());
    assert!(
        store
            .profiles()
            .group_member_fallback(detail, candidate, false)
            .await
            .unwrap()
            .is_none()
    );

    let pending = store
        .profiles()
        .start_profile_query(Peer::Group(group.clone()))
        .await
        .unwrap();
    let newer = store
        .profiles()
        .start_profile_query(Peer::Group(group.clone()))
        .await
        .unwrap();
    let latest = store
        .profiles()
        .finish_group_members_query(newer, vec![member("JOINED", "newer")], 30, true)
        .await
        .unwrap();
    assert_eq!(latest[0].nickname.as_deref(), Some("newer"));
    let older_result = store
        .profiles()
        .finish_group_members_query(
            pending,
            vec![member("JOINED", "old"), member("LEFT", "old")],
            30,
            true,
        )
        .await
        .unwrap();
    assert_eq!(older_result.len(), 1);
    assert_eq!(older_result[0].nickname.as_deref(), Some("newer"));

    let pending = store
        .profiles()
        .start_profile_query(Peer::Group(group.clone()))
        .await
        .unwrap();
    store
        .profiles()
        .remove_group_profiles(group.clone(), None)
        .await
        .unwrap();
    assert!(
        store
            .profiles()
            .finish_group_members_query(pending, vec![member("JOINED", "old")], 30, true)
            .await
            .unwrap()
            .is_empty()
    );
    let after = store
        .profiles()
        .start_profile_query(Peer::Group(group))
        .await
        .unwrap();
    assert!(
        store
            .profiles()
            .finish_group_members_query(after, Vec::new(), 30, false)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_private_event_wins_over_a_request_started_in_the_same_second() {
    let store = store();
    let user = UserOpenId::new("USER").unwrap();
    store
        .identities()
        .identity(IdentityKind::User, user.as_str())
        .await
        .unwrap();
    let query = store
        .profiles()
        .start_profile_query(Peer::User(user.clone()))
        .await
        .unwrap();
    store
        .profiles()
        .observe_private(
            user,
            PrivateProfileUpdate {
                nickname: Some("event".into()),
                ..PrivateProfileUpdate::default()
            },
            60,
            query.started_at,
        )
        .await
        .unwrap();
    let (_, nickname) = store
        .profiles()
        .finish_private_query(
            query,
            PrivateProfileUpdate {
                nickname: Some("remote".into()),
                ..PrivateProfileUpdate::default()
            },
            60,
        )
        .await
        .unwrap();
    assert_eq!(nickname, "event");
}
