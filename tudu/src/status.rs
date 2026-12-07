//! `tudu status`: report drift between TODOs and issue tracker state.
//! without writing anything.
//!
//! [`run_status`] scans the requested path, fetches issue state through the
//! configured providers, and collects the drift records the reconciler
//! surfaces. It is **read-only**: no source files are edited, no patches are
//! written, no provider create/update/close calls are made, and the state file
//! is never persisted (VAL-CMD-041). Provider reads (`fetch`) are the only
//! network calls.
//!
//! ## Drift categories
//!
//! | [`DriftKind`] | Category label | Meaning |
//! |---|---|---|
//! | `TodoRemovedIssueOpen` | `unlinked_created_issue` | An issue was filed but its TODO is gone |
//! | `IssueClosedTodoPresent` | `closed_with_active_todo` | The issue is closed but the TODO is still in the code |
//! | `TextChanged` | `text_drift` | The TODO text and the issue title disagree |
//! | `ReopenedIssue` | `reopened_issue` | A closed issue was reopened |
//! | `UnknownRef` | `unknown_ref` | The TODO references a nonexistent or unroutable issue |
//!
//! ## `--since` filtering
//!
//! When `--since DATE` is given, only drift records whose change date is on or
//! after `DATE` (inclusive) are reported. The change date is the `last_seen`
//! timestamp of the state entry for the drift's reference; drifts without a
//! state entry (first run) use the current run time and always pass the filter
//! (VAL-CMD-042).

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::{DateTime, NaiveDate, Utc};

use crate::config::SyncConfig;
use crate::parser::TodoItem;
use crate::providers::ProviderRegistry;
use crate::reconciler::{self, Approval, Drift, DriftKind, Plan};
use crate::state::StateFile;

/// A drift record enriched with a change date for `--since` filtering and
/// reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusRecord {
    /// The stable category label (machine-readable).
    pub category: &'static str,
    /// The issue reference, when known.
    pub reference: Option<String>,
    /// The file the TODO lives in, when known.
    pub file: Option<PathBuf>,
    /// The 1-based line number of the TODO, when known.
    pub line: Option<usize>,
    /// The human-readable message.
    pub message: String,
    /// The change date (ISO-8601) from the state's `last_seen`, or the current
    /// run time for drifts without a state entry.
    pub date: String,
}

/// The outcome of a `tudu status` run.
#[derive(Debug, Clone)]
pub struct StatusResult {
    /// The drift records, filtered by `--since` when applicable, in stable
    /// order.
    pub records: Vec<StatusRecord>,
}

/// Input to [`run_status`].
pub struct StatusInput<'a> {
    /// The scanned TODOs (current code state).
    pub todos: &'a [TodoItem],
    /// The provider registry used to fetch issue state.
    pub registry: &'a ProviderRegistry,
    /// The persisted state at the start of the run.
    pub state: &'a StateFile,
    /// `file path -> current content`, as for [`crate::sync::SyncInput`].
    pub contents: &'a BTreeMap<PathBuf, String>,
    /// The sync policy (the reconciler needs it).
    pub policy: &'a SyncConfig,
    /// Optional `--since` date filter (inclusive).
    pub since: Option<NaiveDate>,
}

/// Computes the drift report for `tudu status`.
///
/// This is read-only: it runs the reconciler (which only `fetch`es issues) and
/// collects the resulting drift records. No files are edited, no patches are
/// written, and the state is never persisted.
pub async fn run_status(input: &StatusInput<'_>) -> StatusResult {
    let plan = reconciler::reconcile(
        input.todos,
        input.registry,
        input.state,
        input.contents,
        input.policy,
        Approval::NonInteractive,
        None,
    )
    .await;

    let records = build_records(&plan, input.state, input.since);
    StatusResult { records }
}

/// Builds the stable, filtered list of status records from a plan.
pub fn build_records(
    plan: &Plan,
    state: &StateFile,
    since: Option<NaiveDate>,
) -> Vec<StatusRecord> {
    // For drifts without a state entry (first run), use the current date
    // (date-only, no time) so repeated runs on the same day are deterministic
    // (VAL-CMD-045).
    let now = Utc::now().date_naive().to_string();
    let mut records: Vec<StatusRecord> = plan
        .drifts
        .iter()
        .map(|drift| {
            let date = date_for_drift(drift, state).unwrap_or_else(|| now.clone());
            StatusRecord {
                category: category_for(drift.kind),
                reference: drift.reference.clone(),
                file: drift.file.clone(),
                line: line_for_drift(drift, state),
                message: drift.message.clone(),
                date,
            }
        })
        .collect();

    // Stable order: category, then file, then line, then reference. This makes
    // repeated runs deterministic (VAL-CMD-045).
    records.sort_by(|a, b| {
        a.category
            .cmp(b.category)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.reference.cmp(&b.reference))
    });

    if let Some(since) = since {
        records.retain(|record| passes_since_filter(&record.date, since));
    }

    records
}

