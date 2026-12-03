use super::*;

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
async fn search_matches_literal_openid_or_numeric_id_and_pages_tied_entities() {
    let dir = TempDir::new("identity-search");
    let db = dir.join("store.sqlite");
    let store = Store::open(&db, "102030405").unwrap();
    let id = store.identity(IdentityKind::User, "Case_%A").await.unwrap();
    store
        .bind_identity(IdentityKind::User, "Case_%B", id)
        .await
        .unwrap();
    store.identity(IdentityKind::Group, "CaseXY").await.unwrap();
    let (server, hub) =
        running_server(dir.join("config.toml"), dir.join("mappings.toml"), store).await;

    let first = page(&server, "?q=%20cAsE_%25%20&limit=1").await;
    assert_eq!(
        first["known_identities"],
        json!([{"entity_id":id,"kind":"user","openid":"Case_%A"}])
    );
    assert_eq!(first["has_more"], true);
    let last = page(&server, "?q=case_%25&limit=1&offset=1").await;
    assert_eq!(
        last["known_identities"],
        json!([{"entity_id":id,"kind":"user","openid":"Case_%B"}])
    );
    assert_eq!(last["has_more"], false);
    let by_id = page(&server, &format!("?q={id}")).await;
    assert_eq!(by_id["known_identities"].as_array().unwrap().len(), 2);
    let past_end = page(&server, "?q=case_%25&offset=2").await;
    assert_eq!(past_end["known_identities"], json!([]));
    assert_eq!(past_end["has_more"], false);
    hub.shutdown();
    server.stop().await;
}

#[tokio::test]
async fn identity_pages_have_a_bounded_default_and_reject_invalid_ranges() {
    let dir = TempDir::new("identity-limit");
    let store = Store::open(&dir.join("store.sqlite"), "102030405").unwrap();
    let ids = (0..101).map(|n| format!("USER_{n}")).collect::<Vec<_>>();
    store
        .identity_batch(IdentityKind::User, &ids)
        .await
        .unwrap();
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
async fn mapping_summary_does_not_query_the_identity_table() {
    let dir = TempDir::new("identity-summary");
    let db = dir.join("store.sqlite");
    drop(Store::open(&db, "102030405").unwrap());
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("DROP TABLE identity", [])
        .unwrap();
    let store = Store::open(&db, "102030405").unwrap();
    let mapping_path = dir.join("mappings.toml");
    std::fs::write(&mapping_path, "[groups]\nGROUP_A = 42\n").unwrap();
    let (server, hub) = running_server(dir.join("config.toml"), mapping_path, store).await;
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
        json!([{"openid":"GROUP_A", "id":42}])
    );
    let failed = client
        .get(server.url("/api/mappings/identities"))
        .bearer_auth("map-token")
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 500);
    hub.shutdown();
    server.stop().await;
}
