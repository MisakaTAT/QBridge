use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

const SINGLE: &str = r#"<faceType=1,faceId="212",ext="eyJ0ZXh0Ijoi5omY6IWuIn0=">"#;
const LAUGH: &str = r#"<faceType=1,faceId="182",ext="eyJ0ZXh0Ijoi56yR5ZOtIn0=">"#;
const SUPER: &str = r#"<faceType=3,faceId="317",ext="eyJ0ZXh0Ijoi6I+c5rGqIn0=">"#;
const SHOP: &str = r#"<faceType=4,faceId="",ext="eyJ0ZXh0IjoiW+i3r+i/h10ifQ==">"#;
const STICKER: &str = r#"<faceType=6,faceId="0",ext="eyJ0ZXh0IjoiIn0=">"#;

const SINGLE_CQ: &str =
    r#"[CQ:face,id=212,raw={"faceIndex":212&#44;"faceText":"/托腮"&#44;"faceType":1}]"#;
const LAUGH_CQ: &str =
    r#"[CQ:face,id=182,raw={"faceIndex":182&#44;"faceText":"/笑哭"&#44;"faceType":1}]"#;

fn single_segment() -> Value {
    json!({"type":"face", "data":{
        "id":"212", "raw":{"faceIndex":212, "faceText":"/托腮", "faceType":1}
    }})
}

