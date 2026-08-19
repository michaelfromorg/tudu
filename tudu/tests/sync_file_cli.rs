//! CLI integration tests for `tudu sync` and `tudu file`.
//!
//! These tests run the real `tudu` binary against throwaway trees. Provider-
//! dependent behaviors (create, update, close) are covered by library-level
//! tests in `src/sync.rs` with `MockProvider`; the CLI tests here focus on
//! path handling, ignore rules, output format, exit codes, and the `--db`
//! validation that happens before any provider call.

mod support;

use assert_cmd::Command;
use support::TempTree;

/// A `tudu sync` command.
fn tudu_sync(tree: &TempTree) -> (String, String, bool) {
    let mut command = Command::cargo_bin("tudu").expect("the binary is built");
    command.arg("sync");
    command.arg(tree.path());
    let output = command.output().expect("the binary runs");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.success(),
    )
}

/// A `tudu file` command.
fn tudu_file(tree: &TempTree) -> (String, String, bool) {
    let mut command = Command::cargo_bin("tudu").expect("the binary is built");
    command.arg("file");
    command.arg(tree.path());
    let output = command.output().expect("the binary runs");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.success(),
    )
}

/// VAL-CMD-001: dry-run plans changes without modifying source files.
#[test]
fn sync_dry_run_leaves_files_unchanged() {
    let tree = TempTree::new("sync-dry-run");
    tree.write(".tudu.yaml", "mode: sync\n");
    let body = "// TODO: untracked\n";
    tree.write("lib.rs", body);

    let (stdout, _stderr, success) = tudu_sync(&tree);
    assert!(success, "stdout: {stdout}");
    // Source file is byte-for-byte unchanged.
    assert_eq!(
        std::fs::read_to_string(tree.join("lib.rs")).unwrap(),
        body,
        "dry-run must not modify source files"
    );
    // The output mentions the dry-run mode.
    assert!(stdout.contains("dry-run"), "stdout: {stdout}");
}

/// VAL-CMD-004: without --apply, no in-place edits happen.
#[test]
fn sync_without_apply_no_in_place_edit() {
    let tree = TempTree::new("sync-no-apply");
    tree.write(".tudu.yaml", "mode: sync\n");
    let body = "// TODO: untracked\n";
    tree.write("lib.rs", body);

    let (_stdout, _stderr, success) = tudu_sync(&tree);
    assert!(success);
    assert_eq!(
        std::fs::read_to_string(tree.join("lib.rs")).unwrap(),
        body,
        "no --apply must not edit files"
    );
}

/// VAL-CMD-006: dry-run uses "planned" wording, apply uses "applied" wording.
#[test]
fn sync_dry_run_uses_planned_wording() {
    let tree = TempTree::new("sync-wording");
    tree.write(".tudu.yaml", "mode: sync\n");
    tree.write("lib.rs", "// TODO: untracked\n");

    let (stdout, _stderr, _) = tudu_sync(&tree);
    assert!(
        stdout.contains("dry-run"),
        "dry-run output should mention 'dry-run': {stdout}"
    );
    assert!(
        !stdout.contains("applied"),
        "dry-run output should not claim 'applied': {stdout}"
    );
}

/// VAL-CMD-007: sync reports no-op actions for untracked TODOs.
#[test]
fn sync_reports_noop_for_untracked() {
    let tree = TempTree::new("sync-noop");
    tree.write(".tudu.yaml", "mode: sync\n");
    tree.write("lib.rs", "// TODO: untracked\n");

    let (stdout, _stderr, success) = tudu_sync(&tree);
    assert!(success, "stdout: {stdout}");
    assert!(
        stdout.contains("no-op"),
        "output should report the no-op action: {stdout}"
    );
}

/// VAL-CMD-008: only tracked TODOs are synchronized; untracked produce no
/// writes.
#[test]
fn sync_untracked_produces_no_writes() {
    let tree = TempTree::new("sync-untracked");
    tree.write(".tudu.yaml", "mode: sync\n");
    let body = "// TODO: untracked\n// TODO(TASK-1): tracked\n";
    tree.write("lib.rs", body);

    let (stdout, _stderr, success) = tudu_sync(&tree);
    // Tracked TODO with no provider → error, so non-zero exit.
    assert!(!success, "tracked TODO with no provider should error");
    // Source unchanged.
    assert_eq!(
        std::fs::read_to_string(tree.join("lib.rs")).unwrap(),
        body,
        "no files should be modified"
    );
    // The untracked TODO is a no-op.
    assert!(stdout.contains("no-op"), "stdout: {stdout}");
}

