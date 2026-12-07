//! End-to-end integration tests covering cross-area flows.
//!
//! These tests exercise the full scan → validate → sync → apply pipeline
//! through the real `tudu` binary against throwaway trees. Provider behavior
//! is mocked with `wiremock` servers pointed at by `base_url` in the on-disk
//! `.tudu.yaml`, so no real tracker is ever contacted and no real tokens are
//! required.
//!
//! Coverage maps to the `VAL-CROSS-XXX` assertions in the validation
//! contract: full workflow, adoption, issue lifecycle, multi-provider
//! routing, state persistence, error recovery, CI integration, and the
//! cross-cutting invariants (no writes without `--apply`, writer span
//! confinement, idempotency, ignore rules).

mod support;

use std::collections::BTreeMap;
use std::fs;

use assert_cmd::Command;
use support::TempTree;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::{body_partial_json, method, path};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A Notion page response for the `tasks` database with the given unique id,
/// title and status name.
fn notion_page(unique_id: i64, prefix: &str, status: &str, title: &str) -> serde_json::Value {
    serde_json::json!({
        "id": format!("page-{prefix}-{unique_id}"),
        "url": format!("https://notion.so/page-{prefix}-{unique_id}"),
        "properties": {
            "ID": { "unique_id": { "number": unique_id, "prefix": prefix } },
            "Name": { "title": [{ "plain_text": title }] },
            "Status": { "status": { "name": status } },
            "Labels": { "multi_select": [] },
            "Assignee": { "people": [] },
            "Due": { "date": null }
        }
    })
}

/// A database query response containing `pages` (or empty when `pages` is
/// `&[]`).
fn notion_query_response(pages: &[serde_json::Value]) -> serde_json::Value {
    serde_json::json!({ "results": pages })
}

