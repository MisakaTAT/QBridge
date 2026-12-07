use qbridge_qq::{error::Error, redact};
use serde_json::{Value, json};

#[test]
fn preserves_non_base64_fields_and_structure() {
    let mut payload = json!({
        "avatar": "https://q.example.com/avatar.png?size=640",
        "share_url": "https://q.example.com/share?access_token=example#profile",
        "clientSecret": "example-secret",
        "access_token": "example-token",
        "authorization": "QQBot example-token",
        "signature": "example-signature",
        "file_info": "example-file-info",
        "content": "长文本".repeat(2000),
        "items": vec!["item"; 40],
        "plain_url": format!("https://example.com/;base64,{}", "QUJD".repeat(100)),
        "file_data": "QUJD",
    });
    for _ in 0..12 {
        payload = json!({"nested": payload});
    }
    assert_eq!(redact::value(&payload).to_string(), payload.to_string());
}

#[test]
fn truncates_only_long_base64_payloads() {
    let encoded = "QUJD".repeat(100);
    let payload = json!({
        "FILE_DATA": encoded,
        "embedded_image": format!("data:image/png;base64,{encoded}"),
        "files": [format!("BASE64://{encoded}"), "base64://QUJD"],
        "base64": [encoded, "not base64"],
    });
    let output: Value = serde_json::from_str(&redact::value(&payload).to_string()).unwrap();
    let shortened = format!("{}… [Base64: 400 characters]", "QUJD".repeat(32));
    assert_eq!(output["FILE_DATA"], shortened);
    assert_eq!(
        output["embedded_image"],
        format!("data:image/png;base64,{shortened}")
    );
    assert_eq!(
        output["files"],
        json!([format!("BASE64://{shortened}"), "base64://QUJD"])
    );
    assert_eq!(output["base64"], json!([shortened, "not base64"]));
}

#[test]
fn preserves_error_details_and_truncates_embedded_base64() {
    let message = format!(
        "invalid type: string \"https://q.example.com/{}\"",
        "x".repeat(5000)
    );
    let error = Error::decode(message);
    assert_eq!(error.log_detail(), error.to_string());

    let encoded = "QUJD".repeat(100);
    let message = format!("invalid value: \"data:image/png;base64,{encoded}\", expected an ID");
    assert_eq!(
        redact::text(&message),
        format!(
            "invalid value: \"data:image/png;base64,{}… [Base64: 400 characters]\", expected an ID",
            "QUJD".repeat(32)
        )
    );

    let cq = format!("[CQ:image,file=base64://{encoded}==]");
    assert_eq!(
        redact::text(&cq),
        format!(
            "[CQ:image,file=base64://{}… [Base64: 402 characters]]",
            "QUJD".repeat(32)
        )
    );

    let map = json!({
        "group_id": 123,
        "message": cq,
    });
    let logged: Value =
        serde_json::from_str(&redact::map(map.as_object().unwrap()).to_string()).unwrap();
    assert_eq!(logged["group_id"], 123);
    assert_eq!(
        logged["message"],
        format!(
            "[CQ:image,file=base64://{}… [Base64: 402 characters]]",
            "QUJD".repeat(32)
        )
    );
}