/// VAL-CMD-019: sync failures produce non-zero exit status.
#[test]
fn sync_tracked_no_provider_exits_nonzero() {
    let tree = TempTree::new("sync-error");
    tree.write(".tudu.yaml", "mode: sync\n");
    tree.write("lib.rs", "// TODO(TASK-1): tracked\n");

    let (_stdout, _stderr, success) = tudu_sync(&tree);
    assert!(
        !success,
        "tracked TODO with no provider should exit non-zero"
    );
}

/// VAL-CMD-021: sync respects configured path and ignore rules.
#[test]
fn sync_respects_gitignore() {
    let tree = TempTree::new("sync-ignore");
    tree.write(".tudu.yaml", "mode: sync\n");
    tree.write(".gitignore", "ignored.rs\n");
    tree.write("lib.rs", "// TODO: visible\n");
    tree.write("ignored.rs", "// TODO(TASK-1): ignored\n");

    let (stdout, _stderr, success) = tudu_sync(&tree);
    assert!(success, "stdout: {stdout}");
    // The ignored file's TODO is not processed.
    assert!(
        !stdout.contains("ignored.rs"),
        "ignored file should not appear in sync output: {stdout}"
    );
    assert!(
        stdout.contains("lib.rs"),
        "non-ignored file should appear: {stdout}"
    );
}

/// VAL-CMD-023: JSON sync output is machine-readable and complete.
#[test]
fn sync_json_output_is_valid_json() {
    let tree = TempTree::new("sync-json");
    tree.write(".tudu.yaml", "mode: sync\n");
    tree.write("lib.rs", "// TODO: untracked\n");

    let mut command = Command::cargo_bin("tudu").unwrap();
    command.args(["sync", "--format", "json"]);
    command.arg(tree.path());
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let records: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is valid JSON");
    let array = records.as_array().expect("JSON output is an array");
    assert!(!array.is_empty(), "at least one action record");
    // Each record has a "type" and "action" field.
    for record in array {
        assert!(record["type"].is_string(), "record has a type: {record}");
        assert!(
            record["action"].is_string(),
            "record has an action: {record}"
        );
        assert!(
            record["status"].is_string(),
            "record has a status: {record}"
        );
    }
}

/// VAL-CMD-023: JSON sync output for errors includes the error message.
#[test]
fn sync_json_includes_errors() {
    let tree = TempTree::new("sync-json-error");
    tree.write(".tudu.yaml", "mode: sync\n");
    tree.write("lib.rs", "// TODO(TASK-1): tracked\n");

    let mut command = Command::cargo_bin("tudu").unwrap();
    command.args(["sync", "--format", "json"]);
    command.arg(tree.path());
    let output = command.output().unwrap();
    assert!(!output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    let records: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is valid JSON");
    let array = records.as_array().expect("JSON output is an array");
    let error_record = array
        .iter()
        .find(|r| r["type"] == "error")
        .expect("an error record is present");
    assert!(error_record["message"].is_string(), "error has a message");
}

/// `tudu file` with no providers exits non-zero.
#[test]
fn file_no_providers_exits_nonzero() {
    let tree = TempTree::new("file-no-providers");
    tree.write(".tudu.yaml", "mode: sync\n");
    tree.write("lib.rs", "// TODO: untracked\n");

    let (_stdout, stderr, success) = tudu_file(&tree);
    assert!(!success, "file with no providers should exit non-zero");
    assert!(
        stderr.contains("no providers") || stderr.contains("cannot file"),
        "stderr should mention the missing providers: {stderr}"
    );
}

/// VAL-CMD-027: file with an unknown --db fails clearly without creating issues.
#[test]
fn file_unknown_db_exits_nonzero() {
    let tree = TempTree::new("file-unknown-db");
    tree.write(
        ".tudu.yaml",
        "notion:\n  databases:\n    tasks:\n      database_id: aaa\n      prefix: TASK\n  default_database: tasks\n  token: secret\n",
    );
    tree.write("lib.rs", "// TODO: untracked\n");

    let mut command = Command::cargo_bin("tudu").unwrap();
    command.args(["file", "--db", "bugs", "--apply"]);
    command.arg(tree.path());
    let output = command.output().unwrap();
    assert!(
        !output.status.success(),
        "unknown --db should exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown database") || stderr.contains("bugs"),
        "stderr should mention the unknown database: {stderr}"
    );
    // Source unchanged — no issues created.
    assert_eq!(
        std::fs::read_to_string(tree.join("lib.rs")).unwrap(),
        "// TODO: untracked\n",
        "no file should be modified for an unknown --db"
    );
}

