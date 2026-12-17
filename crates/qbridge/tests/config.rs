use qbridge::config::{
    Config, Error, IntentName, LogLevel, LogRotation, MessageFormatConfig, ResolvedQqSource,
    WebhookConfig,
};
use qbridge_ob11::MessageFormat;
use qbridge_qq::{Intents, ShardConfig};

const SAMPLE: &str = r#"
self_id = 10000
access_token = "ob11-token"
message_format = "string"
heartbeat_ms = 5000

[http]
bind = "127.0.0.1:5700"

[forward_ws]

[[reverse_ws]]
url = "ws://127.0.0.1:6700/onebot/v11/ws"
role = "universal"
reconnect_ms = 3000

[[http_post]]
url = "http://127.0.0.1:5701/"
secret = "post-secret"
timeout_ms = 5000

[qq]
app_id = "1234"
secret = "literal-secret"
source = "gateway"
intents = ["group_and_c2c", "group_member", "interaction"]

[storage]
path = "data/test.sqlite"

[limits]
max_body_bytes = 1048576
max_ws_bytes = 1048576
queue_capacity = 256
rate_limit_ms = 500
"#;

#[test]
fn accepts_only_supported_image_download_proxy_schemes() {
    for scheme in ["http", "https", "socks5", "socks5h"] {
        let config = Config::parse(&format!(
            "{SAMPLE}\n[image_download]\nproxy = \"{scheme}://127.0.0.1:7890\""
        ))
        .unwrap();
        config.resolve().unwrap();
    }

    let authenticated = Config::parse(&format!(
        "{SAMPLE}\n[image_download]\nproxy = \"socks5h://proxy-user:proxy%40password@127.0.0.1:1080\""
    ))
    .unwrap();
    authenticated.resolve().unwrap();

    let config = Config::parse(&format!(
        "{SAMPLE}\n[image_download]\nproxy = \"ftp://user:proxy-password@127.0.0.1:21\""
    ))
    .unwrap();
    let Err(error) = config.resolve() else {
        panic!("unsupported proxy scheme was accepted");
    };
    let error = error.to_string();
    assert!(error.contains("image_download.proxy"));
    assert!(!error.contains("proxy-password"));
}

#[test]
fn parses_and_resolves_the_transport_sections() {
    let config = Config::parse(SAMPLE).unwrap();
    let resolved = config.resolve().unwrap();
    assert_eq!(resolved.qq.app_id, "1234");
    assert_eq!(resolved.qq.secret, "literal-secret");
    assert_eq!(
        resolved.qq.source,
        ResolvedQqSource::Gateway {
            intents: Intents::default(),
            shards: ShardConfig::Auto,
        }
    );
    assert_eq!(resolved.storage_path.to_str().unwrap(), "data/test.sqlite");
    assert_eq!(resolved.self_id, 10_000);
    assert_eq!(resolved.access_token.as_deref(), Some("ob11-token"));
    assert_eq!(resolved.message_format, MessageFormat::String);
    assert_eq!(resolved.heartbeat_ms, 5000);
    assert_eq!(resolved.http_bind.unwrap().to_string(), "127.0.0.1:5700");
    assert_eq!(
        resolved.forward_ws_bind.unwrap().to_string(),
        "127.0.0.1:5700"
    );
    assert_eq!(resolved.reverse_ws.len(), 1);
    assert_eq!(
        resolved.reverse_ws[0].url.as_str(),
        "ws://127.0.0.1:6700/onebot/v11/ws"
    );
    assert_eq!(resolved.http_post.len(), 1);
    assert_eq!(resolved.http_post[0].secret.as_deref(), Some("post-secret"));
    assert_eq!(resolved.limits.queue_capacity, 256);
    assert_eq!(resolved.identity.mode, qbridge::store::IdentityIdMode::Hash);
    assert_eq!(resolved.identity.salt, "qbridge");
    assert_eq!(resolved.identity.bits, 52);
}