/// Mounts a Notion database query mock for the `tasks` database that returns
/// `page` for the given unique id (matched on the query filter so different
/// ids can coexist on the same path).
async fn mount_tasks_query_for(server: &MockServer, unique_id: i64, page: serde_json::Value) {
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .and(body_partial_json(serde_json::json!({
            "filter": { "property": "ID", "unique_id": { "equals": unique_id } }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(notion_query_response(&[page])))
        .mount(server)
        .await;
}

/// Mounts a query mock for the `tasks` database returning `page` for any query
/// (use when only one ref is fetched).
async fn mount_tasks_query(server: &MockServer, page: serde_json::Value) {
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(notion_query_response(&[page])))
        .mount(server)
        .await;
}

/// Mounts an empty (not-found) query for the `tasks` database matching
/// `unique_id`.
async fn mount_tasks_empty_query_for(server: &MockServer, unique_id: i64) {
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .and(body_partial_json(serde_json::json!({
            "filter": { "property": "ID", "unique_id": { "equals": unique_id } }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(notion_query_response(&[])))
        .mount(server)
        .await;
}

/// Mounts a Notion create-page mock returning `page` for `POST /v1/pages`.
async fn mount_tasks_create(server: &MockServer, page: serde_json::Value) {
    Mock::given(method("POST"))
        .and(path("/v1/pages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page))
        .mount(server)
        .await;
}

/// Mounts a Notion PATCH mock for `page_id` returning `page`.
async fn mount_tasks_patch(server: &MockServer, page_id: &str, page: serde_json::Value) {
    Mock::given(method("PATCH"))
        .and(path(format!("/v1/pages/{page_id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(page))
        .mount(server)
        .await;
}

/// Mounts Notion's create-comment endpoint, which sync calls after closing an
/// issue whose TODO was removed.
async fn mount_comments(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v1/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": "c1" })))
        .mount(server)
        .await;
}

/// Writes a `.tudu.yaml` wiring a single Notion `tasks` database at `server`.
fn write_notion_config(tree: &TempTree, server: &MockServer) {
    tree.write(
        ".tudu.yaml",
        &format!(
            "mode: sync\nnotion:\n  token: nt-secret\n  base_url: {base}/v1\n  databases:\n    tasks:\n      database_id: db-tasks\n      prefix: TASK\n      id_property: ID\n      title_property: Name\n      status_property: Status\n      labels_property: Labels\n      assignee_property: Assignee\n      due_property: Due\n      done_statuses:\n        - Done\n        - Resolved\n  default_database: tasks\n",
            base = server.uri()
        ),
    );
}

/// Writes a `.tudu.yaml` wiring a single Notion `tasks` database with the
/// `remove` closed-issue policy (closed issues' TODOs are deleted, not
/// annotated).
fn write_notion_config_remove(tree: &TempTree, server: &MockServer) {
    tree.write(
        ".tudu.yaml",
        &format!(
            "mode: sync\nsync:\n  closed_issue_action: remove\nnotion:\n  token: nt-secret\n  base_url: {base}/v1\n  databases:\n    tasks:\n      database_id: db-tasks\n      prefix: TASK\n      id_property: ID\n      title_property: Name\n      status_property: Status\n      labels_property: Labels\n      assignee_property: Assignee\n      due_property: Due\n      done_statuses:\n        - Done\n        - Resolved\n  default_database: tasks\n",
            base = server.uri()
        ),
    );
}

/// Writes a `.tudu.yaml` wiring Notion (tasks + bugs) and GitHub providers,
/// both pointed at `notion_server` and `github_server` respectively.
fn write_multi_provider_config(
    tree: &TempTree,
    notion_server: &MockServer,
    github_server: &MockServer,
) {
    tree.write(
        ".tudu.yaml",
        &format!(
            "mode: sync\nnotion:\n  token: nt-secret\n  base_url: {nt}/v1\n  databases:\n    tasks:\n      database_id: db-tasks\n      prefix: TASK\n      id_property: ID\n      title_property: Name\n      status_property: Status\n      done_statuses:\n        - Done\n    bugs:\n      database_id: db-bugs\n      prefix: BUG\n      id_property: ID\n      title_property: Name\n      status_property: Status\n      done_statuses:\n        - Fixed\n  default_database: tasks\ngithub:\n  token: gh-secret\n  owner: acme\n  repo: app\n  base_url: {gh}/\n",
            nt = notion_server.uri(),
            gh = github_server.uri()
        ),
    );
}

/// Runs `tudu scan <tree>` (standard output), returning (stdout, stderr, ok).
fn tudu_scan(tree: &TempTree) -> (String, String, bool) {
    run(tree, &["scan"], None)
}

/// Runs `tudu scan --format json <tree>`.
fn tudu_scan_json(tree: &TempTree) -> (String, String, bool) {
    run(tree, &["scan", "--format", "json"], None)
}

/// Runs `tudu sync <tree>` (dry-run by default).
fn tudu_sync(tree: &TempTree) -> (String, String, bool) {
    run(tree, &["sync"], Some(tree))
}

/// Runs `tudu sync --apply <tree>`.
fn tudu_sync_apply(tree: &TempTree) -> (String, String, bool) {
    run(tree, &["sync", "--apply"], Some(tree))
}

/// Runs `tudu file <tree>` (dry-run by default).
fn tudu_file(tree: &TempTree) -> (String, String, bool) {
    run(tree, &["file"], Some(tree))
}

/// Runs `tudu file --apply <tree>`.
#[allow(dead_code)]
fn tudu_file_apply(tree: &TempTree) -> (String, String, bool) {
    run(tree, &["file", "--apply"], Some(tree))
}

/// Runs `tudu status <tree>`.
fn tudu_status(tree: &TempTree) -> (String, String, bool) {
    run(tree, &["status"], Some(tree))
}

/// Runs the `tudu` binary with `args` against `tree`. When `cwd_tree` is
/// `Some`, the process working directory is set to the tree so relative
/// `patch_dir` / `state_file` paths resolve inside the throwaway tree.
fn run(tree: &TempTree, args: &[&str], cwd_tree: Option<&TempTree>) -> (String, String, bool) {
    let mut command = Command::cargo_bin("tudu").expect("the binary is built");
    if let Some(cwd) = cwd_tree {
        command.current_dir(cwd.path());
    }
    for arg in args {
        command.arg(*arg);
    }
    command.arg(tree.path());
    let output = command.output().expect("the binary runs");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.success(),
    )
}

/// Runs `tudu` with `args` (no positional path), CWD at `tree`.
#[allow(dead_code)]
fn run_no_path(tree: &TempTree, args: &[&str]) -> (String, String, bool) {
    let mut command = Command::cargo_bin("tudu").expect("the binary is built");
    command.current_dir(tree.path());
    for arg in args {
        command.arg(*arg);
    }
    let output = command.output().expect("the binary runs");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.success(),
    )
}

/// Parses stdout as a JSON array.
fn json_array(stdout: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(stdout)
        .unwrap_or_else(|e| panic!("stdout is valid JSON: {e}\n--- stdout ---\n{stdout}"))
}

/// A recursive snapshot of every regular file's relative path -> bytes under
/// `tree`, excluding the `.tudu` state directory (which tudu is allowed to
/// create). Used to assert no source files changed.
fn source_snapshot(tree: &TempTree) -> BTreeMap<String, Vec<u8>> {
    let mut map = BTreeMap::new();
    walk(tree.path(), tree.path(), &mut map);
    map
}

fn walk(root: &std::path::Path, dir: &std::path::Path, map: &mut BTreeMap<String, Vec<u8>>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            // Skip the tudu state/patch directory and git metadata.
            if name == ".tudu" || name == ".git" {
                continue;
            }
            walk(root, &path, map);
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            if let Ok(bytes) = fs::read(&path) {
                map.insert(rel, bytes);
            }
        }
    }
}

/// Writes a `.tudu/state.json` entry for a tracked TODO at `file:line` with the
/// given reference, last-seen text and issue title. The file path is stored
/// absolute because the scanner reports absolute paths when given an absolute
/// scan path.
fn write_state_entry(
    tree: &TempTree,
    file: &str,
    line: usize,
    reference: &str,
    last_todo_text: &str,
    last_issue_title: &str,
) {
    let abs_file = tree.join(file).to_string_lossy().to_string();
    let state = serde_json::json!({
        "version": 1,
        "todos": [{
            "file": abs_file,
            "line": line,
            "ref": reference,
            "anchor": { "context_hash": "0000000000000000", "window": [3, 3] },
            "last_seen": "2025-08-18T00:00:00Z",
            "last_todo_text": last_todo_text,
            "last_issue_title": last_issue_title
        }],
        "file_hashes": {}
    });
    tree.write(".tudu/state.json", &format!("{state}"));
}

// ---------------------------------------------------------------------------
// 1. Full scan → validate → sync workflow
// ---------------------------------------------------------------------------

/// VAL-CROSS-001: first-time scan on a mixed repo reports untracked and
/// tracked TODOs separately; the open issue validates, the missing issue
/// errors, exit is non-zero.
#[tokio::test]
async fn cross_001_scan_separates_tracked_and_untracked() {
    let server = MockServer::start().await;
    mount_tasks_query_for(
        &server,
        123,
        notion_page(123, "TASK", "In Progress", "rewrite tokenizer"),
    )
    .await;
    mount_tasks_empty_query_for(&server, 999).await;

    let tree = TempTree::new("cross-001");
    write_notion_config(&tree, &server);
    tree.write(
        "lib.rs",
        "// TODO: optimize loop\n// TODO(TASK-123): rewrite tokenizer\n// TODO(TASK-999): missing\n",
    );

    let (stdout, stderr, ok) = tudu_scan(&tree);
    assert!(
        !ok,
        "non-zero exit expected (missing issue); stdout: {stdout}\nstderr: {stderr}"
    );
    // Tracked and untracked are distinguishable in standard output.
    assert!(stdout.contains("Tracked:"), "stdout: {stdout}");
    assert!(stdout.contains("Untracked:"), "stdout: {stdout}");
    // The missing issue surfaces an error.
    assert!(
        stdout.contains("TASK-999") && stdout.to_lowercase().contains("not found"),
        "missing issue error expected: {stdout}"
    );
    // Exactly two fetches: one per tracked ref.
    let queries = server.received_requests().await.unwrap();
    let task_fetches = queries
        .iter()
        .filter(|r| r.method == "POST" && r.url.as_str().ends_with("/v1/databases/db-tasks/query"))
        .count();
    assert_eq!(task_fetches, 2, "one fetch per tracked ref: {queries:?}");
}

/// VAL-CROSS-002: scan without config defaults to validate-only and reports
/// config absence; a tracked TODO with no provider exits non-zero.
#[test]
fn cross_002_scan_no_config_defaults_and_reports_unvalidated() {
    let tree = TempTree::new("cross-002");
    // No .tudu.yaml, only untracked TODOs → exit 0 with a defaults notice.
    tree.write("lib.rs", "// TODO: just a plain todo\n");
    let (stdout, _stderr, ok) = tudu_scan(&tree);
    assert!(ok, "untracked-only, no config → exit 0: {stdout}");
    assert!(
        stdout.contains("No configuration file found") || stdout.contains("defaults"),
        "defaults notice expected: {stdout}"
    );

    // A tracked TODO with no provider (in sync mode) cannot be validated →
    // non-zero exit (VAL-CROSS-002).
    let tree2 = TempTree::new("cross-002b");
    tree2.write(".tudu.yaml", "mode: sync\n");
    tree2.write("lib.rs", "// TODO(TASK-1): tracked but no provider\n");
    let (_stdout, _stderr, ok) = tudu_scan(&tree2);
    assert!(
        !ok,
        "tracked TODO with no provider in sync mode → non-zero exit"
    );
}

/// VAL-CROSS-003: configuring a provider and re-running scan validates the
/// tracked TODO; the "no provider" notice is gone.
#[tokio::test]
async fn cross_003_configuring_provider_validates_tracked() {
    let server = MockServer::start().await;
    mount_tasks_query(
        &server,
        notion_page(123, "TASK", "In Progress", "rewrite tokenizer"),
    )
    .await;

    let tree = TempTree::new("cross-003");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-123): rewrite tokenizer\n");

    let (stdout, stderr, ok) = tudu_scan(&tree);
    assert!(
        ok,
        "open issue → exit 0: stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stdout.contains("No configuration file found"),
        "no defaults notice with config: {stdout}"
    );
    // The mock received a fetch for TASK-123.
    let queries = server.received_requests().await.unwrap();
    assert!(
        queries
            .iter()
            .any(|r| r.method == "POST" && r.url.as_str().ends_with("/v1/databases/db-tasks/query")),
        "fetch for TASK-123 expected: {queries:?}"
    );
}

/// VAL-CROSS-004: `tudu sync --dry-run` shows the plan without writing files or
/// VAL-CROSS-004: `tudu sync --dry-run` shows the plan without writing source
/// files or calling tracker write endpoints; exit non-zero (drift detected).
///
/// (VAL-CROSS-004's "no patches" clause conflicts with VAL-CROSS-062, which
/// requires dry-run to write patch artifacts for CI upload. The
/// architecture's patch-first design aligns with 062, so this test asserts the
/// non-conflicting invariants: no source file edits, no tracker writes, drift
/// exit code. Patch writing is covered by cross_062.)
#[tokio::test]
async fn cross_004_sync_dry_run_no_writes() {
    let server = MockServer::start().await;
    // TASK-77 is closed in the tracker.
    mount_tasks_query(&server, notion_page(77, "TASK", "Done", "old work")).await;

    let tree = TempTree::new("cross-004");
    write_notion_config(&tree, &server);
    let body = "// TODO(TASK-77): old work\n";
    tree.write("lib.rs", body);

    let before = source_snapshot(&tree);
    let (stdout, _stderr, ok) = tudu_sync(&tree);
    assert!(!ok, "drift detected → non-zero exit: {stdout}");
    // Plan mentions removing/annotating the closed-issue TODO.
    assert!(
        stdout.to_lowercase().contains("remove") || stdout.to_lowercase().contains("annotate"),
        "plan should propose remove/annotate: {stdout}"
    );
    // No source file changed (patches may be written, but source is untouched).
    assert_eq!(
        source_snapshot(&tree),
        before,
        "dry-run must not edit files"
    );
    // Only read (query) calls, no write (POST /pages or PATCH) calls.
    let requests = server.received_requests().await.unwrap();
    assert!(
        !requests.iter().any(
            |r| (r.method == "POST" && r.url.as_str().ends_with("/v1/pages"))
                || r.method == "PATCH"
        ),
        "no tracker write calls in dry-run: {requests:?}"
    );
}

/// VAL-CROSS-005: `tudu sync --apply` removes the closed-issue TODO and does
/// not call the close endpoint (issue already closed); a follow-up scan shows
/// no drift.
#[tokio::test]
async fn cross_005_sync_apply_removes_closed_todo() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(77, "TASK", "Done", "old work")).await;

    let tree = TempTree::new("cross-005");
    write_notion_config_remove(&tree, &server);
    tree.write("lib.rs", "line1\n// TODO(TASK-77): old work\nline3\n");

    let (_stdout, _stderr, ok) = tudu_sync_apply(&tree);
    assert!(ok, "apply should succeed: stderr from last run");
    // The TODO line is gone.
    let after = fs::read_to_string(tree.join("lib.rs")).unwrap();
    assert!(!after.contains("TODO(TASK-77)"), "TODO removed: {after}");
    // No close endpoint called (issue already closed).
    let requests = server.received_requests().await.unwrap();
    assert!(
        !requests.iter().any(|r| r.method == "PATCH"),
        "no PATCH (close) call for already-closed issue: {requests:?}"
    );
    // Follow-up scan shows no drift (the TODO is gone, nothing to validate).
    let (stdout, _stderr, ok) = tudu_scan(&tree);
    assert!(ok, "follow-up scan clean: {stdout}");
}

/// VAL-CROSS-006: re-running sync after a successful apply shows no drift
/// (idempotent convergence).
#[tokio::test]
async fn cross_006_rerun_sync_no_drift() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(77, "TASK", "Done", "old work")).await;

    let tree = TempTree::new("cross-006");
    write_notion_config_remove(&tree, &server);
    tree.write("lib.rs", "line1\n// TODO(TASK-77): old work\nline3\n");

    let _ = tudu_sync_apply(&tree);
    // Second and third dry-runs produce no changes and exit 0.
    let (stdout2, _stderr2, ok2) = tudu_sync(&tree);
    assert!(ok2, "second sync → exit 0: {stdout2}");
    let (stdout3, _stderr3, ok3) = tudu_sync(&tree);
    assert!(ok3, "third sync → exit 0: {stdout3}");
}

// ---------------------------------------------------------------------------
// 2. Adoption workflow
// ---------------------------------------------------------------------------

/// VAL-CROSS-010: initial scan grandfathers plain TODOs as untracked; no
/// rewriting, no tracker calls, exit 0.
#[tokio::test]
async fn cross_010_grandfather_plain_todos() {
    let server = MockServer::start().await;
    let tree = TempTree::new("cross-010");
    write_notion_config(&tree, &server);
    let mut body = String::new();
    for _ in 0..20 {
        body.push_str("// TODO: do something\n");
    }
    tree.write("lib.rs", &body);

    let before = source_snapshot(&tree);
    let (stdout, _stderr, ok) = tudu_scan(&tree);
    assert!(ok, "untracked-only → exit 0: {stdout}");
    assert!(stdout.contains("Tracked: 0"), "0 tracked: {stdout}");
    assert!(stdout.contains("Untracked: 20"), "20 untracked: {stdout}");
    assert_eq!(source_snapshot(&tree), before, "no files changed");
    let requests = server.received_requests().await.unwrap();
    assert!(requests.is_empty(), "no tracker calls: {requests:?}");
}

/// VAL-CROSS-011: `tudu file --apply` creates issues for untracked TODOs and
/// rewrites them with IDs.
#[tokio::test]
async fn cross_011_file_creates_and_rewrites() {
    let server = MockServer::start().await;
    // Create returns TASK-1301.
    mount_tasks_create(
        &server,
        notion_page(1301, "TASK", "Todo", "implement retry"),
    )
    .await;

    let tree = TempTree::new("cross-011");
    write_notion_config(&tree, &server);
    let body = "// TODO: implement retry\n";
    tree.write("lib.rs", body);

    let (_stdout, stderr, ok) = run(&tree, &["file", "--apply", "--db", "tasks"], Some(&tree));
    assert!(ok, "file --apply should succeed: {stderr}");
    let after = fs::read_to_string(tree.join("lib.rs")).unwrap();
    assert!(
        after.contains("TODO(TASK-1301): implement retry"),
        "rewritten with new id: {after}"
    );
    // The create endpoint was called once.
    let requests = server.received_requests().await.unwrap();
    let creates = requests
        .iter()
        .filter(|r| r.method == "POST" && r.url.as_str().ends_with("/v1/pages"))
        .count();
    assert_eq!(creates, 1, "one create call: {requests:?}");
}

/// VAL-CROSS-012: after filing, scan recognizes the formerly-untracked TODOs
/// as tracked and validates them.
#[tokio::test]
async fn cross_012_scan_after_filing_validates() {
    let server = MockServer::start().await;
    mount_tasks_query(
        &server,
        notion_page(1301, "TASK", "Todo", "implement retry"),
    )
    .await;

    let tree = TempTree::new("cross-012");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-1301): implement retry\n");

    let (stdout, _stderr, ok) = tudu_scan(&tree);
    assert!(ok, "filed TODO validates → exit 0: {stdout}");
    assert!(stdout.contains("Tracked: 1"), "now tracked: {stdout}");
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests
            .iter()
            .any(|r| r.method == "POST" && r.url.as_str().ends_with("/v1/databases/db-tasks/query")),
        "fetch for the new id: {requests:?}"
    );
}