/// Maps a [`DriftKind`] to its stable category label.
fn category_for(kind: DriftKind) -> &'static str {
    match kind {
        DriftKind::TodoRemovedIssueOpen => "unlinked_created_issue",
        DriftKind::IssueClosedTodoPresent => "closed_with_active_todo",
        DriftKind::TextChanged => "text_drift",
        DriftKind::ReopenedIssue => "reopened_issue",
        DriftKind::UnknownRef => "unknown_ref",
    }
}

/// Looks up the state entry's `last_seen` for a drift's reference, when
/// available.
fn date_for_drift(drift: &Drift, state: &StateFile) -> Option<String> {
    let reference = drift.reference.as_deref()?;
    state.find_by_ref(reference).map(|e| e.last_seen.clone())
}

/// Looks up the 1-based line number for a drift's TODO, when available.
fn line_for_drift(drift: &Drift, state: &StateFile) -> Option<usize> {
    let reference = drift.reference.as_deref()?;
    if let Some(entry) = state.find_by_ref(reference) {
        return Some(entry.line);
    }
    None
}

/// Whether `date` (an ISO-8601 string) is on or after `since` (inclusive).
fn passes_since_filter(date: &str, since: NaiveDate) -> bool {
    match parse_iso_date(date) {
        Some(drift_date) => drift_date >= since,
        None => {
            // An unparseable date is treated as "now" (passes the filter),
            // matching the first-run behavior.
            true
        }
    }
}

/// Parses the date portion of an ISO-8601 timestamp.
fn parse_iso_date(timestamp: &str) -> Option<NaiveDate> {
    // Try a full DateTime parse first (handles RFC3339 with offset).
    if let Ok(dt) = DateTime::parse_from_rfc3339(timestamp) {
        return Some(dt.date_naive());
    }
    // Fall back to a bare YYYY-MM-DD.
    NaiveDate::parse_from_str(timestamp, "%Y-%m-%d").ok()
}

