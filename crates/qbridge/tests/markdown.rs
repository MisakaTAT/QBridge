mod common;

use common::{memory_store, now, service};
use qbridge::store::IdentityKind;
use qbridge_ob11::Call;
use serde_json::json;

#[tokio::test]
async fn handwritten_markdown_uploads_images_and_preserves_the_original_ob11_message() {
    let service = service().await;
    let store = memory_store();
    let group = store
        .identities()
        .identity(IdentityKind::Group, "GROUP")
        .await
        .unwrap();
    let bridge = service.bridge(store.clone());
    let url = format!("{}/image", service.base);
    let content = format!(
        "# 图集\n\n[打开]({url}) `![代码]({url})`\n\n\\![示例]({url})\n\n```md\n![源码]({url})\n```\n\n<qqbot-at-everyone />\n[![图 *A* \\] #1px #2px]({url} \"标题\")]({url})\n\n![已有](qqbot-media://image/v1/old)\n\n![图 B][共用] [链接][共用]\n\n[共用]: {url}"
    );
    let uploaded = "qqbot-media://image/v1/new";
    let expected = content
        .replace(
            &format!("#1px #2px]({url} \"标题\")"),
            &format!("#64px #64px]({uploaded} \"标题\")"),
        )
        .replace("![图 B][共用]", &format!("![图 B #64px #64px]({uploaded})"));
    service.fake.respond_to(
        "/v2/media-images/prepare",
        200,
        json!({"upload_id": "UPLOAD", "presigned_url": format!("{}/put", service.base)}),
    );
    service.fake.respond_to("/put", 200, json!({}));
    service
        .fake
        .respond_to("/v2/media-images/complete", 200, json!({"url": uploaded}));
    service
        .fake
        .respond_to("/v2/groups/GROUP/messages", 200, json!({"id": "OUT"}));

    let message = json!([
        {"type": "markdown", "data": {"content": content}},
        {"type": "keyboard", "data": {"id": "KEYBOARD"}}
    ]);
    let params = json!({"group_id": group, "active": true, "message": message});
    let call = Call::parse("send_group_msg", params.as_object().unwrap().clone()).unwrap();
    let sent = bridge.execute(call.action).await.unwrap();
    let requests = service.fake.requests();
    let outgoing = &requests.last().unwrap().body;
    assert_eq!(outgoing["markdown"]["content"], expected);
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.path == "/v2/media-images/prepare")
            .count(),
        1
    );
    assert_eq!(outgoing["keyboard"]["id"], "KEYBOARD");
    let id = sent["message_id"].as_i64().unwrap() as i32;
    let cached = qbridge::bridge::query::get_msg(
        &bridge,
        qbridge_ob11::action::MessageRef { message_id: id },
        now(),
    )
    .await
    .unwrap();
    assert_eq!(cached["message"], message);
}