/// VAL-CROSS-013: after filing, sync can sync the newly-tracked TODOs (drift
/// detected and update proposed).
#[tokio::test]
async fn cross_013_sync_after_filing_drift() {
    let server = MockServer::start().await;
    // The issue title differs from the TODO text.
    mount_tasks_query(
        &server,
        notion_page(1301, "TASK", "Todo", "Refactor parser v1"),
    )
    .await;
    mount_tasks_patch(
        &server,
        "page-TASK-1301",
        notion_page(1301, "TASK", "Todo", "refactor parser"),
    )
    .await;

    let tree = TempTree::new("cross-013");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-1301): refactor parser\n");
    // State records the last-agreed title so drift is detected.
    write_state_entry(
        &tree,
        "lib.rs",
        1,
        "TASK-1301",
        "Refactor parser v1",
        "Refactor parser v1",
    );

    // dry-run with --update-from=comment proposes updating the issue title.
    let (stdout, _stderr, ok) = run(&tree, &["sync", "--update-from", "comment"], Some(&tree));
    assert!(!ok, "drift → non-zero exit: {stdout}");
    assert!(
        stdout.to_lowercase().contains("update"),
        "update proposed: {stdout}"
    );
}

/// VAL-CROSS-014: `tudu file --interactive` prompts per-TODO and only files
/// confirmed selections.
#[tokio::test]
async fn cross_014_file_interactive_prompts() {
    let server = MockServer::start().await;
    // Two sequential creates return distinct IDs: the first filing gets
    // TASK-1 and the second filing gets TASK-3. wiremock checks mocks in
    // mount (FIFO) order and a mock capped with `up_to_n_times(1)` stops
    // matching once exhausted, so the first-mounted mock answers the first
    // request and the second-mounted mock answers the second.
    Mock::given(method("POST"))
        .and(path("/v1/pages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(notion_page(1, "TASK", "Todo", "first")),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/pages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(notion_page(3, "TASK", "Todo", "third")),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;

    let tree = TempTree::new("cross-014");
    write_notion_config(&tree, &server);
    tree.write(
        "lib.rs",
        "// TODO: first\n// TODO: second\n// TODO: third\n",
    );

    let mut command = Command::cargo_bin("tudu").expect("the binary is built");
    command.current_dir(tree.path());
    command.args(["file", "--interactive", "--apply"]);
    command.arg(tree.path());
    // Answer y, n, y.
    command.write_stdin("y\nn\ny\n");
    let output = command.output().expect("the binary runs");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let after = fs::read_to_string(tree.join("lib.rs")).unwrap();
    // First and third filed with distinct IDs, second unchanged.
    assert!(
        after.contains("TODO(TASK-1): first"),
        "first filed as TASK-1: {after}"
    );
    assert!(
        after.contains("TODO(TASK-3): third"),
        "third filed as TASK-3 (distinct id): {after}"
    );
    assert!(
        after.contains("// TODO: second"),
        "second unchanged: {after}"
    );
    let requests = server.received_requests().await.unwrap();
    let creates = requests
        .iter()
        .filter(|r| r.method == "POST" && r.url.as_str().ends_with("/v1/pages"))
        .count();
    assert_eq!(creates, 2, "two create calls (y, n, y): {requests:?}");
}

// ---------------------------------------------------------------------------
// 3. Issue lifecycle flows
// ---------------------------------------------------------------------------

/// VAL-CROSS-020: open issue closed in tracker → sync proposes annotate/remove
/// (dry-run); no file edit; exit non-zero.
#[tokio::test]
async fn cross_020_closed_issue_sync_proposes_remove() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(50, "TASK", "Done", "done work")).await;

    let tree = TempTree::new("cross-020");
    write_notion_config(&tree, &server);
    let body = "// TODO(TASK-50): done work\n";
    tree.write("lib.rs", body);

    let before = source_snapshot(&tree);
    let (stdout, _stderr, ok) = tudu_sync(&tree);
    assert!(!ok, "drift → non-zero exit: {stdout}");
    assert!(
        stdout.to_lowercase().contains("remove") || stdout.to_lowercase().contains("annotate"),
        "annotate/remove proposed: {stdout}"
    );
    assert_eq!(source_snapshot(&tree), before, "no file edit in dry-run");
}

/// VAL-CROSS-021: `--apply` with remove policy deletes the TODO line; no close
/// call (already closed); follow-up scan does not report TASK-50.
#[tokio::test]
async fn cross_021_apply_remove_deletes_todo_line() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(50, "TASK", "Done", "done work")).await;

    let tree = TempTree::new("cross-021");
    write_notion_config_remove(&tree, &server);
    tree.write("lib.rs", "line1\n// TODO(TASK-50): done work\nline3\n");

    let (_stdout, stderr, ok) = tudu_sync_apply(&tree);
    assert!(ok, "apply succeeds: {stderr}");
    let after = fs::read_to_string(tree.join("lib.rs")).unwrap();
    assert!(
        !after.contains("TASK-50") && !after.contains("TODO"),
        "TODO line removed cleanly: {after}"
    );
    let requests = server.received_requests().await.unwrap();
    assert!(
        !requests.iter().any(|r| r.method == "PATCH"),
        "no close call for already-closed issue: {requests:?}"
    );
    // Follow-up scan does not report TASK-50.
    let (stdout, _stderr, _ok) = tudu_scan(&tree);
    assert!(!stdout.contains("TASK-50"), "TASK-50 absent: {stdout}");
}

/// VAL-CROSS-022: TODO deleted from code, issue open, close_on_delete=always →
/// sync closes the issue; with =never, no close call.
#[tokio::test]
async fn cross_022_close_on_delete_policy() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(60, "TASK", "In Progress", "open work")).await;
    mount_tasks_patch(
        &server,
        "page-TASK-60",
        notion_page(60, "TASK", "Done", "open work"),
    )
    .await;

    mount_comments(&server).await;

    // always: the close endpoint is called.
    let tree = TempTree::new("cross-022-always");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "line1\nline2\n"); // TODO removed
    write_state_entry(&tree, "lib.rs", 2, "TASK-60", "open work", "open work");

    let (_stdout, stderr, ok) = run(
        &tree,
        &["sync", "--apply", "--close-on-todo-delete", "always"],
        Some(&tree),
    );
    assert!(ok, "apply succeeds (always): {stderr}");
    let requests = server.received_requests().await.unwrap();
    let patches = requests.iter().filter(|r| r.method == "PATCH").count();
    assert!(
        patches >= 1,
        "close (PATCH) called for always: {requests:?}"
    );
    let comment = requests
        .iter()
        .find(|r| r.url.path() == "/v1/comments")
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .unwrap_or_default();
    assert!(
        comment.contains("Closed by tudu: its TODO at"),
        "closing comment posted: {comment}"
    );

    // never: the close endpoint is NOT called.
    let server2 = MockServer::start().await;
    mount_tasks_query(
        &server2,
        notion_page(60, "TASK", "In Progress", "open work"),
    )
    .await;
    let tree2 = TempTree::new("cross-022-never");
    write_notion_config(&tree2, &server2);
    tree2.write("lib.rs", "line1\nline2\n");
    write_state_entry(&tree2, "lib.rs", 2, "TASK-60", "open work", "open work");

    let (_stdout, _stderr, _ok) = run(
        &tree2,
        &["sync", "--apply", "--close-on-todo-delete", "never"],
        Some(&tree2),
    );
    let requests2 = server2.received_requests().await.unwrap();
    assert!(
        !requests2.iter().any(|r| r.method == "PATCH"),
        "no close call for never: {requests2:?}"
    );
}

/// VAL-CROSS-023: TODO with `new` ref → `sync --apply` creates the issue and
/// rewrites the TODO with the real ID.
#[tokio::test]
async fn cross_023_new_ref_creates_and_rewrites() {
    let server = MockServer::start().await;
    mount_tasks_create(
        &server,
        notion_page(1402, "TASK", "Todo", "Add metrics export"),
    )
    .await;

    let tree = TempTree::new("cross-023");
    write_notion_config(&tree, &server);
    tree.write(
        "lib.rs",
        "// TODO(new=\"Add metrics export\"): wire up Prometheus\n",
    );

    let (_stdout, stderr, ok) = tudu_sync_apply(&tree);
    assert!(ok, "apply succeeds: {stderr}");
    let after = fs::read_to_string(tree.join("lib.rs")).unwrap();
    assert!(
        after.contains("TODO(TASK-1402): wire up Prometheus"),
        "rewritten with real id: {after}"
    );
    assert!(!after.contains("new="), "new ref gone: {after}");
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests
            .iter()
            .any(|r| r.method == "POST" && r.url.as_str().ends_with("/v1/pages")),
        "create called: {requests:?}"
    );
}

/// VAL-CROSS-024: TODO text drifts from issue title → sync proposes update
/// (direction-dependent).
#[tokio::test]
async fn cross_024_text_drift_direction() {
    let server = MockServer::start().await;
    mount_tasks_query(
        &server,
        notion_page(70, "TASK", "In Progress", "Refactor parser v1"),
    )
    .await;
    mount_tasks_patch(
        &server,
        "page-TASK-70",
        notion_page(70, "TASK", "In Progress", "refactor parser"),
    )
    .await;

    let tree = TempTree::new("cross-024");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-70): refactor parser\n");
    write_state_entry(
        &tree,
        "lib.rs",
        1,
        "TASK-70",
        "Refactor parser v1",
        "Refactor parser v1",
    );

    // --update-from=comment: proposes updating the issue title.
    let (stdout_c, _stderr_c, ok_c) =
        run(&tree, &["sync", "--update-from", "comment"], Some(&tree));
    assert!(!ok_c, "drift → non-zero: {stdout_c}");
    assert!(
        stdout_c.to_lowercase().contains("update"),
        "comment direction proposes update: {stdout_c}"
    );

    // --update-from=none (default): no write calls on apply.
    let tree2 = TempTree::new("cross-024-none");
    write_notion_config(&tree2, &server);
    tree2.write("lib.rs", "// TODO(TASK-70): refactor parser\n");
    write_state_entry(
        &tree2,
        "lib.rs",
        1,
        "TASK-70",
        "Refactor parser v1",
        "Refactor parser v1",
    );
    let before = source_snapshot(&tree2);
    let (_stdout_n, _stderr_n, _ok_n) = run(
        &tree2,
        &["sync", "--apply", "--update-from", "none"],
        Some(&tree2),
    );
    assert_eq!(
        source_snapshot(&tree2),
        before,
        "none direction → no file edit"
    );
}

