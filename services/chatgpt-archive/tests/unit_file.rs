//! The shipped systemd unit agrees with the shipped configuration example and with the binary.

#![expect(
    clippy::expect_used,
    reason = "a file that is missing from the repository is the failure under test"
)]

use std::path::Path;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_ratatoskr-chatgpt-archive");

fn deploy(path: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../deploy")
        .join(path);
    std::fs::read_to_string(path).expect("the deploy file exists")
}

/// The value of the one `key=` line of `file`.
fn value<'file>(file: &'file str, key: &str) -> &'file str {
    let mut values = file
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(name, _)| *name == key)
        .map(|(_, value)| value);
    let value = values.next().expect("the file sets the key");
    assert!(values.next().is_none(), "{key} is set once");
    value
}

/// The settings of the example.
fn settings() -> Vec<(String, String)> {
    deploy("systemd/chatgpt.conf.example")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

fn check_config(settings: Vec<(String, String)>) -> Output {
    Command::new(BIN)
        .arg("check-config")
        .env_clear()
        .envs(settings)
        .output()
        .expect("the service binary runs")
}

#[test]
fn the_unit_runs_the_binary_with_the_files_that_the_example_names() {
    let unit = deploy("systemd/ratatoskr-chatgpt.service");
    let example = deploy("systemd/chatgpt.conf.example");

    let name = Path::new(BIN)
        .file_name()
        .and_then(|name| name.to_str())
        .expect("the binary has a name");
    let binary = format!("/usr/local/bin/{name}");
    assert_eq!(value(&unit, "ExecStart"), binary);
    assert_eq!(
        value(&unit, "ExecStartPre"),
        format!("{binary} check-config")
    );
    let environment = value(&unit, "EnvironmentFile");
    assert!(example.starts_with(&format!("# {environment} ")));
    assert_eq!(
        value(&unit, "ReadOnlyPaths"),
        value(&example, "RATATOSKR__RECEIPT__EVENT_BUS_NKEY_SEED_PATH")
    );
    assert_eq!(
        value(&unit, "ReadWritePaths")
            .split(' ')
            .collect::<Vec<_>>(),
        [
            value(&example, "RATATOSKR__STORAGE__BLOB_ROOT"),
            value(&example, "RATATOSKR__STORAGE__RECEIPT_STAGING_ROOT"),
        ]
    );
}

#[test]
fn the_unit_gives_the_process_longer_to_stop_than_its_own_window() {
    let unit = deploy("systemd/ratatoskr-chatgpt.service");
    let limit: u64 = value(&unit, "TimeoutStopSec")
        .trim_end_matches('s')
        .parse()
        .expect("whole seconds");
    let config = ratatoskr_chatgpt_archive::config::Config::from_environment(settings())
        .expect("the example is a valid configuration");
    // The listeners stop first, and then the tasks, each within the window.
    let window = 2 * config.limits.shutdown_timeout_ms / 1000;
    assert!(limit > window, "{limit} s against {window} s");
}

#[test]
fn the_user_of_the_unit_is_declared() {
    let unit = deploy("systemd/ratatoskr-chatgpt.service");
    let users = deploy("sysusers.d/ratatoskr-chatgpt.conf");
    assert_eq!(value(&unit, "User"), value(&unit, "Group"));
    assert!(users.lines().any(|line| {
        line.split_whitespace().take(2).collect::<Vec<_>>() == ["u", value(&unit, "User")]
    }));
}

#[test]
fn check_config_accepts_the_example_and_shows_no_secret() {
    let output = check_config(settings());

    let shown = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{shown}");
    assert!(output.stdout.is_empty(), "stdout is for log records");
    assert!(shown.contains("configuration is valid"), "{shown}");
    assert!(shown.contains("127.0.0.1:8096"), "{shown}");
    for secret in ["CHANGE-ME", "postgres://", "nats://", "chatgpt.nkey"] {
        assert!(!shown.contains(secret), "{secret} is shown");
    }
}

#[test]
fn check_config_refuses_a_configuration_that_the_service_would_refuse() {
    let mut settings = settings();
    settings.retain(|(key, _)| key != "RATATOSKR__STORAGE__BLOB_ROOT");
    let output = check_config(settings);

    assert_eq!(output.status.code(), Some(78));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("RATATOSKR__STORAGE__BLOB_ROOT"),
        "the refusal names the key"
    );
}
