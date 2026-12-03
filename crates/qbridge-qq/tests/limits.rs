use qbridge_qq::{
    Error,
    error::{http_status, ws_codes},
    limits,
};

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

    assert!(Error::is_token_invalid_code(11241));
    assert!(Error::is_token_invalid_code(11261));
    assert!(Error::is_token_invalid_code(11275));
    assert!(Error::is_token_invalid_code(100007));
    assert!(Error::is_token_invalid_code(100016));
    assert!(!Error::is_token_invalid_code(100001));
    assert!(!Error::is_token_invalid_code(11253));
    assert!(qbridge_qq::error::codes::reason(100001).is_some());
    assert!(qbridge_qq::error::codes::reason(100007).is_some());
    assert!(qbridge_qq::error::codes::reason(100016).is_some());

    for code in [11253, 11254, 11265, 11282] {
        let error = Error::Api {
            http_status: 403,
            code: Some(code),
            message: String::new(),
            trace_id: None,
        };
        assert!(error.is_permission_denied(), "expected {code}");
    }
    for code in [
        50045, 50046, 304026, 304027, 304028, 304103, 40034005, 40034024, 40034128, 40054005,
    ] {
        let error = Error::Api {
            http_status: 400,
            code: Some(code),
            message: String::new(),
            trace_id: None,
        };
        assert!(error.is_passive_reply_rejected(), "expected {code}");
    }

    let empty_msg = Error::Api {
        http_status: 403,
        code: Some(11253),
        message: String::new(),
        trace_id: None,
    };
    assert!(empty_msg.code_reason().is_some());
    assert!(empty_msg.to_string().contains("应用未获得调用该接口的权限"));

    let async_audit = Error::Api {
        http_status: http_status::ACCEPTED,
        code: Some(304023),
        message: "waiting audit".into(),
        trace_id: None,
    };
    assert!(async_audit.is_async_accepted());
    assert!(!async_audit.is_passive_reply_rejected());

    let rate_limited = Error::Api {
        http_status: http_status::TOO_MANY_REQUESTS,
        code: None,
        message: "rate limited".into(),
        trace_id: None,
    };
    assert!(rate_limited.is_rate_limited());
    assert!(rate_limited.is_chunk_retryable());
    for status in [200, 201, 202, 204, 401, 404, 405, 429, 500, 504] {
        assert!(http_status::reason(status).is_some(), "missing {status}");
    }

    for code in [1100104, 40011028, 40034101, 40054003] {
        let error = Error::Api {
            http_status: 400,
            code: Some(code),
            message: String::new(),
            trace_id: None,
        };
        assert!(error.is_group_unavailable(), "expected {code}");
    }
    let denied_404 = Error::Api {
        http_status: 404,
        code: Some(11253),
        message: String::new(),
        trace_id: None,
    };
    assert!(!denied_404.is_group_unavailable());

    assert_eq!(limits::GROUP_PASSIVE_WINDOW_SECS, 3600);
    assert_eq!(limits::PRIVATE_PASSIVE_WINDOW_SECS, 3600);
    assert_eq!(limits::GROUP_STANDARD_REPLY_LIMIT, 5);
    assert_eq!(limits::GROUP_ADMIN_REPLY_LIMIT, 50);
    assert_eq!(limits::PRIVATE_REPLY_LIMIT, 4);
    assert_eq!(limits::DIRECT_MEDIA_MAX_BYTES, 5 * 1024 * 1024);
    assert_eq!(limits::CHUNKED_MEDIA_MAX_BYTES, 200 * 1024 * 1024);
}

#[test]
fn gateway_close_codes_match_official_rules() {
    for code in [4001, 4002, 4004, 4010, 4011, 4012, 4013, 4014, 4914, 4915] {
        assert!(ws_codes::is_fatal(code), "expected {code} to be fatal");
        assert!(!ws_codes::should_reset_session(code));
        assert!(!ws_codes::is_resumable(code));
        assert!(ws_codes::reason(code).is_some());
    }
    for code in [4006, 4007, 4900, 4905, 4913] {
        assert!(!ws_codes::is_fatal(code));
        assert!(
            ws_codes::should_reset_session(code),
            "expected {code} to reset session"
        );
        assert!(!ws_codes::is_resumable(code));
        assert!(ws_codes::reason(code).is_some());
    }
    for code in [4008, 4009] {
        assert!(!ws_codes::is_fatal(code));
        assert!(!ws_codes::should_reset_session(code));
        assert!(ws_codes::is_resumable(code));
        assert!(ws_codes::reason(code).is_some());
    }
}
