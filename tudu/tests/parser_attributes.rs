//! Attribute parsing and malformed-TODO reporting, seen through the CLI.
//!
//! The unit tests in `src/parser/attributes.rs` pin the attribute grammar; these
//! tests pin what a user gets out of a scan: the parsed values that reach the
//! report, and the error format the PRD documents for a TODO that cannot be
//! read.
//!
//! The command is still `tudu <PATH>`; `m1-scan-command` turns it into
//! `tudu scan <PATH>` and only [`scan`] has to change.

mod support;

use assert_cmd::Command;
use serde_json::Value;
use support::{TempTree, json_records};

/// A configuration with no providers, so no scan can reach a tracker.
const NO_PROVIDERS: &str = "mode: validate\noutput:\n  format: standard\n";

/// The stdout of a scan over `tree`.
fn scan(tree: &TempTree, extra: &[&str]) -> String {
    let output = Command::cargo_bin("tudu")
        .expect("the binary is built")
        .arg(tree.path())
        .args(extra)
        .output()
        .expect("the binary runs");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A tree holding a single source file with `contents`.
fn tree_with(label: &str, name: &str, contents: &str) -> TempTree {
    let tree = TempTree::new(label);
    tree.write(".tudu.yaml", NO_PROVIDERS);
    tree.write(name, contents);
    tree
}

/// The attributes of every TODO in the JSON report, in scan order.
fn attributes(stdout: &str) -> Vec<Value> {
    json_records(stdout)
        .into_iter()
        .map(|record| record["attributes"].clone())
        .collect()
}

/// VAL-PARSE-070, VAL-PARSE-080, VAL-PARSE-090, VAL-PARSE-100, VAL-PARSE-110:
/// every attribute form survives the trip through the scanner.
#[test]
fn every_attribute_form_reaches_the_report() {
    let tree = tree_with(
        "attributes",
        "src/lib.rs",
        concat!(
            "// TODO(TASK-1, bidir, close_on_delete): flags\n",
            "// TODO(TASK-2, assignee=@alice, due=2025-09-01): text\n",
            "// TODO(TASK-3, labels=urgent,backend): list\n",
            "// TODO(TASK-4, status=\"In Progress\", section=\"a,b,c\"): quoted\n",
            "// TODO(TASK-5, prop.priority=high, prop.estimated.hours=8): props\n",
        ),
    );

    let attributes = attributes(&scan(&tree, &["--format", "json"]));
    assert_eq!(attributes[0]["bidir"], true);
    assert_eq!(attributes[0]["close_on_delete"], true);
    assert_eq!(attributes[1]["assignee"], "@alice");
    assert_eq!(attributes[1]["due"], "2025-09-01");
    assert_eq!(
        attributes[2]["labels"],
        serde_json::json!(["urgent", "backend"])
    );
    assert_eq!(attributes[3]["status"], "In Progress");
    assert_eq!(attributes[3]["section"], "a,b,c");
    assert_eq!(attributes[4]["prop.priority"], "high");
    assert_eq!(attributes[4]["prop.estimated.hours"], "8");
}

/// VAL-PARSE-092: a single label is a one-element list, like any other label
/// set.
#[test]
fn single_labels_are_still_a_list() {
    let tree = tree_with(
        "single-label",
        "src/lib.rs",
        "// TODO(TASK-701, labels=performance): single label\n",
    );

    let attributes = attributes(&scan(&tree, &["--format", "json"]));
    assert_eq!(attributes[0]["labels"], serde_json::json!(["performance"]));
}

/// VAL-PARSE-174: commas without spaces separate attributes too.
#[test]
fn attributes_separated_by_bare_commas_are_split() {
    let tree = tree_with(
        "bare-commas",
        "src/lib.rs",
        "// TODO(TASK-100,bidir,labels=urgent): no spaces after commas\n",
    );

    let attributes = attributes(&scan(&tree, &["--format", "json"]));
    assert_eq!(attributes[0]["bidir"], true);
    assert_eq!(attributes[0]["labels"], serde_json::json!(["urgent"]));
}

/// VAL-PARSE-140, VAL-PARSE-141, VAL-PARSE-142: several markers on one line are
/// reported as several TODOs.
#[test]
fn several_todos_on_one_line_are_reported_separately() {
    let tree = tree_with(
        "same-line",
        "src/lib.rs",
        "// TODO(TASK-1): first // FIXME(BUG-2): second // TODO: third\n",
    );

    let records = json_records(&scan(&tree, &["--format", "json"]));
    let references: Vec<&Value> = records.iter().map(|record| &record["reference"]).collect();
    assert_eq!(references.len(), 3, "{records:?}");
    assert_eq!(references[0]["id"], "TASK-1");
    assert_eq!(references[1]["id"], "BUG-2");
    assert_eq!(references[2]["kind"], "untracked");
    assert!(records.iter().all(|record| record["line"] == 1));
}

/// VAL-PARSE-129: the standard report names the file, line, comment and what is
/// wrong with it.
#[test]
fn a_malformed_todo_is_reported_in_the_standard_format() {
    let tree = tree_with(
        "malformed",
        "src/main.ts",
        "const x = 1;\n// TODO(): missing ref\n",
    );

    let stdout = scan(&tree, &[]);
    let expected = format!(
        "ERROR: Malformed TODO\n{}:2: // TODO(): missing ref: missing ref; expected TODO(<ref>):\n",
        tree.join("src/main.ts").display()
    );
    assert!(stdout.contains(&expected), "{stdout}");
}

/// VAL-PARSE-129: the JSON report uses the record shape from the PRD.
#[test]
fn a_malformed_todo_is_reported_in_json() {
    let tree = tree_with(
        "malformed-json",
        "src/main.ts",
        "// TODO(TASK-1, assignee=): missing value\n",
    );

    let records = json_records(&scan(&tree, &["--format", "json"]));
    let problem = &records[0];
    assert_eq!(problem["type"], "Malformed TODO");
    assert_eq!(problem["line"], 1);
    assert!(
        problem["filename"]
            .as_str()
            .expect("filename is a string")
            .ends_with("src/main.ts"),
        "{problem}"
    );
    assert_eq!(
        problem["message"],
        "attribute 'assignee=' has no value; expected assignee=<value>"
    );
}

/// A scan of well-formed TODOs reports no errors at all.
#[test]
fn well_formed_todos_produce_no_errors() {
    let tree = tree_with(
        "clean",
        "src/lib.rs",
        concat!(
            "// TODO(TASK-1, bidir, labels=a,b): fine\n",
            "// TODO(not-an-id): untracked, not malformed\n",
            "// TODO(alice): untracked, not malformed\n",
            "// TODO: plain\n",
        ),
    );

    let stdout = scan(&tree, &[]);
    assert!(!stdout.contains("ERROR"), "{stdout}");
}
