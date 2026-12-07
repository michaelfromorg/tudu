//! CLI-level tests for file discovery.
//!
//! They run the real binary against throwaway trees, so they cover what a user
//! sees: which files a scan reports, how `.tudu.yaml` changes that, and which
//! exit code a broken configuration produces.

mod support;

use assert_cmd::Command;
use support::{TempTree, json_file_names, json_records};

/// A configuration with no providers, so no scan can reach a tracker.
const NO_PROVIDERS: &str = "mode: validate\noutput:\n  format: standard\n";

fn tudu() -> Command {
    let mut cmd = Command::cargo_bin("tudu").expect("the binary is built");
    cmd.arg("scan");
    cmd
}

struct Run {
    stdout: String,
    stderr: String,
    success: bool,
}

fn scan(tree: &TempTree, extra: &[&str]) -> Run {
    let mut command = tudu();
    command.arg(tree.path());
    command.args(extra);
    let output = command.output().expect("the binary runs");
    Run {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        success: output.status.success(),
    }
}

fn scan_json(tree: &TempTree, extra: &[&str]) -> Run {
    let mut args = vec!["--format", "json"];
    args.extend_from_slice(extra);
    scan(tree, &args)
}

fn sorted(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names
}

/// VAL-SCAN-001, VAL-SCAN-002
#[test]
fn a_scan_reports_non_ignored_files_and_honours_gitignore() {
    let tree = TempTree::new("cli-gitignore");
    tree.write(".tudu.yaml", NO_PROVIDERS);
    tree.write(".gitignore", "build/\nsecret.rs\n*.min.js\n");
    tree.write("src/lib.rs", "// TODO(TASK-1): kept\n");
    tree.write("src/deep/nested/mod.rs", "\n// TODO(TASK-2): kept\n");
    tree.write("secret.rs", "// TODO: ignored by name\n");
    tree.write("build/out.rs", "// TODO: ignored by directory\n");
    tree.write("web/app.min.js", "// TODO: ignored by glob\n");

    let run = scan_json(&tree, &[]);
    assert!(run.success, "stderr: {}", run.stderr);
    assert_eq!(sorted(json_file_names(&run.stdout)), ["lib.rs", "mod.rs"]);

    let records = json_records(&run.stdout);
    let nested = records
        .iter()
        .find(|record| {
            record["filename"]
                .as_str()
                .or_else(|| record["file"].as_str())
                .unwrap_or("")
                .ends_with("mod.rs")
        })
        .expect("the nested file is reported");
    assert_eq!(nested["line"], 2);
    assert_eq!(nested["reference"]["id"], "TASK-2");
}

/// VAL-SCAN-003
#[test]
fn a_scan_honours_tuduignore() {
    let tree = TempTree::new("cli-tuduignore");
    tree.write(".tudu.yaml", NO_PROVIDERS);
    tree.write(".tuduignore", "generated/\nscratch.rs\n*.bak.py\n");
    tree.write("app.rs", "// TODO(TASK-1): kept\n");
    tree.write("generated/api.rs", "// TODO: ignored directory\n");
    tree.write("deep/scratch.rs", "// TODO: ignored name\n");
    tree.write("deep/old.bak.py", "# TODO: ignored glob\n");
    tree.write("deep/service.py", "# TODO(TASK-2): kept\n");

    let run = scan_json(&tree, &[]);
    assert!(run.success, "stderr: {}", run.stderr);
    assert_eq!(
        sorted(json_file_names(&run.stdout)),
        ["app.rs", "service.py"]
    );
}

/// VAL-SCAN-004
#[test]
fn configured_ignore_globs_are_read_from_the_scanned_directory() {
    let tree = TempTree::new("cli-config-ignore");
    tree.write(
        ".tudu.yaml",
        "scan:\n  ignore:\n    - vendor/**\n    - \"**/*.generated.rs\"\n    - fixtures/ignored.*\n",
    );
    tree.write("src/lib.rs", "// TODO(TASK-1): kept\n");
    tree.write("vendor/dep/lib.rs", "// TODO: ignored\n");
    tree.write("src/api.generated.rs", "// TODO: ignored\n");
    tree.write("fixtures/ignored.py", "# TODO: ignored\n");
    tree.write("fixtures/kept.py", "# TODO(TASK-2): kept\n");

    let run = scan_json(&tree, &[]);
    assert!(run.success, "stderr: {}", run.stderr);
    assert_eq!(sorted(json_file_names(&run.stdout)), ["kept.py", "lib.rs"]);
}

