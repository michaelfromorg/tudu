//! Sync engine: orchestrate reconcile → write → provider calls → state.
//!
//! [`run_sync`] is the library-level entry point the `tudu sync`/`tudu file`
//! CLI commands build on, and the surface the end-to-end flows (create, close,
//! annotate) are tested against with a [`MockProvider`]. It never reaches the
//! network on its own: every provider call goes through the
//! [`ProviderRegistry`] the caller assembles.
//!
//! ## Modes
//!
//! - `apply = false` (dry-run / patch mode): writes unified-diff patches to
//!   `patch_dir` and makes **no** provider mutations and **no** source edits
//!   (VAL-SYNC-064, VAL-CMD-003).
//! - `apply = true`: posts tracker mutations (create/update/close), rewrites
//!   the source files in place, and persists the updated state.
//!
//! ## Idempotency
//!
//! Because the reconciler emits `Noop` for an agreeing TODO ↔ issue pair and
//! the writer emits no diff for an already-converged line, a second `run_sync`
//! with the same inputs produces no patches and no edits (VAL-SYNC-043,
//! VAL-SYNC-044).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::Utc;

use crate::anchor::Anchor;
use crate::config::SyncConfig;
use crate::parser::TodoItem;
use crate::providers::{Issue, ProviderRegistry};
use crate::reconciler::{self, Action, Approval, Plan};
use crate::state::{AnchorEntry, StateFile, TodoEntry};
use crate::writer::{EditKind, FileEdit, WriteInput, WriteResult};

/// Input to [`run_sync`].
pub struct SyncInput<'a> {
    /// The scanned TODOs (current code state).
    pub todos: &'a [TodoItem],
    /// The provider registry used to fetch/mutate issues.
    pub registry: &'a ProviderRegistry,
    /// The persisted state at the start of the run.
    pub state: &'a StateFile,
    /// The sync policy.
    pub policy: &'a SyncConfig,
    /// `file path -> current content` for every file the writer may edit.
    pub contents: &'a BTreeMap<PathBuf, String>,
    /// Approval for `close_on_delete=ask` decisions.
    pub approval: Approval,
    /// Whether to apply edits/mutations in place (`true`) or write patches
    /// (`false`).
    pub apply: bool,
}

/// The outcome of a sync run.
#[derive(Debug, Clone)]
pub struct SyncResult {
    /// The reconciled plan.
    pub plan: Plan,
    /// The writer's result (patches written or files edited).
    pub writes: WriteResult,
    /// The updated state to persist (caller writes it to disk).
    pub new_state: StateFile,
    /// Issues created during the run (`ref -> Issue`), for reporting.
    pub created: Vec<Issue>,
    /// References closed during the run, for reporting.
    pub closed: Vec<String>,
    /// References updated during the run, for reporting.
    pub updated: Vec<String>,
    /// Errors surfaced during the run (provider failures, lost anchors).
    pub errors: Vec<String>,
}

