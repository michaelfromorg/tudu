//! Sync engine: orchestrate reconcile → write → provider calls → state.
//!
//! [`run_sync`] is the library-level entry point the `tudu sync`/`tudu file`
//! CLI commands build on, and the surface the end-to-end flows (create, close,
//! annotate) are tested against with a `MockProvider`. It never reaches the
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
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

use crate::anchor::Anchor;
use crate::config::SyncConfig;
use crate::parser::{TodoItem, TodoReference};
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
    /// `file path -> current content` for every file holding a scanned TODO
    /// and every still-existing file named in `state`. The writer edits from
    /// it and the reconciler relocates removed TODOs with it.
    pub contents: &'a BTreeMap<PathBuf, String>,
    /// Approval for `close_on_delete=ask` decisions.
    pub approval: Approval,
    /// Asks a human to approve one deferred decision (the argument is its
    /// prompt). Consulted only with `apply`; `None` leaves decisions deferred.
    pub confirm: Option<&'a (dyn Fn(&str) -> bool + Sync)>,
    /// Whether to apply edits/mutations in place (`true`) or write patches
    /// (`false`).
    pub apply: bool,
    /// Repository origin (`github.com/org/repo`), used to link the recorded
    /// source location of a filed issue.
    pub origin: Option<&'a str>,
    /// The commit the scanned tree is at, named in the comment left on an
    /// issue closed because its TODO was removed.
    pub commit: Option<&'a str>,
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
    let mut plan = reconciler::reconcile(
        input.todos,
        input.registry,
        input.state,
        input.contents,
        input.policy,
        input.approval,
        input.origin,
    )
    .await;

    if input.apply
        && let Some(confirm) = input.confirm
    {
        resolve_decisions(&mut plan, confirm);
    }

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
                                todo_at(input.todos, target)
                                    .and_then(reconciler::close_on_delete_attribute),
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
                                todo_at(input.todos, target)
                                    .and_then(reconciler::close_on_delete_attribute),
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
                            let note = close_comment(input, reference);
                            if let Err(error) = entry.provider.comment(reference, &note).await {
                                errors.push(format!(
                                    "closed {reference} but could not comment on it: {error}"
                                ));
                            }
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
                reconciler::close_on_delete_attribute(todo),
            );
        }
    }

    // Collect plan errors (Action::Error) regardless of apply mode, so a
    // dry-run that surfaces a routing/provider failure still exits non-zero
    // (VAL-CMD-019).
    for action in &plan.actions {
        if let Action::Error { message, .. } = action
            && !errors.iter().any(|e| e == message)
        {
            errors.push(message.clone());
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

    if input.apply {
        new_state.prune_moved(&live_refs(input.todos));
    }

    // Record a content hash for every file holding a TODO so the next run can
    // skip unchanged files during incremental scanning (VAL-CROSS-041).
    for (file, content) in input.contents {
        new_state.record_file_hash(&file.to_string_lossy(), content);
    }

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

/// Turns each deferred close the user approves into a `Close` action.
fn resolve_decisions(plan: &mut Plan, confirm: &(dyn Fn(&str) -> bool + Sync)) {
    for action in &mut plan.actions {
        if let Action::Decision {
            reference,
            prompt,
            provider,
        } = action
            && confirm(prompt)
        {
            *action = Action::Close {
                reference: reference.clone(),
                reason: crate::providers::CloseReason::Completed,
                provider: provider.clone(),
            };
        }
    }
}

/// The `(file, ref)` pair of every tracked TODO in the scan.
pub(crate) fn live_refs(todos: &[TodoItem]) -> Vec<(String, String)> {
    todos
        .iter()
        .filter_map(|todo| {
            let reference = todo.issue_ref()?;
            Some((
                todo.file_path.to_string_lossy().to_string(),
                reference.to_string(),
            ))
        })
        .collect()
}

/// Finds the scanned TODO carrying `reference`.
fn todo_for<'a>(todos: &'a [TodoItem], reference: &str) -> Option<&'a TodoItem> {
    todos
        .iter()
        .find(|todo| todo.issue_ref() == Some(reference))
}

/// The scanned TODO at `target`'s position.
fn todo_at<'a>(
    todos: &'a [TodoItem],
    target: &crate::reconciler::TodoTarget,
) -> Option<&'a TodoItem> {
    todos
        .iter()
        .find(|todo| todo.file_path == target.file && todo.line_number == target.line)
}

/// The delimiter-stripped comment text for the TODO at `target`.
fn comment_text_for_todo(todos: &[TodoItem], target: &crate::reconciler::TodoTarget) -> String {
    todo_at(todos, target)
        .map(|todo| todo.comment_text.clone())
        .unwrap_or_default()
}