/// VAL-SCAN-004
#[test]
fn an_invalid_configuration_fails_with_a_diagnostic() {
    let tree = TempTree::new("cli-bad-config");
    tree.write("app.rs", "// TODO(TASK-1): kept\n");
    tree.write(".tudu.yaml", "scan:\n  ignore:\n    - \"src/{a,b\"\n");

    let run = scan(&tree, &[]);
    assert!(!run.success, "stdout: {}", run.stdout);
    assert!(run.stderr.contains("invalid"), "stderr: {}", run.stderr);

    let broken_yaml = TempTree::new("cli-bad-yaml");
    broken_yaml.write("app.rs", "// TODO(TASK-1): kept\n");
    broken_yaml.write(".tudu.yaml", "scan:\n  ignore: [unclosed\n");

    let run = scan(&broken_yaml, &[]);
    assert!(!run.success, "stdout: {}", run.stdout);
    assert!(
        run.stderr.contains("configuration"),
        "stderr: {}",
        run.stderr
    );
}

/// VAL-SCAN-005
#[test]
fn a_configured_include_allowlist_restricts_the_scan() {
    let tree = TempTree::new("cli-config-include");
    tree.write(
        ".tudu.yaml",
        "scan:\n  include:\n    - src/**\n    - \"*.md\"\n",
    );
    tree.write(".gitignore", "src/secret.rs\n");
    tree.write("src/lib.rs", "// TODO(TASK-1): allowlisted\n");
    tree.write("src/secret.rs", "// TODO: ignored and allowlisted\n");
    tree.write("notes.md", "<!-- TODO(TASK-2): allowlisted -->\n");
    tree.write("tests/cli.rs", "// TODO: not allowlisted\n");

    let run = scan_json(&tree, &[]);
    assert!(run.success, "stderr: {}", run.stderr);
    assert_eq!(sorted(json_file_names(&run.stdout)), ["lib.rs", "notes.md"]);
}

/// VAL-SCAN-017
#[test]
fn the_configured_case_policy_decides_which_extensions_are_scanned() {
    let tree = TempTree::new("cli-case-extensions");
    tree.write("lower.rs", "// TODO(TASK-1): always scanned\n");
    tree.write("upper.RS", "// TODO(TASK-2): case-insensitive only\n");
    tree.write("sensitive.yaml", "scan:\n  match_case_insensitive: false\n");
    tree.write(
        "insensitive.yaml",
        "scan:\n  match_case_insensitive: true\n",
    );

    let strict = scan_json(
        &tree,
        &["--config", tree.join("sensitive.yaml").to_str().unwrap()],
    );
    assert!(strict.success, "stderr: {}", strict.stderr);
    assert_eq!(json_file_names(&strict.stdout), ["lower.rs"]);

    let relaxed = scan_json(
        &tree,
        &["--config", tree.join("insensitive.yaml").to_str().unwrap()],
    );
    assert!(relaxed.success, "stderr: {}", relaxed.stderr);
    assert_eq!(
        sorted(json_file_names(&relaxed.stdout)),
        ["lower.rs", "upper.RS"]
    );
}