#[test]
fn applies_defaults_for_optional_sections() {
    let config = Config::parse(
        r#"
self_id = 1

[forward_ws]

[qq]
app_id = "1"
secret = "s"
"#,
    )
    .unwrap();
    let resolved = config.resolve().unwrap();
    assert_eq!(
        resolved.qq.source,
        ResolvedQqSource::Gateway {
            intents: Intents::default(),
            shards: ShardConfig::Auto,
        }
    );
    assert_eq!(
        resolved.storage_path.to_str().unwrap(),
        "data/qbridge.sqlite"
    );
    assert_eq!(resolved.cache.inbound_ttl_secs, 3600);
    assert_eq!(resolved.cache.sent_ttl_secs, 3600);
    assert_eq!(resolved.cache.profile_ttl_secs, 600);
    assert_eq!(resolved.cache.stream_ttl_secs, 300);
    assert_eq!(resolved.cache.cleanup_interval.as_secs(), 60);
    assert_eq!(resolved.message_format, MessageFormat::Array);
    assert_eq!(resolved.heartbeat_ms, 15_000);
    assert!(resolved.http_bind.is_none());
    assert_eq!(
        resolved.forward_ws_bind.unwrap().to_string(),
        "127.0.0.1:5700"
    );
    assert_eq!(resolved.limits.max_body_bytes, 64 * 1024 * 1024);
    assert_eq!(resolved.limits.max_ws_bytes, 64 * 1024 * 1024);
    assert!(resolved.reverse_ws.is_empty());
    assert!(resolved.http_post.is_empty());
    assert_eq!(config.message_format, MessageFormatConfig::Array);
    assert_eq!(resolved.logging.level, LogLevel::Info);
    assert!(resolved.logging.file.enabled);
    assert_eq!(resolved.logging.file.directory.to_str(), Some("data/logs"));
    assert_eq!(resolved.logging.file.rotation, LogRotation::Daily);
    assert_eq!(resolved.logging.file.max_files.get(), 7);
}

#[test]
fn forward_websocket_is_disabled_when_its_section_is_omitted() {
    let config = Config::parse(
        r#"
self_id = 1

[http]
bind = "127.0.0.1:5700"

[qq]
app_id = "1"
secret = "s"
"#,
    )
    .unwrap();
    let resolved = config.resolve().unwrap();
    assert!(resolved.http_bind.is_some());
    assert!(resolved.forward_ws_bind.is_none());
}

#[test]
fn supports_forward_ws_without_http_api() {
    let config = Config::parse(
        r#"
self_id = 1

[forward_ws]
bind = "127.0.0.1:5701"

[qq]
app_id = "1"
secret = "s"
"#,
    )
    .unwrap();
    let resolved = config.resolve().unwrap();
    assert!(resolved.http_bind.is_none());
    assert_eq!(
        resolved.forward_ws_bind.unwrap().to_string(),
        "127.0.0.1:5701"
    );
}

