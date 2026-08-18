//! CLI integration tests.
//!
//! Every invocation passes an explicit provider-free `--config` so the output
//! depends only on the fixture tree: no tracker tokens, no network, no
//! environment-dependent banners.

mod support;

use assert_cmd::Command;
use insta::assert_snapshot;
use std::path::PathBuf;
use support::TempTree;

fn repo_fixture() -> PathBuf {
    PathBuf::from("tests/fixtures/repo")
}

fn config_fixture() -> PathBuf {
    PathBuf::from("tests/fixtures/config/no-providers.tudu.yaml")
}

/// A `tudu scan` command pre-configured with the no-providers config fixture.
fn tudu() -> Command {
    let mut cmd = Command::cargo_bin("tudu").unwrap();
    cmd.arg("scan");
    cmd.arg("--config").arg(config_fixture());
    cmd
}

/// A clean fixture tree with no malformed TODOs, for tests that need exit 0.
fn clean_tree() -> TempTree {
    let tree = TempTree::new("cli-clean-tree");
    tree.write(".tudu.yaml", "mode: validate\n");
    tree.write(
        "app.rs",
        "// TODO: clean untracked\n// TODO(TASK-1): clean tracked\n",
    );
    tree
}

#[test]
fn snapshot_normal() {
    let output = tudu().arg(repo_fixture()).output().unwrap();
    // The repo fixture has a malformed TODO, so exit is non-zero.
    assert!(
        !output.status.success(),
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
    // The repo fixture has a malformed TODO, so exit is non-zero.
    assert!(
        !output.status.success(),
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

    // The repo fixture has a malformed TODO, so exit is non-zero.
    assert!(
        !output.status.success(),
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
        .arg("scan")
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

/// VAL-SCANCMD-001: `scan` is a recognized subcommand.
#[test]
fn scan_help_exits_zero() {
    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--help")
        .output()
        .unwrap();

    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("scan"), "{stdout}");
    assert!(stdout.contains("PATH"), "{stdout}");
    assert!(stdout.contains("--format"), "{stdout}");
    assert!(stdout.contains("--verbose"), "{stdout}");
    assert!(stdout.contains("--config"), "{stdout}");
    assert!(stdout.contains("--basepath"), "{stdout}");
}

/// VAL-SCANCMD-001: the subcommand is listed by `tudu --help`.
#[test]
fn scan_is_listed_in_top_level_help() {
    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("--help")
        .output()
        .unwrap();

    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("scan"), "{stdout}");
}

/// VAL-SCANCMD-002: `tudu scan` with no path scans the current directory.
#[test]
fn scan_with_no_path_scans_cwd() {
    let output = tudu().output().unwrap();
    // Exit code may be non-zero if the CWD has malformed TODOs, but it must
    // NOT fail with a clap "missing required argument" error.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("missing required argument"),
        "stderr: {stderr}"
    );
}

/// VAL-SCANCMD-066: `--format` rejects unknown values.
#[test]
fn unknown_format_yaml_exits_non_zero() {
    let output = tudu()
        .arg(repo_fixture())
        .args(["--format", "yaml"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown output format 'yaml'"), "{stderr}");
    assert!(stderr.contains("standard"), "{stderr}");
    assert!(stderr.contains("json"), "{stderr}");
}

/// VAL-SCANCMD-013: empty scan prints a no-TODOs message and exits 0.
#[test]
fn empty_scan_prints_no_todos_message() {
    let tree = TempTree::new("cli-empty");
    tree.write(".tudu.yaml", "mode: validate\n");
    tree.write("empty.rs", "");

    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(tree.join(".tudu.yaml"))
        .arg(tree.path())
        .output()
        .unwrap();

    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("No TODOs found"), "{stdout}");
}

/// VAL-SCANCMD-057, VAL-SCANCMD-058: no config debug dump or token status on stdout.
#[test]
fn no_config_debug_dump_on_stdout() {
    let output = tudu().arg(repo_fixture()).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("Using configuration:"), "{stdout}");
    assert!(!stdout.contains("Found token:"), "{stdout}");
    assert!(!stdout.contains("NOTION_TOKEN"), "{stdout}");
}

/// VAL-SCANCMD-074: NOTION_TOKEN absence does not crash scan.
#[test]
fn notion_token_absence_does_not_crash() {
    let tree = clean_tree();
    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(config_fixture())
        .arg(tree.path())
        .output()
        .unwrap();
    // With no-providers config, the scan should succeed regardless of tokens.
    assert!(output.status.success(), "{:?}", output.status);
}

/// VAL-SCANCMD-068: scan does not write to source files.
#[test]
fn scan_does_not_write_source_files() {
    let tree = TempTree::new("cli-readonly");
    tree.write(".tudu.yaml", "mode: validate\n");
    tree.write("app.rs", "// TODO(TASK-1): test\n");

    let before = std::fs::read(tree.join("app.rs")).unwrap();
    let _ = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(tree.join(".tudu.yaml"))
        .arg(tree.path())
        .output()
        .unwrap();
    let after = std::fs::read(tree.join("app.rs")).unwrap();
    assert_eq!(before, after, "scan modified the source file");
}

/// VAL-SCANCMD-023: non-zero exit on malformed tracked TODO.
#[test]
fn malformed_todo_exits_non_zero() {
    let tree = TempTree::new("cli-malformed");
    tree.write(".tudu.yaml", "mode: validate\n");
    tree.write("app.rs", "// TODO(): missing ref\n");

    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(tree.join(".tudu.yaml"))
        .arg(tree.path())
        .output()
        .unwrap();

    assert!(!output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("ERROR: Malformed TODO"), "{stdout}");
    assert!(stdout.contains("app.rs"), "{stdout}");
}

/// VAL-SCANCMD-022: exit 0 on a clean scan.
#[test]
fn clean_scan_exits_zero() {
    let tree = clean_tree();
    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(config_fixture())
        .arg(tree.path())
        .output()
        .unwrap();

    assert!(output.status.success(), "{:?}", output.status);
}

/// VAL-SCANCMD-030: default config when no `.tudu.yaml` present.
#[test]
fn no_config_notice_in_output() {
    let tree = TempTree::new("cli-no-config");
    tree.write("app.rs", "// TODO: test\n");

    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg(tree.path())
        .output()
        .unwrap();

    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("No configuration file found. Using defaults."),
        "{stdout}"
    );
}