#[tokio::test]
async fn five_face_samples_render_and_reread_in_both_onebot_formats() {
    let service = service().await;
    let bridge = service.bridge(memory_store());
    let sticker_url = "https://example.com/sticker.jpg?a=1&b=2";
    let attachment =
        json!({"content_type":"image/jpeg", "url":sticker_url, "height":1138, "width":1212});
    let cases = [
        ("single-face", SINGLE.to_owned(), json!([]), json!([single_segment()]), SINGLE_CQ.to_owned()),
        ("two-faces", format!("{SINGLE}{LAUGH}"), json!([]), json!([single_segment(),
            {"type":"face", "data":{"id":"182", "raw":{"faceIndex":182, "faceText":"/笑哭", "faceType":1}}}
        ]), format!("{SINGLE_CQ}{LAUGH_CQ}")),
        ("super-face", SUPER.to_owned(), json!([]), json!([
            {"type":"face", "data":{"id":"317", "raw":{"faceIndex":317, "faceText":"/菜汪", "faceType":3}}}
        ]), r#"[CQ:face,id=317,raw={"faceIndex":317&#44;"faceText":"/菜汪"&#44;"faceType":3}]"#.to_owned()),
        ("shop-face", SHOP.to_owned(), json!([]), json!([
            {"type":"text", "data":{"text":"[路过]"}}
        ]), "&#91;路过&#93;".to_owned()),
        ("custom-sticker", STICKER.to_owned(), json!([attachment]), json!([
            {"type":"image", "data":{
                "file":sticker_url, "url":sticker_url, "qq_attachment":{
                    "asr_refer_text":null, "content_type":"image/jpeg", "filename":null,
                    "height":1138, "size":null, "url":sticker_url, "voice_wav_url":null, "width":1212
                }
            }}
        ]), concat!(
            "[CQ:image,file=https://example.com/sticker.jpg?a=1&amp;b=2,",
            r#"qq_attachment={"asr_refer_text":null&#44;"content_type":"image/jpeg"&#44;"filename":null&#44;"height":1138&#44;"size":null&#44;"url":"https://example.com/sticker.jpg?a=1&amp;b=2"&#44;"voice_wav_url":null&#44;"width":1212},"#,
            "url=https://example.com/sticker.jpg?a=1&amp;b=2]"
        ).to_owned()),
    ];
    for (id, content, attachments, expected, cq) in cases {
        let event = bridge.translate(Envelope::parse(None, "GROUP_MESSAGE_CREATE", json!({
            "id": id, "timestamp": now(), "group_openid": "GROUP", "author": {"member_openid": "USER"},
            "content": content, "attachments": attachments,
        }))).await.unwrap();
        let pushed = event_value(&event);
        assert_eq!(pushed["message"], expected, "{id}");
        assert_eq!(pushed["raw_message"], cq, "{id}");
        assert_eq!(event.to_value(MessageFormat::String)["message"], cq, "{id}");
        let message_id = i32::try_from(pushed["message_id"].as_i64().unwrap()).unwrap();
        let cached = qbridge::bridge::query::get_msg(&bridge, MessageRef { message_id }, now())
            .await
            .unwrap();
        assert_eq!(cached["message"], expected, "{id}");
        assert_eq!(cached["raw_message"], cq, "{id}");
        assert_eq!(cached["qq"]["data"]["content"], content, "{id}");
    }
}

#[tokio::test]
async fn face_priority_fallback_and_group_mentions_preserve_original_order() {
    let service = service().await;
    let store = memory_store();
    let target = store
        .identities()
        .identity(IdentityKind::User, "MENTION")
        .await
        .unwrap();
    let bridge = service.bridge(store);
    let literal = "<@MENTION>[CQ:at,qq=all]";
    let ext = STANDARD.encode(json!({"text":literal}).to_string());
    let malformed = r#"<faceType=1,faceId="abc",ext="YQ==">"#;
    let fallback = r#"<faceType=02,faceId="",ext="e30=">"#;
    let wide_id = "18446744073709551616000000000000000000000";
    let wide_index: Value = serde_json::from_str(wide_id).unwrap();
    let content = format!(
        r#"前 <faceType=06,faceId="9",ext="A">{malformed}<faceType=8,faceId="000",ext="{ext}"> 中{fallback}<@MENTION><faceType=27,faceId="00{wide_id}",ext="A">{SINGLE} 后"#
    );
    let event = bridge.translate(Envelope::parse(None, "GROUP_MESSAGE_CREATE", json!({
        "id":"MIXED", "timestamp":now(), "group_openid":"GROUP", "author":{"member_openid":"USER"},
        "content":content
    }))).await.unwrap();
    assert_eq!(
        event_value(&event)["message"],
        json!([
            {"type":"text", "data":{"text":format!("前 {malformed}{literal} 中{fallback}")}},
            {"type":"at", "data":{"qq":target.to_string()}},
            {"type":"face", "data":{"id":format!("00{wide_id}"), "raw":{"faceIndex":wide_index, "faceText":"", "faceType":27}}},
            single_segment(),
            {"type":"text", "data":{"text":" 后"}},
        ])
    );
}

#[tokio::test]
async fn quote_fallback_skips_empty_sticker_candidates_and_caches_faces() {
    let service = service().await;
    let bridge = service.bridge(memory_store());
    let image = "https://example.com/a.jpg";
    let event = bridge.translate(Envelope::parse(None, "C2C_MESSAGE_CREATE", json!({
        "id":"REPLY", "timestamp":now(), "author":{"user_openid":"USER"},
        "message_scene":{"ext":["ref_msg_idx=REF"]},
        "content":format!(" {SUPER}"),
        "msg_elements":[
            {"msg_idx":"REF", "content":STICKER},
            {"msg_idx":"REF", "content":format!("{SINGLE}a{SHOP}b"), "attachments":[{"content_type":"image/jpeg", "url":image}]},
        ]
    }))).await.unwrap();
    let pushed = event_value(&event);
    assert_eq!(pushed["message"][0]["type"], "reply");
    assert_eq!(pushed["message"][1]["data"]["raw"]["faceText"], "/菜汪");
    let message_id = pushed["message"][0]["data"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let quoted = qbridge::bridge::query::get_msg(&bridge, MessageRef { message_id }, now())
        .await
        .unwrap();
    assert_eq!(
        quoted["message"],
        json!([
            {"type":"image", "data":{"file":image, "url":image}},
            single_segment(),
            {"type":"text", "data":{"text":"a[路过]b"}},
        ])
    );
    assert_eq!(
        quoted["raw_message"],
        format!("[CQ:image,file={image},url={image}]{SINGLE_CQ}a&#91;路过&#93;b")
    );
}
