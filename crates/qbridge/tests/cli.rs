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
