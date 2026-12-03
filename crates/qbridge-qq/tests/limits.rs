use qbridge_qq::{Error, limits};

#[test]
fn error_classifications_cover_qq_platform_codes() {
    let denied = Error::Api {
        http_status: 403,
        code: Some(11253),
        message: "no permission".into(),
        trace_id: None,
    };
    assert!(denied.is_permission_denied());
    assert!(!denied.is_passive_reply_rejected());
    assert!(!denied.is_chunk_retryable());

    let passive_expired = Error::Api {
        http_status: 400,
        code: Some(40034128),
        message: "expired".into(),
        trace_id: None,
    };
    assert!(passive_expired.is_passive_reply_rejected());
    assert!(!passive_expired.is_permission_denied());

    let passive_by_text = Error::Api {
        http_status: 400,
        code: Some(999999),
        message: "invalid msg_id".into(),
        trace_id: None,
    };
    assert!(passive_by_text.is_passive_reply_rejected());

    let server_error = Error::Api {
        http_status: 500,
        code: Some(40034005),
        message: "msg_id".into(),
        trace_id: None,
    };
    assert!(!server_error.is_passive_reply_rejected());
    assert!(server_error.is_chunk_retryable());

    let chunk_transient = Error::Api {
        http_status: 400,
        code: Some(40093001),
        message: "try again".into(),
        trace_id: None,
    };
    assert!(chunk_transient.is_chunk_retryable());
    assert!(Error::network("timeout").is_chunk_retryable());
    assert!(!Error::network("timeout").is_passive_reply_rejected());

    assert_eq!(limits::GROUP_PASSIVE_WINDOW_SECS, 3600);
    assert_eq!(limits::PRIVATE_PASSIVE_WINDOW_SECS, 3600);
    assert_eq!(limits::GROUP_STANDARD_REPLY_LIMIT, 5);
    assert_eq!(limits::GROUP_ADMIN_REPLY_LIMIT, 50);
    assert_eq!(limits::PRIVATE_REPLY_LIMIT, 4);
    assert_eq!(limits::DIRECT_MEDIA_MAX_BYTES, 5 * 1024 * 1024);
    assert_eq!(limits::CHUNKED_MEDIA_MAX_BYTES, 200 * 1024 * 1024);
}