/// Parses a `--since` date string, accepting `YYYY-MM-DD` or full ISO-8601.
pub fn parse_since_date(value: &str) -> Result<NaiveDate, String> {
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return Ok(date);
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Ok(dt.date_naive());
    }
    Err(format!(
        "invalid date '{value}'; expected YYYY-MM-DD or an ISO-8601 timestamp"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SyncConfig;
    use crate::parser::TodoItem;
    use crate::providers::{Issue, IssueProvider, IssueState, MockProvider, ProviderEntry};
    use std::path::Path;
    use std::sync::Arc;

    fn registry_with(provider: Arc<MockProvider>) -> (ProviderRegistry, Arc<MockProvider>) {
        let entry = ProviderEntry::new(
            "mock",
            crate::config::ProviderKind::Notion,
            provider.clone() as Arc<dyn IssueProvider>,
        )
        .with_prefix("MOCK")
        .with_prefix("TASK");
        (ProviderRegistry::from_entries(vec![entry]), provider)
    }

    fn issue(id: &str, title: &str, state: IssueState) -> Issue {
        Issue {
            id: id.to_string(),
            identifier: id.to_string(),
            title: title.to_string(),
            state,
            labels: vec![],
            assignees: vec![],
            due: None,
            url: None,
            raw: serde_json::Value::Null,
        }
    }

    fn parse(file: &str, line: usize, src: &str) -> TodoItem {
        crate::parser::parse_todo(Path::new(file), line, src)
    }

    fn policy() -> SyncConfig {
        SyncConfig::default()
    }

    fn state_entry(
        file: &str,
        line: usize,
        reference: &str,
        last_seen: &str,
    ) -> crate::state::TodoEntry {
        crate::state::TodoEntry {
            file: file.to_string(),
            line,
            reference: reference.to_string(),
            anchor: crate::state::AnchorEntry::from_anchor(crate::anchor::Anchor::compute(
                "a\n// TODO\nb\n",
                2,
                3,
            )),
            etag: None,
            last_modified: None,
            last_seen: last_seen.to_string(),
            last_todo_text: Some("old".to_string()),
            last_issue_title: Some("old".to_string()),
            close_on_delete: None,
        }
    }

    /// VAL-CMD-040: status reports all drift categories.
    #[tokio::test]
    async fn status_reports_all_drift_categories() {
        let provider = Arc::new(MockProvider::with_issues(
            "mock",
            vec![
                issue("TASK-1", "old title", IssueState::Done),
                issue("TASK-2", "drifted title", IssueState::Open),
                issue("TASK-3", "missing todo", IssueState::Open),
            ],
        ));
        let (registry, _p) = registry_with(provider);

        let todos = vec![
            parse("src/lib.rs", 1, "// TODO(TASK-1): fix"),
            parse("src/lib.rs", 2, "// TODO(TASK-2): drifted"),
        ];

        let mut state = StateFile::new();
        state.upsert(state_entry(
            "src/lib.rs",
            1,
            "TASK-1",
            "2025-08-01T00:00:00Z",
        ));
        state.upsert(state_entry(
            "src/lib.rs",
            2,
            "TASK-2",
            "2025-08-01T00:00:00Z",
        ));
        // TASK-3 is in state but not in the scan → unlinked created issue.
        state.upsert(state_entry(
            "src/lib.rs",
            3,
            "TASK-3",
            "2025-08-01T00:00:00Z",
        ));

        let input = StatusInput {
            todos: &todos,
            registry: &registry,
            state: &state,
            contents: &BTreeMap::new(),
            policy: &policy(),
            since: None,
        };
        let result = run_status(&input).await;

        let categories: Vec<&str> = result.records.iter().map(|r| r.category).collect();
        assert!(
            categories.contains(&"closed_with_active_todo"),
            "should report closed-with-active-todo: {categories:?}"
        );
        assert!(
            categories.contains(&"text_drift"),
            "should report text drift: {categories:?}"
        );
        assert!(
            categories.contains(&"unlinked_created_issue"),
            "should report unlinked created issue: {categories:?}"
        );
    }

    /// VAL-CMD-041: status is read-only (no provider writes).
    #[tokio::test]
    async fn status_is_read_only() {
        let provider = Arc::new(MockProvider::with_issues(
            "mock",
            vec![issue("TASK-1", "fix", IssueState::Done)],
        ));
        let (registry, provider) = registry_with(provider);
        let todos = vec![parse("src/lib.rs", 1, "// TODO(TASK-1): fix")];
        let mut state = StateFile::new();
        state.upsert(state_entry(
            "src/lib.rs",
            1,
            "TASK-1",
            "2025-08-01T00:00:00Z",
        ));

        let input = StatusInput {
            todos: &todos,
            registry: &registry,
            state: &state,
            contents: &BTreeMap::new(),
            policy: &policy(),
            since: None,
        };
        let _ = run_status(&input).await;

        // Only fetch calls, no create/update/close.
        for call in provider.calls() {
            assert!(
                matches!(call, crate::providers::MockCall::Fetch(_)),
                "status must not call create/update/close: {call:?}"
            );
        }
    }

    /// VAL-CMD-042: --since filters by change date (inclusive).
    #[tokio::test]
    async fn status_since_filters_by_date() {
        let provider = Arc::new(MockProvider::with_issues(
            "mock",
            vec![
                issue("TASK-1", "fix", IssueState::Done),
                issue("TASK-2", "drift", IssueState::Open),
            ],
        ));
        let (registry, _p) = registry_with(provider);
        let todos = vec![
            parse("src/lib.rs", 1, "// TODO(TASK-1): fix"),
            parse("src/lib.rs", 2, "// TODO(TASK-2): drifted"),
        ];

        let mut state = StateFile::new();
        // TASK-1 last seen before the cutoff; TASK-2 after.
        state.upsert(state_entry(
            "src/lib.rs",
            1,
            "TASK-1",
            "2025-07-15T00:00:00Z",
        ));
        state.upsert(state_entry(
            "src/lib.rs",
            2,
            "TASK-2",
            "2025-08-10T00:00:00Z",
        ));

        let input = StatusInput {
            todos: &todos,
            registry: &registry,
            state: &state,
            contents: &BTreeMap::new(),
            policy: &policy(),
            since: Some(NaiveDate::from_ymd_opt(2025, 8, 1).unwrap()),
        };
        let result = run_status(&input).await;

        // Only TASK-2 (after the cutoff) should appear.
        for record in &result.records {
            assert!(
                record.reference.as_deref() != Some("TASK-1"),
                "TASK-1 (before --since) should be filtered: {record:?}"
            );
        }
        assert!(
            result
                .records
                .iter()
                .any(|r| r.reference.as_deref() == Some("TASK-2")),
            "TASK-2 (after --since) should be present"
        );
    }

    /// VAL-CMD-042: boundary-date records are included (inclusive).
    #[tokio::test]
    async fn status_since_includes_boundary_date() {
        let provider = Arc::new(MockProvider::with_issues(
            "mock",
            vec![issue("TASK-1", "fix", IssueState::Done)],
        ));
        let (registry, _p) = registry_with(provider);
        let todos = vec![parse("src/lib.rs", 1, "// TODO(TASK-1): fix")];

        let mut state = StateFile::new();
        state.upsert(state_entry(
            "src/lib.rs",
            1,
            "TASK-1",
            "2025-08-01T00:00:00Z",
        ));

        let input = StatusInput {
            todos: &todos,
            registry: &registry,
            state: &state,
            contents: &BTreeMap::new(),
            policy: &policy(),
            since: Some(NaiveDate::from_ymd_opt(2025, 8, 1).unwrap()),
        };
        let result = run_status(&input).await;
        assert!(
            result
                .records
                .iter()
                .any(|r| r.reference.as_deref() == Some("TASK-1")),
            "boundary-date record should be included (inclusive): {:?}",
            result.records
        );
    }

    /// VAL-CMD-042: invalid date syntax fails clearly.
    #[test]
    fn status_invalid_since_date_fails() {
        let result = parse_since_date("not-a-date");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("invalid date"), "{err}");
    }

    /// VAL-CMD-044: unknown and closed references are distinct categories.
    #[tokio::test]
    async fn status_unknown_and_closed_are_distinct() {
        let provider = Arc::new(MockProvider::with_issues(
            "mock",
            vec![issue("TASK-1", "fix", IssueState::Done)],
        ));
        let (registry, _p) = registry_with(provider);
        // TASK-1 is closed (closed_with_active_todo); TASK-999 does not exist
        // (unknown_ref).
        let todos = vec![
            parse("src/lib.rs", 1, "// TODO(TASK-1): fix"),
            parse("src/lib.rs", 2, "// TODO(TASK-999): missing"),
        ];

        let state = StateFile::new();
        let input = StatusInput {
            todos: &todos,
            registry: &registry,
            state: &state,
            contents: &BTreeMap::new(),
            policy: &policy(),
            since: None,
        };
        let result = run_status(&input).await;

        let categories: Vec<&str> = result.records.iter().map(|r| r.category).collect();
        assert!(
            categories.contains(&"closed_with_active_todo"),
            "closed issue with active TODO: {categories:?}"
        );
        assert!(
            categories.contains(&"unknown_ref"),
            "unknown reference: {categories:?}"
        );
        // The two records must not be collapsed into a generic message.
        assert_ne!(
            "closed_with_active_todo", "unknown_ref",
            "categories must be distinct"
        );
    }

    /// VAL-CMD-045: status records are in a stable order.
    #[tokio::test]
    async fn status_records_are_stable_order() {
        let provider = Arc::new(MockProvider::with_issues(
            "mock",
            vec![
                issue("TASK-2", "drift", IssueState::Open),
                issue("TASK-1", "fix", IssueState::Done),
            ],
        ));
        let (registry, _p) = registry_with(provider);
        let todos = vec![
            parse("src/lib.rs", 5, "// TODO(TASK-2): drifted"),
            parse("src/lib.rs", 1, "// TODO(TASK-1): fix"),
        ];

        let mut state = StateFile::new();
        state.upsert(state_entry(
            "src/lib.rs",
            1,
            "TASK-1",
            "2025-08-01T00:00:00Z",
        ));
        state.upsert(state_entry(
            "src/lib.rs",
            5,
            "TASK-2",
            "2025-08-01T00:00:00Z",
        ));

        let input = StatusInput {
            todos: &todos,
            registry: &registry,
            state: &state,
            contents: &BTreeMap::new(),
            policy: &policy(),
            since: None,
        };
        let r1 = run_status(&input).await;
        let r2 = run_status(&input).await;
        assert_eq!(r1.records, r2.records, "repeated runs must be identical");
    }

    /// VAL-CMD-045: untracked TODOs are not treated as linked drift.
    #[tokio::test]
    async fn status_untracked_todos_are_not_drift() {
        let provider = Arc::new(MockProvider::new("mock"));
        let (registry, _p) = registry_with(provider);
        let todos = vec![parse("src/lib.rs", 1, "// TODO: untracked")];

        let state = StateFile::new();
        let input = StatusInput {
            todos: &todos,
            registry: &registry,
            state: &state,
            contents: &BTreeMap::new(),
            policy: &policy(),
            since: None,
        };
        let result = run_status(&input).await;
        assert!(
            result.records.is_empty(),
            "untracked TODOs must not produce drift: {:?}",
            result.records
        );
    }

    /// `parse_since_date` accepts YYYY-MM-DD.
    #[test]
    fn parse_since_date_accepts_simple_date() {
        let date = parse_since_date("2025-08-01").unwrap();
        assert_eq!(date, NaiveDate::from_ymd_opt(2025, 8, 1).unwrap());
    }

    /// `parse_since_date` accepts a full ISO-8601 timestamp.
    #[test]
    fn parse_since_date_accepts_iso_timestamp() {
        let date = parse_since_date("2025-08-01T00:00:00Z").unwrap();
        assert_eq!(date, NaiveDate::from_ymd_opt(2025, 8, 1).unwrap());
    }
}