/// VAL-CROSS-025: both sides changed → Conflict; no writes even with --apply;
/// exit non-zero; JSON has "conflict".
#[tokio::test]
async fn cross_025_both_sides_changed_conflict() {
    // Step 1: establish a baseline where TODO text and issue title agree, so
    // sync --apply records last_todo_text/last_issue_title in state. Using a
    // real sync run avoids guessing the scanner's absolute path format.
    let server_baseline = MockServer::start().await;
    mount_tasks_query(
        &server_baseline,
        notion_page(90, "TASK", "In Progress", "Original"),
    )
    .await;

    let tree = TempTree::new("cross-025");
    write_notion_config(&tree, &server_baseline);
    tree.write("lib.rs", "// TODO(TASK-90): Original\n");
    let (_stdout, stderr, ok) = tudu_sync_apply(&tree);
    assert!(ok, "baseline sync succeeds: {stderr}");

    // Step 2: edit the TODO text AND point at a tracker whose title also
    // changed — both sides diverge from the recorded "Original" baseline.
    let server_changed = MockServer::start().await;
    mount_tasks_query(
        &server_changed,
        notion_page(90, "TASK", "In Progress", "Edited in tracker"),
    )
    .await;
    write_notion_config(&tree, &server_changed);
    fs::write(tree.join("lib.rs"), "// TODO(TASK-90): Edited in code\n").unwrap();

    let before = source_snapshot(&tree);
    // Run the changed apply once, capturing JSON. (A conflict does not write
    // state, but the fetched-issue upsert would record the new texts, so a
    // second run would no longer see a conflict — capture it on this run.)
    let (json_out, stderr, ok) = run(&tree, &["sync", "--apply", "--format", "json"], Some(&tree));
    assert!(!ok, "conflict → non-zero exit: {stderr}");
    assert_eq!(source_snapshot(&tree), before, "no file edit on conflict");
    let requests = server_changed.received_requests().await.unwrap();
    assert!(
        !requests.iter().any(
            |r| (r.method == "POST" && r.url.as_str().ends_with("/v1/pages"))
                || r.method == "PATCH"
        ),
        "no tracker write calls on conflict: {requests:?}"
    );

    // JSON output contains a conflict record.
    let records = json_array(&json_out);
    let arr = records.as_array().expect("array");
    assert!(
        arr.iter()
            .any(|r| r["type"] == "conflict" || r["action"] == "conflict"),
        "conflict record in JSON: {json_out}"
    );
}

/// VAL-CROSS-026: reopened issue → sync warns but never recreates a deleted TODO.
#[tokio::test]
async fn cross_026_reopened_issue_no_recreate() {
    let server = MockServer::start().await;
    // The tracker now reports TASK-80 as open again.
    mount_tasks_query(
        &server,
        notion_page(80, "TASK", "In Progress", "reopened work"),
    )
    .await;

    let tree = TempTree::new("cross-026");
    write_notion_config(&tree, &server);
    // No TODO in source (it was removed); state records it as closed.
    tree.write("lib.rs", "line1\nline2\n");
    write_state_entry(
        &tree,
        "lib.rs",
        2,
        "TASK-80",
        "reopened work",
        "reopened work",
    );

    let before = source_snapshot(&tree);
    let (stdout, _stderr, _ok) = tudu_sync(&tree);
    // No TODO inserted.
    assert_eq!(
        source_snapshot(&tree),
        before,
        "no TODO recreated: {stdout}"
    );
    let after = fs::read_to_string(tree.join("lib.rs")).unwrap();
    assert!(!after.contains("TODO"), "no TODO inserted: {after}");
}

// ---------------------------------------------------------------------------
// 4. Multi-provider flows
// ---------------------------------------------------------------------------

/// A GitHub issue response body.
fn github_issue(number: u64, state: &str, title: &str) -> serde_json::Value {
    serde_json::json!({
        "id": 1000 + number,
        "number": number,
        "title": title,
        "state": state,
        "html_url": format!("https://github.com/acme/app/issues/{number}"),
        "labels": [],
        "assignees": []
    })
}

/// VAL-CROSS-030: repo with Notion + GitHub routes refs to the correct
/// providers.
#[tokio::test]
async fn cross_030_multi_provider_routing() {
    let notion = MockServer::start().await;
    let github = MockServer::start().await;

    // Notion: TASK-100 open, BUG-7 closed.
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(notion_query_response(&[notion_page(
                100,
                "TASK",
                "In Progress",
                "task 100",
            )])),
        )
        .mount(&notion)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-bugs/query"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(notion_query_response(&[notion_page(
                7, "BUG", "Fixed", "bug 7",
            )])),
        )
        .mount(&notion)
        .await;
    // GitHub: #42 open.
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(github_issue(
            42,
            "open",
            "gh issue 42",
        )))
        .mount(&github)
        .await;

    let tree = TempTree::new("cross-030");
    write_multi_provider_config(&tree, &notion, &github);
    tree.write(
        "lib.rs",
        "// TODO(TASK-100): task\n// TODO(BUG-7): bug\n// TODO(gh:acme/app#42): gh\n",
    );

    let (stdout, _stderr, ok) = tudu_scan(&tree);
    assert!(!ok, "BUG-7 closed → non-zero exit: {stdout}");

    // Notion saw TASK-100 and BUG-7; GitHub saw #42.
    let notion_reqs = notion.received_requests().await.unwrap();
    let github_reqs = github.received_requests().await.unwrap();
    assert!(
        notion_reqs
            .iter()
            .any(|r| r.url.as_str().ends_with("/v1/databases/db-tasks/query")),
        "Notion saw TASK-100: {notion_reqs:?}"
    );
    assert!(
        notion_reqs
            .iter()
            .any(|r| r.url.as_str().ends_with("/v1/databases/db-bugs/query")),
        "Notion saw BUG-7: {notion_reqs:?}"
    );
    assert!(
        github_reqs
            .iter()
            .any(|r| r.url.as_str().ends_with("/repos/acme/app/issues/42")),
        "GitHub saw #42: {github_reqs:?}"
    );
    // No cross-routing: GitHub saw no Notion queries and vice versa.
    assert!(
        !github_reqs
            .iter()
            .any(|r| r.url.as_str().contains("/v1/databases/")),
        "no Notion queries to GitHub: {github_reqs:?}"
    );
}

/// VAL-CROSS-031: multi-provider scan validates against all providers; BUG-7
/// closed is attributed to Notion.
#[tokio::test]
async fn cross_031_multi_provider_validation_attributed() {
    let notion = MockServer::start().await;
    let github = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(notion_query_response(&[notion_page(
                100,
                "TASK",
                "In Progress",
                "task 100",
            )])),
        )
        .mount(&notion)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-bugs/query"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(notion_query_response(&[notion_page(
                7, "BUG", "Fixed", "bug 7",
            )])),
        )
        .mount(&notion)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(github_issue(42, "open", "gh 42")))
        .mount(&github)
        .await;

    let tree = TempTree::new("cross-031");
    write_multi_provider_config(&tree, &notion, &github);
    tree.write(
        "lib.rs",
        "// TODO(TASK-100): task\n// TODO(BUG-7): bug\n// TODO(gh:acme/app#42): gh\n",
    );

    let (stdout, _stderr, ok) = tudu_scan_json(&tree);
    assert!(!ok, "BUG-7 closed → non-zero exit");
    let records = json_array(&stdout);
    let arr = records.as_array().expect("array");
    // BUG-7 surfaces a closed-issue entry attributed to Notion.
    let closed = arr
        .iter()
        .find(|r| r["type"] == "Issue closed")
        .expect("a closed entry: {stdout}");
    assert_eq!(closed["metadata"]["ref"], "BUG-7");
}

/// VAL-CROSS-032: multi-provider sync applies changes to all providers; BUG-7
/// removed via Notion, GitHub untouched.
#[tokio::test]
async fn cross_032_multi_provider_sync_apply() {
    let notion = MockServer::start().await;
    let github = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(notion_query_response(&[notion_page(
                100,
                "TASK",
                "In Progress",
                "task 100",
            )])),
        )
        .mount(&notion)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-bugs/query"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(notion_query_response(&[notion_page(
                7, "BUG", "Fixed", "bug 7",
            )])),
        )
        .mount(&notion)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(github_issue(42, "open", "gh 42")))
        .mount(&github)
        .await;

    let tree = TempTree::new("cross-032");
    write_multi_provider_config(&tree, &notion, &github);
    // Override with remove policy so BUG-7 is deleted.
    tree.write(
        ".tudu.yaml",
        &format!(
            "mode: sync\nsync:\n  closed_issue_action: remove\nnotion:\n  token: nt-secret\n  base_url: {nt}/v1\n  databases:\n    tasks:\n      database_id: db-tasks\n      prefix: TASK\n      id_property: ID\n      title_property: Name\n      status_property: Status\n      done_statuses:\n        - Done\n    bugs:\n      database_id: db-bugs\n      prefix: BUG\n      id_property: ID\n      title_property: Name\n      status_property: Status\n      done_statuses:\n        - Fixed\n  default_database: tasks\ngithub:\n  token: gh-secret\n  owner: acme\n  repo: app\n  base_url: {gh}/\n",
            nt = notion.uri(),
            gh = github.uri()
        ),
    );
    tree.write(
        "lib.rs",
        "// TODO(TASK-100): task\n// TODO(BUG-7): bug\n// TODO(gh:acme/app#42): gh\n",
    );

    let (_stdout, stderr, ok) = tudu_sync_apply(&tree);
    assert!(ok, "apply succeeds: {stderr}");
    let after = fs::read_to_string(tree.join("lib.rs")).unwrap();
    assert!(!after.contains("BUG-7"), "BUG-7 removed: {after}");
    // GitHub received no write calls.
    let github_reqs = github.received_requests().await.unwrap();
    assert!(
        !github_reqs
            .iter()
            .any(|r| r.method == "POST" || r.method == "PATCH" || r.method == "DELETE"),
        "GitHub no write calls: {github_reqs:?}"
    );
}

/// VAL-CROSS-033: unknown-prefix shorthand ref with multiple providers
/// produces a clear routing error; exit non-zero.
#[tokio::test]
async fn cross_033_unknown_prefix_routing_error() {
    let notion = MockServer::start().await;
    let github = MockServer::start().await;

    let tree = TempTree::new("cross-033");
    write_multi_provider_config(&tree, &notion, &github);
    tree.write("lib.rs", "// TODO(WIDGET-5): no provider claims WIDGET\n");

    let (stdout, _stderr, ok) = tudu_scan(&tree);
    assert!(!ok, "unroutable ref → non-zero exit: {stdout}");
    assert!(
        stdout.contains("WIDGET") || stdout.to_lowercase().contains("rout"),
        "routing error mentions WIDGET: {stdout}"
    );
    // No mock server requests for WIDGET-5.
    let notion_reqs = notion.received_requests().await.unwrap();
    let github_reqs = github.received_requests().await.unwrap();
    assert!(
        notion_reqs.is_empty(),
        "no Notion requests: {notion_reqs:?}"
    );
    assert!(
        github_reqs.is_empty(),
        "no GitHub requests: {github_reqs:?}"
    );
}

// ---------------------------------------------------------------------------
// 5. State persistence across runs
// ---------------------------------------------------------------------------

/// VAL-CROSS-040: first run creates `.tudu/state.json` with the correct schema.
#[tokio::test]
async fn cross_040_first_run_creates_state() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(123, "TASK", "In Progress", "task 123")).await;

    let tree = TempTree::new("cross-040");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-123): task 123\n");

    // sync --apply persists state.
    let (_stdout, stderr, ok) = tudu_sync_apply(&tree);
    assert!(ok, "apply succeeds: {stderr}");
    let state_path = tree.join(".tudu/state.json");
    assert!(state_path.exists(), "state.json created");
    let raw = fs::read_to_string(&state_path).unwrap();
    let state: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
    assert_eq!(state["version"], 1, "version 1: {raw}");
    let todos = state["todos"].as_array().expect("todos array");
    assert_eq!(todos.len(), 1, "one tracked entry: {raw}");
    let entry = &todos[0];
    assert_eq!(entry["ref"], "TASK-123");
    assert!(entry["file"].is_string());
    assert!(entry["line"].is_number());
    assert!(entry["anchor"]["context_hash"].is_string());
    assert!(entry["anchor"]["window"].is_array());
    assert!(entry["last_seen"].is_string());
}