/// VAL-SCANCMD-027: `--config FILE` loads a custom config path.
#[test]
fn custom_config_path_is_loaded() {
    let tree = TempTree::new("cli-custom-config");
    tree.write("app.rs", "// TODO: test\n");
    tree.write("verbose.yaml", "output:\n  verbose: true\n");

    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(tree.join("verbose.yaml"))
        .arg(tree.path())
        .output()
        .unwrap();

    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    // Verbose output includes "Tracking issue" or "Not synced" labels.
    assert!(
        stdout.contains("Not synced") || stdout.contains("Tracking issue"),
        "config-driven verbose should produce verbose output: {stdout}"
    );
}

/// VAL-SCANCMD-029: malformed config file exits non-zero.
#[test]
fn malformed_config_exits_non_zero() {
    let tree = TempTree::new("cli-bad-config");
    tree.write("app.rs", "// TODO: test\n");
    tree.write("bad.yaml", "scan:\n  ignore: [unclosed\n");

    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(tree.join("bad.yaml"))
        .arg(tree.path())
        .output()
        .unwrap();

    assert!(!output.status.success(), "{:?}", output.status);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("bad.yaml"), "{stderr}");
}

/// VAL-SCANCMD-020: verbose can be enabled via config.
#[test]
fn verbose_enabled_via_config() {
    let tree = TempTree::new("cli-config-verbose");
    tree.write("app.rs", "// TODO(TASK-1): tracked\n");
    tree.write("loud.yaml", "output:\n  verbose: true\n");
    tree.write("quiet.yaml", "output:\n  verbose: false\n");

    let loud = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(tree.join("loud.yaml"))
        .arg(tree.path())
        .output()
        .unwrap();
    assert!(loud.status.success(), "{:?}", loud.status);
    let loud_stdout = String::from_utf8_lossy(&loud.stdout);
    assert!(
        loud_stdout.contains("Tracking issue TASK-1"),
        "{loud_stdout}"
    );

    let quiet = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(tree.join("quiet.yaml"))
        .arg(tree.path())
        .output()
        .unwrap();
    assert!(quiet.status.success(), "{:?}", quiet.status);
    let quiet_stdout = String::from_utf8_lossy(&quiet.stdout);
    assert!(
        !quiet_stdout.contains("Tracking issue TASK-1"),
        "{quiet_stdout}"
    );
}