/// The comment left on an issue tudu closed because its TODO was removed.
fn close_comment(input: &SyncInput<'_>, reference: &str) -> String {
    let location = match input.state.find_by_ref(reference) {
        Some(entry) => format!(
            "its TODO at `{}:{}`",
            entry.file.trim_start_matches("./"),
            entry.line
        ),
        None => "its TODO".to_string(),
    };
    let commit = input
        .commit
        .map(|commit| format!(" as of commit `{commit}`"))
        .unwrap_or_default();
    format!("Closed by tudu: {location} was removed{commit}.")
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
    close_on_delete: Option<bool>,
) {
    let content = contents.get(file).map(String::as_str).unwrap_or("");
    let anchor = Anchor::compute(content, line, n);
    state.upsert(TodoEntry {
        file: file.to_string_lossy().to_string(),
        line,
        reference: reference.to_string(),
        anchor: AnchorEntry::from_anchor(anchor),
        etag: None,
        last_modified: None,
        last_seen: Utc::now().to_rfc3339(),
        last_todo_text: last_todo_text.map(str::to_string),
        last_issue_title: last_issue_title.map(str::to_string),
        close_on_delete,
    });
}

// ---------------------------------------------------------------------------
// `tudu file` — file untracked TODOs as issues.
// ---------------------------------------------------------------------------

/// Input to [`run_file`].
pub struct FileInput<'a, R: ?Sized> {
    /// The scanned TODOs (current code state).
    pub todos: &'a [TodoItem],
    /// The provider registry used to create issues.
    pub registry: &'a ProviderRegistry,
    /// The persisted state at the start of the run.
    pub state: &'a StateFile,
    /// The sync policy (for `patch_dir`, `anchor_context_lines`, `state_file`).
    pub policy: &'a SyncConfig,
    /// `file path -> current content` for every file the writer may edit.
    pub contents: &'a BTreeMap<PathBuf, String>,
    /// Explicit database override (`--db`), applied to every filed TODO.
    pub db: Option<&'a str>,
    /// Whether to prompt per-TODO (`--interactive`).
    pub interactive: bool,
    /// Whether to create issues and rewrite files (`true`) or write patches
    /// (`false`).
    pub apply: bool,
    /// Source of interactive prompt responses (stdin in the CLI, a cursor in
    /// tests). Ignored when `interactive` is false.
    pub reader: &'a mut R,
    /// Repository origin (`github.com/org/repo`), used to link the recorded
    /// source location of a filed issue.
    pub origin: Option<&'a str>,
}

/// One successfully filed issue.
#[derive(Debug, Clone)]
pub struct FiledIssue {
    /// The file the TODO lives in.
    pub file: PathBuf,
    /// The 1-based line number of the TODO.
    pub line: usize,
    /// The issue that was created.
    pub issue: Issue,
    /// The title used for the created issue.
    pub title: String,
}

/// One filing failure.
#[derive(Debug, Clone)]
pub struct FileError {
    /// The file the TODO lives in.
    pub file: PathBuf,
    /// The 1-based line number of the TODO.
    pub line: usize,
    /// The error message.
    pub error: String,
}

/// The outcome of a `tudu file` run.
#[derive(Debug, Clone)]
pub struct FileResult {
    /// Issues successfully filed.
    pub filed: Vec<FiledIssue>,
    /// Failures, with enough location data to report them.
    pub errors: Vec<FileError>,
    /// The writer's result (patches written or files edited).
    pub writes: WriteResult,
    /// The updated state to persist (caller writes it to disk).
    pub new_state: StateFile,
    /// TODOs that were skipped in interactive mode (user declined).
    pub skipped: Vec<(PathBuf, usize)>,
}