/// Runs one sync pass: reconcile, write, mutate providers, update state.
pub async fn run_sync(input: &SyncInput<'_>) -> SyncResult {
    let plan = reconciler::reconcile(
        input.todos,
        input.registry,
        input.state,
        input.policy,
        input.approval,
    )
    .await;

    let mut file_edits: Vec<FileEdit> = plan.file_edits(input.todos);
    let mut created: Vec<Issue> = Vec::new();
    let mut closed: Vec<String> = Vec::new();
    let mut updated: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut new_state = input.state.clone();

    if input.apply {
        // Execute provider-side actions and collect the resulting file edits.
        for action in &plan.actions {
            match action {
                Action::Create {
                    target,
                    new_issue,
                    provider,
                } => {
                    let Some(entry) = input.registry.named(provider) else {
                        errors.push(format!("provider '{provider}' not configured for create"));
                        continue;
                    };
                    match entry.provider.create(new_issue.clone()).await {
                        Ok(issue) => {
                            let new_ref = entry.provider.to_ref(&issue);
                            file_edits.push(FileEdit {
                                file: target.file.clone(),
                                line: target.line,
                                comment_text: comment_text_for_todo(input.todos, target),
                                kind: EditKind::RewriteRef {
                                    new_ref: new_ref.clone(),
                                },
                            });
                            created.push(issue.clone());
                            // Persist state for the newly tracked TODO.
                            upsert_state(
                                &mut new_state,
                                &target.file,
                                target.line,
                                &new_ref,
                                input.policy.anchor_context_lines,
                                input.contents,
                                Some(new_issue.title.as_str()),
                                Some(&issue.title),
                            );
                        }
                        Err(error) => errors.push(format!("create for {provider} failed: {error}")),
                    }
                }
                Action::UpdateIssue {
                    target,
                    patch,
                    provider,
                } => {
                    let Some(reference) = target.reference.as_deref() else {
                        continue;
                    };
                    let Some(entry) = input.registry.named(provider) else {
                        errors.push(format!("provider '{provider}' not configured for update"));
                        continue;
                    };
                    match entry.provider.update(reference, patch.clone()).await {
                        Ok(issue) => {
                            updated.push(reference.to_string());
                            let todo_text =
                                patch.title.as_deref().unwrap_or(&issue.title).to_string();
                            upsert_state(
                                &mut new_state,
                                &target.file,
                                target.line,
                                reference,
                                input.policy.anchor_context_lines,
                                input.contents,
                                Some(&todo_text),
                                Some(&issue.title),
                            );
                        }
                        Err(error) => {
                            errors.push(format!("update for {reference} failed: {error}"))
                        }
                    }
                }
                Action::Close {
                    reference,
                    reason,
                    provider,
                } => {
                    let Some(entry) = input.registry.named(provider) else {
                        errors.push(format!("provider '{provider}' not configured for close"));
                        continue;
                    };
                    match entry.provider.close(reference, *reason).await {
                        Ok(_) => {
                            closed.push(reference.to_string());
                            // VAL-SYNC-062: state no longer contains the TODO.
                            new_state.remove(&entry_file_for(input, reference), reference);
                        }
                        Err(error) => errors.push(format!("close for {reference} failed: {error}")),
                    }
                }
                Action::Error { message, .. } => errors.push(message.clone()),
                _ => {}
            }
        }

        // Update state for fetched tracked TODOs that were not created/closed.
        for (reference, issue) in &plan.fetched_issues {
            let Some(todo) = todo_for(input.todos, reference) else {
                continue;
            };
            // Skip refs already handled above (created/updated/closed).
            if created.iter().any(|i| i.identifier == *reference)
                || updated.iter().any(|r| r == reference)
                || closed.iter().any(|r| r == reference)
            {
                continue;
            }
            let todo_text = reconciler::todo_human_text(todo);
            upsert_state(
                &mut new_state,
                &todo.file_path,
                todo.line_number,
                reference,
                input.policy.anchor_context_lines,
                input.contents,
                Some(&todo_text),
                Some(&issue.title),
            );
        }
    }

    // Write file edits (patches or in-place). In patch mode no provider calls
    // were made and no state changes are committed.
    let writes = if file_edits.is_empty() {
        WriteResult::default()
    } else {
        crate::writer::write_edits(&WriteInput {
            edits: &file_edits,
            contents: input.contents,
            patch_dir: &input.policy.patch_dir,
            apply: input.apply,
        })
        .unwrap_or_default()
    };

    SyncResult {
        plan,
        writes,
        new_state,
        created,
        closed,
        updated,
        errors,
    }
}

/// Finds the scanned TODO carrying `reference`.
fn todo_for<'a>(todos: &'a [TodoItem], reference: &str) -> Option<&'a TodoItem> {
    todos
        .iter()
        .find(|todo| todo.issue_ref() == Some(reference))
}

/// The delimiter-stripped comment text for the TODO at `target`.
fn comment_text_for_todo(todos: &[TodoItem], target: &crate::reconciler::TodoTarget) -> String {
    todos
        .iter()
        .find(|todo| todo.file_path == target.file && todo.line_number == target.line)
        .map(|todo| todo.comment_text.clone())
        .unwrap_or_default()
}

/// Best-effort file path for a state entry being closed: the path stored in
/// state, or the path of the current TODO carrying the ref, or the ref itself.
fn entry_file_for(input: &SyncInput<'_>, reference: &str) -> String {
    if let Some(entry) = input.state.find_by_ref(reference) {
        return entry.file.clone();
    }
    if let Some(todo) = todo_for(input.todos, reference) {
        return todo.file_path.to_string_lossy().to_string();
    }
    reference.to_string()
}

