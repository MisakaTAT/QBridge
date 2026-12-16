use super::*;

#[tokio::test]
async fn setup_mappings_are_saved_to_the_configured_file() {
    let dir = TempDir::new("setup-mappings");
    let config_path = dir.join("qbridge.toml");
    let mapping_path = dir.join("mappings.toml");
    let mut config = Config::starter_template("127.0.0.1:0".parse().unwrap());
    config.identity.mapping_file = mapping_path.clone();
    config.save(&config_path).unwrap();
    let server = TestServer::start(
        config_path,
        "map-token",
        false,
        false,
        RuntimeState::Setup { last_error: None },
    )
    .await;
    let client = reqwest::Client::new();
    let url = server.url("/api/mappings");

    let rejected = client
        .post(&url)
        .bearer_auth("map-token")
        .json(&json!({"kind":"user", "openid":"USER", "id":config.self_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 400);
    assert!(!mapping_path.exists());

    let id = 9_007_199_254_740_993_i64;
    let added: Value = client
        .post(&url)
        .bearer_auth("map-token")
        .json(&json!({"kind":"user", "openid":" USER ", "id":id.to_string()}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(added, json!({"ok":true, "entity_id":id.to_string()}));
    let listed: Value = client
        .get(&url)
        .bearer_auth("map-token")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        listed["users"],
        json!([{"openid":"USER", "id":id.to_string()}])
    );
    assert_eq!(listed["known_identities"], json!([]));
    assert_eq!(
        qbridge::store::CustomMappings::load(&mapping_path, config.self_id)
            .unwrap()
            .users["USER"],
        id
    );

    let removed: Value = client
        .delete(&url)
        .bearer_auth("map-token")
        .json(&json!({"kind":"user", "openid":"USER"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(removed, json!({"ok":true, "previous_id":id.to_string()}));
    assert!(
        qbridge::store::CustomMappings::load(&mapping_path, config.self_id)
            .unwrap()
            .users
            .is_empty()
    );
    server.stop().await;
}

async fn page(server: &TestServer, query: &str) -> Value {
    let response = reqwest::Client::new()
        .get(server.url(&format!("/api/mappings/identities{query}")))
        .bearer_auth("map-token")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

#[tokio::test]
async fn search_matches_literal_openid_or_numeric_id_across_number_spaces() {
    let dir = TempDir::new("identity-search");
    let db = dir.join("store.sqlite");
    let store = Store::open(&db, "102030405").unwrap();
    let id = 42;
    let mut mappings = qbridge::store::CustomMappings::default();
    mappings.groups.insert("Case_A".into(), id);
    mappings.users.insert("Case_B".into(), id);
    mappings.users.insert("CaseXY".into(), 60);
    store
        .identities()
        .apply_custom_mappings(&mappings, 10_000)
        .await
        .unwrap();
    let (server, hub) =
        running_server(dir.join("config.toml"), dir.join("mappings.toml"), store).await;

    let first = page(&server, "?q=%20cAsE_%20&limit=1").await;
    assert_eq!(
        first["known_identities"],
        json!([{"entity_id":id.to_string(),"kind":"group","openid":"Case_A"}])
    );
    assert_eq!(first["has_more"], true);
    let last = page(&server, "?q=case_&limit=1&offset=1").await;
    assert_eq!(
        last["known_identities"],
        json!([{"entity_id":id.to_string(),"kind":"user","openid":"Case_B"}])
    );
    assert_eq!(last["has_more"], false);
    let by_id = page(&server, &format!("?q={id}")).await;
    assert_eq!(by_id["known_identities"].as_array().unwrap().len(), 2);
    let past_end = page(&server, "?q=case_&offset=2").await;
    assert_eq!(past_end["known_identities"], json!([]));
    assert_eq!(past_end["has_more"], false);
    hub.shutdown();
    server.stop().await;
}

#[tokio::test]
async fn identity_pages_have_a_bounded_default_and_reject_invalid_ranges() {
    let dir = TempDir::new("identity-limit");
    let store = Store::open(&dir.join("store.sqlite"), "102030405").unwrap();
    for n in 0..101 {
        store
            .identities()
            .identity(IdentityKind::User, &format!("USER_{n}"))
            .await
            .unwrap();
    }
    let (server, hub) =
        running_server(dir.join("config.toml"), dir.join("mappings.toml"), store).await;
    let client = reqwest::Client::new();
    assert_eq!(
        client
            .get(server.url("/api/mappings/identities"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let default = page(&server, "").await;
    assert_eq!(default["known_identities"].as_array().unwrap().len(), 50);
    assert_eq!(default["has_more"], true);
    let max = page(&server, "?limit=100&offset=1").await;
    assert_eq!(max["known_identities"].as_array().unwrap().len(), 100);
    assert_eq!(max["has_more"], false);
    for invalid in [
        "limit=0",
        "limit=101",
        "offset=-1",
        "offset=9223372036854775808",
    ] {
        assert_eq!(
            client
                .get(server.url(&format!("/api/mappings/identities?{invalid}")))
                .bearer_auth("map-token")
                .send()
                .await
                .unwrap()
                .status(),
            400,
            "{invalid}"
        );
    }
    let legacy: Value = client
        .get(server.url("/api/mappings"))
        .bearer_auth("map-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(legacy["known_identities"].as_array().unwrap().len(), 101);
    hub.shutdown();
    server.stop().await;
}

#[tokio::test]
async fn mapping_summary_shows_applied_numbers_until_reload() {
    let dir = TempDir::new("identity-summary");
    let store = Store::open(&dir.join("store.sqlite"), "102030405").unwrap();
    let mapping_path = dir.join("mappings.toml");
    std::fs::write(&mapping_path, "[groups]\nGROUP_A = 42\n").unwrap();
    let applied = qbridge::store::CustomMappings::load(&mapping_path, 10_000).unwrap();
    store
        .identities()
        .apply_custom_mappings(&applied, 10_000)
        .await
        .unwrap();
    let (server, hub) = running_server(dir.join("config.toml"), mapping_path.clone(), store).await;
    std::fs::write(&mapping_path, "[groups]\nGROUP_A = 45\n").unwrap();
    let client = reqwest::Client::new();
    let summary = client
        .get(server.url("/api/mappings?include_known=false"))
        .bearer_auth("map-token")
        .send()
        .await
        .unwrap();
    assert_eq!(summary.status(), 200);
    assert_eq!(
        summary.json::<Value>().await.unwrap()["groups"],
        json!([{"openid":"GROUP_A", "id":"42"}])
    );
    let known = page(&server, "").await;
    assert_eq!(
        known["known_identities"],
        json!([{"entity_id":"42","kind":"group","openid":"GROUP_A"}])
    );
    hub.shutdown();
    server.stop().await;
}