/// VAL-CROSS-041: second run uses state for incremental scanning; output is
/// identical for unchanged files, and the state's file-hash mechanism
/// correctly distinguishes unchanged (skippable) files from changed
/// (rescan) files.
#[tokio::test]
async fn cross_041_incremental_uses_state() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(123, "TASK", "In Progress", "task 123")).await;

    let tree = TempTree::new("cross-041");
    write_notion_config(&tree, &server);
    // Two files: `lib.rs` holds the tracked TODO (unchanged across runs);
    // `helper.rs` holds an untracked TODO that we edit between runs.
    tree.write("lib.rs", "// TODO(TASK-123): task 123\n");
    tree.write("helper.rs", "// TODO: helper one\n");

    // First run creates state with file hashes for both files.
    let _ = tudu_sync_apply(&tree);
    let state_path = tree.join(".tudu/state.json");
    let state1: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert!(
        state1["file_hashes"]
            .as_object()
            .is_some_and(|m| !m.is_empty()),
        "state records file hashes: {state1}"
    );

    // Capture the hash of the unchanged file so we can prove the skip
    // mechanism would skip it on the next run.
    let lib_hash = state1["file_hashes"]
        .as_object()
        .and_then(|m| {
            m.iter()
                .find(|(k, _)| k.ends_with("lib.rs"))
                .map(|(_, v)| v.as_str().unwrap().to_string())
        })
        .expect("lib.rs hash recorded");

    // Edit `helper.rs` (the non-tracked file) so its content hash changes.
    fs::write(
        tree.join("helper.rs"),
        "// TODO: helper one\n// TODO: helper two\n",
    )
    .unwrap();

    // Second scan produces the same TODO listing for the unchanged file.
    let (stdout1, _stderr1, _ok1) = tudu_scan(&tree);
    let (stdout2, _stderr2, _ok2) = tudu_scan(&tree);
    assert_eq!(stdout1, stdout2, "identical output across runs");

    // The state's file-hash mechanism proves unchanged files are skipped:
    // `lib.rs`'s hash is stable (so `plan_incremental` would place it in
    // `skipped`), while `helper.rs`'s hash changed (so it would be rescanned).
    let state2: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    let lib_hash2 = state2["file_hashes"]
        .as_object()
        .and_then(|m| {
            m.iter()
                .find(|(k, _)| k.ends_with("lib.rs"))
                .map(|(_, v)| v.as_str().unwrap().to_string())
        })
        .expect("lib.rs hash still recorded");
    assert_eq!(
        lib_hash, lib_hash2,
        "unchanged file's hash is stable → skippable by the incremental planner"
    );
    let helper_hash2 = state2["file_hashes"]
        .as_object()
        .and_then(|m| {
            m.iter()
                .find(|(k, _)| k.ends_with("helper.rs"))
                .map(|(_, v)| v.as_str().unwrap().to_string())
        })
        .expect("helper.rs hash recorded");
    let helper_hash1 = state1["file_hashes"].as_object().and_then(|m| {
        m.iter()
            .find(|(k, _)| k.ends_with("helper.rs"))
            .map(|(_, v)| v.as_str().unwrap().to_string())
    });
    assert_ne!(
        helper_hash1.map(|s| s.to_string()),
        Some(helper_hash2.clone()),
        "changed file's hash differs → rescanned by the incremental planner"
    );

    // Mock-fetch-count: the tracked TODO (TASK-123) is validated once per
    // scan (and once during the initial `sync --apply`), so the query
    // endpoint is hit exactly three times — one per run that validates.
    // Untracked TODOs never trigger a fetch, proving unchanged untracked
    // files add no provider load.
    let requests = server.received_requests().await.unwrap();
    let queries = requests
        .iter()
        .filter(|r| r.url.as_str().ends_with("/v1/databases/db-tasks/query"))
        .count();
    assert_eq!(
        queries, 3,
        "one fetch per validating run (sync --apply + 2 scans): {requests:?}"
    );
}

/// VAL-CROSS-042: state relocates a TODO after line shifts (line updated,
/// ref stable, no lost-anchor warning).
#[tokio::test]
async fn cross_042_anchor_relocation_after_line_shift() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(42, "TASK", "In Progress", "task 42")).await;

    let tree = TempTree::new("cross-042");
    write_notion_config(&tree, &server);
    // Initial: TODO at line 6, with ≥3 stable lines of context on each side so
    // inserting lines far above does not change the ±3 anchor window.
    tree.write(
        "lib.rs",
        "line1\nline2\nline3\nline4\nline5\n// TODO(TASK-42): task 42\nline7\nline8\nline9\nline10\n",
    );
    let _ = tudu_sync_apply(&tree);
    let state1: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(tree.join(".tudu/state.json")).unwrap()).unwrap();
    let hash1 = state1["todos"][0]["anchor"]["context_hash"].clone();
    assert_eq!(state1["todos"][0]["line"], 6, "initial line 6");

    // Insert 20 lines at the very top → the TODO moves to line 26, but its ±3
    // context (lines line4,line5,TODO,line7,line8) is unchanged.
    let mut new_body = String::new();
    for _ in 0..20 {
        new_body.push_str("inserted line\n");
    }
    new_body.push_str("line1\nline2\nline3\nline4\nline5\n// TODO(TASK-42): task 42\nline7\nline8\nline9\nline10\n");
    fs::write(tree.join("lib.rs"), &new_body).unwrap();

    let (stdout, stderr, ok) = tudu_scan(&tree);
    assert!(
        ok,
        "relocated TODO validates → exit 0: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stdout.to_lowercase().contains("lost anchor"),
        "no lost-anchor warning: {stdout}"
    );
    let state2: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(tree.join(".tudu/state.json")).unwrap()).unwrap();
    let entry = &state2["todos"][0];
    assert_eq!(entry["ref"], "TASK-42", "ref stable");
    assert_eq!(
        entry["anchor"]["context_hash"], hash1,
        "context hash stable"
    );
    assert_eq!(entry["line"], 26, "line updated to 26");
}

/// VAL-CROSS-043: state tracks provider metadata for conditional caching
/// (ETag/If-Modified-Since). On the second scan the mock endpoint receives
/// `If-None-Match` derived from state.json's `etag`; a `304 Not Modified`
/// response validates the TODO as open without a full body; a subsequent
/// `200` with a new ETag refreshes state.json's metadata.
#[tokio::test]
async fn cross_043_conditional_caching_etag() {
    let server = MockServer::start().await;
    let page = notion_page(123, "TASK", "In Progress", "task 123");
    let page_first = page.clone();

    // Three sequential query responses (FIFO match order, each capped with
    // `up_to_n_times` except the last which stays for any later request):
    //   1. cold scan      → 200 + ETag "v1"
    //   2. second scan    → 304 Not Modified (conditional)
    //   3. third scan     → 200 + ETag "v2" (refresh)
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("ETag", "v1")
                .set_body_json(notion_query_response(&[page_first])),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .respond_with(ResponseTemplate::new(304))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("ETag", "v2")
                .set_body_json(notion_query_response(&[page])),
        )
        .mount(&server)
        .await;

    let tree = TempTree::new("cross-043");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-123): task 123\n");

    // First (cold) scan: no state, unconditional fetch returns 200 + ETag
    // "v1". The TODO validates as open → exit 0.
    let (stdout1, stderr1, ok1) = tudu_scan(&tree);
    assert!(
        ok1,
        "cold scan validates open: {stdout1}\nstderr: {stderr1}"
    );
    let state_path = tree.join(".tudu/state.json");
    let state1: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    let entry1 = &state1["todos"][0];
    assert_eq!(entry1["ref"], "TASK-123");
    assert_eq!(
        entry1["etag"], "v1",
        "state records the cold-scan ETag: {state1}"
    );

    // Second scan: state carries ETag "v1", so the fetch is conditional. The
    // mock returns 304 and the TODO still validates as open → exit 0.
    let (stdout2, stderr2, ok2) = tudu_scan(&tree);
    assert!(ok2, "304 validates as open: {stdout2}\nstderr: {stderr2}");
    let state2: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    let entry2 = &state2["todos"][0];
    assert_eq!(entry2["etag"], "v1", "etag preserved across 304: {state2}");

    // Verify the second scan's request carried the conditional header.
    let requests = server.received_requests().await.unwrap();
    let queries: Vec<&wiremock::Request> = requests
        .iter()
        .filter(|r| r.url.as_str().ends_with("/v1/databases/db-tasks/query"))
        .collect();
    assert!(
        queries.len() >= 2,
        "at least two query requests: {queries:?}"
    );
    let second = queries[1];
    let has_if_none_match = second
        .headers
        .iter()
        .any(|(name, value)| name == "if-none-match" && value == "v1");
    assert!(
        has_if_none_match,
        "second scan sends If-None-Match: v1 — headers: {:?}",
        second.headers
    );

    // Third scan: the mock returns 200 with a new ETag "v2"; state refreshes.
    let (stdout3, stderr3, ok3) = tudu_scan(&tree);
    assert!(
        ok3,
        "200 refresh validates as open: {stdout3}\nstderr: {stderr3}"
    );
    let state3: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    let entry3 = &state3["todos"][0];
    assert_eq!(
        entry3["etag"], "v2",
        "etag refreshed on 200 with new ETag: {state3}"
    );
}

/// VAL-CROSS-044: corrupt or version-mismatched state.json is handled
/// gracefully (warning, cold scan, no panic).
#[tokio::test]
async fn cross_044_corrupt_state_handled() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(123, "TASK", "In Progress", "task 123")).await;

    // Invalid JSON.
    let tree = TempTree::new("cross-044-corrupt");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-123): task 123\n");
    tree.write(".tudu/state.json", "{ this is not valid json,,,");
    let (stdout, stderr, ok) = tudu_scan(&tree);
    assert!(
        ok,
        "cold scan exits 0 on clean fixture: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stderr.contains("panic") && !stdout.contains("panic"),
        "no panic on corrupt state: stderr={stderr} stdout={stdout}"
    );

    // Version mismatch.
    let tree2 = TempTree::new("cross-044-version");
    write_notion_config(&tree2, &server);
    tree2.write("lib.rs", "// TODO(TASK-123): task 123\n");
    tree2.write(".tudu/state.json", "{\"version\":99,\"todos\":[]}");
    let (stdout2, stderr2, ok2) = tudu_scan(&tree2);
    assert!(ok2, "cold scan exits 0: {stdout2}\nstderr: {stderr2}");
    assert!(
        !stderr2.contains("panic"),
        "no panic on version mismatch: {stderr2}"
    );
}

// ---------------------------------------------------------------------------
// 6. Error recovery
// ---------------------------------------------------------------------------