/// Inserts or replaces a state entry for `(file, reference)`.
#[allow(clippy::too_many_arguments)]
fn upsert_state(
    state: &mut StateFile,
    file: &Path,
    line: usize,
    reference: &str,
    n: usize,
    contents: &BTreeMap<PathBuf, String>,
    last_todo_text: Option<&str>,
    last_issue_title: Option<&str>,
) {
    let content = contents.get(file).map(String::as_str).unwrap_or("");
    let anchor = Anchor::compute(content, line, n);
    state.upsert(TodoEntry {
        file: file.to_string_lossy().to_string(),
        line,
        reference: reference.to_string(),
        anchor: AnchorEntry::from_anchor(anchor),
        etag: None,
        last_seen: Utc::now().to_rfc3339(),
        last_todo_text: last_todo_text.map(str::to_string),
        last_issue_title: last_issue_title.map(str::to_string),
    });
}

/// Computes the anchor for a TODO using the configured window size.
///
/// VAL-SYNC-070: the anchor window size is honored from config.
pub fn compute_todo_anchor(todo: &TodoItem, content: &str, policy: &SyncConfig) -> Anchor {
    Anchor::compute(content, todo.line_number, policy.anchor_context_lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CloseOnTodoDelete, ClosedIssueAction, SyncDirection, UpdateFrom};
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

    /// VAL-SYNC-061: end-to-end create flow (new → Create → rewrite).
    #[tokio::test]
    async fn e2e_create_flow() {
        let dir = tempdir("create");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        let provider = Arc::new(MockProvider::new("mock"));
        let (registry, provider) = registry_with(provider);
        let body = "line1\n// TODO(new): implement X\nline3\n".to_string();
        std::fs::write(&src, &body).unwrap();
        let todos = vec![parse(&src_str, 2, "// TODO(new): implement X")];
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.clone());
        let input = SyncInput {
            todos: &todos,
            registry: &registry,
            state: &StateFile::new(),
            policy: &policy(),
            contents: &map,
            approval: Approval::NonInteractive,
            apply: true,
        };
        let result = run_sync(&input).await;
        assert_eq!(result.created.len(), 1);
        assert_eq!(result.created[0].identifier, "MOCK-1");
        // Source rewritten with the new id.
        assert_eq!(result.writes.applied, vec![src.clone()]);
        assert_eq!(
            std::fs::read_to_string(&src).unwrap(),
            "line1\n// TODO(MOCK-1): implement X\nline3\n"
        );
        // State updated with the new ref.
        assert!(
            result
                .new_state
                .todos
                .iter()
                .any(|e| e.reference == "MOCK-1")
        );

        // Idempotent: a second run with the rewritten file is a no-op.
        let new_body = std::fs::read_to_string(&src).unwrap();
        let todos2 = vec![parse(&src_str, 2, "// TODO(MOCK-1): implement X")];
        let provider2 = Arc::new(MockProvider::with_issues(
            "mock",
            vec![issue("MOCK-1", "implement X", IssueState::Open)],
        ));
        let (registry2, _p2) = registry_with(provider2);
        let mut map2 = BTreeMap::new();
        map2.insert(src.clone(), new_body);
        let input2 = SyncInput {
            todos: &todos2,
            registry: &registry2,
            state: &result.new_state,
            policy: &policy(),
            contents: &map2,
            approval: Approval::NonInteractive,
            apply: true,
        };
        let result2 = run_sync(&input2).await;
        assert!(
            result2.writes.applied.is_empty(),
            "{:?}",
            result2.writes.applied
        );
        assert!(result2.created.is_empty());
        // The create call was recorded on the first provider.
        assert!(
            provider
                .calls()
                .iter()
                .any(|c| matches!(c, crate::providers::MockCall::Create(_)))
        );
    }

    /// VAL-SYNC-062: end-to-end close flow (remove TODO → Close issue).
    #[tokio::test]
    async fn e2e_close_flow() {
        let provider = Arc::new(MockProvider::with_issues(
            "mock",
            vec![issue("TASK-1", "fix", IssueState::Open)],
        ));
        let (registry, provider) = registry_with(provider);
        let mut state = StateFile::new();
        state.upsert(crate::state::TodoEntry {
            file: "src/lib.rs".to_string(),
            line: 2,
            reference: "TASK-1".to_string(),
            anchor: crate::state::AnchorEntry::from_anchor(crate::anchor::Anchor::compute(
                "a\n// TODO(TASK-1): fix\nb\n",
                2,
                3,
            )),
            etag: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: Some("fix".to_string()),
            last_issue_title: Some("fix".to_string()),
        });
        let mut p = policy();
        p.close_on_todo_delete = CloseOnTodoDelete::Always;
        let input = SyncInput {
            todos: &[],
            registry: &registry,
            state: &state,
            policy: &p,
            contents: &BTreeMap::new(),
            approval: Approval::NonInteractive,
            apply: true,
        };
        let result = run_sync(&input).await;
        assert_eq!(result.closed, vec!["TASK-1"]);
        assert!(
            result.new_state.todos.is_empty(),
            "state no longer contains the TODO"
        );
        assert!(
            provider.calls().iter().any(
                |c| matches!(c, crate::providers::MockCall::Close { id, .. } if id == "TASK-1")
            )
        );
    }

    /// VAL-SYNC-063: end-to-end annotate flow (closed issue → annotate TODO).
    #[tokio::test]
    async fn e2e_annotate_flow() {
        let dir = tempdir("annotate");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        let provider = Arc::new(MockProvider::with_issues(
            "mock",
            vec![issue("TASK-1", "fix", IssueState::Done)],
        ));
        let (registry, provider) = registry_with(provider);
        let body = "line1\n// TODO(TASK-1): fix\nline3\n".to_string();
        std::fs::write(&src, &body).unwrap();
        let todos = vec![parse(&src_str, 2, "// TODO(TASK-1): fix")];
        let mut p = policy();
        p.closed_issue_action = ClosedIssueAction::Annotate;
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body);
        let input = SyncInput {
            todos: &todos,
            registry: &registry,
            state: &StateFile::new(),
            policy: &p,
            contents: &map,
            approval: Approval::NonInteractive,
            apply: true,
        };
        let result = run_sync(&input).await;
        assert!(!result.writes.applied.is_empty());
        assert_eq!(
            std::fs::read_to_string(&src).unwrap(),
            "line1\n// TODO(TASK-1, closed): fix\nline3\n"
        );
        assert!(
            provider
                .calls()
                .iter()
                .all(|c| !matches!(c, crate::providers::MockCall::Close { .. }))
        );
        assert!(
            result
                .new_state
                .todos
                .iter()
                .any(|e| e.reference == "TASK-1")
        );
    }

    /// VAL-SYNC-064: patch-only run leaves repo untouched.
    #[tokio::test]
    async fn patch_only_leaves_repo_untouched() {
        let dir = tempdir("patch-only-sync");
        let src = dir.join("src/lib.rs");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        let body = "line1\n// TODO(TASK-1): old\nline3\n";
        std::fs::write(&src, body).unwrap();
        let provider = Arc::new(MockProvider::with_issues(
            "mock",
            vec![issue("TASK-1", "new", IssueState::Open)],
        ));
        let (registry, provider) = registry_with(provider);
        let todos = vec![parse("src/lib.rs", 2, "// TODO(TASK-1): old")];
        let mut state = StateFile::new();
        state.upsert(crate::state::TodoEntry {
            file: "src/lib.rs".to_string(),
            line: 2,
            reference: "TASK-1".to_string(),
            anchor: crate::state::AnchorEntry::from_anchor(crate::anchor::Anchor::compute(
                body, 2, 3,
            )),
            etag: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: Some("old".to_string()),
            last_issue_title: Some("old".to_string()),
        });
        let mut p = policy();
        p.update_from = UpdateFrom::Issue;
        p.default_direction = SyncDirection::Bidir;
        p.patch_dir = dir.join("patches");
        let mut map = BTreeMap::new();
        map.insert(PathBuf::from("src/lib.rs"), body.to_string());
        let input = SyncInput {
            todos: &todos,
            registry: &registry,
            state: &state,
            policy: &p,
            contents: &map,
            approval: Approval::NonInteractive,
            apply: false,
        };
        let result = run_sync(&input).await;
        assert_eq!(std::fs::read_to_string(&src).unwrap(), body);
        assert_eq!(result.writes.patches.len(), 1);
        assert!(
            provider
                .calls()
                .iter()
                .all(|c| matches!(c, crate::providers::MockCall::Fetch(_)))
        );
    }

    /// VAL-SYNC-044: patch-then-apply converges (third run is a no-op).
    #[tokio::test]
    async fn patch_then_apply_converges() {
        let dir = tempdir("converge");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        let body = "line1\n// TODO(TASK-1): old\nline3\n";
        std::fs::write(&src, body).unwrap();
        let provider = Arc::new(MockProvider::with_issues(
            "mock",
            vec![issue("TASK-1", "new", IssueState::Open)],
        ));
        let (registry, _provider) = registry_with(provider);
        let todos = vec![parse(&src_str, 2, "// TODO(TASK-1): old")];
        let mut state = StateFile::new();
        state.upsert(crate::state::TodoEntry {
            file: src_str.clone(),
            line: 2,
            reference: "TASK-1".to_string(),
            anchor: crate::state::AnchorEntry::from_anchor(crate::anchor::Anchor::compute(
                body, 2, 3,
            )),
            etag: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: Some("old".to_string()),
            last_issue_title: Some("old".to_string()),
        });
        let mut p = policy();
        p.update_from = UpdateFrom::Issue;
        p.default_direction = SyncDirection::Bidir;
        p.patch_dir = dir.join("patches");
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.to_string());

        // Run 1: patch mode.
        let r1 = run_sync(&SyncInput {
            todos: &todos,
            registry: &registry,
            state: &state,
            policy: &p,
            contents: &map,
            approval: Approval::NonInteractive,
            apply: false,
        })
        .await;
        assert_eq!(r1.writes.patches.len(), 1);

        // Run 2: apply mode with the rewritten content.
        let new_body = "line1\n// TODO(TASK-1): new\nline3\n".to_string();
        std::fs::write(&src, &new_body).unwrap();
        let todos2 = vec![parse(&src_str, 2, "// TODO(TASK-1): new")];
        let mut map2 = BTreeMap::new();
        map2.insert(src.clone(), new_body.clone());
        let r2 = run_sync(&SyncInput {
            todos: &todos2,
            registry: &registry,
            state: &r1.new_state,
            policy: &p,
            contents: &map2,
            approval: Approval::NonInteractive,
            apply: true,
        })
        .await;
        assert_eq!(std::fs::read_to_string(&src).unwrap(), new_body);

        // Run 3: should be a no-op.
        let todos3 = vec![parse(&src_str, 2, "// TODO(TASK-1): new")];
        let mut map3 = BTreeMap::new();
        map3.insert(src.clone(), new_body.clone());
        let r3 = run_sync(&SyncInput {
            todos: &todos3,
            registry: &registry,
            state: &r2.new_state,
            policy: &p,
            contents: &map3,
            approval: Approval::NonInteractive,
            apply: true,
        })
        .await;
        assert!(r3.writes.applied.is_empty(), "{:?}", r3.writes.applied);
    }

    /// VAL-SYNC-070: anchor window size honored from config.
    #[test]
    fn anchor_window_size_honored_from_config() {
        // Content differs at line ±4, so N=3 and N=5 hashes differ.
        let content = "l0\nl1\nl2\nl3\n// TODO(TASK-1): fix\nl5\nl6\nl7\nl8\n";
        let todo = parse("src/lib.rs", 5, "// TODO(TASK-1): fix");
        let mut p3 = policy();
        p3.anchor_context_lines = 3;
        let mut p5 = policy();
        p5.anchor_context_lines = 5;
        let a3 = compute_todo_anchor(&todo, content, &p3);
        let a5 = compute_todo_anchor(&todo, content, &p5);
        assert_ne!(
            a3.context_hash, a5.context_hash,
            "config N must flow through"
        );
    }

    fn tempdir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tudu-sync-test-{label}-{}-{}-{}",
            std::process::id(),
            nanos,
            id
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }
}
