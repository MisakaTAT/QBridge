use std::process::Command;

fn qbridge(argument: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_qbridge"))
        .arg(argument)
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn prints_the_version() {
    let expected = format!("qbridge {}\n", qbridge::VERSION);
    assert_eq!(qbridge("--version"), expected);
    assert_eq!(qbridge("-V"), expected);
}

#[test]
fn local_builds_are_marked_as_dev_unless_a_release_version_is_injected() {
    match option_env!("QBRIDGE_VERSION") {
        Some(version) if !version.is_empty() => assert_eq!(qbridge::VERSION, version),
        _ => assert!(qbridge::VERSION.ends_with("-dev")),
    }
}

#[test]
fn help_lists_the_version_flag() {
    let help = qbridge("--help");
    assert!(help.contains("[--version]"));
    assert!(help.contains("[--healthcheck]"));
}

#[test]
fn rejects_check_and_healthcheck_together() {
    let output = Command::new(env!("CARGO_BIN_EXE_qbridge"))
        .args(["--check", "--healthcheck"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn check_validates_mapping_file_when_present() {
    let dir = std::env::temp_dir().join(format!("qbridge-cli-check-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mapping_path = dir.join("mappings.toml");
    let config_path = dir.join("qbridge.toml");
    let config = format!(
        r#"
self_id = 10000

[forward_ws]

[qq]
app_id = "1234"
secret = "secret"

[identity]
mapping_file = "{}"
"#,
        mapping_path.display().to_string().replace('\\', "\\\\")
    );
    std::fs::write(&config_path, config).unwrap();

    // Missing mapping file is valid.
    let ok = Command::new(env!("CARGO_BIN_EXE_qbridge"))
        .args(["--check", "--config"])
        .arg(&config_path)
        .output()
        .unwrap();
    assert!(ok.status.success());

    // Valid mapping file passes.
    std::fs::write(&mapping_path, "[groups]\n\"GROUP_1\" = 12345\n").unwrap();
    let ok = Command::new(env!("CARGO_BIN_EXE_qbridge"))
        .args(["--check", "--config"])
        .arg(&config_path)
        .output()
        .unwrap();
    assert!(ok.status.success());

    // Invalid mapping file fails --check.
    std::fs::write(&mapping_path, "[groups]\n\"GROUP_1\" = 10000\n").unwrap();
    let err = Command::new(env!("CARGO_BIN_EXE_qbridge"))
        .args(["--check", "--config"])
        .arg(&config_path)
        .output()
        .unwrap();
    assert!(!err.status.success());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn check_accepts_empty_optional_secret_env_and_rejects_missing_env() {
    let dir = std::env::temp_dir().join(format!("qbridge-cli-env-secret-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("qbridge.toml");
    let config = r#"
self_id = 10000
access_token = { env = "QBRIDGE_TEST_OPT_TOKEN" }

[http]
bind = "127.0.0.1:5700"

[[http_post]]
url = "http://127.0.0.1:5701/"
secret = { env = "QBRIDGE_TEST_OPT_POST_SECRET" }

[image_download]
proxy = { env = "QBRIDGE_TEST_OPT_PROXY" }

[web]
enabled = true
token = { env = "QBRIDGE_TEST_OPT_WEB_TOKEN" }

[qq]
app_id = "1234"
secret = "secret"
"#;
    std::fs::write(&config_path, config).unwrap();

    // Missing referenced environment variable fails --check.
    let missing = Command::new(env!("CARGO_BIN_EXE_qbridge"))
        .args(["--check", "--config"])
        .arg(&config_path)
        .env_remove("QBRIDGE_TEST_OPT_TOKEN")
        .env("QBRIDGE_TEST_OPT_POST_SECRET", "")
        .env("QBRIDGE_TEST_OPT_PROXY", "")
        .env("QBRIDGE_TEST_OPT_WEB_TOKEN", "")
        .output()
        .unwrap();
    assert!(!missing.status.success());
    let stderr = String::from_utf8(missing.stderr).unwrap();
    assert!(stderr.contains("QBRIDGE_TEST_OPT_TOKEN"), "{stderr}");

    // Existing environment variables set to empty string pass --check.
    let empty = Command::new(env!("CARGO_BIN_EXE_qbridge"))
        .args(["--check", "--config"])
        .arg(&config_path)
        .env("QBRIDGE_TEST_OPT_TOKEN", "")
        .env("QBRIDGE_TEST_OPT_POST_SECRET", "")
        .env("QBRIDGE_TEST_OPT_PROXY", "")
        .env("QBRIDGE_TEST_OPT_WEB_TOKEN", "")
        .output()
        .unwrap();
    assert!(
        empty.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&empty.stderr)
    );

    let _ = std::fs::remove_dir_all(dir);
}
