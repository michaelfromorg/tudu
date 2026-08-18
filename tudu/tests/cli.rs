//! CLI integration tests.
//!
//! Every invocation passes an explicit provider-free `--config` so the output
//! depends only on the fixture tree: no tracker tokens, no network, no
//! environment-dependent banners.

use assert_cmd::Command;
use insta::assert_snapshot;
use std::path::PathBuf;

fn repo_fixture() -> PathBuf {
    PathBuf::from("tests/fixtures/repo")
}

fn config_fixture() -> PathBuf {
    PathBuf::from("tests/fixtures/config/no-providers.tudu.yaml")
}

fn tudu() -> Command {
    let mut cmd = Command::cargo_bin("tudu").unwrap();
    cmd.arg("--config").arg(config_fixture());
    cmd
}

#[test]
fn snapshot_normal() {
    let output = tudu().arg(repo_fixture()).output().unwrap();

    assert!(
        output.status.success(),
        "tudu exited with {:?}",
        output.status
    );
    assert_snapshot!("run_default", String::from_utf8_lossy(&output.stdout));
}

#[test]
fn snapshot_verbose() {
    let output = tudu()
        .arg(repo_fixture())
        .arg("--verbose")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "tudu exited with {:?}",
        output.status
    );
    assert_snapshot!("run_verbose", String::from_utf8_lossy(&output.stdout));
}

#[test]
fn json_output_is_machine_readable() {
    let output = tudu()
        .arg(repo_fixture())
        .args(["--format", "json"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "tudu exited with {:?}",
        output.status
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let records: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is valid JSON");
    assert!(records.as_array().is_some_and(|items| !items.is_empty()));
}

#[test]
fn missing_path_exits_non_zero() {
    let output = tudu()
        .arg("tests/fixtures/does-not-exist")
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("does-not-exist"), "{stderr}");
    assert!(stderr.contains("does not exist"), "{stderr}");
}

#[test]
fn missing_config_exits_non_zero() {
    let mut cmd = Command::cargo_bin("tudu").unwrap();
    let output = cmd
        .arg("--config")
        .arg("tests/fixtures/config/nope.yaml")
        .arg(repo_fixture())
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("nope.yaml"), "{stderr}");
}

#[test]
fn unknown_format_exits_non_zero() {
    let output = tudu()
        .arg(repo_fixture())
        .args(["--format", "xml"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown output format 'xml'"), "{stderr}");
}