/// VAL-SCANCMD-021: `--format` flag overrides config `output.format`.
#[test]
fn format_flag_overrides_config() {
    let tree = TempTree::new("cli-format-override");
    tree.write("app.rs", "// TODO: test\n");
    tree.write("standard.yaml", "output:\n  format: standard\n");
    tree.write("json.yaml", "output:\n  format: json\n");

    // config=standard, flag=json → JSON
    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(tree.join("standard.yaml"))
        .args(["--format", "json"])
        .arg(tree.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str::<serde_json::Value>(&stdout).expect("valid JSON");

    // config=json, flag=standard → standard
    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(tree.join("json.yaml"))
        .args(["--format", "standard"])
        .arg(tree.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Scanned and found"), "{stdout}");

    // config=json, no flag → JSON
    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(tree.join("json.yaml"))
        .arg(tree.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str::<serde_json::Value>(&stdout).expect("valid JSON");
}

/// VAL-SCANCMD-031: `--basepath PATH` resolves reported paths.
#[test]
fn basepath_resolves_reported_paths() {
    let tree = TempTree::new("cli-basepath");
    tree.write(".tudu.yaml", "mode: validate\n");
    tree.write("src/app.rs", "// TODO: test\n");

    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(tree.join(".tudu.yaml"))
        .arg("--basepath")
        .arg(tree.path())
        .arg(tree.join("src"))
        .output()
        .unwrap();

    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("app.rs"), "{stdout}");
    // With basepath set, the path should be relative to the basepath.
    assert!(
        !stdout.contains(&tree.path().display().to_string()),
        "basepath prefix should be stripped: {stdout}"
    );
}

/// VAL-SCANCMD-016: JSON output contains NO non-JSON lines.
#[test]
fn json_output_has_no_non_json_lines() {
    let tree = clean_tree();
    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(config_fixture())
        .args(["--format", "json"])
        .arg(tree.path())
        .output()
        .unwrap();

    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    // The entire stdout must be valid JSON.
    serde_json::from_str::<serde_json::Value>(&stdout).expect("stdout is pure JSON");
    assert!(!stdout.contains("Scanned and found"), "{stdout}");
    assert!(!stdout.contains("Using configuration"), "{stdout}");
}

/// VAL-SCANCMD-059: scan output is deterministic across runs.
#[test]
fn scan_output_is_deterministic() {
    let first = tudu().arg(repo_fixture()).output().unwrap();
    let second = tudu().arg(repo_fixture()).output().unwrap();
    assert_eq!(first.stdout, second.stdout, "output differs between runs");
}

/// VAL-SCANCMD-073: tracked vs untracked counts are surfaced.
#[test]
fn tracked_untracked_counts_in_summary() {
    let output = tudu().arg(repo_fixture()).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Tracked:"), "{stdout}");
    assert!(stdout.contains("Untracked:"), "{stdout}");
}

/// VAL-SCANCMD-010: standard output prints total TODO count and file count.
#[test]
fn summary_line_shows_total_and_file_count() {
    let output = tudu().arg(repo_fixture()).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Total: 37 TODOs across 4 file(s)"),
        "{stdout}"
    );
}

/// VAL-SCANCMD-011: standard output prints scan count banner.
#[test]
fn banner_shows_scan_count() {
    let output = tudu().arg(repo_fixture()).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Scanned and found 37 TODOs"), "{stdout}");
}

/// VAL-SCANCMD-012: standard output distinguishes tracked vs untracked.
#[test]
fn standard_output_distinguishes_tracked_untracked() {
    let output = tudu().arg(repo_fixture()).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("[tracked:"), "{stdout}");
    assert!(stdout.contains("[untracked]"), "{stdout}");
}

/// VAL-SCANCMD-065: standard output uses stable section separators.
#[test]
fn standard_output_uses_section_separators() {
    let output = tudu().arg(repo_fixture()).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("=========================="), "{stdout}");
}