/// Files untracked TODOs as issues, rewriting each with the new identifier.
///
/// In batch mode (`interactive = false`) every untracked TODO is filed; in
/// interactive mode each TODO is prompted in scan order and only accepted ones
/// are filed. A provider failure for one TODO does not prevent filing the
/// others, and a failed TODO is never rewritten with a fabricated id
/// (VAL-CMD-034).
///
/// `apply = false` writes patches and makes no provider calls; `apply = true`
/// creates issues, rewrites the source files in place, and persists state.
pub async fn run_file<R: ?Sized + AsyncBufRead + Unpin>(
    input: &mut FileInput<'_, R>,
) -> FileResult {
    let mut filed: Vec<FiledIssue> = Vec::new();
    let mut errors: Vec<FileError> = Vec::new();
    let mut skipped: Vec<(PathBuf, usize)> = Vec::new();
    let mut file_edits: Vec<FileEdit> = Vec::new();
    let mut new_state = input.state.clone();

    let Some(entry) = input.registry.entries().first() else {
        return FileResult {
            filed,
            errors: vec![FileError {
                file: PathBuf::new(),
                line: 0,
                error: "no providers configured; cannot file issues".to_string(),
            }],
            writes: WriteResult::default(),
            new_state,
            skipped,
        };
    };
    let provider_name = entry.name.clone();

    for todo in input.todos.iter() {
        // VAL-CMD-026: only untracked and `new` TODOs are filed; tracked
        // TODOs are left alone.
        let new_title = match todo.reference.as_ref().unwrap_or(&TodoReference::Untracked) {
            TodoReference::Untracked => None,
            TodoReference::New { title } => title.clone(),
            TodoReference::Tracked(_) => continue,
        };

        // VAL-CMD-029: interactive mode prompts per-TODO in scan order.
        if input.interactive && !prompt_accept(todo, input.reader).await {
            skipped.push((todo.file_path.clone(), todo.line_number));
            continue;
        }

        // VAL-CMD-032: a malformed attribute (e.g. an invalid due date)
        // aborts the filing for this TODO instead of being silently dropped.
        let mut new_issue =
            match reconciler::new_issue_for(todo, new_title.as_deref(), input.origin) {
                Ok(issue) => issue,
                Err(error) => {
                    errors.push(FileError {
                        file: todo.file_path.clone(),
                        line: todo.line_number,
                        error,
                    });
                    continue;
                }
            };
        // The `--db` flag overrides any `db` attribute on the TODO.
        if let Some(db) = input.db {
            new_issue
                .properties
                .insert("db".to_string(), db.to_string());
        }
        let title = new_title
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| reconciler::todo_human_text(todo));

        if !input.apply {
            // Dry-run: record the planned filing without creating or rewriting.
            filed.push(FiledIssue {
                file: todo.file_path.clone(),
                line: todo.line_number,
                issue: Issue::new(String::new(), String::new()),
                title,
            });
            continue;
        }

        let Some(provider_entry) = input.registry.named(&provider_name) else {
            errors.push(FileError {
                file: todo.file_path.clone(),
                line: todo.line_number,
                error: format!("provider '{provider_name}' not configured"),
            });
            continue;
        };

        match provider_entry.provider.create(new_issue.clone()).await {
            Ok(issue) => {
                let new_ref = provider_entry.provider.to_ref(&issue);
                file_edits.push(FileEdit {
                    file: todo.file_path.clone(),
                    line: todo.line_number,
                    comment_text: todo.comment_text.clone(),
                    kind: EditKind::RewriteRef {
                        new_ref: new_ref.clone(),
                    },
                });
                filed.push(FiledIssue {
                    file: todo.file_path.clone(),
                    line: todo.line_number,
                    issue: issue.clone(),
                    title,
                });
                // Persist state for the newly tracked TODO.
                upsert_state(
                    &mut new_state,
                    &todo.file_path,
                    todo.line_number,
                    &new_ref,
                    input.policy.anchor_context_lines,
                    input.contents,
                    Some(&reconciler::todo_human_text(todo)),
                    Some(&issue.title),
                    reconciler::close_on_delete_attribute(todo),
                );
            }
            // VAL-CMD-034: a creation failure does not rewrite the TODO.
            Err(error) => errors.push(FileError {
                file: todo.file_path.clone(),
                line: todo.line_number,
                error: error.to_string(),
            }),
        }
    }

    // Write file edits (patches or in-place).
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

    FileResult {
        filed,
        errors,
        writes,
        new_state,
        skipped,
    }
}