#[test]
fn group_member_mentions_defaults_on_and_round_trips() {
    let with_option = |line: &str| SAMPLE.replace("[qq]", &format!("[qq]\n{line}"));
    for (line, expected) in [
        ("", true),
        ("group_member_mentions = true", true),
        ("group_member_mentions = false", false),
    ] {
        let config = Config::parse(&with_option(line)).unwrap();
        assert_eq!(config.resolve().unwrap().qq.group_member_mentions, expected);
        let saved = config.to_toml_string().unwrap();
        assert!(saved.contains(&format!("group_member_mentions = {expected}")));
    }
    assert!(matches!(
        Config::parse(&with_option(r#"group_member_mentions = "true""#)),
        Err(Error::Toml(_))
    ));
}

#[test]
fn prepend_self_mention_defaults_off_and_round_trips() {
    let with_option = |line: &str| SAMPLE.replace("[qq]", &format!("[qq]\n{line}"));
    for (line, expected) in [
        ("", false),
        ("prepend_self_mention_on_group_at = true", true),
        ("prepend_self_mention_on_group_at = false", false),
    ] {
        let config = Config::parse(&with_option(line)).unwrap();
        assert_eq!(
            config
                .resolve()
                .unwrap()
                .qq
                .prepend_self_mention_on_group_at,
            expected
        );
        let saved = config.to_toml_string().unwrap();
        assert!(saved.contains(&format!("prepend_self_mention_on_group_at = {expected}")));
    }
}

#[test]
fn rejects_unknown_fields() {
    let error = Config::parse(
        r#"
self_id = 1
unexpected = true

[qq]
app_id = "1"
secret = "s"
"#,
    )
    .unwrap_err();
    assert!(matches!(error, Error::Toml(_)));
}

#[test]
fn rejects_legacy_ob11_section() {
    let error = Config::parse(
        r#"
[qq]
app_id = "1"
secret = "s"

[ob11]
self_id = 1
"#,
    )
    .unwrap_err();
    assert!(matches!(error, Error::Toml(_)));
}

#[test]
fn resolves_environment_references_and_reports_missing_variables() {
    let config = Config::parse(
        r#"
self_id = 1

[qq]
app_id = "1"
secret = { env = "QBRIDGE_TEST_MISSING_SECRET_987654" }
"#,
    )
    .unwrap();
    assert!(matches!(
        config.resolve(),
        Err(Error::MissingEnv(name)) if name == "QBRIDGE_TEST_MISSING_SECRET_987654"
    ));
}

#[test]
fn validates_source_and_limits() {
    let webhook_without_config = Config::parse(
        r#"
self_id = 1

[qq]
app_id = "1"
secret = "s"
source = "webhook"
"#,
    )
    .unwrap();
    assert!(matches!(
        webhook_without_config.resolve(),
        Err(Error::Invalid(message)) if message.contains("qq.webhook")
    ));

    let bad_self_id = Config::parse(
        r#"
self_id = 0

[qq]
app_id = "1"
secret = "s"
"#,
    )
    .unwrap();
    assert!(matches!(
        bad_self_id.resolve(),
        Err(Error::Invalid(message)) if message.contains("self_id")
    ));

    let no_transport = Config::parse(
        r#"
self_id = 1

[qq]
app_id = "1"
secret = "s"
"#,
    )
    .unwrap()
    .resolve()
    .unwrap();
    assert!(no_transport.http_bind.is_none());
    assert!(no_transport.forward_ws_bind.is_none());
    assert!(no_transport.reverse_ws.is_empty());
    assert!(no_transport.http_post.is_empty());

    let bad_queue = Config::parse(
        r#"
self_id = 1

[qq]
app_id = "1"
secret = "s"

[limits]
queue_capacity = 0
"#,
    )
    .unwrap();
    assert!(matches!(
        bad_queue.resolve(),
        Err(Error::Invalid(message)) if message.contains("limits")
    ));
}

#[test]
fn accepts_outbound_transports_without_an_ob11_listener() {
    let account = "self_id = 1\n[qq]\napp_id = \"1\"\nsecret = \"s\"\n";
    for transport in [
        "[[reverse_ws]]\nurl = \"ws://127.0.0.1:6700/ws\"\n",
        "[[http_post]]\nurl = \"http://127.0.0.1:5701/\"\n",
    ] {
        let config = Config::parse(&format!("{account}{transport}"))
            .unwrap()
            .resolve()
            .unwrap();
        assert!(config.http_bind.is_none());
        assert!(config.forward_ws_bind.is_none());
        assert_eq!(config.reverse_ws.len() + config.http_post.len(), 1);
    }
}

#[test]
fn validates_websocket_and_post_urls() {
    for section in ["reverse_ws", "http_post"] {
        let text =
            format!("self_id=1\n[qq]\napp_id='1'\nsecret='s'\n[[{section}]]\nurl='private-path'");
        let error = Config::parse(&text)
            .unwrap()
            .resolve()
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains("relative URL without a base") && !error.contains("private-path"),
            "{error}"
        );
    }
    let config = Config::parse(
        r#"
self_id = 1

[qq]
app_id = "1"
secret = "s"

[[reverse_ws]]
url = "http://127.0.0.1/ws"
"#,
    )
    .unwrap();
    assert!(matches!(config.resolve(), Err(Error::Invalid(_))));

    let config = Config::parse(
        r#"
self_id = 1

[qq]
app_id = "1"
secret = "s"

[[http_post]]
url = "ws://127.0.0.1/"
"#,
    )
    .unwrap();
    assert!(matches!(config.resolve(), Err(Error::Invalid(_))));

    let config = Config::parse(
        r#"
self_id = 1

[http]
bind = "127.0.0.1:5700"

[qq]
app_id = "1"
secret = "s"

[[reverse_ws]]
url = "ws://127.0.0.1/ws"
role = "api"
"#,
    )
    .unwrap();
    let resolved = config.resolve().unwrap();
    assert_eq!(
        resolved.reverse_ws[0].role,
        qbridge::server::session::Role::Api
    );
    assert_eq!(resolved.reverse_ws[0].reconnect.as_millis(), 3000);
}

#[test]
fn secret_debug_is_redacted() {
    let config = Config::parse(SAMPLE).unwrap();
    let debug = format!("{:?}", config.qq.secret);
    assert!(!debug.contains("literal-secret"));
    assert!(debug.contains("REDACTED"));
    assert_eq!(config.qq.intents[0], IntentName::GroupAndC2c);
    assert_eq!(config.qq.intents[1], IntentName::GroupMember);
    assert_eq!(config.qq.intents[2], IntentName::Interaction);
}

#[test]
fn accepts_sequence_identity_mode() {
    let config = Config::parse(
        r#"
self_id = 1

[forward_ws]

[qq]
app_id = "1"
secret = "s"

[identity]
mode = "sequence"
"#,
    )
    .unwrap();
    assert_eq!(
        config.resolve().unwrap().identity.mode,
        qbridge::store::IdentityIdMode::Sequence
    );
    assert!(matches!(
        Config::parse(
            r#"
self_id = 1

[forward_ws]

[qq]
app_id = "1"
secret = "s"

[identity]
bits = 64
"#,
        )
        .unwrap()
        .resolve(),
        Err(Error::Invalid(message)) if message.contains("identity.bits")
    ));
}

#[test]
fn parses_and_validates_gateway_shards_and_cache_policy() {
    let count = Config::parse(
        r#"
self_id = 1

[forward_ws]

[qq]
app_id = "1"
secret = "s"
shards = 4

[cache]
inbound_ttl_secs = 7200
sent_ttl_secs = 1800
profile_ttl_secs = 1200
stream_ttl_secs = 120
cleanup_interval_secs = 30
"#,
    )
    .unwrap()
    .resolve()
    .unwrap();
    assert_eq!(
        count.qq.source,
        ResolvedQqSource::Gateway {
            intents: Intents::default(),
            shards: ShardConfig::Count(4),
        }
    );
    assert_eq!(count.cache.inbound_ttl_secs, 7200);
    assert_eq!(count.cache.sent_ttl_secs, 1800);
    assert_eq!(count.cache.profile_ttl_secs, 1200);
    assert_eq!(count.cache.stream_ttl_secs, 120);
    assert_eq!(count.cache.cleanup_interval.as_secs(), 30);

    let single = Config::parse(
        r#"
self_id = 1

[forward_ws]

[qq]
app_id = "1"
secret = "s"
shards = [2, 4]
"#,
    )
    .unwrap()
    .resolve()
    .unwrap();
    assert_eq!(
        single.qq.source,
        ResolvedQqSource::Gateway {
            intents: Intents::default(),
            shards: ShardConfig::Single { id: 2, count: 4 },
        }
    );

    let webhook = Config::parse(
        r#"
self_id = 1

[qq]
app_id = "1"
secret = "s"
source = "webhook"

[qq.webhook]
bind = "127.0.0.1:8080"
path = "/qq/webhook"
"#,
    )
    .unwrap()
    .resolve()
    .unwrap();
    assert_eq!(
        webhook.qq.source,
        ResolvedQqSource::Webhook(WebhookConfig {
            bind: "127.0.0.1:8080".parse().unwrap(),
            path: "/qq/webhook".into(),
        })
    );

    for invalid in [
        "self_id = 1\n[forward_ws]\n[qq]\napp_id = \"1\"\nsecret = \"s\"\nshards = 0\n",
        "self_id = 1\n[forward_ws]\n[qq]\napp_id = \"1\"\nsecret = \"s\"\nshards = [4, 4]\n",
        "self_id = 1\n[forward_ws]\n[qq]\napp_id = \"1\"\nsecret = \"s\"\nshards = [0, 0]\n",
        "self_id = 1\n[forward_ws]\n[qq]\napp_id = \"1\"\nsecret = \"s\"\n[cache]\nsent_ttl_secs = 0\n",
        "self_id = 1\n[forward_ws]\n[qq]\napp_id = \"1\"\nsecret = \"s\"\n[cache]\nstream_ttl_secs = -1\n",
        "self_id = 1\n[forward_ws]\n[qq]\napp_id = \"1\"\nsecret = \"s\"\n[cache]\ncleanup_interval_secs = 0\n",
    ] {
        assert!(
            matches!(
                Config::parse(invalid).unwrap().resolve(),
                Err(Error::Invalid(_))
            ),
            "expected invalid config for:\n{invalid}"
        );
    }
}

#[test]
fn parses_and_validates_identity_mapping_file_and_commands() {
    let default_resolved = Config::parse(
        r#"
self_id = 1

[forward_ws]

[qq]
app_id = "1"
secret = "s"
"#,
    )
    .unwrap()
    .resolve()
    .unwrap();
    assert_eq!(
        default_resolved.mapping_file.to_str().unwrap(),
        "data/mappings.toml"
    );
    assert!(!default_resolved.identity_commands.get_openid);
    assert_eq!(
        default_resolved.identity_commands.get_openid_command,
        "/getopenid"
    );
    assert!(!default_resolved.identity_commands.register_mapping);
    assert_eq!(
        default_resolved.identity_commands.register_mapping_command,
        "/registermapping"
    );
    assert!(!default_resolved.identity_commands.allow_self_mapping);
    assert!(default_resolved.identity_commands.admin_openids.is_empty());

    let custom = Config::parse(
        r#"
self_id = 1

[forward_ws]

[qq]
app_id = "1"
secret = "s"

[identity]
mapping_file = "custom/maps.toml"

[identity.commands]
get_openid = true
get_openid_command = "/oid"
register_mapping = true
register_mapping_command = "/map"
allow_self_mapping = true
admin_openids = ["ADMIN_OPENID_1", "ADMIN-2"]
"#,
    )
    .unwrap()
    .resolve()
    .unwrap();
    assert_eq!(custom.mapping_file.to_str().unwrap(), "custom/maps.toml");
    assert!(custom.identity_commands.get_openid);
    assert_eq!(custom.identity_commands.get_openid_command, "/oid");
    assert!(custom.identity_commands.register_mapping);
    assert_eq!(custom.identity_commands.register_mapping_command, "/map");
    assert!(custom.identity_commands.allow_self_mapping);
    assert_eq!(
        custom.identity_commands.admin_openids,
        vec!["ADMIN_OPENID_1".to_owned(), "ADMIN-2".to_owned()]
    );

    for invalid in [
        "self_id = 1\n[forward_ws]\n[qq]\napp_id = \"1\"\nsecret = \"s\"\n[identity]\nmapping_file = \"\"\n",
        "self_id = 1\n[forward_ws]\n[qq]\napp_id = \"1\"\nsecret = \"s\"\n[identity.commands]\nget_openid_command = \"\"\n",
        "self_id = 1\n[forward_ws]\n[qq]\napp_id = \"1\"\nsecret = \"s\"\n[identity.commands]\nget_openid_command = \"/get openid\"\n",
        "self_id = 1\n[forward_ws]\n[qq]\napp_id = \"1\"\nsecret = \"s\"\n[identity.commands]\nregister_mapping_command = \"   \"\n",
        "self_id = 1\n[forward_ws]\n[qq]\napp_id = \"1\"\nsecret = \"s\"\n[identity.commands]\nget_openid_command = \"/same\"\nregister_mapping_command = \"/same\"\n",
        "self_id = 1\n[forward_ws]\n[qq]\napp_id = \"1\"\nsecret = \"s\"\n[identity.commands]\nadmin_openids = [\"bad/id\"]\n",
        "self_id = 1\n[forward_ws]\n[qq]\napp_id = \"1\"\nsecret = \"s\"\n[identity.commands]\nadmin_openids = [\"\"]\n",
    ] {
        assert!(
            matches!(
                Config::parse(invalid).unwrap().resolve(),
                Err(Error::Invalid(_))
            ),
            "expected invalid config for:\n{invalid}"
        );
    }
}

#[test]
fn example_config_and_starter_template_disable_all_ob11_transports() {
    let example = Config::parse(include_str!("../../../qbridge.example.toml")).unwrap();
    assert!(example.http.is_none());
    assert!(example.forward_ws.is_none());
    assert!(example.reverse_ws.is_empty());
    assert!(example.http_post.is_empty());

    let starter = Config::starter_template("127.0.0.1:5780".parse().unwrap());
    assert!(starter.http.is_none());
    assert!(starter.forward_ws.is_none());
    assert!(starter.reverse_ws.is_empty());
    assert!(starter.http_post.is_empty());
    assert!(starter.web.as_ref().unwrap().enabled);
}

#[test]
fn serializes_and_saves_config_with_web_and_env_secrets() {
    let dir = std::env::temp_dir().join(format!("qbridge-config-save-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("qbridge.toml");

    let mut cfg = Config::starter_template("127.0.0.1:5780".parse().unwrap());
    cfg.access_token = Some(qbridge::config::Secret::Env(qbridge::config::EnvRef {
        env: "QBRIDGE_TOKEN".into(),
    }));
    cfg.qq.app_id = "102030405".into();
    cfg.qq.secret = qbridge::config::Secret::Literal("qq-secret".into());
    cfg.http_post.push(qbridge::config::HttpPostConfig {
        url: "http://127.0.0.1:8081/".into(),
        timeout_ms: 5000,
        secret: Some(qbridge::config::Secret::Env(qbridge::config::EnvRef {
            env: "QBRIDGE_POST_SECRET".into(),
        })),
    });
    cfg.web = Some(qbridge::config::WebConfig {
        enabled: true,
        bind: Some("127.0.0.1:5780".parse().unwrap()),
        token: Some(qbridge::config::Secret::Literal("my-web-pass".into())),
    });

    cfg.save(&path).unwrap();
    let reloaded = Config::load(&path).unwrap();
    assert_eq!(reloaded.qq.app_id, "102030405");
    assert!(reloaded.web.as_ref().unwrap().enabled);
    assert_eq!(reloaded.http_post.len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn malformed_config_reports_location_without_echoing_values() {
    let error = Config::parse("[qq]\ngroup_member_mentions = \"test-value\"").unwrap_err();
    assert!(error.to_string().contains("line 2"));
    assert!(
        error.to_string().contains("expected") && error.to_string().contains("bool"),
        "{error}"
    );
    assert!(!format!("{error:?}").contains("test-value"));

    let error = Config::parse("[qq]\ngroup_at_markdown = true")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("unknown field `group_at_markdown`"),
        "{error}"
    );
    assert!(!error.contains("= true"));

    let error = Config::parse("[qq]\nsource = 'test-value'")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("unknown variant") && error.contains("gateway"),
        "{error}"
    );
    assert!(!error.contains("test-value"));
}

#[test]
fn empty_optional_secrets_resolve_to_none_while_missing_envs_and_empty_qq_secret_fail() {
    for empty in ["", "   "] {
        let resolved = Config::parse(&format!(
            r#"
self_id = 1
access_token = "{empty}"

[http]
bind = "127.0.0.1:5700"

[[http_post]]
url = "http://127.0.0.1:5701/"
secret = "{empty}"

[image_download]
proxy = "{empty}"

[web]
enabled = true
token = "{empty}"

[qq]
app_id = "1"
secret = "s"
"#
        ))
        .unwrap()
        .resolve()
        .unwrap();
        assert!(resolved.access_token.is_none());
        assert!(resolved.http_post[0].secret.is_none());
        assert!(resolved.image_download_proxy.is_none());
    }

    for (snippet, expected_env) in [
        (
            r#"
self_id = 1
access_token = { env = "QBRIDGE_TEST_MISSING_ACCESS_TOKEN_111" }
[qq]
app_id = "1"
secret = "s"
"#,
            "QBRIDGE_TEST_MISSING_ACCESS_TOKEN_111",
        ),
        (
            r#"
self_id = 1
[[http_post]]
url = "http://127.0.0.1:5701/"
secret = { env = "QBRIDGE_TEST_MISSING_POST_SECRET_222" }
[qq]
app_id = "1"
secret = "s"
"#,
            "QBRIDGE_TEST_MISSING_POST_SECRET_222",
        ),
        (
            r#"
self_id = 1
[image_download]
proxy = { env = "QBRIDGE_TEST_MISSING_PROXY_333" }
[qq]
app_id = "1"
secret = "s"
"#,
            "QBRIDGE_TEST_MISSING_PROXY_333",
        ),
        (
            r#"
self_id = 1
[web]
enabled = true
token = { env = "QBRIDGE_TEST_MISSING_WEB_TOKEN_444" }
[qq]
app_id = "1"
secret = "s"
"#,
            "QBRIDGE_TEST_MISSING_WEB_TOKEN_444",
        ),
    ] {
        assert!(matches!(
            Config::parse(snippet).unwrap().resolve(),
            Err(Error::MissingEnv(name)) if name == expected_env
        ));
    }

    assert!(matches!(
        Config::parse("self_id = 1\n[qq]\napp_id = \"1\"\nsecret = \"\"\n")
            .unwrap()
            .resolve(),
        Err(Error::Invalid(message)) if message.contains("qq.secret")
    ));
}

#[test]
fn web_bind_stays_omitted_on_round_trip_and_resolves_default() {
    let config = Config::parse(&format!("{SAMPLE}\n[web]\nenabled = true\n")).unwrap();
    let web = config.web.as_ref().unwrap();
    assert!(web.bind.is_none());
    let serialized = config.to_toml_string().unwrap();
    let web_section = serialized.split("[web]").nth(1).unwrap();
    assert!(!web_section.contains("bind ="), "{serialized}");

    let resolved = config.resolve().unwrap();
    assert_eq!(resolved.web.bind, qbridge::config::default_web_bind());
    assert!(resolved.web.token.is_none());
}

#[test]
fn rejects_empty_storage_path_and_invalid_webhook_segments() {
    for empty in ["", "   "] {
        assert!(matches!(
            Config::parse(&format!(
                r#"
self_id = 1
[storage]
path = "{empty}"
[qq]
app_id = "1"
secret = "s"
"#
            ))
            .unwrap()
            .resolve(),
            Err(Error::Invalid(msg)) if msg.contains("storage.path")
        ));
    }

    for path in ["/qq/:hook", "/*"] {
        assert!(matches!(
            Config::parse(&format!(
                r#"
self_id = 1
[qq]
app_id = "1"
secret = "s"
source = "webhook"
[qq.webhook]
bind = "127.0.0.1:8080"
path = "{path}"
"#
            ))
            .unwrap()
            .resolve(),
            Err(Error::Invalid(msg)) if msg.contains("qq.webhook.path")
        ));
    }

    assert!(matches!(
        qbridge::store::Store::open(std::path::Path::new(""), "1"),
        Err(qbridge::store::Error::InvalidConfig)
    ));
}
