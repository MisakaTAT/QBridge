use super::{event, memory_store, text_event};
use qbridge::store::Conversation;
use serde_json::{Value, json};

const GROUP: Conversation = Conversation::Group(1);

fn image_event(segments: Value) -> Value {
    event(10, segments)
}

#[tokio::test]
async fn finds_an_image_before_a_thousand_newer_inbound_messages() {
    let store = memory_store();
    let url = "https://example.com/first.png";
    let image = image_event(json!([{"type":"image", "data":{"file":"first", "url":url}}]));
    store
        .save_inbound(GROUP, "image", 10, 100, &image, None)
        .await
        .unwrap();
    let text = text_event(11, "later");
    for n in 0..1000 {
        store
            .save_inbound(GROUP, &n.to_string(), 11, 100, &text, None)
            .await
            .unwrap();
    }
    assert_eq!(
        store.image_url("first", 20).await.unwrap().as_deref(),
        Some(url)
    );
}

#[tokio::test]
async fn image_aliases_follow_message_order_expiry_and_recall() {
    let store = memory_store();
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
    let old_id = store
        .save_inbound(GROUP, "old", 10, 100, &old, None)
        .await
        .unwrap()
        .unwrap();
    let new_id = store
        .save_inbound(GROUP, "new", 11, 30, &new, None)
        .await
        .unwrap()
        .unwrap();
    let duplicate =
        image_event(json!([{"type":"image", "data":{"file":"excluded", "url":new_url}}]));
    assert!(
        store
            .save_inbound(GROUP, "new", 12, 100, &duplicate, None)
            .await
            .unwrap()
            .is_none()
    );
    store
        .save_outbound(GROUP, "outbound", 12, 100, &duplicate, None)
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
            store.image_url(alias, 20).await.unwrap().as_deref(),
            Some(expected)
        );
    }
    assert!(store.image_url("excluded", 20).await.unwrap().is_none());
    assert_eq!(
        store.image_url("shared", 30).await.unwrap().as_deref(),
        Some(old_url)
    );
    store.remove_recalled(new_id).await.unwrap();
    assert_eq!(
        store.image_url("shared", 20).await.unwrap().as_deref(),
        Some(old_url)
    );
    assert!(store.image_url(new_url, 20).await.unwrap().is_none());
    store.clean_expired(100).await.unwrap();
    assert!(store.message(old_id, 20).await.unwrap().is_none());
    assert!(store.image_url("shared", 20).await.unwrap().is_none());
}