/// VAL-SCANCMD-060: file grouping order is sorted.
#[test]
fn file_grouping_order_is_sorted() {
    let output = tudu().arg(repo_fixture()).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let app_pos = stdout.find("app.py").unwrap();
    let html_pos = stdout.find("index.html").unwrap();
    let js_pos = stdout.find("main.js").unwrap();
    let rs_pos = stdout.find("test.rs").unwrap();
    assert!(app_pos < html_pos, "app.py should come before index.html");
    assert!(html_pos < js_pos, "index.html should come before main.js");
    assert!(js_pos < rs_pos, "main.js should come before test.rs");
}

/// VAL-SCANCMD-064: `tudu scan` exit code is 0 for help and clean empty-dir scan.
#[test]
fn help_and_clean_scan_exit_zero() {
    let help = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--help")
        .output()
        .unwrap();
    assert!(help.status.success(), "{:?}", help.status);

    let tree = TempTree::new("cli-clean-empty");
    tree.write(".tudu.yaml", "mode: validate\n");
    let clean = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(tree.join(".tudu.yaml"))
        .arg(tree.path())
        .output()
        .unwrap();
    assert!(clean.status.success(), "{:?}", clean.status);
}

/// VAL-SCANCMD-032: `.tuduignore` is respected.
#[test]
fn tuduignore_is_respected() {
    let output = tudu().arg(repo_fixture()).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("ignore.py"), "{stdout}");
}

/// VAL-SCANCMD-042: TODO inside a string or identifier is not matched.
#[test]
fn todo_in_string_is_not_matched() {
    let output = tudu().arg(repo_fixture()).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("FALSE POSITIVES"), "{stdout}");
    assert!(!stdout.contains("todoApp"), "{stdout}");
}

/// VAL-SCANCMD-069: scan handles UTF-8 files with non-ASCII content.
#[test]
fn scan_handles_non_ascii_content() {
    let tree = TempTree::new("cli-utf8");
    tree.write(".tudu.yaml", "mode: validate\n");
    tree.write("app.rs", "// TODO: café ☕ résumé\n");

    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(tree.join(".tudu.yaml"))
        .arg("--verbose")
        .arg(tree.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "exit: {:?}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    // In verbose mode, the full line content is shown.
    assert!(
        stdout.contains("café"),
        "café not found in stdout: {stdout}"
    );
}

/// VAL-SCANCMD-070: scan handles a file with no trailing newline.
#[test]
fn scan_handles_no_trailing_newline() {
    let tree = TempTree::new("cli-no-newline");
    tree.write(".tudu.yaml", "mode: validate\n");
    tree.write("app.rs", "// TODO: no newline at end");

    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(tree.join(".tudu.yaml"))
        .arg("--verbose")
        .arg(tree.path())
        .output()
        .unwrap();

    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("no newline"), "{stdout}");
}

/// VAL-SCANCMD-071: scan handles empty file.
#[test]
fn scan_handles_empty_file() {
    let tree = TempTree::new("cli-empty-file");
    tree.write(".tudu.yaml", "mode: validate\n");
    tree.write("empty.rs", "");

    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(tree.join(".tudu.yaml"))
        .arg(tree.join("empty.rs"))
        .output()
        .unwrap();

    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("No TODOs found"), "{stdout}");
}

/// VAL-SCANCMD-005: missing path exits non-zero with a clear error.
#[test]
fn missing_path_exits_non_zero_with_clear_error() {
    let output = tudu()
        .arg("tests/fixtures/does-not-exist")
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("does-not-exist"), "{stderr}");
    assert!(stderr.contains("does not exist"), "{stderr}");
}

/// VAL-SCANCMD-007: non-file, non-dir path exits non-zero.
#[test]
fn non_file_non_dir_path_exits_non_zero() {
    let tree = TempTree::new("cli-fifo");
    let fifo_path = tree.join("myfifo");
    #[cfg(unix)]
    {
        std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("mkfifo works");
    }

    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg("--config")
        .arg(config_fixture())
        .arg(&fifo_path)
        .output()
        .unwrap();

    assert!(!output.status.success(), "{:?}", output.status);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.is_empty(), "stderr should be non-empty");
}