/// VAL-SCAN-032
#[test]
fn the_configured_case_policy_decides_which_markers_are_reported() {
    let tree = TempTree::new("cli-case-markers");
    tree.write(
        "app.rs",
        "// TODO(TASK-1): upper\n// todo(TASK-2): lower\n/* FixMe: mixed */\n<x>\n",
    );
    tree.write("page.html", "<!-- todo: lower in markup -->\n");
    tree.write("sensitive.yaml", "scan:\n  match_case_insensitive: false\n");
    tree.write(
        "insensitive.yaml",
        "scan:\n  match_case_insensitive: true\n",
    );

    let strict = scan_json(
        &tree,
        &["--config", tree.join("sensitive.yaml").to_str().unwrap()],
    );
    assert!(strict.success, "stderr: {}", strict.stderr);
    let records = json_records(&strict.stdout);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["line"], 1);

    let relaxed = scan_json(
        &tree,
        &["--config", tree.join("insensitive.yaml").to_str().unwrap()],
    );
    assert!(relaxed.success, "stderr: {}", relaxed.stderr);
    let records = json_records(&relaxed.stdout);
    assert_eq!(records.len(), 4, "{records:?}");
    assert_eq!(
        sorted(json_file_names(&relaxed.stdout)),
        ["app.rs", "app.rs", "app.rs", "page.html"]
    );
}

/// VAL-SCAN-018, VAL-SCAN-019
#[test]
fn recognized_names_are_scanned_and_unknown_types_are_skipped() {
    let tree = TempTree::new("cli-file-types");
    tree.write(".tudu.yaml", NO_PROVIDERS);
    tree.write("app.rs", "// TODO(TASK-1): supported\n");
    tree.write("Makefile", "# TODO(TASK-2): recognized name\nall:\n");
    tree.write(
        "Dockerfile",
        "FROM scratch\n# TODO(TASK-3): recognized name\n",
    );
    tree.write("NOTES", "TODO: arbitrary extensionless file\n");
    tree.write("data.unknownext", "// TODO: unsupported extension\n");

    let run = scan_json(&tree, &[]);
    assert!(run.success, "stderr: {}", run.stderr);
    assert_eq!(
        sorted(json_file_names(&run.stdout)),
        ["Dockerfile", "Makefile", "app.rs"]
    );
}

/// VAL-SCAN-020, VAL-SCAN-021
#[test]
fn empty_and_binary_files_keep_the_scan_successful() {
    let tree = TempTree::new("cli-binary");
    tree.write(".tudu.yaml", NO_PROVIDERS);
    tree.write("control.rs", "// TODO(TASK-1): the text control\n");
    tree.write("empty.rs", "");
    tree.write("blank.rs", "\n\n");
    tree.write_bytes("payload.rs", b"// TODO: never reported\n\x00\x01\x00\n");
    tree.write_bytes("latin1.rs", b"// TODO: never reported\n// caf\xe9\n");

    let run = scan_json(&tree, &[]);
    assert!(run.success, "stderr: {}", run.stderr);
    assert_eq!(json_file_names(&run.stdout), ["control.rs"]);
    assert!(!run.stdout.contains("payload.rs"), "stdout: {}", run.stdout);
}

/// VAL-SCAN-030
#[test]
fn tracked_and_untracked_markers_are_classified_in_the_output() {
    let tree = TempTree::new("cli-classification");
    tree.write(".tudu.yaml", NO_PROVIDERS);
    tree.write(
        "app.rs",
        concat!(
            "// TODO: plain\n",
            "// FIXME: plain\n",
            "// TODO(alice): a person\n",
            "// TODO(TASK-1): tracked\n",
            "// TODO TASK-2: legacy\n",
        ),
    );

    let run = scan_json(&tree, &[]);
    assert!(run.success, "stderr: {}", run.stderr);
    let records = json_records(&run.stdout);
    assert_eq!(records.len(), 5);

    let kinds: Vec<&str> = records
        .iter()
        .map(|record| record["reference"]["kind"].as_str().expect("a kind"))
        .collect();
    assert_eq!(
        kinds,
        ["untracked", "untracked", "untracked", "tracked", "tracked"]
    );
    assert_eq!(records[3]["reference"]["id"], "TASK-1");
    assert_eq!(records[0]["marker"], "todo");
    assert_eq!(records[1]["marker"], "fixme");

    // The legacy `TODO TASK-2:` form (no parentheses) is tracked too.
    assert_eq!(records[4]["line"], 5);
    assert_eq!(records[4]["reference"]["id"], "TASK-2");
    assert!(
        records[4]["content"]
            .as_str()
            .expect("content")
            .contains("TODO TASK-2:"),
        "{records:?}"
    );
}

