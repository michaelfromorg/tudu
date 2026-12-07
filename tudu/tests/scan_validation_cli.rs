//! CLI integration tests for provider-backed scan validation.
//!
//! These run the real `tudu scan` binary against a throwaway tree whose
//! `.tudu.yaml` wires a Linear provider at an in-process wiremock server.
//! They cover the scan-command validation assertions:
//!
//! - VAL-SCANCMD-024: a tracked TODO whose issue is unknown exits non-zero
//!   and surfaces an "Issue doesn't exist" entry.
//! - VAL-SCANCMD-025: a tracked TODO whose issue is closed exits non-zero
//!   and surfaces an "Issue closed" entry.
//! - VAL-SCANCMD-075: a provider HTTP failure surfaces as a "Provider error"
//!   entry (non-zero exit) and never panics.

mod support;

use assert_cmd::Command;
use support::TempTree;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::{body_partial_json, method, path};

/// A Linear issue GraphQL response body with the given state type.
fn linear_issue_body(identifier: &str, state_type: &str) -> serde_json::Value {
    serde_json::json!({
        "data": {
            "issue": {
                "id": "uuid-1234",
                "identifier": identifier,
                "title": "Issue title",
                "url": format!("https://linear.app/issue/{identifier}"),
                "state": { "id": "state-1", "name": "State", "type": state_type },
                "assignee": { "id": "user-uuid", "name": "Alice" },
                "labels": { "nodes": [ { "id": "l1", "name": "bug" } ] },
                "team": { "id": "team-uuid", "key": "ENG" }
            }
        }
    })
}

/// The "issue not found" GraphQL response (null `issue`, no errors).
fn linear_not_found_body() -> serde_json::Value {
    serde_json::json!({ "data": { "issue": null }, "errors": [] })
}

/// Writes a `.tudu.yaml` that wires a Linear provider at `graphql_url`.
fn write_linear_config(tree: &TempTree, graphql_url: &str) {
    tree.write(
        ".tudu.yaml",
        &format!("linear:\n  token: lin-secret\n  team: ENG\n  base_url: {graphql_url}\n"),
    );
}

fn tudu_scan(tree: &TempTree) -> (String, String, bool) {
    let mut command = Command::cargo_bin("tudu").expect("the binary is built");
    command.args(["scan", "--format", "json"]);
    command.arg(tree.path());
    let output = command.output().expect("the binary runs");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.success(),
    )
}

/// VAL-SCANCMD-024: an unknown tracked issue exits non-zero and surfaces an
/// "Issue doesn't exist" entry.
#[tokio::test]
async fn scan_exits_non_zero_on_unknown_tracked_issue() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(serde_json::json!({
            "variables": { "id": "LIN-404" }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(linear_not_found_body()))
        .mount(&server)
        .await;

    let tree = TempTree::new("cli-unknown-issue");
    write_linear_config(&tree, &format!("{}/graphql", server.uri()));
    tree.write("app.rs", "// TODO(lin:LIN-404): tracked but unknown\n");

    let (stdout, stderr, success) = tudu_scan(&tree);
    assert!(
        !success,
        "expected non-zero exit; stdout: {stdout}\nstderr: {stderr}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is valid JSON");
    let records = parsed.as_array().expect("JSON output is an array");
    let validation = records
        .iter()
        .find(|record| record["type"] == "Issue doesn't exist")
        .expect("an 'Issue doesn't exist' validation entry is present");
    assert_eq!(validation["metadata"]["ref"], "lin:LIN-404");
    assert!(
        validation["filename"]
            .as_str()
            .unwrap_or("")
            .ends_with("app.rs"),
        "filename: {}",
        validation["filename"]
    );
    assert_eq!(validation["line"], 1);
}

/// VAL-SCANCMD-025: a closed tracked issue exits non-zero and surfaces an
/// "Issue closed" entry.
#[tokio::test]
async fn scan_exits_non_zero_on_closed_tracked_issue() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(serde_json::json!({
            "variables": { "id": "LIN-100" }
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(linear_issue_body("LIN-100", "completed")),
        )
        .mount(&server)
        .await;

    let tree = TempTree::new("cli-closed-issue");
    write_linear_config(&tree, &format!("{}/graphql", server.uri()));
    tree.write("app.rs", "// TODO(lin:LIN-100): tracked but closed\n");

    let (stdout, stderr, success) = tudu_scan(&tree);
    assert!(
        !success,
        "expected non-zero exit; stdout: {stdout}\nstderr: {stderr}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is valid JSON");
    let records = parsed.as_array().expect("JSON output is an array");
    let validation = records
        .iter()
        .find(|record| record["type"] == "Issue closed")
        .expect("an 'Issue closed' validation entry is present");
    assert_eq!(validation["metadata"]["ref"], "lin:LIN-100");
    assert!(
        validation["filename"]
            .as_str()
            .unwrap_or("")
            .ends_with("app.rs"),
        "filename: {}",
        validation["filename"]
    );
}

/// VAL-SCANCMD-025: an open tracked issue does NOT produce a validation entry
/// and the scan succeeds.
#[tokio::test]
async fn scan_succeeds_on_open_tracked_issue() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(linear_issue_body("LIN-200", "started")),
        )
        .mount(&server)
        .await;

    let tree = TempTree::new("cli-open-issue");
    write_linear_config(&tree, &format!("{}/graphql", server.uri()));
    tree.write("app.rs", "// TODO(lin:LIN-200): tracked and open\n");

    let (stdout, stderr, success) = tudu_scan(&tree);
    assert!(
        success,
        "expected zero exit; stdout: {stdout}\nstderr: {stderr}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is valid JSON");
    let records = parsed.as_array().expect("JSON output is an array");
    assert!(
        !records.iter().any(|record| record["type"] == "Issue closed"
            || record["type"] == "Issue doesn't exist"
            || record["type"] == "Provider error"),
        "no validation entries expected for an open issue; got: {records:?}"
    );
}