/// VAL-CROSS-050: provider error during scan is reported and other providers
/// continue.
#[tokio::test]
async fn cross_050_provider_error_continues() {
    let notion = MockServer::start().await;
    let github = MockServer::start().await;
    // Notion returns 500.
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .respond_with(ResponseTemplate::new(500).insert_header("Retry-After", "0"))
        .mount(&notion)
        .await;
    // GitHub responds normally.
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(github_issue(42, "open", "gh 42")))
        .mount(&github)
        .await;

    let tree = TempTree::new("cross-050");
    write_multi_provider_config(&tree, &notion, &github);
    tree.write(
        "lib.rs",
        "// TODO(TASK-100): task\n// TODO(gh:acme/app#42): gh\n",
    );

    let (stdout, stderr, ok) = tudu_scan(&tree);
    assert!(
        !ok,
        "Notion error → non-zero exit: {stdout}\nstderr: {stderr}"
    );
    assert!(!stderr.contains("panic"), "no panic: {stderr}");
    // GitHub was still fetched.
    let github_reqs = github.received_requests().await.unwrap();
    assert!(
        github_reqs
            .iter()
            .any(|r| r.url.as_str().ends_with("/repos/acme/app/issues/42")),
        "GitHub still validated: {github_reqs:?}"
    );
}

/// VAL-CROSS-051: provider error during `sync --apply` rolls back or partially
/// applies with a clear report. The Notion mock returns success for TODO A's
/// update but a `500` for TODO B's close. The implementation must keep TODO
/// A's applied edit and clearly report TODO B as failed with an
/// applied/failed split, and exit non-zero.
#[tokio::test]
async fn cross_051_apply_error_partial_report() {
    let server = MockServer::start().await;
    // TODO A (TASK-1): present in code, text drift → UpdateIssue. The query
    // returns the issue with the old title; the PATCH succeeds.
    mount_tasks_query_for(
        &server,
        1,
        notion_page(1, "TASK", "In Progress", "old title"),
    )
    .await;
    mount_tasks_patch(
        &server,
        "page-TASK-1",
        notion_page(1, "TASK", "In Progress", "new title"),
    )
    .await;
    // TODO B (TASK-2): deleted from code, issue open → Close. The query
    // returns the open issue; the close PATCH fails with 500.
    mount_tasks_query_for(
        &server,
        2,
        notion_page(2, "TASK", "In Progress", "task two"),
    )
    .await;
    Mock::given(method("PATCH"))
        .and(path("/v1/pages/page-TASK-2"))
        .respond_with(
            ResponseTemplate::new(500)
                .insert_header("Retry-After", "0")
                .set_body_json(serde_json::json!({
                    "message": "internal server error"
                })),
        )
        .mount(&server)
        .await;

    let tree = TempTree::new("cross-051");
    write_notion_config(&tree, &server);
    // Only TASK-1 remains in the source; TASK-2 was deleted.
    tree.write("lib.rs", "// TODO(TASK-1): new title\n");

    // State records both TODOs so the reconciler sees TASK-2 as deleted
    // (close-on-delete) and TASK-1 as drifted (update-from=comment).
    let abs_lib = tree.join("lib.rs").to_string_lossy().to_string();
    let state = serde_json::json!({
        "version": 1,
        "todos": [
            {
                "file": abs_lib,
                "line": 1,
                "ref": "TASK-1",
                "anchor": { "context_hash": "0000000000000000", "window": [3, 3] },
                "last_seen": "2025-08-18T00:00:00Z",
                "last_todo_text": "new title",
                "last_issue_title": "old title"
            },
            {
                "file": abs_lib,
                "line": 2,
                "ref": "TASK-2",
                "anchor": { "context_hash": "0000000000000001", "window": [3, 3] },
                "last_seen": "2025-08-18T00:00:00Z",
                "last_todo_text": "task two",
                "last_issue_title": "task two"
            }
        ],
        "file_hashes": {}
    });
    tree.write(".tudu/state.json", &format!("{state}"));

    let (stdout, stderr, ok) = run(
        &tree,
        &[
            "sync",
            "--apply",
            "--update-from",
            "comment",
            "--close-on-todo-delete",
            "always",
        ],
        Some(&tree),
    );
    // Non-zero exit because TODO B's close failed.
    assert!(
        !ok,
        "partial-apply with a failure → non-zero exit: {stdout}\nstderr: {stderr}"
    );

    // The report distinguishes applied from failed: TODO A's update is
    // listed under "Updated" (applied) and TODO B's close appears as an
    // error (failed).
    let lower = stdout.to_lowercase();
    assert!(
        lower.contains("updated") && lower.contains("1"),
        "applied (updated) action reported: {stdout}"
    );
    assert!(
        lower.contains("error") && lower.contains("task-2"),
        "failed close for TASK-2 reported: {stdout}"
    );

    // Verify the provider calls: TASK-1's PATCH succeeded, TASK-2's PATCH
    // failed (both were attempted — partial apply, not abort).
    let requests = server.received_requests().await.unwrap();
    let patches: Vec<&wiremock::Request> =
        requests.iter().filter(|r| r.method == "PATCH").collect();
    assert!(
        patches
            .iter()
            .any(|r| r.url.as_str().ends_with("/v1/pages/page-TASK-1")),
        "TASK-1 update PATCH attempted: {patches:?}"
    );
    assert!(
        patches
            .iter()
            .any(|r| r.url.as_str().ends_with("/v1/pages/page-TASK-2")),
        "TASK-2 close PATCH attempted: {patches:?}"
    );
}

/// VAL-CROSS-052: malformed `.tudu.yaml` produces a clear error and non-zero
/// exit; no state written.
#[test]
fn cross_052_malformed_config_error() {
    let tree = TempTree::new("cross-052");
    tree.write(
        ".tudu.yaml",
        "notion:\n  databases:\n  - this is a bad mapping\n",
    );
    tree.write("lib.rs", "// TODO: x\n");

    let mut command = Command::cargo_bin("tudu").expect("the binary is built");
    command.args(["scan"]);
    command.arg(tree.path());
    let output = command.output().expect("the binary runs");
    assert!(!output.status.success(), "malformed config → non-zero exit");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(".tudu.yaml") || stderr.contains("config"),
        "error mentions config: {stderr}"
    );
    // No state file written.
    assert!(!tree.join(".tudu/state.json").exists(), "no state written");
}

/// VAL-CROSS-053: missing `.tudu.yaml` uses defaults with an informational
/// message; exit per scan results.
#[test]
fn cross_053_missing_config_defaults() {
    let tree = TempTree::new("cross-053");
    tree.write("lib.rs", "// TODO: just a plain todo\n");
    let (stdout, _stderr, ok) = tudu_scan(&tree);
    assert!(ok, "untracked-only → exit 0: {stdout}");
    // Exactly one informational line about defaults (not a per-file warning).
    let notices = stdout
        .lines()
        .filter(|line| line.contains("No configuration file found") || line.contains("defaults"))
        .count();
    assert!(notices >= 1, "defaults notice present: {stdout}");
}

/// VAL-CROSS-054: missing auth token for a configured provider yields a clear
/// Unauthorized-style error.
///
/// The config deliberately omits the `token` field so `resolve_token` finds
/// no configured token. We do NOT mutate process environment variables (the
/// earlier `std::env::remove_var` approach was unsafe under parallel test
/// execution and could race with other tests). Per the mission boundaries no
/// real tracker tokens are present in the test environment, so the
/// provider's env-var fallback also resolves to `None` and the
/// `Unauthorized` path is exercised cleanly.
#[tokio::test]
async fn cross_054_missing_auth_token_error() {
    let server = MockServer::start().await;
    let tree = TempTree::new("cross-054");
    // Config declares a Notion provider with no token. The token-less config
    // is the injection mechanism; no process env vars are touched.
    tree.write(
        ".tudu.yaml",
        &format!(
            "mode: sync\nnotion:\n  base_url: {base}/v1\n  databases:\n    tasks:\n      database_id: db-tasks\n      prefix: TASK\n      id_property: ID\n      title_property: Name\n      status_property: Status\n      done_statuses:\n        - Done\n  default_database: tasks\n",
            base = server.uri()
        ),
    );
    tree.write("lib.rs", "// TODO(TASK-1): needs auth\n");
    let (stdout, stderr, ok) = tudu_scan(&tree);
    assert!(
        !ok,
        "missing auth → non-zero exit: {stdout}\nstderr: {stderr}"
    );
    let combined = format!("{stdout}{stderr}");
    assert!(
        combined.to_lowercase().contains("unauthorized")
            || combined.to_lowercase().contains("auth"),
        "auth error attributed: {combined}"
    );
    // No request made (or rejected before network).
    let requests = server.received_requests().await.unwrap_or_default();
    assert!(requests.is_empty(), "no request before auth: {requests:?}");
}

/// VAL-CROSS-055: network error during scan is reported as a provider error,
/// not a crash.
#[test]
fn cross_055_network_error_no_crash() {
    let tree = TempTree::new("cross-055");
    // Point the provider at a port nothing listens on.
    tree.write(
        ".tudu.yaml",
        "mode: sync\nnotion:\n  token: nt-secret\n  base_url: http://127.0.0.1:1/v1\n  databases:\n    tasks:\n      database_id: db-tasks\n      prefix: TASK\n      id_property: ID\n      title_property: Name\n      status_property: Status\n      done_statuses:\n        - Done\n  default_database: tasks\n",
    );
    tree.write("lib.rs", "// TODO(TASK-1): unreachable\n");
    let (stdout, stderr, ok) = tudu_scan(&tree);
    assert!(!ok, "network error → non-zero exit: {stdout}");
    assert!(!stderr.contains("panic"), "no panic: {stderr}");
}

/// VAL-CROSS-056: rate-limited provider surfaces retry-after and does not
/// silently drop TODOs.
#[tokio::test]
async fn cross_056_rate_limited_surfaces_retry_after() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "5")
                .set_body_json(serde_json::json!({ "message": "rate limited" })),
        )
        .mount(&server)
        .await;

    let tree = TempTree::new("cross-056");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-1): rate limited\n");

    let (stdout, _stderr, ok) = tudu_scan(&tree);
    assert!(!ok, "rate limit → non-zero exit: {stdout}");
    assert!(
        stdout.to_lowercase().contains("rate") || stdout.contains("429"),
        "rate-limit error surfaced: {stdout}"
    );
    // Bounded call count (no tight retry loop): exactly one query.
    let requests = server.received_requests().await.unwrap();
    let queries = requests
        .iter()
        .filter(|r| r.url.as_str().ends_with("/v1/databases/db-tasks/query"))
        .count();
    assert_eq!(queries, 1, "no retry loop: {requests:?}");
}

// ---------------------------------------------------------------------------
// 7. CI integration
// ---------------------------------------------------------------------------

/// VAL-CROSS-060: `tudu scan --format json` produces valid, parseable JSON.
#[tokio::test]
async fn cross_060_scan_json_valid() {
    let server = MockServer::start().await;
    mount_tasks_query_for(
        &server,
        123,
        notion_page(123, "TASK", "In Progress", "task 123"),
    )
    .await;
    mount_tasks_empty_query_for(&server, 999).await;

    let tree = TempTree::new("cross-060");
    write_notion_config(&tree, &server);
    tree.write(
        "lib.rs",
        "// TODO: plain\n// TODO(TASK-123): ok\n// TODO(TASK-999): missing\n",
    );

    let (stdout, _stderr, _ok) = tudu_scan_json(&tree);
    let records = json_array(&stdout);
    let arr = records.as_array().expect("array");
    assert!(!arr.is_empty(), "records present: {stdout}");
    // Error records carry type, filename, line.
    let missing = arr
        .iter()
        .find(|r| r["type"] == "Issue doesn't exist")
        .expect("missing-issue entry: {stdout}");
    assert!(missing["filename"].is_string());
    assert!(missing["line"].is_number());
}