/// VAL-SCAN-035
#[test]
fn standard_and_json_output_describe_the_same_todos() {
    let tree = TempTree::new("cli-formats");
    tree.write(".tudu.yaml", NO_PROVIDERS);
    tree.write("app.rs", "// TODO(TASK-1): tracked\n// FIXME: untracked\n");
    tree.write("service.py", "# TODO(TASK-2, labels=api): tracked\n");

    let json = scan_json(&tree, &[]);
    let standard = scan(&tree, &["--verbose"]);
    assert!(json.success && standard.success, "{}", standard.stderr);

    let records = json_records(&json.stdout);
    assert_eq!(records.len(), 3);
    assert!(
        standard.stdout.contains("Total: 3 TODOs across 2 file(s)"),
        "stdout: {}",
        standard.stdout
    );

    for record in &records {
        let line = record["line"].as_u64().expect("a line number");
        let content = record["content"].as_str().expect("content");
        assert!(
            standard.stdout.contains(&format!("Line {line}: {content}")),
            "standard output is missing {content:?}:\n{}",
            standard.stdout
        );

        let expected = match record["reference"]["kind"].as_str() {
            Some("tracked") => format!(
                "Tracking issue {}",
                record["reference"]["id"].as_str().expect("an id")
            ),
            _ => "Not synced".to_string(),
        };
        assert!(
            standard.stdout.contains(&expected),
            "standard output is missing {expected:?}"
        );
    }
}

/// VAL-SCAN-036
#[test]
fn naming_a_single_file_reports_only_that_file() {
    let tree = TempTree::new("cli-single-file");
    tree.write(".tudu.yaml", NO_PROVIDERS);
    tree.write("app.rs", "// TODO(TASK-1): the requested file\n");
    tree.write("sibling.rs", "// TODO(TASK-2): an unrelated sibling\n");

    let output = tudu()
        .arg(tree.join("app.rs"))
        .args(["--format", "json"])
        .output()
        .expect("the binary runs");
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(json_file_names(&stdout), ["app.rs"]);
    assert!(!stdout.contains("sibling.rs"), "stdout: {stdout}");
}

/// VAL-SCAN-036
#[test]
fn naming_a_binary_file_succeeds_with_no_records() {
    let tree = TempTree::new("cli-single-binary");
    tree.write(".tudu.yaml", NO_PROVIDERS);
    tree.write_bytes("payload.rs", b"// TODO: never reported\n\x00\x00\n");

    let output = tudu()
        .arg(tree.join("payload.rs"))
        .args(["--format", "json"])
        .output()
        .expect("the binary runs");

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "[]",
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// VAL-SCAN-001
#[test]
fn a_missing_path_exits_non_zero_with_a_clear_error() {
    let tree = TempTree::new("cli-missing");
    tree.write("app.rs", "// TODO(TASK-1): present\n");

    let output = tudu()
        .arg(tree.join("does-not-exist"))
        .output()
        .expect("the binary runs");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("does-not-exist"), "stderr: {stderr}");
    assert!(stderr.contains("does not exist"), "stderr: {stderr}");
    assert!(
        String::from_utf8_lossy(&output.stdout).is_empty(),
        "nothing is printed on stdout"
    );
}

/// `scan` flags an attribute value that sync could never send, so CI catches
/// it before a sync run does.
#[test]
fn scan_reports_an_invalid_due_date_as_malformed() {
    let tree = TempTree::new("scan-bad-due");
    tree.write(".tudu.yaml", NO_PROVIDERS);
    tree.write("lib.rs", "// TODO(TASK-5, due=2025-13-40): bad date\n");

    let run = scan(&tree, &[]);

    assert!(!run.success);
    assert!(
        run.stdout
            .contains("attribute 'due=2025-13-40' is invalid; expected a date as YYYY-MM-DD"),
        "stdout: {}\nstderr: {}",
        run.stdout,
        run.stderr
    );
}