/// VAL-SCANCMD-075: a provider HTTP failure surfaces as a "Provider error"
/// entry (non-zero exit) and does not panic.
#[tokio::test]
async fn scan_surfaces_provider_http_failure_as_error_without_panic() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(500).insert_header("Retry-After", "0"))
        .mount(&server)
        .await;

    let tree = TempTree::new("cli-provider-500");
    write_linear_config(&tree, &format!("{}/graphql", server.uri()));
    tree.write("app.rs", "// TODO(lin:LIN-500): provider failure\n");

    let (stdout, stderr, success) = tudu_scan(&tree);
    assert!(
        !success,
        "expected non-zero exit; stdout: {stdout}\nstderr: {stderr}"
    );
    // No panic / backtrace in stderr.
    assert!(
        !stderr.contains("panic") && !stderr.contains("RUST_BACKTRACE"),
        "no panic expected; stderr: {stderr}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is valid JSON");
    let records = parsed.as_array().expect("JSON output is an array");
    let validation = records
        .iter()
        .find(|record| record["type"] == "Provider error")
        .expect("a 'Provider error' validation entry is present");
    assert_eq!(validation["metadata"]["ref"], "lin:LIN-500");
}

/// VAL-SCANCMD-075: an unreachable provider host surfaces as a "Provider
/// error" entry (non-zero exit) and does not panic.
#[test]
fn scan_surfaces_unreachable_provider_as_error_without_panic() {
    let tree = TempTree::new("cli-provider-unreachable");
    // Point the provider at a port nothing is listening on.
    write_linear_config(&tree, "http://127.0.0.1:1/graphql");
    tree.write("app.rs", "// TODO(lin:LIN-1): unreachable provider\n");

    let (stdout, stderr, success) = tudu_scan(&tree);
    assert!(
        !success,
        "expected non-zero exit; stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stderr.contains("panic"),
        "no panic expected; stderr: {stderr}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("stdout is valid JSON");
    let records = parsed.as_array().expect("JSON output is an array");
    assert!(
        records
            .iter()
            .any(|record| record["type"] == "Provider error"),
        "a 'Provider error' validation entry is present; got: {records:?}"
    );
}

/// VAL-SCANCMD-026 (regression guard): with no providers configured, a
/// tracked TODO is listed but not validated, and the scan succeeds.
#[test]
fn scan_with_no_providers_does_not_validate_tracked_todos() {
    let tree = TempTree::new("cli-no-providers-tracked");
    tree.write(
        ".tudu.yaml",
        "mode: validate\noutput:\n  format: standard\n",
    );
    tree.write("app.rs", "// TODO(lin:LIN-1): tracked but no provider\n");

    let mut command = Command::cargo_bin("tudu").expect("the binary is built");
    command.args(["scan", "--format", "json"]);
    command.arg(tree.path());
    let output = command.output().expect("the binary runs");
    assert!(
        output.status.success(),
        "expected zero exit with no providers; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    let records = parsed.as_array().expect("array");
    assert!(
        !records
            .iter()
            .any(|record| record["type"] == "Provider error"
                || record["type"] == "Issue doesn't exist"
                || record["type"] == "Issue closed"),
        "no validation entries expected without providers; got: {records:?}"
    );
    assert!(
        records
            .iter()
            .any(|record| record["reference"]["kind"] == "tracked"),
        "the tracked TODO is still listed"
    );
}