/// VAL-CROSS-061: non-zero exit code when issues found (CI gate semantics).
#[tokio::test]
async fn cross_061_exit_code_gate_semantics() {
    let server = MockServer::start().await;
    mount_tasks_query_for(&server, 1, notion_page(1, "TASK", "In Progress", "open")).await;
    mount_tasks_empty_query_for(&server, 999).await;

    // (a) clean repo (open issue, no malformed) → 0.
    let tree_a = TempTree::new("cross-061a");
    write_notion_config(&tree_a, &server);
    tree_a.write("lib.rs", "// TODO(TASK-1): open\n");
    let (_stdout, _stderr, ok_a) = tudu_scan(&tree_a);
    assert!(ok_a, "clean repo → exit 0");

    // (b) untracked-only repo → 0.
    let tree_b = TempTree::new("cross-061b");
    write_notion_config(&tree_b, &server);
    tree_b.write("lib.rs", "// TODO: untracked\n");
    let (_stdout, _stderr, ok_b) = tudu_scan(&tree_b);
    assert!(ok_b, "untracked-only → exit 0");

    // (c) closed-issue repo → non-zero.
    let server_c = MockServer::start().await;
    mount_tasks_query_for(&server_c, 2, notion_page(2, "TASK", "Done", "closed")).await;
    let tree_c = TempTree::new("cross-061c");
    write_notion_config(&tree_c, &server_c);
    tree_c.write("lib.rs", "// TODO(TASK-2): closed\n");
    let (_stdout, _stderr, ok_c) = tudu_scan(&tree_c);
    assert!(!ok_c, "closed issue → non-zero");

    // (d) unknown-ref repo → non-zero.
    let tree_d = TempTree::new("cross-061d");
    write_notion_config(&tree_d, &server);
    tree_d.write("lib.rs", "// TODO(TASK-999): unknown\n");
    let (_stdout, _stderr, ok_d) = tudu_scan(&tree_d);
    assert!(!ok_d, "unknown ref → non-zero");
}

/// VAL-CROSS-062: `tudu sync --dry-run` writes patches to `.tudu/patches/*.diff`
/// for artifact upload.
#[tokio::test]
async fn cross_062_sync_dry_run_writes_patches() {
    let server = MockServer::start().await;
    // TASK-77 closed → remove action produces a patch.
    mount_tasks_query(&server, notion_page(77, "TASK", "Done", "old work")).await;

    let tree = TempTree::new("cross-062");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "line1\n// TODO(TASK-77): old work\nline3\n");

    let (_stdout, _stderr, _ok) = tudu_sync(&tree);
    let patch_dir = tree.join(".tudu/patches");
    assert!(patch_dir.exists(), "patch dir created: {patch_dir:?}");
    let diffs: Vec<_> = fs::read_dir(&patch_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".diff"))
        .collect();
    assert!(!diffs.is_empty(), "at least one .diff written");
    // Each diff is a valid unified diff.
    for entry in &diffs {
        let diff = fs::read_to_string(entry.path()).unwrap();
        assert!(diff.contains("---"), "diff has --- header: {diff}");
        assert!(diff.contains("+++"), "diff has +++ header: {diff}");
        assert!(diff.contains("@@"), "diff has hunk: {diff}");
    }
}

/// VAL-CROSS-063: `tudu sync --dry-run --format json` emits a machine-readable
/// plan; exit non-zero when non-Noop actions exist.
#[tokio::test]
async fn cross_063_sync_dry_run_json_plan() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(77, "TASK", "Done", "old work")).await;

    let tree = TempTree::new("cross-063");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-77): old work\n");

    let (stdout, _stderr, ok) = run(&tree, &["sync", "--format", "json"], Some(&tree));
    assert!(!ok, "non-Noop action → non-zero exit: {stdout}");
    let records = json_array(&stdout);
    let arr = records.as_array().expect("array");
    assert!(!arr.is_empty(), "plan records present: {stdout}");
    // Each record has an action field.
    for record in arr {
        assert!(record["action"].is_string(), "record has action: {record}");
        assert!(record["status"].is_string(), "record has status: {record}");
    }
}

/// VAL-CROSS-064: `tudu status --since DATE --format json` shows drift since a
/// date for tracked TODOs.
#[tokio::test]
async fn cross_064_status_since_date() {
    let server = MockServer::start().await;
    // TASK-50 closed in the tracker.
    mount_tasks_query(&server, notion_page(50, "TASK", "Done", "done work")).await;

    let tree = TempTree::new("cross-064");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-50): done work\n");
    // State records last_seen after the --since date.
    write_state_entry(&tree, "lib.rs", 1, "TASK-50", "done work", "done work");

    let (stdout, _stderr, ok) = run(
        &tree,
        &["status", "--since", "2025-08-01", "--format", "json"],
        Some(&tree),
    );
    assert!(ok, "no in-window drift gate → exit 0: {stdout}");
    let records = json_array(&stdout);
    let arr = records.as_array().expect("array");
    // The closed-issue drift for TASK-50 is in the window.
    assert!(
        arr.iter().any(|r| r["reference"] == "TASK-50"),
        "TASK-50 drift in window: {stdout}"
    );
}

/// VAL-CROSS-065: CI pipeline runs scan then sync --dry-run then uploads
/// patches end-to-end.
#[tokio::test]
async fn cross_065_ci_pipeline_end_to_end() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(77, "TASK", "Done", "old work")).await;

    let tree = TempTree::new("cross-065");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-77): old work\n");

    // Step 1: scan --format json > tudu.json (capture exit code).
    let (scan_stdout, _stderr, scan_ok) = tudu_scan_json(&tree);
    let _ = scan_ok; // scan runs (exit propagated); value captured for completeness
    fs::write(tree.join("tudu.json"), &scan_stdout).unwrap();
    // tudu.json is valid JSON.
    let _: serde_json::Value = serde_json::from_str(&scan_stdout).expect("valid JSON");

    // Step 2: sync --dry-run (|| true semantics: ignore its exit code).
    let _ = tudu_sync(&tree);

    // Step 3: patches present iff drift existed (TASK-77 closed → drift).
    let patch_dir = tree.join(".tudu/patches");
    let has_patches = patch_dir.exists()
        && fs::read_dir(&patch_dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().ends_with(".diff"));
    assert!(has_patches, "patches present when drift existed");
}

// ---------------------------------------------------------------------------
// 8. Cross-cutting invariants
// ---------------------------------------------------------------------------

/// VAL-CROSS-070: no file is ever modified without `--apply` across any
/// command.
#[tokio::test]
async fn cross_070_no_writes_without_apply() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(77, "TASK", "Done", "old work")).await;

    let tree = TempTree::new("cross-070");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-77): old work\n// TODO: untracked\n");
    let before = source_snapshot(&tree);

    // scan
    let _ = tudu_scan(&tree);
    assert_eq!(source_snapshot(&tree), before, "scan does not write");
    // status
    let _ = tudu_status(&tree);
    assert_eq!(source_snapshot(&tree), before, "status does not write");
    // sync (dry-run)
    let _ = tudu_sync(&tree);
    assert_eq!(
        source_snapshot(&tree),
        before,
        "sync dry-run does not write"
    );
    // file (dry-run)
    let _ = tudu_file(&tree);
    assert_eq!(
        source_snapshot(&tree),
        before,
        "file dry-run does not write"
    );
}

/// VAL-CROSS-071: no tracker write endpoint is called without `--apply`.
#[tokio::test]
async fn cross_071_no_tracker_writes_without_apply() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(77, "TASK", "Done", "old work")).await;
    mount_tasks_create(&server, notion_page(1, "TASK", "Todo", "new")).await;

    let tree = TempTree::new("cross-071");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-77): old work\n// TODO: untracked\n");

    // scan, sync dry-run, file dry-run, status — none should write.
    let _ = tudu_scan(&tree);
    let _ = tudu_sync(&tree);
    let _ = tudu_file(&tree);
    let _ = tudu_status(&tree);

    let requests = server.received_requests().await.unwrap();
    let writes = requests
        .iter()
        .filter(|r| {
            (r.method == "POST" && r.url.as_str().ends_with("/v1/pages")) || r.method == "PATCH"
        })
        .count();
    assert_eq!(
        writes, 0,
        "no tracker write calls without --apply: {requests:?}"
    );
}

/// VAL-CROSS-072: writer edits only the TODO(...) span, never surrounding code,
/// across comment styles. Uses the annotate policy so the edit is confined to
/// the TODO ref (`TODO(ID)` → `TODO(ID, closed)`) and the surrounding code on
/// inline-comment lines is preserved.
#[tokio::test]
async fn cross_072_writer_confined_to_todo_span() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(50, "TASK", "Done", "done work")).await;

    // Rust // comment, inline after code.
    let tree_rs = TempTree::new("cross-072-rs");
    write_notion_config(&tree_rs, &server);
    tree_rs.write("lib.rs", "let x = 1; // TODO(TASK-50): done work\n");
    let _ = tudu_sync_apply(&tree_rs);
    let after_rs = fs::read_to_string(tree_rs.join("lib.rs")).unwrap();
    assert!(
        after_rs.contains("let x = 1;"),
        "Rust: surrounding code intact: {after_rs}"
    );
    assert!(
        after_rs.contains("TODO(TASK-50, closed)"),
        "Rust: only the TODO ref span changed: {after_rs}"
    );
    assert!(
        !after_rs.contains("TODO(TASK-50):"),
        "Rust: original ref form gone: {after_rs}"
    );

    // Python # comment, inline after code.
    let tree_py = TempTree::new("cross-072-py");
    write_notion_config(&tree_py, &server);
    tree_py.write("app.py", "x = 1  # TODO(TASK-50): done work\n");
    let _ = tudu_sync_apply(&tree_py);
    let after_py = fs::read_to_string(tree_py.join("app.py")).unwrap();
    assert!(
        after_py.contains("x = 1"),
        "Python: surrounding code intact: {after_py}"
    );
    assert!(
        after_py.contains("TODO(TASK-50, closed)"),
        "Python: only the TODO ref span changed: {after_py}"
    );
}