/// `tudu file` dry-run leaves files unchanged.
#[test]
fn file_dry_run_leaves_files_unchanged() {
    let tree = TempTree::new("file-dry-run");
    tree.write(
        ".tudu.yaml",
        "notion:\n  databases:\n    tasks:\n      database_id: aaa\n      prefix: TASK\n  default_database: tasks\n  token: secret\n",
    );
    let body = "// TODO: untracked\n";
    tree.write("lib.rs", body);

    let (_stdout, _stderr, success) = tudu_file(&tree);
    // Without --apply, no provider calls are made; the dry-run succeeds.
    assert!(success, "dry-run file should succeed");
    assert_eq!(
        std::fs::read_to_string(tree.join("lib.rs")).unwrap(),
        body,
        "dry-run must not modify source files"
    );
}

/// `tudu file` ignores tracked TODOs (no providers → error for tracked, but
/// untracked are planned).
#[test]
fn file_ignores_tracked_todos() {
    let tree = TempTree::new("file-ignores-tracked");
    tree.write(
        ".tudu.yaml",
        "notion:\n  databases:\n    tasks:\n      database_id: aaa\n      prefix: TASK\n  default_database: tasks\n  token: secret\n",
    );
    let body = "// TODO(TASK-1): tracked\n// TODO: untracked\n";
    tree.write("lib.rs", body);

    let (stdout, _stderr, _success) = tudu_file(&tree);
    // The dry-run should plan to file only the untracked TODO.
    assert!(
        stdout.contains("1 issue(s) filed") || stdout.contains("1 issue"),
        "should plan 1 filing: {stdout}"
    );
    // Source unchanged in dry-run.
    assert_eq!(
        std::fs::read_to_string(tree.join("lib.rs")).unwrap(),
        body,
        "dry-run must not modify source files"
    );
}

/// `tudu file` JSON output is valid JSON.
#[test]
fn file_json_output_is_valid_json() {
    let tree = TempTree::new("file-json");
    tree.write(
        ".tudu.yaml",
        "notion:\n  databases:\n    tasks:\n      database_id: aaa\n      prefix: TASK\n  default_database: tasks\n  token: secret\n",
    );
    tree.write("lib.rs", "// TODO: untracked\n");

    let mut command = Command::cargo_bin("tudu").unwrap();
    command.args(["file", "--format", "json"]);
    command.arg(tree.path());
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let records: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is valid JSON");
    let array = records.as_array().expect("JSON output is an array");
    assert!(!array.is_empty());
    let filed = array
        .iter()
        .find(|r| r["type"] == "filed")
        .expect("a filed record is present");
    assert!(filed["file"].is_string());
    assert!(filed["line"].is_number());
    assert!(filed["title"].is_string());
}

/// `tudu sync --apply` with no providers and only untracked TODOs succeeds
/// (no writes needed).
#[test]
fn sync_apply_untracked_only_succeeds() {
    let tree = TempTree::new("sync-apply-untracked");
    tree.write(".tudu.yaml", "mode: sync\n");
    let body = "// TODO: untracked\n";
    tree.write("lib.rs", body);

    let mut command = Command::cargo_bin("tudu").unwrap();
    command.args(["sync", "--apply"]);
    command.arg(tree.path());
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Untracked TODOs with create_on_missing=false are no-ops; no file change.
    assert_eq!(std::fs::read_to_string(tree.join("lib.rs")).unwrap(), body);
}

/// `tudu sync` missing path exits non-zero.
#[test]
fn sync_missing_path_exits_nonzero() {
    let tree = TempTree::new("sync-missing-path");
    tree.write(".tudu.yaml", "mode: sync\n");

    let mut command = Command::cargo_bin("tudu").unwrap();
    command.args(["sync"]);
    command.arg(tree.join("does-not-exist"));
    let output = command.output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("does-not-exist") || stderr.contains("does not exist"),
        "{stderr}"
    );
}

