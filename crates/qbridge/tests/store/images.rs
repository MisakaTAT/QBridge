use super::{cache_inbound, event, group_peer, memory_store, text_event};
use qbridge::store::IdentityKind;
use serde_json::{Value, json};

fn image_event(segments: Value) -> Value {
    event(10, segments)
}

#[tokio::test]
async fn finds_an_image_before_a_thousand_newer_inbound_messages() {
    let store = memory_store();
    store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let group = group_peer("GROUP");
    let url = "https://example.com/first.png";
    let image = image_event(json!([{"type":"image", "data":{"file":"first", "url":url}}]));
    cache_inbound(&store, &group, "image", 10, 100, &image, None)
        .await
        .unwrap();
    let text = text_event(11, "later");
    for n in 0..1000 {
        cache_inbound(&store, &group, &n.to_string(), 11, 100, &text, None)
            .await
            .unwrap();
    }
    assert_eq!(
        store
            .messages()
            .image_url("first", 20)
            .await
            .unwrap()
            .as_deref(),
        Some(url)
    );
}

#[tokio::test]
async fn image_aliases_follow_message_order_expiry_and_recall() {
    let store = memory_store();
    store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let group = group_peer("GROUP");
    let old_url = "http://example.com/old.png";
    let new_url = "https://example.com/new.png";
    let other_url = "https://example.com/other.png";
    let old = image_event(json!([
        {"type":"image", "data":{"file":"shared", "url":old_url}},
        {"type":"image", "data":{"file":"shared", "url":other_url}},
        {"type":"image", "data":{"file":"https://example.com/fallback", "url":"non-http-alias"}},
        {"type":"image", "data":{"url":"https://example.com/url-only"}}
    ]));
    let new = image_event(json!([{"type":"image", "data":{"file":"shared", "url":new_url}}]));
    let old_id = cache_inbound(&store, &group, "old", 10, 100, &old, None)
        .await
        .unwrap()
        .unwrap();
    let new_id = cache_inbound(&store, &group, "new", 11, 30, &new, None)
        .await
        .unwrap()
        .unwrap();
    let duplicate =
        image_event(json!([{"type":"image", "data":{"file":"excluded", "url":new_url}}]));
    assert!(
        cache_inbound(&store, &group, "new", 12, 100, &duplicate, None)
            .await
            .unwrap()
            .is_none()
    );
    store
        .messages()
        .save_outbound(&group, "outbound", 12, 100, &duplicate["message"], None)
        .await
        .unwrap();
    for (alias, expected) in [
        ("shared", new_url),
        (new_url, new_url),
        (other_url, other_url),
        ("non-http-alias", "https://example.com/fallback"),
        (
            "https://example.com/url-only",
            "https://example.com/url-only",
        ),
    ] {
        assert_eq!(
            store
                .messages()
                .image_url(alias, 20)
                .await
                .unwrap()
                .as_deref(),
            Some(expected)
        );
    }
    assert!(
        store
            .messages()
            .image_url("excluded", 20)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .messages()
            .image_url("shared", 30)
            .await
            .unwrap()
            .as_deref(),
        Some(old_url)
    );
    store.messages().remove_recalled(new_id).await.unwrap();
    assert_eq!(
        store
            .messages()
            .image_url("shared", 20)
            .await
            .unwrap()
            .as_deref(),
        Some(old_url)
    );
    assert!(
        store
            .messages()
            .image_url(new_url, 20)
            .await
            .unwrap()
            .is_none()
    );
    store.clean_expired(100).await.unwrap();
    assert!(
        store
            .messages()
            .message(old_id, 20)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .messages()
            .image_url("shared", 20)
            .await
            .unwrap()
            .is_none()
    );
}