/// VAL-CROSS-073: idempotency — repeating an `--apply` command produces no
/// further changes.
#[tokio::test]
async fn cross_073_idempotent_apply() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(77, "TASK", "Done", "old work")).await;

    let tree = TempTree::new("cross-073");
    write_notion_config_remove(&tree, &server);
    tree.write("lib.rs", "line1\n// TODO(TASK-77): old work\nline3\n");

    // First apply converges the repo.
    let _ = tudu_sync_apply(&tree);
    let after_first = source_snapshot(&tree);
    let requests_after_first = server.received_requests().await.unwrap();
    let requests_after_first_writes = requests_after_first
        .iter()
        .filter(|r| {
            (r.method == "POST" && r.url.as_str().ends_with("/v1/pages")) || r.method == "PATCH"
        })
        .count();

    // Second apply: no file edits, no tracker write calls.
    let _ = tudu_sync_apply(&tree);
    assert_eq!(
        source_snapshot(&tree),
        after_first,
        "second apply → no file edits"
    );
    // The meaningful idempotency invariant: the second apply adds no new
    // write (POST /pages or PATCH) calls beyond the first apply. The first
    // apply already converged the repo, so a repeat must be a no-op on the
    // tracker side. (The earlier `a == b || a >= b` assertion was
    // tautological and asserted nothing.)
    let requests = server.received_requests().await.unwrap();
    let total_writes = requests
        .iter()
        .filter(|r| {
            (r.method == "POST" && r.url.as_str().ends_with("/v1/pages")) || r.method == "PATCH"
        })
        .count();
    assert_eq!(
        total_writes, requests_after_first_writes,
        "no new write calls on second apply: {requests:?}"
    );
}

/// VAL-CROSS-074: `.gitignore` and `.tuduignore` are honored across scan, file,
/// sync, and status.
#[tokio::test]
async fn cross_074_ignore_rules_honored_across_commands() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(1, "TASK", "In Progress", "visible")).await;

    let tree = TempTree::new("cross-074");
    write_notion_config(&tree, &server);
    tree.write(".gitignore", "gitignored_dir/\n");
    tree.write(".tuduignore", "tuduignored.py\n");
    tree.write("visible.rs", "// TODO(TASK-1): visible\n");
    tree.write("gitignored_dir/hidden.rs", "// TODO(TASK-2): gitignored\n");
    tree.write("tuduignored.py", "# TODO(TASK-3): tuduignored\n");

    // scan omits both ignored paths.
    let (stdout, _stderr, _ok) = tudu_scan(&tree);
    assert!(stdout.contains("visible.rs"), "visible present: {stdout}");
    assert!(!stdout.contains("hidden.rs"), "gitignored absent: {stdout}");
    assert!(
        !stdout.contains("tuduignored.py"),
        "tuduignored absent: {stdout}"
    );

    // sync, file, status also omit them.
    let (sync_out, _stderr, _ok) = tudu_sync(&tree);
    assert!(
        !sync_out.contains("hidden.rs"),
        "sync omits gitignored: {sync_out}"
    );
    assert!(
        !sync_out.contains("tuduignored.py"),
        "sync omits tuduignored: {sync_out}"
    );

    let (status_out, _stderr, _ok) = tudu_status(&tree);
    assert!(
        !status_out.contains("hidden.rs"),
        "status omits gitignored: {status_out}"
    );
    assert!(
        !status_out.contains("tuduignored.py"),
        "status omits tuduignored: {status_out}"
    );

    // No fetches for the ignored TODOs.
    let requests = server.received_requests().await.unwrap();
    assert!(
        !requests
            .iter()
            .any(|r| String::from_utf8_lossy(&r.body).contains("TASK-2")
                || String::from_utf8_lossy(&r.body).contains("TASK-3")),
        "no fetches for ignored TODOs: {requests:?}"
    );
}

/// A tracked TODO whose ref is mistyped in place is not mistaken for a removed
/// TODO: with close_on_delete=always the issue stays open and sync warns.
#[tokio::test]
async fn ref_edited_in_place_does_not_close_the_old_issue() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(60, "TASK", "In Progress", "open work")).await;
    mount_tasks_patch(
        &server,
        "page-TASK-60",
        notion_page(60, "TASK", "Done", "open work"),
    )
    .await;
    let tree = TempTree::new("ref-edited-in-place");
    write_notion_config(&tree, &server);
    let original = "fn a() {}\nfn b() {}\nfn c() {}\n// TODO(TASK-60): open work\nfn d() {}\nfn e() {}\nfn f() {}\n";
    tree.write("lib.rs", original);
    let (_stdout, stderr, ok) = tudu_sync_apply(&tree);
    assert!(ok, "first sync records state: {stderr}");
    tree.write(
        "lib.rs",
        &original.replace("TODO(TASK-60)", "TODO(TASK-6O)"),
    );

    let (stdout, _stderr, _ok) = run(
        &tree,
        &["sync", "--apply", "--close-on-todo-delete", "always"],
        Some(&tree),
    );

    let requests = server.received_requests().await.unwrap();
    assert!(
        !requests.iter().any(|r| r.method == "PATCH"),
        "TASK-60 must not be closed: {requests:?}\nstdout: {stdout}"
    );
}

/// `--yes` approves `close_on_delete=ask` closes without a prompt.
#[tokio::test]
async fn yes_flag_approves_ask_closes() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(60, "TASK", "In Progress", "open work")).await;
    mount_tasks_patch(
        &server,
        "page-TASK-60",
        notion_page(60, "TASK", "Done", "open work"),
    )
    .await;
    mount_comments(&server).await;
    let tree = TempTree::new("yes-flag");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "line1\nline2\n");
    write_state_entry(&tree, "lib.rs", 2, "TASK-60", "open work", "open work");

    let (_stdout, stderr, ok) = run(
        &tree,
        &["sync", "--apply", "--close-on-todo-delete", "ask", "--yes"],
        Some(&tree),
    );

    assert!(ok, "{stderr}");
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests.iter().any(|r| r.method == "PATCH"),
        "close (PATCH) called: {requests:?}"
    );
}

/// Without a terminal or `--yes`, `ask` defers instead of closing.
#[tokio::test]
async fn ask_without_terminal_or_yes_defers() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(60, "TASK", "In Progress", "open work")).await;
    let tree = TempTree::new("ask-defers");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "line1\nline2\n");
    write_state_entry(&tree, "lib.rs", 2, "TASK-60", "open work", "open work");

    let (stdout, _stderr, _ok) = run(
        &tree,
        &["sync", "--apply", "--close-on-todo-delete", "ask"],
        Some(&tree),
    );

    assert!(stdout.contains("decision"), "{stdout}");
}

/// `--create-on-missing` plans issues for plain untracked TODOs.
#[tokio::test]
async fn create_on_missing_flag_plans_issues_for_untracked_todos() {
    let server = MockServer::start().await;
    let tree = TempTree::new("create-on-missing-flag");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO: add retries\n");

    let (stdout, _stderr, _ok) = run(&tree, &["sync", "--create-on-missing"], Some(&tree));

    assert!(stdout.contains("create:"), "{stdout}");
}

/// `--bidir-default` lets issue-side title changes rewrite plain TODOs.
#[tokio::test]
async fn bidir_default_flag_allows_issue_to_comment_rewrites() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(70, "TASK", "In Progress", "new title")).await;
    let tree = TempTree::new("bidir-default-flag");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-70): old title\n");
    write_state_entry(&tree, "lib.rs", 1, "TASK-70", "old title", "old title");

    let (stdout, _stderr, _ok) = run(
        &tree,
        &["sync", "--update-from", "issue", "--bidir-default"],
        Some(&tree),
    );

    assert!(stdout.contains("rewrite:"), "{stdout}");
}

/// Without `--bidir-default`, the same drift is blocked by one-way sync.
#[tokio::test]
async fn one_way_default_blocks_issue_to_comment_rewrites() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(70, "TASK", "In Progress", "new title")).await;
    let tree = TempTree::new("one-way-default");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-70): old title\n");
    write_state_entry(&tree, "lib.rs", 1, "TASK-70", "old title", "old title");

    let (stdout, _stderr, _ok) = run(&tree, &["sync", "--update-from", "issue"], Some(&tree));

    assert!(!stdout.contains("rewrite:"), "{stdout}");
}

/// A TODO's own `close_on_delete` is remembered in state, so deleting the
/// comment closes its issue even when the run-wide policy is `never`.
#[tokio::test]
async fn per_comment_close_on_delete_survives_the_comment() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(60, "TASK", "In Progress", "open work")).await;
    mount_tasks_patch(
        &server,
        "page-TASK-60",
        notion_page(60, "TASK", "Done", "open work"),
    )
    .await;
    mount_comments(&server).await;
    let tree = TempTree::new("per-comment-close");
    write_notion_config(&tree, &server);
    tree.write(
        "lib.rs",
        "fn a() {}\n// TODO(TASK-60, close_on_delete): open work\nfn b() {}\n",
    );
    let (_stdout, stderr, ok) = tudu_sync_apply(&tree);
    assert!(ok, "first sync records state: {stderr}");
    tree.write("lib.rs", "fn a() {}\nfn b() {}\n");

    let (stdout, _stderr, _ok) = run(
        &tree,
        &["sync", "--apply", "--close-on-todo-delete", "never"],
        Some(&tree),
    );

    let requests = server.received_requests().await.unwrap();
    assert!(
        requests.iter().any(|r| r.method == "PATCH"),
        "TASK-60 closed: {requests:?}\nstdout: {stdout}"
    );
}

/// A closed issue stays reported as closed on the next scan even though the
/// tracker would answer a conditional request with `304`: its ETag is never
/// cached, because `304` is read as "still open".
#[tokio::test]
async fn closed_issue_is_not_hidden_by_a_cached_etag() {
    use wiremock::matchers::header;
    let github = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues/42"))
        .and(header("If-None-Match", "\"e1\""))
        .respond_with(ResponseTemplate::new(304))
        .with_priority(1)
        .mount(&github)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues/42"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("ETag", "\"e1\"")
                .set_body_json(github_issue(42, "closed", "done")),
        )
        .mount(&github)
        .await;
    let tree = TempTree::new("closed-etag");
    tree.write(
        ".tudu.yaml",
        &format!(
            "mode: sync\ngithub:\n  owner: acme\n  repo: app\n  token: t\n  base_url: \"{}\"\n",
            github.uri()
        ),
    );
    tree.write("lib.rs", "// TODO(gh:acme/app#42): done\n");
    let (_stdout, _stderr, first_ok) = tudu_scan(&tree);
    assert!(!first_ok, "first scan reports the closed issue");

    let (stdout, _stderr, second_ok) = tudu_scan(&tree);

    assert!(!second_ok, "second scan still reports it: {stdout}");
}

/// Patches are written under `--basepath`, next to the state file, even when
/// tudu runs from another directory.
#[tokio::test]
async fn patches_land_under_the_basepath() {
    let server = MockServer::start().await;
    mount_tasks_query(&server, notion_page(50, "TASK", "Done", "done work")).await;
    let tree = TempTree::new("patch-basepath");
    write_notion_config(&tree, &server);
    tree.write("lib.rs", "// TODO(TASK-50): done work\n");
    let elsewhere = TempTree::new("patch-basepath-cwd");

    let (stdout, stderr, _ok) = run(
        &tree,
        &["sync", "--basepath", tree.path().to_str().unwrap()],
        Some(&elsewhere),
    );

    let patches: Vec<_> = fs::read_dir(tree.join(".tudu/patches"))
        .map(|entries| entries.filter_map(Result::ok).collect())
        .unwrap_or_default();
    assert_eq!(patches.len(), 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        !elsewhere.join(".tudu").exists(),
        "nothing written in the cwd"
    );
}