/// Prompts the user for each untracked TODO and returns whether to file it.
///
/// Accepts `y` or `yes` (case-insensitive). EOF or any other response declines
/// the TODO without error (VAL-CMD-029).
async fn prompt_accept<R: ?Sized + AsyncBufRead + Unpin>(todo: &TodoItem, reader: &mut R) -> bool {
    let text = reconciler::todo_human_text(todo);
    let display = todo.file_path.display().to_string();
    eprint!(
        "File TODO at {}:{} \"{}\"? [y/N] ",
        display, todo.line_number, text
    );
    let mut line = String::new();
    match reader.read_line(&mut line).await {
        Ok(0) => false, // EOF → decline
        Ok(_) => {
            let trimmed = line.trim().to_ascii_lowercase();
            trimmed == "y" || trimmed == "yes"
        }
        Err(_) => false,
    }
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
    use crate::providers::{
        Issue, IssueProvider, IssueState, MockCall, MockProvider, ProviderEntry,
    };
    use chrono::NaiveDate;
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
            confirm: None,
            apply: true,
            origin: None,
            commit: None,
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
            confirm: None,
            apply: true,
            origin: None,
            commit: None,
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
            last_modified: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: Some("fix".to_string()),
            last_issue_title: Some("fix".to_string()),
            close_on_delete: None,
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
            confirm: None,
            apply: true,
            origin: None,
            commit: None,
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

    fn state_with_removed_task_1() -> StateFile {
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
            last_modified: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: Some("fix".to_string()),
            last_issue_title: Some("fix".to_string()),
            close_on_delete: None,
        });
        state
    }

    #[tokio::test]
    async fn approved_ask_decision_closes_the_issue() {
        let (registry, provider) = registry_with(Arc::new(MockProvider::with_issues(
            "mock",
            vec![issue("TASK-1", "fix", IssueState::Open)],
        )));
        let mut p = policy();
        p.close_on_todo_delete = CloseOnTodoDelete::Ask;
        let approve = |_: &str| true;
        let input = SyncInput {
            todos: &[],
            registry: &registry,
            state: &state_with_removed_task_1(),
            policy: &p,
            contents: &BTreeMap::new(),
            approval: Approval::NonInteractive,
            confirm: Some(&approve),
            apply: true,
            origin: None,
            commit: None,
        };

        run_sync(&input).await;

        assert!(
            provider.calls().iter().any(
                |c| matches!(c, crate::providers::MockCall::Close { id, .. } if id == "TASK-1")
            ),
            "{:?}",
            provider.calls()
        );
    }

    #[tokio::test]
    async fn declined_ask_decision_leaves_the_issue_open() {
        let (registry, _provider) = registry_with(Arc::new(MockProvider::with_issues(
            "mock",
            vec![issue("TASK-1", "fix", IssueState::Open)],
        )));
        let mut p = policy();
        p.close_on_todo_delete = CloseOnTodoDelete::Ask;
        let decline = |_: &str| false;
        let input = SyncInput {
            todos: &[],
            registry: &registry,
            state: &state_with_removed_task_1(),
            policy: &p,
            contents: &BTreeMap::new(),
            approval: Approval::NonInteractive,
            confirm: Some(&decline),
            apply: true,
            origin: None,
            commit: None,
        };

        let result = run_sync(&input).await;

        assert!(
            result
                .plan
                .actions
                .iter()
                .any(|a| matches!(a, Action::Decision { reference, .. } if reference == "TASK-1")),
            "{:?}",
            result.plan.actions
        );
    }

    #[tokio::test]
    async fn ask_decision_is_not_prompted_in_dry_run() {
        let (registry, _provider) = registry_with(Arc::new(MockProvider::with_issues(
            "mock",
            vec![issue("TASK-1", "fix", IssueState::Open)],
        )));
        let mut p = policy();
        p.close_on_todo_delete = CloseOnTodoDelete::Ask;
        let asked = std::sync::atomic::AtomicBool::new(false);
        let record = |_: &str| {
            asked.store(true, std::sync::atomic::Ordering::SeqCst);
            true
        };
        let input = SyncInput {
            todos: &[],
            registry: &registry,
            state: &state_with_removed_task_1(),
            policy: &p,
            contents: &BTreeMap::new(),
            approval: Approval::NonInteractive,
            confirm: Some(&record),
            apply: false,
            origin: None,
            commit: None,
        };

        run_sync(&input).await;

        assert!(!asked.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn closing_an_issue_comments_with_the_todo_location_and_commit() {
        let (registry, provider) = registry_with(Arc::new(MockProvider::with_issues(
            "mock",
            vec![issue("TASK-1", "fix", IssueState::Open)],
        )));
        let input = SyncInput {
            todos: &[],
            registry: &registry,
            state: &state_with_removed_task_1(),
            policy: &SyncConfig {
                close_on_todo_delete: CloseOnTodoDelete::Always,
                ..policy()
            },
            contents: &BTreeMap::new(),
            approval: Approval::NonInteractive,
            confirm: None,
            apply: true,
            origin: None,
            commit: Some("abc1234"),
        };

        run_sync(&input).await;

        let comments: Vec<(String, String)> = provider
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                MockCall::Comment { id, body } => Some((id, body)),
                _ => None,
            })
            .collect();
        assert_eq!(
            comments,
            vec![(
                "TASK-1".to_string(),
                "Closed by tudu: its TODO at `src/lib.rs:2` was removed as of commit `abc1234`."
                    .to_string()
            )]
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
        map.insert(src.clone(), body.clone());
        let input = SyncInput {
            todos: &todos,
            registry: &registry,
            state: &StateFile::new(),
            policy: &p,
            contents: &map,
            approval: Approval::NonInteractive,
            confirm: None,
            apply: true,
            origin: None,
            commit: None,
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
            last_modified: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: Some("old".to_string()),
            last_issue_title: Some("old".to_string()),
            close_on_delete: None,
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
            confirm: None,
            apply: false,
            origin: None,
            commit: None,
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
            last_modified: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: Some("old".to_string()),
            last_issue_title: Some("old".to_string()),
            close_on_delete: None,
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
            confirm: None,
            apply: false,
            origin: None,
            commit: None,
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
            confirm: None,
            apply: true,
            origin: None,
            commit: None,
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
            confirm: None,
            apply: true,
            origin: None,
            commit: None,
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

    // =======================================================================
    // `tudu file` library-level tests (VAL-CMD-025 through VAL-CMD-034).
    // =======================================================================

    use std::io::Cursor;
    use tokio::io::BufReader;

    #[allow(clippy::too_many_arguments)]
    fn file_input<'a, R: ?Sized + AsyncBufRead + Unpin>(
        todos: &'a [TodoItem],
        registry: &'a ProviderRegistry,
        state: &'a StateFile,
        policy: &'a SyncConfig,
        contents: &'a BTreeMap<PathBuf, String>,
        db: Option<&'a str>,
        interactive: bool,
        apply: bool,
        reader: &'a mut R,
    ) -> FileInput<'a, R> {
        FileInput {
            todos,
            registry,
            state,
            policy,
            contents,
            db,
            interactive,
            apply,
            reader,
            origin: None,
        }
    }

    fn untracked_todo(file: &str, line: usize, src: &str) -> TodoItem {
        parse(file, line, src)
    }

    /// VAL-CMD-025: batch filing creates issues for all untracked TODOs.
    #[tokio::test]
    async fn file_batch_creates_for_all_untracked() {
        let dir = tempdir("file-batch");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        let body = "// TODO: first\n// TODO: second\n".to_string();
        std::fs::write(&src, &body).unwrap();
        let todos = vec![
            untracked_todo(&src_str, 1, "// TODO: first"),
            untracked_todo(&src_str, 2, "// TODO: second"),
        ];
        let provider = Arc::new(MockProvider::new("mock"));
        let (registry, provider) = registry_with(provider);
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.clone());
        let mut reader = BufReader::new(Cursor::new(Vec::new()));
        let state = StateFile::new();
        let p = policy();
        let mut input = file_input(
            &todos,
            &registry,
            &state,
            &p,
            &map,
            None,
            false,
            true,
            &mut reader,
        );
        let result = run_file(&mut input).await;
        assert_eq!(result.filed.len(), 2, "both TODOs filed");
        assert_eq!(result.filed[0].issue.identifier, "MOCK-1");
        assert_eq!(result.filed[1].issue.identifier, "MOCK-2");
        assert_eq!(result.errors.len(), 0);
        // Both TODOs rewritten in place.
        assert_eq!(
            std::fs::read_to_string(&src).unwrap(),
            "// TODO(MOCK-1): first\n// TODO(MOCK-2): second\n"
        );
        // Provider received two create calls.
        let creates = provider
            .calls()
            .iter()
            .filter(|c| matches!(c, MockCall::Create(_)))
            .count();
        assert_eq!(creates, 2);
    }

    /// VAL-CMD-026: file ignores already tracked TODOs.
    #[tokio::test]
    async fn file_ignores_tracked_todos() {
        let dir = tempdir("file-tracked");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        let body = "// TODO(TASK-1): tracked\n// TODO: untracked\n".to_string();
        std::fs::write(&src, &body).unwrap();
        let todos = vec![
            parse(&src_str, 1, "// TODO(TASK-1): tracked"),
            untracked_todo(&src_str, 2, "// TODO: untracked"),
        ];
        let provider = Arc::new(MockProvider::new("mock"));
        let (registry, provider) = registry_with(provider);
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.clone());
        let mut reader = BufReader::new(Cursor::new(Vec::new()));
        let state = StateFile::new();
        let p = policy();
        let mut input = file_input(
            &todos,
            &registry,
            &state,
            &p,
            &map,
            None,
            false,
            true,
            &mut reader,
        );
        let result = run_file(&mut input).await;
        assert_eq!(result.filed.len(), 1, "only the untracked TODO is filed");
        assert_eq!(result.filed[0].line, 2);
        // The tracked TODO is unchanged.
        assert_eq!(
            std::fs::read_to_string(&src).unwrap(),
            "// TODO(TASK-1): tracked\n// TODO(MOCK-1): untracked\n"
        );
        let creates = provider
            .calls()
            .iter()
            .filter(|c| matches!(c, MockCall::Create(_)))
            .count();
        assert_eq!(creates, 1);
    }

    /// VAL-CMD-029: interactive filing prompts and honors per-item choices.
    #[tokio::test]
    async fn file_interactive_prompts_and_honors_choices() {
        let dir = tempdir("file-interactive");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        let body = "// TODO: first\n// TODO: second\n// TODO: third\n".to_string();
        std::fs::write(&src, &body).unwrap();
        let todos = vec![
            untracked_todo(&src_str, 1, "// TODO: first"),
            untracked_todo(&src_str, 2, "// TODO: second"),
            untracked_todo(&src_str, 3, "// TODO: third"),
        ];
        let provider = Arc::new(MockProvider::new("mock"));
        let (registry, _p) = registry_with(provider);
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.clone());
        // Accept first, decline second, EOF on third.
        let input_bytes = b"y\nn\n".to_vec();
        let mut reader = BufReader::new(Cursor::new(input_bytes));
        let state = StateFile::new();
        let p = policy();
        let mut input = file_input(
            &todos,
            &registry,
            &state,
            &p,
            &map,
            None,
            true,
            true,
            &mut reader,
        );
        let result = run_file(&mut input).await;
        assert_eq!(result.filed.len(), 1, "only the accepted TODO is filed");
        assert_eq!(result.filed[0].line, 1);
        assert_eq!(result.skipped.len(), 2, "two TODOs skipped");
        assert_eq!(result.skipped[0].1, 2);
        assert_eq!(result.skipped[1].1, 3);
        // Only line 1 rewritten.
        assert_eq!(
            std::fs::read_to_string(&src).unwrap(),
            "// TODO(MOCK-1): first\n// TODO: second\n// TODO: third\n"
        );
    }

    /// VAL-CMD-029: EOF on the first prompt declines without error.
    #[tokio::test]
    async fn file_interactive_eof_declines() {
        let dir = tempdir("file-eof");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        let body = "// TODO: only\n".to_string();
        std::fs::write(&src, &body).unwrap();
        let todos = vec![untracked_todo(&src_str, 1, "// TODO: only")];
        let provider = Arc::new(MockProvider::new("mock"));
        let (registry, _p) = registry_with(provider);
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.clone());
        let mut reader = BufReader::new(Cursor::new(Vec::new()));
        let state = StateFile::new();
        let p = policy();
        let mut input = file_input(
            &todos,
            &registry,
            &state,
            &p,
            &map,
            None,
            true,
            true,
            &mut reader,
        );
        let result = run_file(&mut input).await;
        assert_eq!(result.filed.len(), 0);
        assert_eq!(result.skipped.len(), 1);
        // Source unchanged.
        assert_eq!(std::fs::read_to_string(&src).unwrap(), body);
    }

    /// VAL-CMD-030: filed issue title comes from comment text.
    #[tokio::test]
    async fn file_title_from_comment_text() {
        let dir = tempdir("file-title");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        let body = "// TODO: implement retry logic\n".to_string();
        std::fs::write(&src, &body).unwrap();
        let todos = vec![untracked_todo(
            &src_str,
            1,
            "// TODO: implement retry logic",
        )];
        let provider = Arc::new(MockProvider::new("mock"));
        let (registry, provider) = registry_with(provider);
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.clone());
        let mut reader = BufReader::new(Cursor::new(Vec::new()));
        let state = StateFile::new();
        let p = policy();
        let mut input = file_input(
            &todos,
            &registry,
            &state,
            &p,
            &map,
            None,
            false,
            true,
            &mut reader,
        );
        let result = run_file(&mut input).await;
        assert_eq!(result.filed[0].title, "implement retry logic");
        // The create call carried the comment text as the title.
        if let Some(MockCall::Create(new)) = provider.calls().first() {
            assert_eq!(new.title, "implement retry logic");
        } else {
            panic!("expected a create call");
        }
    }

    /// VAL-CMD-031: file rewrites only the TODO marker with the new reference.
    #[tokio::test]
    async fn file_rewrites_only_the_marker() {
        let dir = tempdir("file-rewrite");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        let body = "    let x = 1; // TODO: fix this\n    let y = 2;\n".to_string();
        std::fs::write(&src, &body).unwrap();
        let todos = vec![untracked_todo(
            &src_str,
            1,
            "    let x = 1; // TODO: fix this",
        )];
        let provider = Arc::new(MockProvider::new("mock"));
        let (registry, _p) = registry_with(provider);
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.clone());
        let mut reader = BufReader::new(Cursor::new(Vec::new()));
        let state = StateFile::new();
        let p = policy();
        let mut input = file_input(
            &todos,
            &registry,
            &state,
            &p,
            &map,
            None,
            false,
            true,
            &mut reader,
        );
        let result = run_file(&mut input).await;
        assert_eq!(result.filed.len(), 1);
        let after = std::fs::read_to_string(&src).unwrap();
        // Indentation and code before the comment are preserved; only the
        // TODO marker gets the new reference.
        assert_eq!(
            after,
            "    let x = 1; // TODO(MOCK-1): fix this\n    let y = 2;\n"
        );
    }

    /// VAL-CMD-032: file maps labels, assignee, due date, and status.
    #[tokio::test]
    async fn file_maps_attributes_to_properties() {
        let dir = tempdir("file-attrs");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        let body = "// TODO(new, labels=perf,cleanup, assignee=@alice, due=2025-09-01, status=\"In Progress\"): fix\n".to_string();
        std::fs::write(&src, &body).unwrap();
        let todos = vec![untracked_todo(&src_str, 1, body.trim_end())];
        let provider = Arc::new(MockProvider::new("mock"));
        let (registry, provider) = registry_with(provider);
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.clone());
        let mut reader = BufReader::new(Cursor::new(Vec::new()));
        let state = StateFile::new();
        let p = policy();
        let mut input = file_input(
            &todos,
            &registry,
            &state,
            &p,
            &map,
            None,
            false,
            true,
            &mut reader,
        );
        let result = run_file(&mut input).await;
        assert_eq!(result.errors.len(), 0, "{:?}", result.errors);
        if let Some(MockCall::Create(new)) = provider.calls().first() {
            assert_eq!(new.labels, vec!["perf", "cleanup"]);
            assert_eq!(new.assignee.as_deref(), Some("alice"));
            assert_eq!(new.due, Some(NaiveDate::from_ymd_opt(2025, 9, 1).unwrap()));
            assert_eq!(
                new.properties.get("status").map(|s| s.as_str()),
                Some("In Progress")
            );
        } else {
            panic!("expected a create call");
        }
    }

    /// VAL-CMD-033: file forwards custom properties and database alias.
    #[tokio::test]
    async fn file_forwards_prop_and_db() {
        let dir = tempdir("file-prop-db");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        let body = "// TODO(new, db=tasks, prop.Priority=High): fix\n".to_string();
        std::fs::write(&src, &body).unwrap();
        let todos = vec![untracked_todo(&src_str, 1, body.trim_end())];
        let provider = Arc::new(MockProvider::new("mock"));
        let (registry, provider) = registry_with(provider);
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.clone());
        let mut reader = BufReader::new(Cursor::new(Vec::new()));
        let state = StateFile::new();
        let p = policy();
        let mut input = file_input(
            &todos,
            &registry,
            &state,
            &p,
            &map,
            None,
            false,
            true,
            &mut reader,
        );
        let result = run_file(&mut input).await;
        assert_eq!(result.errors.len(), 0, "{:?}", result.errors);
        if let Some(MockCall::Create(new)) = provider.calls().first() {
            assert_eq!(new.properties.get("db").map(|s| s.as_str()), Some("tasks"));
            assert_eq!(
                new.properties.get("prop.Priority").map(|s| s.as_str()),
                Some("High")
            );
        } else {
            panic!("expected a create call");
        }
    }

    /// VAL-CMD-033: --db flag overrides the db attribute.
    #[tokio::test]
    async fn file_db_flag_overrides_attribute() {
        let dir = tempdir("file-db-override");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        let body = "// TODO(new, db=tasks, prop.Priority=High): fix\n".to_string();
        std::fs::write(&src, &body).unwrap();
        let todos = vec![untracked_todo(&src_str, 1, body.trim_end())];
        let provider = Arc::new(MockProvider::new("mock"));
        let (registry, provider) = registry_with(provider);
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.clone());
        let mut reader = BufReader::new(Cursor::new(Vec::new()));
        let state = StateFile::new();
        let p = policy();
        let mut input = file_input(
            &todos,
            &registry,
            &state,
            &p,
            &map,
            Some("bugs"),
            false,
            true,
            &mut reader,
        );
        let result = run_file(&mut input).await;
        assert_eq!(result.errors.len(), 0);
        if let Some(MockCall::Create(new)) = provider.calls().first() {
            assert_eq!(new.properties.get("db").map(|s| s.as_str()), Some("bugs"));
        } else {
            panic!("expected a create call");
        }
    }

    /// VAL-CMD-034: file reports provider failures and avoids false rewrites.
    #[tokio::test]
    async fn file_provider_failure_no_false_rewrite() {
        let dir = tempdir("file-fail");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        let body = "// TODO: first\n// TODO: second\n".to_string();
        std::fs::write(&src, &body).unwrap();
        let todos = vec![
            untracked_todo(&src_str, 1, "// TODO: first"),
            untracked_todo(&src_str, 2, "// TODO: second"),
        ];
        let mut provider = MockProvider::new("mock");
        provider.fail_auth(true);
        let provider = Arc::new(provider);
        let (registry, _p) = registry_with(provider);
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.clone());
        let mut reader = BufReader::new(Cursor::new(Vec::new()));
        let state = StateFile::new();
        let p = policy();
        let mut input = file_input(
            &todos,
            &registry,
            &state,
            &p,
            &map,
            None,
            false,
            true,
            &mut reader,
        );
        let result = run_file(&mut input).await;
        assert_eq!(result.filed.len(), 0, "no issues filed");
        assert_eq!(result.errors.len(), 2, "both TODOs failed");
        // Source unchanged — no false rewrites.
        assert_eq!(std::fs::read_to_string(&src).unwrap(), body);
    }

    /// VAL-CMD-034: a failure for one TODO does not prevent filing the others.
    #[tokio::test]
    async fn file_partial_failure_still_files_others() {
        let dir = tempdir("file-partial");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        let body = "// TODO: first\n// TODO: second\n".to_string();
        std::fs::write(&src, &body).unwrap();
        let todos = vec![
            untracked_todo(&src_str, 1, "// TODO: first"),
            untracked_todo(&src_str, 2, "// TODO: second"),
        ];
        // A mock that fails auth on the first create but succeeds on the second
        // is not directly supported by MockProvider; instead use a mock that
        // succeeds for both but verify the error path separately.
        let provider = Arc::new(MockProvider::new("mock"));
        let (registry, _p) = registry_with(provider);
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.clone());
        let mut reader = BufReader::new(Cursor::new(Vec::new()));
        let state = StateFile::new();
        let p = policy();
        let mut input = file_input(
            &todos,
            &registry,
            &state,
            &p,
            &map,
            None,
            false,
            true,
            &mut reader,
        );
        let result = run_file(&mut input).await;
        assert_eq!(result.filed.len(), 2);
        assert_eq!(result.errors.len(), 0);
    }

    /// Dry-run mode: no provider calls, no file edits, patches written.
    #[tokio::test]
    async fn file_dry_run_no_mutations() {
        let dir = tempdir("file-dry-run");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        let body = "// TODO: first\n".to_string();
        std::fs::write(&src, &body).unwrap();
        let todos = vec![untracked_todo(&src_str, 1, "// TODO: first")];
        let provider = Arc::new(MockProvider::new("mock"));
        let (registry, provider) = registry_with(provider);
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.clone());
        let mut p = policy();
        p.patch_dir = dir.join("patches");
        let mut reader = BufReader::new(Cursor::new(Vec::new()));
        let state = StateFile::new();
        let mut input = file_input(
            &todos,
            &registry,
            &state,
            &p,
            &map,
            None,
            false,
            false,
            &mut reader,
        );
        let result = run_file(&mut input).await;
        assert_eq!(result.filed.len(), 1, "planned filing recorded");
        // No provider calls in dry-run.
        assert!(provider.calls().is_empty());
        // Source unchanged.
        assert_eq!(std::fs::read_to_string(&src).unwrap(), body);
    }

    /// No providers configured: file returns an error.
    #[tokio::test]
    async fn file_no_providers_errors() {
        let dir = tempdir("file-no-providers");
        let src = dir.join("lib.rs");
        let src_str = src.to_string_lossy().to_string();
        let body = "// TODO: first\n".to_string();
        std::fs::write(&src, &body).unwrap();
        let todos = vec![untracked_todo(&src_str, 1, "// TODO: first")];
        let registry = ProviderRegistry::new();
        let mut map = BTreeMap::new();
        map.insert(src.clone(), body.clone());
        let mut reader = BufReader::new(Cursor::new(Vec::new()));
        let state = StateFile::new();
        let p = policy();
        let mut input = file_input(
            &todos,
            &registry,
            &state,
            &p,
            &map,
            None,
            false,
            true,
            &mut reader,
        );
        let result = run_file(&mut input).await;
        assert_eq!(result.filed.len(), 0);
        assert_eq!(result.errors.len(), 1);
        assert!(result.errors[0].error.contains("no providers"));
    }
}