/// VAL-CMD-032: `tudu file` with an invalid `due` date exits non-zero and
/// surfaces a diagnostic mentioning the invalid due date, without creating
/// a partial issue.
#[test]
fn file_invalid_due_date_exits_nonzero() {
    let tree = TempTree::new("file-bad-due");
    tree.write(
        ".tudu.yaml",
        "notion:\n  databases:\n    tasks:\n      database_id: aaa\n      prefix: TASK\n  default_database: tasks\n  token: secret\n",
    );
    let body = "// TODO(new, due=not-a-date): fix the scheduler\n";
    tree.write("lib.rs", body);

    let mut command = Command::cargo_bin("tudu").unwrap();
    command.args(["file", "--apply"]);
    command.arg(tree.path());
    let output = command.output().unwrap();
    assert!(
        !output.status.success(),
        "invalid due date should exit non-zero"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");
    assert!(
        combined.contains("invalid due date") && combined.contains("not-a-date"),
        "output should mention the invalid due date: {combined}"
    );
    // Source unchanged — no issue was created.
    assert_eq!(
        std::fs::read_to_string(tree.join("lib.rs")).unwrap(),
        body,
        "no file should be modified for an invalid due date"
    );
}

/// VAL-CMD-032: `tudu file` dry-run with an invalid `due` date also exits
/// non-zero (the malformed attribute is detected before any provider call).
#[test]
fn file_invalid_due_date_dry_run_exits_nonzero() {
    let tree = TempTree::new("file-bad-due-dry");
    tree.write(
        ".tudu.yaml",
        "notion:\n  databases:\n    tasks:\n      database_id: aaa\n      prefix: TASK\n  default_database: tasks\n  token: secret\n",
    );
    let body = "// TODO(new, due=2025-13-40): fix the scheduler\n";
    tree.write("lib.rs", body);

    let mut command = Command::cargo_bin("tudu").unwrap();
    command.args(["file"]);
    command.arg(tree.path());
    let output = command.output().unwrap();
    assert!(
        !output.status.success(),
        "invalid due date should exit non-zero even in dry-run"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");
    assert!(
        combined.contains("invalid due date"),
        "output should mention the invalid due date: {combined}"
    );
    assert_eq!(
        std::fs::read_to_string(tree.join("lib.rs")).unwrap(),
        body,
        "dry-run must not modify source files"
    );
}

/// VAL-CMD-032: `tudu sync` with an invalid `due` date in a TODO that would be
/// filed (a `new` ref) exits non-zero and surfaces a diagnostic mentioning
/// the invalid due date.
#[test]
fn sync_invalid_due_date_exits_nonzero() {
    let tree = TempTree::new("sync-bad-due");
    tree.write(".tudu.yaml", "mode: sync\n");
    let body = "// TODO(new, due=not-a-date): fix the scheduler\n";
    tree.write("lib.rs", body);

    let mut command = Command::cargo_bin("tudu").unwrap();
    command.args(["sync", "--apply"]);
    command.arg(tree.path());
    let output = command.output().unwrap();
    assert!(
        !output.status.success(),
        "invalid due date should exit non-zero"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");
    assert!(
        combined.contains("invalid due date") && combined.contains("not-a-date"),
        "output should mention the invalid due date: {combined}"
    );
    // Source unchanged — no issue was created.
    assert_eq!(
        std::fs::read_to_string(tree.join("lib.rs")).unwrap(),
        body,
        "no file should be modified for an invalid due date"
    );
}

/// VAL-CMD-032: `tudu sync` JSON output records the malformed-attribute
/// error for an invalid `due` date.
#[test]
fn sync_invalid_due_date_json_error() {
    let tree = TempTree::new("sync-bad-due-json");
    tree.write(".tudu.yaml", "mode: sync\n");
    tree.write(
        "lib.rs",
        "// TODO(new, due=not-a-date): fix the scheduler\n",
    );

    let mut command = Command::cargo_bin("tudu").unwrap();
    command.args(["sync", "--format", "json"]);
    command.arg(tree.path());
    let output = command.output().unwrap();
    assert!(!output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    let records: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is valid JSON");
    let array = records.as_array().expect("JSON output is an array");
    let error_record = array
        .iter()
        .find(|r| r["type"] == "error" || r["action"] == "error")
        .expect("an error record is present");
    let message = error_record["message"]
        .as_str()
        .expect("error record has a message");
    assert!(
        message.contains("invalid due date") && message.contains("not-a-date"),
        "error message should mention the invalid due date: {message}"
    );
}

/// `tudu sync --verbose` does not print secrets.
#[test]
fn sync_verbose_no_secrets() {
    let tree = TempTree::new("sync-verbose");
    tree.write(
        ".tudu.yaml",
        "mode: sync\nnotion:\n  token: secret-token-value\n  databases:\n    tasks:\n      database_id: aaa\n      prefix: TASK\n  default_database: tasks\n",
    );
    tree.write("lib.rs", "// TODO: untracked\n");

    let mut command = Command::cargo_bin("tudu").unwrap();
    command.args(["sync", "--verbose"]);
    command.arg(tree.path());
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // The token must never appear in output.
    assert!(
        !stdout.contains("secret-token-value"),
        "verbose output must not print the token: {stdout}"
    );
    assert!(
        !stderr.contains("secret-token-value"),
        "verbose stderr must not print the token: {stderr}"
    );
}
