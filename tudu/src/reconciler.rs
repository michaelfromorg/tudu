//! Reconciler: compute an action plan from TODO ↔ issue state.
//!
//! Given the current [`TodoItem`]s, a [`ProviderRegistry`] for fetching issue
//! state, the persisted [`StateFile`] (last-seen text/title for conflict
//! detection), and a [`SyncConfig`] policy, [`reconcile`] produces a [`Plan`]
//! of [`Action`]s. The plan is the single source of truth for what the writer
//! and the sync engine should do; it never performs a write itself.
//!
//! ## Actions
//!
//! | Action | Meaning |
//! |---|---|
//! | [`Action::Noop`] | TODO and issue agree; nothing to do |
//! | [`Action::Create`] | `TODO(new=...)` (or untracked under `create_on_missing`) → create an issue |
//! | [`Action::UpdateIssue`] | comment → issue title update |
//! | [`Action::RewriteComment`] | issue → comment text rewrite |
//! | [`Action::Annotate`] | closed issue → mark the TODO `closed` in code |
//! | [`Action::Remove`] | closed issue → delete the TODO line |
//! | [`Action::Close`] | TODO removed → close the issue |
//! | [`Action::Conflict`] | both sides changed; no write |
//! | [`Action::Error`] | provider/routing failure; no write |
//! | [`Action::Decision`] | `close_on_delete=ask` without approval; deferred |
//! | [`Action::Warning`] | drift surfaced without a write (e.g. `update_from=none`) |
//!
//! ## Policy
//!
//! - `default_direction` (`one_way`/`bidir`) gates issue→comment rewrites; a
//!   per-comment `bidir`/`one_way` attribute overrides the default.
//! - `update_from` (`none`/`issue`/`comment`) selects which side's text wins.
//! - `close_on_todo_delete` (`ask`/`never`/`always`) gates the `Close` action
//!   when a TODO disappears; `ask` without approval defers via [`Action::Decision`].
//! - `create_on_missing` gates `Create` for plain untracked TODOs (`new` refs
//!   always create).
//! - `closed_issue_action` (`annotate`/`remove`) chooses the action for a
//!   TODO whose issue is closed.

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::NaiveDate;

use crate::anchor::{DEFAULT_NEARBY_RADIUS, relocate};
use crate::config::{CloseOnTodoDelete, ClosedIssueAction, SyncConfig, SyncDirection, UpdateFrom};
use crate::parser::syntax::find_todo;
use crate::parser::{TodoAttributeValue, TodoItem, TodoReference};
use crate::providers::{Issue, IssuePatch, IssueSource, NewIssue, ProviderRegistry, Route};
use crate::state::{StateFile, TodoEntry};

/// Identifies a single TODO for the plan and writer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TodoTarget {
    /// Repository-relative file path.
    pub file: PathBuf,
    /// 1-based line number of the TODO.
    pub line: usize,
    /// The issue reference, when tracked.
    pub reference: Option<String>,
}

impl TodoTarget {
    fn from_todo(todo: &TodoItem) -> Self {
        Self {
            file: todo.file_path.clone(),
            line: todo.line_number,
            reference: todo.issue_ref().map(str::to_string),
        }
    }
}

/// A planned action for one TODO ↔ issue pair.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// The TODO and issue agree; no write.
    Noop {
        /// The TODO this action refers to.
        target: TodoTarget,
    },
    /// Create a new issue for a `TODO(new=...)` or (under `create_on_missing`)
    /// an untracked TODO.
    Create {
        /// The TODO to rewrite with the new identifier after creation.
        target: TodoTarget,
        /// The issue to create.
        new_issue: NewIssue,
        /// The provider name that should receive the create call.
        provider: String,
    },
    /// Push the comment text into the issue title (comment → issue).
    UpdateIssue {
        /// The TODO whose issue should be updated.
        target: TodoTarget,
        /// The partial update to apply.
        patch: IssuePatch,
        /// The provider name that should receive the update call.
        provider: String,
    },
    /// Rewrite the comment text from the issue title (issue → comment).
    RewriteComment {
        /// The TODO to rewrite.
        target: TodoTarget,
        /// The new text after the colon.
        new_text: String,
        /// The provider that owns the issue.
        provider: String,
    },
    /// Mark a closed issue's TODO as `closed` in code (annotation only).
    Annotate {
        /// The TODO to annotate.
        target: TodoTarget,
        /// The issue reference.
        reference: String,
    },
    /// Delete a closed issue's TODO line from code.
    Remove {
        /// The TODO to remove.
        target: TodoTarget,
        /// The issue reference.
        reference: String,
    },
    /// Close an issue whose TODO was removed from code.
    Close {
        /// The issue reference to close.
        reference: String,
        /// Why the issue is being closed.
        reason: crate::providers::CloseReason,
        /// The provider name that should receive the close call.
        provider: String,
    },
    /// Both sides changed relative to last-seen; no write.
    Conflict {
        /// The issue reference (or marker) in conflict.
        reference: String,
        /// Why the conflict was raised.
        reason: String,
    },
    /// A provider or routing failure; no write for this TODO.
    Error {
        /// The issue reference, when known.
        reference: Option<String>,
        /// The error message.
        message: String,
    },
    /// `close_on_delete=ask` without approval; deferred for a human decision.
    Decision {
        /// The issue reference awaiting a decision.
        reference: String,
        /// The prompt to surface to the user.
        prompt: String,
        /// The provider that would close the issue if approved.
        provider: String,
    },
    /// Drift surfaced without a write (e.g. `update_from=none`, reopened issue).
    Warning {
        /// The issue reference, when known.
        reference: Option<String>,
        /// The kind of warning.
        kind: WarningKind,
        /// The human-readable message.
        message: String,
    },
}

/// The kind of a [`Action::Warning`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarningKind {
    /// TODO text drifted from the issue title but no update is configured.
    TextDrift,
    /// The issue was closed but the TODO is still present (already handled).
    ClosedIssuePresent,
    /// The TODO was removed while the issue is still open (no close policy).
    TodoRemovedIssueOpen,
    /// A previously-closed issue was reopened; never auto-recreate the TODO.
    ReopenedIssue,
    /// An issue→comment rewrite was blocked by `one_way` direction.
    DirectionBlocked,
    /// A tracked ref vanished, but its anchor shows the TODO line was edited
    /// in place (ref changed or broken) rather than removed. Needs a human.
    TodoRewritten,
}

/// A drift record, surfaced for reporting (`tudu status`) independently of the
/// action taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drift {
    /// The issue reference, when known.
    pub reference: Option<String>,
    /// The file the TODO lives in, when known.
    pub file: Option<PathBuf>,
    /// The kind of drift.
    pub kind: DriftKind,
    /// The human-readable message.
    pub message: String,
}

/// The kind of drift detected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriftKind {
    /// TODO text changed while the issue title did not.
    TextChanged,
    /// The issue is closed but the TODO is still present.
    IssueClosedTodoPresent,
    /// The TODO was removed while the issue is still open.
    TodoRemovedIssueOpen,
    /// A previously-closed issue was reopened.
    ReopenedIssue,
    /// The issue reference could not be resolved.
    UnknownRef,
}

/// Approval for `close_on_delete=ask` decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Approval {
    /// Non-interactive (CI): `ask` defers with a [`Action::Decision`], never
    /// auto-closing or erroring.
    #[default]
    NonInteractive,
    /// Approve all pending closes (`tudu sync --yes`).
    ApproveAll,
}

/// The reconciler's output.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// The planned actions, in deterministic order (input order of TODOs, then
    /// removed-TODO state entries).
    pub actions: Vec<Action>,
    /// Drift records surfaced for reporting.
    pub drifts: Vec<Drift>,
    /// Issues successfully fetched during reconciliation, keyed by reference.
    /// The sync engine uses these to update `last_seen` state without
    /// re-fetching.
    pub fetched_issues: BTreeMap<String, Issue>,
}

impl Plan {
    /// An empty plan.
    pub fn new() -> Self {
        Self {
            actions: Vec::new(),
            drifts: Vec::new(),
            fetched_issues: BTreeMap::new(),
        }
    }

    /// Whether the plan contains no actions that would write to a file or
    /// tracker (i.e. only `Noop`, `Warning`, `Decision`, `Conflict`, `Error`).
    pub fn has_writes(&self) -> bool {
        self.actions.iter().any(|action| {
            matches!(
                action,
                Action::Create { .. }
                    | Action::UpdateIssue { .. }
                    | Action::RewriteComment { .. }
                    | Action::Annotate { .. }
                    | Action::Remove { .. }
                    | Action::Close { .. }
            )
        })
    }

    /// The file-side edits implied by the plan (excluding `Create`, whose
    /// rewrite happens after the provider mints an id).
    ///
    /// `todos` is the scanned TODO list the plan was built from, used to
    /// recover each TODO's delimiter-stripped comment text so the writer can
    /// preserve block-comment closers.
    pub fn file_edits(&self, todos: &[TodoItem]) -> Vec<crate::writer::FileEdit> {
        self.actions
            .iter()
            .filter_map(|action| {
                let edit = match action {
                    Action::RewriteComment {
                        target, new_text, ..
                    } => crate::writer::FileEdit {
                        file: target.file.clone(),
                        line: target.line,
                        comment_text: comment_text_for(todos, target),
                        kind: crate::writer::EditKind::RewriteText {
                            new_text: new_text.clone(),
                        },
                    },
                    Action::Annotate { target, .. } => crate::writer::FileEdit {
                        file: target.file.clone(),
                        line: target.line,
                        comment_text: comment_text_for(todos, target),
                        kind: crate::writer::EditKind::AnnotateClosed,
                    },
                    Action::Remove { target, .. } => crate::writer::FileEdit {
                        file: target.file.clone(),
                        line: target.line,
                        comment_text: comment_text_for(todos, target),
                        kind: crate::writer::EditKind::Remove,
                    },
                    _ => return None,
                };
                Some(edit)
            })
            .collect()
    }
}

impl Default for Plan {
    fn default() -> Self {
        Self::new()
    }
}

/// Computes a reconciliation plan.
///
/// The reconciler fetches each tracked TODO's issue through `registry`, so it
/// is async. It never writes: the returned [`Plan`] is the input to the writer
/// and the sync engine. TODOs are processed in input order (the scanner sorts
/// by file then line), and removed-TODO state entries are processed afterward
/// in state order, so the plan is deterministic for identical inputs.
///
/// `contents` maps each file to its current text. It must cover every file
/// holding a scanned TODO and every file named by a state entry that still
/// exists; the reconciler uses it to relocate removed TODOs by anchor and
/// never reads the filesystem itself.
pub async fn reconcile(
    todos: &[TodoItem],
    registry: &ProviderRegistry,
    state: &StateFile,
    contents: &BTreeMap<PathBuf, String>,
    policy: &SyncConfig,
    approval: Approval,
    origin: Option<&str>,
) -> Plan {
    let mut plan = Plan::new();
    let mut seen_refs: Vec<String> = Vec::new();

    for todo in todos {
        let target = TodoTarget::from_todo(todo);
        match todo.reference.as_ref().unwrap_or(&TodoReference::Untracked) {
            TodoReference::Tracked(reference) => {
                seen_refs.push(reference.clone());
                reconcile_tracked(todo, reference, &target, registry, state, policy, &mut plan)
                    .await;
            }
            TodoReference::New { title } => {
                // VAL-SYNC-015: `new` refs always create, regardless of
                // `create_on_missing`.
                let provider = registry
                    .entries()
                    .first()
                    .map(|entry| entry.name.clone())
                    .unwrap_or_else(|| "default".to_string());
                // VAL-CMD-032: a malformed attribute (e.g. an invalid due
                // date) aborts the filing instead of being silently dropped.
                match new_issue_for(todo, title.as_deref(), origin) {
                    Ok(new_issue) => plan.actions.push(Action::Create {
                        target,
                        new_issue,
                        provider,
                    }),
                    Err(message) => plan.actions.push(Action::Error {
                        reference: None,
                        message,
                    }),
                }
            }
            TodoReference::Untracked => {
                // VAL-SYNC-016 / VAL-SYNC-036: untracked TODOs create only under
                // `create_on_missing`; otherwise they are report-only.
                if policy.create_on_missing {
                    let provider = registry
                        .entries()
                        .first()
                        .map(|entry| entry.name.clone())
                        .unwrap_or_else(|| "default".to_string());
                    // VAL-CMD-032: a malformed attribute aborts the filing.
                    match new_issue_for(todo, None, origin) {
                        Ok(new_issue) => plan.actions.push(Action::Create {
                            target,
                            new_issue,
                            provider,
                        }),
                        Err(message) => plan.actions.push(Action::Error {
                            reference: None,
                            message,
                        }),
                    }
                } else {
                    plan.actions.push(Action::Noop { target });
                }
            }
        }
    }

    // Removed TODOs: state entries whose ref no longer appears in the scan.
    for entry in &state.todos {
        if seen_refs.iter().any(|r| r == &entry.reference) {
            continue;
        }
        if let Some(rewritten_at) = rewritten_todo_location(entry, todos, contents, policy) {
            let (file, line) = rewritten_at;
            plan.actions.push(Action::Warning {
                reference: Some(entry.reference.clone()),
                kind: WarningKind::TodoRewritten,
                message: format!(
                    "{} no longer appears, but the TODO at {}:{line} sits where it was; \
                     its reference was edited or broken, so the issue is left untouched. \
                     Restore the reference or remove the TODO.",
                    entry.reference,
                    file.display()
                ),
            });
            continue;
        }
        reconcile_removed(entry, registry, policy, approval, &mut plan).await;
    }

    plan
}

/// Where the TODO for a vanished state entry went, when it was edited in
/// place rather than removed.
///
/// The entry's anchor hashes the lines around the TODO, not the TODO line
/// itself. If that context is found again (nearby, elsewhere in the file, or
/// in another file after a rename) and a scanned TODO sits on the matching
/// line, the comment survived with a different or broken reference. Closing
/// the issue then would be wrong, so the caller warns instead. When the
/// context matches a non-TODO line, or cannot be found unambiguously, the
/// TODO is treated as removed.
fn rewritten_todo_location(
    entry: &TodoEntry,
    todos: &[TodoItem],
    contents: &BTreeMap<PathBuf, String>,
    policy: &SyncConfig,
) -> Option<(PathBuf, usize)> {
    let anchor = entry.anchor.to_anchor()?;
    let old_file = PathBuf::from(&entry.file);
    let candidates: Vec<(PathBuf, String)> = contents
        .iter()
        .filter(|(path, _)| **path != old_file)
        .map(|(path, content)| (path.clone(), content.clone()))
        .collect();
    let relocation = relocate(
        &old_file,
        entry.line,
        anchor.context_hash,
        policy.anchor_context_lines,
        DEFAULT_NEARBY_RADIUS,
        contents.get(&old_file).map(String::as_str),
        &candidates,
    );
    let (file, line) = (relocation.file()?.to_path_buf(), relocation.line()?);
    todos
        .iter()
        .any(|todo| todo.file_path == file && todo.line_number == line)
        .then_some((file, line))
}

/// Reconciles a single tracked TODO against its fetched issue.
async fn reconcile_tracked(
    todo: &TodoItem,
    reference: &str,
    target: &TodoTarget,
    registry: &ProviderRegistry,
    state: &StateFile,
    policy: &SyncConfig,
    plan: &mut Plan,
) {
    let route = registry.route(reference);
    let entry = match route {
        Route::Hit(entry) => entry,
        Route::MissingProvider(kind) => {
            // VAL-SYNC-035: unknown ref surfaces an error, no write.
            plan.actions.push(Action::Error {
                reference: Some(reference.to_string()),
                message: format!("no {kind} provider configured for '{reference}'"),
            });
            plan.drifts.push(Drift {
                reference: Some(reference.to_string()),
                file: Some(todo.file_path.clone()),
                kind: DriftKind::UnknownRef,
                message: format!("no provider configured for '{reference}'"),
            });
            return;
        }
        Route::UnknownPrefix(prefix) => {
            plan.actions.push(Action::Error {
                reference: Some(reference.to_string()),
                message: format!("no provider matches the '{prefix}' prefix"),
            });
            plan.drifts.push(Drift {
                reference: Some(reference.to_string()),
                file: Some(todo.file_path.clone()),
                kind: DriftKind::UnknownRef,
                message: format!("unknown prefix '{prefix}'"),
            });
            return;
        }
        Route::Unroutable => {
            plan.actions.push(Action::Error {
                reference: Some(reference.to_string()),
                message: format!("cannot route reference '{reference}'"),
            });
            plan.drifts.push(Drift {
                reference: Some(reference.to_string()),
                file: Some(todo.file_path.clone()),
                kind: DriftKind::UnknownRef,
                message: format!("unroutable reference '{reference}'"),
            });
            return;
        }
    };

    let issue = match entry.provider.fetch(reference).await {
        Ok(issue) => issue,
        Err(error) if error.is_not_found() => {
            // VAL-SYNC-035: NotFound surfaces an error, no write.
            plan.actions.push(Action::Error {
                reference: Some(reference.to_string()),
                message: error.to_string(),
            });
            plan.drifts.push(Drift {
                reference: Some(reference.to_string()),
                file: Some(todo.file_path.clone()),
                kind: DriftKind::UnknownRef,
                message: error.to_string(),
            });
            return;
        }
        Err(error) => {
            // VAL-SYNC-067: provider error surfaces, no write.
            plan.actions.push(Action::Error {
                reference: Some(reference.to_string()),
                message: error.to_string(),
            });
            return;
        }
    };
    plan.fetched_issues
        .insert(reference.to_string(), issue.clone());

    let todo_text = todo_human_text(todo);
    let issue_title = issue.title.as_str();
    // A TODO that moved to another file keeps its history under the old path.
    let last = state
        .find(&todo.file_path.to_string_lossy(), reference)
        .or_else(|| state.find_by_ref(reference));
    let last_todo_text = last.and_then(|e| e.last_todo_text.as_deref());
    let last_issue_title = last.and_then(|e| e.last_issue_title.as_deref());

    // VAL-SYNC-032: closed issue, TODO still present.
    if issue.state.is_closed() {
        // VAL-SYNC-034: if the issue was previously closed and handled, and is
        // now reopened, warn only. We detect "previously handled" via the
        // `closed` annotation attribute on the TODO.
        let already_annotated = todo
            .attributes
            .as_ref()
            .is_some_and(|attrs| attrs.contains_key("closed"));

        if already_annotated {
            // Already annotated for a closed issue; nothing to do.
            plan.actions.push(Action::Noop {
                target: target.clone(),
            });
            return;
        }

        plan.drifts.push(Drift {
            reference: Some(reference.to_string()),
            file: Some(todo.file_path.clone()),
            kind: DriftKind::IssueClosedTodoPresent,
            message: format!("issue {reference} is closed but the TODO is still present"),
        });

        match policy.closed_issue_action {
            // VAL-SYNC-020: annotate marks the TODO closed in code.
            ClosedIssueAction::Annotate => plan.actions.push(Action::Annotate {
                target: target.clone(),
                reference: reference.to_string(),
            }),
            // VAL-SYNC-021: remove deletes the TODO line.
            ClosedIssueAction::Remove => plan.actions.push(Action::Remove {
                target: target.clone(),
                reference: reference.to_string(),
            }),
        }
        return;
    }

    // Issue is open. If the issue was previously closed (last_issue_title
    // recorded but state shows it was handled) and is now reopened, warn only.
    // We approximate "previously closed then reopened" by the presence of the
    // `closed` annotation: a TODO marked `closed` whose issue is now open again
    // was reopened. VAL-SYNC-034.
    let is_annotated = todo
        .attributes
        .as_ref()
        .is_some_and(|attrs| attrs.contains_key("closed"));
    if is_annotated {
        plan.drifts.push(Drift {
            reference: Some(reference.to_string()),
            file: Some(todo.file_path.clone()),
            kind: DriftKind::ReopenedIssue,
            message: format!(
                "issue {reference} was closed and is now reopened; not re-creating the TODO"
            ),
        });
        plan.actions.push(Action::Warning {
            reference: Some(reference.to_string()),
            kind: WarningKind::ReopenedIssue,
            message: format!(
                "issue {reference} reopened; the TODO is already annotated and will not be re-created"
            ),
        });
        return;
    }

    // No drift: TODO and issue agree.
    if todo_text == issue_title {
        // VAL-SYNC-014: Noop when TODO and issue agree.
        plan.actions.push(Action::Noop {
            target: target.clone(),
        });
        return;
    }

    // There is text drift. Determine which side changed vs last-seen.
    let todo_changed = last_todo_text.is_some_and(|t| t != todo_text);
    let issue_changed = last_issue_title.is_some_and(|t| t != issue_title);

    // VAL-SYNC-025 / VAL-SYNC-026: conflict requires both sides changed.
    if todo_changed && issue_changed {
        plan.actions.push(Action::Conflict {
            reference: reference.to_string(),
            reason: "both the TODO text and the issue title changed since the last run".to_string(),
        });
        plan.drifts.push(Drift {
            reference: Some(reference.to_string()),
            file: Some(todo.file_path.clone()),
            kind: DriftKind::TextChanged,
            message: format!("conflicting changes for {reference}"),
        });
        return;
    }

    let direction = per_comment_direction(todo, policy.default_direction);

    if todo_changed && !issue_changed {
        // VAL-SYNC-031: comment → issue update.
        plan.drifts.push(Drift {
            reference: Some(reference.to_string()),
            file: Some(todo.file_path.clone()),
            kind: DriftKind::TextChanged,
            message: format!("TODO text for {reference} changed; issue title unchanged"),
        });
        // VAL-SYNC-017 / VAL-SYNC-019: comment→issue only under update_from=comment.
        if policy.update_from == UpdateFrom::Comment {
            // VAL-CMD-032: a malformed attribute (e.g. an invalid due date)
            // aborts the patch instead of being silently dropped.
            match issue_patch_from_attributes(todo, Some(todo_text.clone())) {
                Ok(patch) => plan.actions.push(Action::UpdateIssue {
                    target: target.clone(),
                    patch,
                    provider: entry.name.clone(),
                }),
                Err(message) => plan.actions.push(Action::Error {
                    reference: Some(reference.to_string()),
                    message,
                }),
            }
        } else {
            // update_from=none or issue → no comment→issue write.
            plan.actions.push(Action::Warning {
                reference: Some(reference.to_string()),
                kind: WarningKind::TextDrift,
                message: format!(
                    "TODO text for {reference} drifted but update_from={:?} blocks a comment→issue update",
                    policy.update_from
                ),
            });
        }
        return;
    }

    if issue_changed && !todo_changed {
        // issue → comment rewrite.
        plan.drifts.push(Drift {
            reference: Some(reference.to_string()),
            file: Some(todo.file_path.clone()),
            kind: DriftKind::TextChanged,
            message: format!("issue title for {reference} changed; TODO text unchanged"),
        });
        // VAL-SYNC-018 / VAL-SYNC-027 / VAL-SYNC-028: issue→comment requires
        // update_from=issue AND bidir direction.
        if policy.update_from == UpdateFrom::Issue && direction == SyncDirection::Bidir {
            plan.actions.push(Action::RewriteComment {
                target: target.clone(),
                new_text: issue_title.to_string(),
                provider: entry.name.clone(),
            });
        } else if policy.update_from == UpdateFrom::Issue && direction == SyncDirection::OneWay {
            // VAL-SYNC-027: one_way blocks issue→code writes.
            plan.actions.push(Action::Warning {
                reference: Some(reference.to_string()),
                kind: WarningKind::DirectionBlocked,
                message: format!(
                    "issue title for {reference} changed but default_direction=one_way blocks an issue→comment rewrite"
                ),
            });
        } else {
            plan.actions.push(Action::Warning {
                reference: Some(reference.to_string()),
                kind: WarningKind::TextDrift,
                message: format!(
                    "issue title for {reference} drifted but update_from={:?} blocks an issue→comment update",
                    policy.update_from
                ),
            });
        }
        return;
    }

    // First run (no last-seen baseline) with text drift: pick a side from
    // update_from/direction. Comment is the source under one_way default.
    plan.drifts.push(Drift {
        reference: Some(reference.to_string()),
        file: Some(todo.file_path.clone()),
        kind: DriftKind::TextChanged,
        message: format!("text drift between TODO and issue {reference} on first run"),
    });
    match (policy.update_from, direction) {
        (UpdateFrom::Comment, _) => {
            match issue_patch_from_attributes(todo, Some(todo_text.clone())) {
                Ok(patch) => plan.actions.push(Action::UpdateIssue {
                    target: target.clone(),
                    patch,
                    provider: entry.name.clone(),
                }),
                // VAL-CMD-032: a malformed attribute aborts the patch.
                Err(message) => plan.actions.push(Action::Error {
                    reference: Some(reference.to_string()),
                    message,
                }),
            }
        }
        (UpdateFrom::Issue, SyncDirection::Bidir) => plan.actions.push(Action::RewriteComment {
            target: target.clone(),
            new_text: issue_title.to_string(),
            provider: entry.name.clone(),
        }),
        (UpdateFrom::Issue, SyncDirection::OneWay) => plan.actions.push(Action::Warning {
            reference: Some(reference.to_string()),
            kind: WarningKind::DirectionBlocked,
            message: format!(
                "first-run drift for {reference}; one_way blocks the issue→comment rewrite"
            ),
        }),
        (UpdateFrom::None, _) => plan.actions.push(Action::Warning {
            reference: Some(reference.to_string()),
            kind: WarningKind::TextDrift,
            message: format!(
                "first-run drift for {reference}; update_from=none blocks any text update"
            ),
        }),
    }
}

/// Reconciles a state entry whose TODO is no longer in the scan (removed).
async fn reconcile_removed(
    entry: &crate::state::TodoEntry,
    registry: &ProviderRegistry,
    policy: &SyncConfig,
    approval: Approval,
    plan: &mut Plan,
) {
    let reference = entry.reference.as_str();
    let route = registry.route(reference);
    let provider_entry = match route {
        Route::Hit(e) => e,
        Route::MissingProvider(kind) => {
            plan.actions.push(Action::Error {
                reference: Some(reference.to_string()),
                message: format!("no {kind} provider configured for '{reference}'"),
            });
            return;
        }
        Route::UnknownPrefix(prefix) => {
            plan.actions.push(Action::Error {
                reference: Some(reference.to_string()),
                message: format!("no provider matches the '{prefix}' prefix"),
            });
            return;
        }
        Route::Unroutable => {
            plan.actions.push(Action::Error {
                reference: Some(reference.to_string()),
                message: format!("cannot route reference '{reference}'"),
            });
            return;
        }
    };

    let issue = match provider_entry.provider.fetch(reference).await {
        Ok(issue) => issue,
        Err(error) if error.is_not_found() => {
            // Issue gone too; nothing to close. Drop silently.
            return;
        }
        Err(error) => {
            plan.actions.push(Action::Error {
                reference: Some(reference.to_string()),
                message: error.to_string(),
            });
            return;
        }
    };

    if issue.state.is_closed() {
        // Already closed; idempotent. Nothing to do.
        return;
    }

    // VAL-SYNC-033: TODO removed, issue still open.
    plan.drifts.push(Drift {
        reference: Some(reference.to_string()),
        file: Some(PathBuf::from(entry.file.clone())),
        kind: DriftKind::TodoRemovedIssueOpen,
        message: format!("TODO for {reference} was removed while the issue is open"),
    });

    // The TODO's own close_on_delete attribute, recorded in state, beats the
    // run-wide policy.
    let close_policy = match entry.close_on_delete {
        Some(true) => CloseOnTodoDelete::Always,
        Some(false) => CloseOnTodoDelete::Never,
        None => policy.close_on_todo_delete,
    };
    match close_policy {
        // VAL-SYNC-022: always close.
        CloseOnTodoDelete::Always => plan.actions.push(Action::Close {
            reference: reference.to_string(),
            reason: crate::providers::CloseReason::Completed,
            provider: provider_entry.name.clone(),
        }),
        // VAL-SYNC-023: never close.
        CloseOnTodoDelete::Never => plan.actions.push(Action::Warning {
            reference: Some(reference.to_string()),
            kind: WarningKind::TodoRemovedIssueOpen,
            message: format!(
                "TODO for {reference} was removed but close_on_delete=never; issue left open"
            ),
        }),
        // VAL-SYNC-024 / VAL-SYNC-068: ask defers without approval.
        CloseOnTodoDelete::Ask => match approval {
            Approval::NonInteractive => plan.actions.push(Action::Decision {
                reference: reference.to_string(),
                prompt: format!(
                    "TODO for {reference} was removed; close the issue? (close_on_delete=ask)"
                ),
                provider: provider_entry.name.clone(),
            }),
            Approval::ApproveAll => plan.actions.push(Action::Close {
                reference: reference.to_string(),
                reason: crate::providers::CloseReason::Completed,
                provider: provider_entry.name.clone(),
            }),
        },
    }
}

/// The TODO's own `close_on_delete` choice: `Some(true)` for the bare flag or
/// `=true`, `Some(false)` for `=false`, `None` when unset or unparseable.
pub(crate) fn close_on_delete_attribute(todo: &TodoItem) -> Option<bool> {
    match todo.attributes.as_ref()?.get("close_on_delete")? {
        TodoAttributeValue::Flag(flag) => Some(*flag),
        TodoAttributeValue::Text(text) => text.parse().ok(),
        TodoAttributeValue::List(_) => None,
    }
}

/// The effective sync direction for a TODO, honoring per-comment overrides.
fn per_comment_direction(todo: &TodoItem, default: SyncDirection) -> SyncDirection {
    let Some(attrs) = todo.attributes.as_ref() else {
        return default;
    };
    let bidir = matches!(attrs.get("bidir"), Some(TodoAttributeValue::Flag(true)));
    let one_way = matches!(attrs.get("one_way"), Some(TodoAttributeValue::Flag(true)));
    if bidir {
        SyncDirection::Bidir
    } else if one_way {
        SyncDirection::OneWay
    } else {
        default
    }
}

/// The human-friendly text after the colon of a TODO.
pub(crate) fn todo_human_text(todo: &TodoItem) -> String {
    find_todo(&todo.comment_text)
        .map(|syntax| syntax.text.to_string())
        .unwrap_or_default()
}

/// The delimiter-stripped comment text for the TODO at `target`, used by the
/// writer to preserve block-comment closers.
fn comment_text_for(todos: &[TodoItem], target: &TodoTarget) -> String {
    todos
        .iter()
        .find(|todo| todo.file_path == target.file && todo.line_number == target.line)
        .map(|todo| todo.comment_text.clone())
        .unwrap_or_default()
}

/// Builds a [`NewIssue`] from a `new` or untracked TODO.
///
/// The title is the explicit `new="..."` title when present, otherwise the
/// comment text after the colon. Attributes translate to labels, assignee,
/// due, and provider-specific properties (VAL-SYNC-069). A malformed attribute
/// (e.g. an invalid `due` date) is surfaced as an `Err` so the caller aborts
/// the filing rather than silently dropping the value (VAL-CMD-032). `origin`
/// is the repository the TODO lives in, used to link the recorded location.
pub(crate) fn new_issue_for(
    todo: &TodoItem,
    new_title: Option<&str>,
    origin: Option<&str>,
) -> Result<NewIssue, String> {
    let title = new_title
        .map(str::to_string)
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| todo_human_text(todo));
    // The title is only the comment text, which says nothing about where the
    // TODO lives; without the location a filed issue cannot be traced back to
    // the code it came from.
    let source = IssueSource::new(&todo.file_path, todo.line_number, origin);
    let mut new = NewIssue {
        title,
        description: Some(issue_description(&source, todo)),
        labels: Vec::new(),
        assignee: None,
        due: None,
        properties: BTreeMap::new(),
        source: Some(source),
    };
    fill_from_attributes(todo, &mut |key, value| {
        apply_attribute_to_new_issue(&mut new, key, value)
    })?;
    Ok(new)
}

/// The body of a filed issue: where the TODO lives and, when given, its
/// `section`. Providers with a description field (GitHub, GitLab, Jira,
/// Linear) carry this back-link; Notion records the location in its own
/// `location_property` instead.
fn issue_description(source: &IssueSource, todo: &TodoItem) -> String {
    let location = match &source.url {
        Some(url) => format!("[`{}`]({url})", source.label()),
        None => format!("`{}`", source.label()),
    };
    let mut description = format!("Filed by tudu from {location}.");
    if let Some(TodoAttributeValue::Text(section)) = todo
        .attributes
        .as_ref()
        .and_then(|attrs| attrs.get("section"))
    {
        description.push_str(&format!("\n\nSection: {section}"));
    }
    description
}

/// Builds an [`IssuePatch`] from a TODO's attributes, optionally setting the
/// title. A malformed attribute is surfaced as an `Err` so the caller aborts
/// the patch rather than silently dropping the value (VAL-CMD-032).
fn issue_patch_from_attributes(
    todo: &TodoItem,
    title: Option<String>,
) -> Result<IssuePatch, String> {
    let mut patch = IssuePatch {
        title,
        ..IssuePatch::default()
    };
    fill_from_attributes(todo, &mut |key, value| {
        apply_attribute_to_patch(&mut patch, key, value)
    })?;
    Ok(patch)
}

/// Iterates a TODO's attributes and calls `sink` for each recognized one.
///
/// If `sink` returns an error (a malformed attribute), iteration stops and the
/// error is propagated to the caller (VAL-CMD-032).
fn fill_from_attributes(
    todo: &TodoItem,
    sink: &mut impl FnMut(&str, &TodoAttributeValue) -> Result<(), String>,
) -> Result<(), String> {
    let Some(attrs) = todo.attributes.as_ref() else {
        return Ok(());
    };
    // Deterministic order.
    let mut keys: Vec<&String> = attrs.keys().collect();
    keys.sort();
    for key in keys {
        let value = attrs.get(key).expect("key came from the same map");
        sink(key, value)?;
    }
    Ok(())
}

/// Applies one attribute to a [`NewIssue`] being built.
///
/// Returns an error message when the attribute is malformed (e.g. an invalid
/// `due` date) so the caller can abort the filing (VAL-CMD-032).
fn apply_attribute_to_new_issue(
    new: &mut NewIssue,
    key: &str,
    value: &TodoAttributeValue,
) -> Result<(), String> {
    match (key, value) {
        ("labels", TodoAttributeValue::List(items)) => new.labels = items.clone(),
        ("labels", TodoAttributeValue::Text(single)) => new.labels = vec![single.clone()],
        ("assignee", TodoAttributeValue::Text(value)) => {
            new.assignee = Some(value.trim_start_matches('@').to_string());
        }
        ("due", TodoAttributeValue::Text(value)) => {
            new.due = Some(parse_due_date(value)?);
        }
        ("status", TodoAttributeValue::Text(value)) => {
            new.properties.insert("status".to_string(), value.clone());
        }
        ("db", TodoAttributeValue::Text(value)) => {
            new.properties.insert("db".to_string(), value.clone());
        }
        (key, TodoAttributeValue::Text(value)) if key.starts_with("prop.") => {
            new.properties.insert(key.to_string(), value.clone());
        }
        (key, TodoAttributeValue::List(items)) if key.starts_with("prop.") => {
            new.properties.insert(key.to_string(), items.join(","));
        }
        _ => {}
    }
    Ok(())
}

/// Applies one attribute to an [`IssuePatch`] being built.
///
/// Returns an error message when the attribute is malformed (e.g. an invalid
/// `due` date) so the caller can abort the patch (VAL-CMD-032).
fn apply_attribute_to_patch(
    patch: &mut IssuePatch,
    key: &str,
    value: &TodoAttributeValue,
) -> Result<(), String> {
    match (key, value) {
        ("labels", TodoAttributeValue::List(items)) => patch.labels = Some(items.clone()),
        ("labels", TodoAttributeValue::Text(single)) => patch.labels = Some(vec![single.clone()]),
        ("assignee", TodoAttributeValue::Text(value)) => {
            patch.assignee = Some(value.trim_start_matches('@').to_string());
        }
        ("due", TodoAttributeValue::Text(value)) => {
            patch.due = Some(parse_due_date(value)?);
        }
        ("status", TodoAttributeValue::Text(value)) => patch.status = Some(value.clone()),
        (key, TodoAttributeValue::Text(value)) if key.starts_with("prop.") => {
            patch.properties.insert(key.to_string(), value.clone());
        }
        (key, TodoAttributeValue::List(items)) if key.starts_with("prop.") => {
            patch.properties.insert(key.to_string(), items.join(","));
        }
        _ => {}
    }
    Ok(())
}

/// Parses a `due` attribute value as `YYYY-MM-DD`, surfacing a malformed-
/// attribute error on failure instead of silently dropping the value
/// (VAL-CMD-032).
fn parse_due_date(value: &str) -> Result<NaiveDate, String> {
    NaiveDate::parse_from_str(value, "%Y-%m-%d").map_err(|_| {
        format!("malformed attribute: invalid due date '{value}' (expected YYYY-MM-DD)")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SyncConfig;
    use crate::providers::{Issue, IssueState, MockProvider, ProviderEntry, ProviderError};
    use crate::state::{AnchorEntry, StateFile, TodoEntry};
    use std::path::Path;
    use std::sync::Arc;

    fn mock_registry_with(provider: MockProvider) -> ProviderRegistry {
        let mock = Arc::new(provider) as Arc<dyn crate::providers::IssueProvider>;
        let entry = ProviderEntry::new("mock", crate::config::ProviderKind::Notion, mock)
            .with_prefix("MOCK")
            .with_prefix("TASK");
        ProviderRegistry::from_entries(vec![entry])
    }

    fn todo_at(file: &str, line: usize, comment: &str) -> TodoItem {
        crate::parser::parse_todo(Path::new(file), line, comment)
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

    fn anchor_entry() -> AnchorEntry {
        AnchorEntry::from_anchor(crate::anchor::Anchor::compute("a\nb\nc\n", 2, 3))
    }

    fn state_with(reference: &str, last_todo: Option<&str>, last_issue: Option<&str>) -> StateFile {
        let mut state = StateFile::new();
        state.upsert(TodoEntry {
            file: "src/lib.rs".to_string(),
            line: 3,
            reference: reference.to_string(),
            anchor: anchor_entry(),
            etag: None,
            last_modified: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: last_todo.map(str::to_string),
            last_issue_title: last_issue.map(str::to_string),
            close_on_delete: None,
        });
        state
    }

    fn policy() -> SyncConfig {
        SyncConfig::default()
    }

    /// VAL-SYNC-014: Noop when TODO and issue agree.
    #[tokio::test]
    async fn noop_when_todo_and_issue_agree() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "fix it", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1): fix it");
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-1", Some("fix it"), Some("fix it")),
            &BTreeMap::new(),
            &policy(),
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(matches!(plan.actions.last(), Some(Action::Noop { .. })));
        assert!(!plan.has_writes());
    }

    /// VAL-SYNC-015: Create action for TODO with `new` ref.
    #[tokio::test]
    async fn create_for_new_ref_with_title() {
        let registry = mock_registry_with(MockProvider::new("mock"));
        let todo = todo_at("src/lib.rs", 3, r#"// TODO(new="X"): implement"#);
        let plan = reconcile(
            &[todo],
            &registry,
            &StateFile::new(),
            &BTreeMap::new(),
            &policy(),
            Approval::NonInteractive,
            None,
        )
        .await;
        match plan.actions.last() {
            Some(Action::Create { new_issue, .. }) => assert_eq!(new_issue.title, "X"),
            other => panic!("expected Create, got {other:?}"),
        }
    }

    /// VAL-SYNC-015: `TODO(new, labels=perf): text` → Create with title=text.
    #[tokio::test]
    async fn create_for_new_ref_without_title_uses_comment_text() {
        let registry = mock_registry_with(MockProvider::new("mock"));
        let todo = todo_at("src/lib.rs", 3, "// TODO(new, labels=perf): text");
        let plan = reconcile(
            &[todo],
            &registry,
            &StateFile::new(),
            &BTreeMap::new(),
            &policy(),
            Approval::NonInteractive,
            None,
        )
        .await;
        match plan.actions.last() {
            Some(Action::Create { new_issue, .. }) => {
                assert_eq!(new_issue.title, "text");
                assert_eq!(new_issue.labels, vec!["perf"]);
            }
            other => panic!("expected Create, got {other:?}"),
        }
    }

    /// VAL-SYNC-016: Create gated by create_on_missing for untracked TODOs.
    #[tokio::test]
    async fn create_on_missing_gates_untracked_todos() {
        let registry = mock_registry_with(MockProvider::new("mock"));
        let todo = todo_at("src/lib.rs", 3, "// TODO: do something");

        let mut off = policy();
        off.create_on_missing = false;
        let plan = reconcile(
            std::slice::from_ref(&todo),
            &registry,
            &StateFile::new(),
            &BTreeMap::new(),
            &off,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .all(|a| !matches!(a, Action::Create { .. }))
        );

        let mut on = policy();
        on.create_on_missing = true;
        let plan = reconcile(
            &[todo],
            &registry,
            &StateFile::new(),
            &BTreeMap::new(),
            &on,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::Create { .. }))
        );
    }

    /// VAL-SYNC-017: Update comment→issue under update_from=comment.
    #[tokio::test]
    async fn update_comment_to_issue() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "old", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1): new");
        let mut p = policy();
        p.update_from = UpdateFrom::Comment;
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-1", Some("old"), Some("old")),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        match plan.actions.last() {
            Some(Action::UpdateIssue { patch, .. }) => {
                assert_eq!(patch.title.as_deref(), Some("new"))
            }
            other => panic!("expected UpdateIssue, got {other:?}"),
        }
    }

    /// VAL-SYNC-018: Update issue→comment under update_from=issue + bidir.
    #[tokio::test]
    async fn update_issue_to_comment() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "new", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1): old");
        let mut p = policy();
        p.update_from = UpdateFrom::Issue;
        p.default_direction = SyncDirection::Bidir;
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-1", Some("old"), Some("old")),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        match plan.actions.last() {
            Some(Action::RewriteComment { new_text, .. }) => assert_eq!(new_text, "new"),
            other => panic!("expected RewriteComment, got {other:?}"),
        }
    }

    /// VAL-SYNC-019: update_from=none suppresses Update; drift warning only.
    #[tokio::test]
    async fn update_suppressed_when_update_from_none() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "old", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1): new");
        let mut p = policy();
        p.update_from = UpdateFrom::None;
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-1", Some("old"), Some("old")),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .all(|a| !matches!(a, Action::UpdateIssue { .. }))
        );
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::Warning { .. }))
        );
        assert!(plan.drifts.iter().any(|d| d.kind == DriftKind::TextChanged));
    }

    /// VAL-SYNC-020: Annotate marks TODO closed in code.
    #[tokio::test]
    async fn annotate_when_issue_closed() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "fix", IssueState::Done)]);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1): fix");
        let mut p = policy();
        p.closed_issue_action = ClosedIssueAction::Annotate;
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-1", Some("fix"), Some("fix")),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::Annotate { .. }))
        );
        assert!(
            plan.drifts
                .iter()
                .any(|d| d.kind == DriftKind::IssueClosedTodoPresent)
        );
    }

    /// VAL-SYNC-021: Remove deletes TODO when issue closed + remove policy.
    #[tokio::test]
    async fn remove_when_issue_closed_and_remove_policy() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "fix", IssueState::Done)]);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1): fix");
        let mut p = policy();
        p.closed_issue_action = ClosedIssueAction::Remove;
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-1", Some("fix"), Some("fix")),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::Remove { .. }))
        );
    }

    /// VAL-SYNC-022: Close when TODO removed + close_on_delete=always.
    #[tokio::test]
    async fn close_when_todo_removed_always() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "fix", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let mut p = policy();
        p.close_on_todo_delete = CloseOnTodoDelete::Always;
        let plan = reconcile(
            &[],
            &registry,
            &state_with("TASK-1", Some("fix"), Some("fix")),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::Close { reference, .. } if reference == "TASK-1"))
        );
    }

    /// The TODO for TASK-1 sat on line 4 of `original_lib()`.
    fn original_lib() -> &'static str {
        "fn a() {}\nfn b() {}\nfn c() {}\n// TODO(TASK-1): fix\nfn d() {}\nfn e() {}\nfn f() {}\n"
    }

    /// State for TASK-1 anchored where it sat in `original_lib()`.
    fn state_for_original_lib(file: &str) -> StateFile {
        let mut state = StateFile::new();
        state.upsert(TodoEntry {
            file: file.to_string(),
            line: 4,
            reference: "TASK-1".to_string(),
            anchor: AnchorEntry::from_anchor(crate::anchor::Anchor::compute(original_lib(), 4, 3)),
            etag: None,
            last_modified: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: Some("fix".to_string()),
            last_issue_title: Some("fix".to_string()),
            close_on_delete: None,
        });
        state
    }

    fn close_always() -> SyncConfig {
        let mut p = policy();
        p.close_on_todo_delete = CloseOnTodoDelete::Always;
        p
    }

    fn task_1_open() -> ProviderRegistry {
        mock_registry_with(MockProvider::with_issues(
            "mock",
            vec![issue("TASK-1", "fix", IssueState::Open)],
        ))
    }

    #[tokio::test]
    async fn todo_whose_ref_was_edited_in_place_warns_instead_of_closing() {
        let edited = original_lib().replace("TODO(TASK-1)", "TODO(TASK-1O)");
        let contents = BTreeMap::from([(PathBuf::from("src/lib.rs"), edited)]);
        let todo = todo_at("src/lib.rs", 4, "// TODO(TASK-1O): fix");

        let plan = reconcile(
            &[todo],
            &task_1_open(),
            &state_for_original_lib("src/lib.rs"),
            &contents,
            &close_always(),
            Approval::NonInteractive,
            None,
        )
        .await;

        let task_1_actions: Vec<&Action> = plan
            .actions
            .iter()
            .filter(|a| match a {
                Action::Warning { reference, .. } => reference.as_deref() == Some("TASK-1"),
                Action::Close { reference, .. } => reference == "TASK-1",
                _ => false,
            })
            .collect();
        assert!(
            matches!(
                task_1_actions.as_slice(),
                [Action::Warning {
                    kind: WarningKind::TodoRewritten,
                    ..
                }]
            ),
            "{task_1_actions:?}"
        );
    }

    #[tokio::test]
    async fn todo_whose_ref_was_dropped_in_place_warns_instead_of_closing() {
        let edited = original_lib().replace("TODO(TASK-1): fix", "TODO: fix");
        let contents = BTreeMap::from([(PathBuf::from("src/lib.rs"), edited)]);
        let todo = todo_at("src/lib.rs", 4, "// TODO: fix");

        let plan = reconcile(
            &[todo],
            &task_1_open(),
            &state_for_original_lib("src/lib.rs"),
            &contents,
            &close_always(),
            Approval::NonInteractive,
            None,
        )
        .await;

        assert!(
            plan.actions.iter().any(|a| matches!(
                a,
                Action::Warning { kind: WarningKind::TodoRewritten, reference: Some(r), .. } if r == "TASK-1"
            )),
            "{:?}",
            plan.actions
        );
    }

    #[tokio::test]
    async fn todo_rewritten_in_a_renamed_file_warns_instead_of_closing() {
        let edited = original_lib().replace("TODO(TASK-1)", "TODO(TASK-1O)");
        let contents = BTreeMap::from([(PathBuf::from("src/renamed.rs"), edited)]);
        let todo = todo_at("src/renamed.rs", 4, "// TODO(TASK-1O): fix");

        let plan = reconcile(
            &[todo],
            &task_1_open(),
            &state_for_original_lib("src/lib.rs"),
            &contents,
            &close_always(),
            Approval::NonInteractive,
            None,
        )
        .await;

        assert!(
            plan.actions.iter().any(|a| matches!(
                a,
                Action::Warning {
                    kind: WarningKind::TodoRewritten,
                    ..
                }
            )),
            "{:?}",
            plan.actions
        );
    }

    #[tokio::test]
    async fn todo_line_replaced_by_code_still_closes() {
        let edited = original_lib().replace("// TODO(TASK-1): fix", "fix();");
        let contents = BTreeMap::from([(PathBuf::from("src/lib.rs"), edited)]);

        let plan = reconcile(
            &[],
            &task_1_open(),
            &state_for_original_lib("src/lib.rs"),
            &contents,
            &close_always(),
            Approval::NonInteractive,
            None,
        )
        .await;

        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::Close { reference, .. } if reference == "TASK-1")),
            "{:?}",
            plan.actions
        );
    }

    #[tokio::test]
    async fn deleted_todo_line_still_closes() {
        let edited = original_lib().replace("// TODO(TASK-1): fix\n", "");
        let contents = BTreeMap::from([(PathBuf::from("src/lib.rs"), edited)]);

        let plan = reconcile(
            &[],
            &task_1_open(),
            &state_for_original_lib("src/lib.rs"),
            &contents,
            &close_always(),
            Approval::NonInteractive,
            None,
        )
        .await;

        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::Close { reference, .. } if reference == "TASK-1")),
            "{:?}",
            plan.actions
        );
    }

    #[tokio::test]
    async fn per_comment_close_on_delete_true_overrides_never_policy() {
        let mut state = state_with("TASK-1", Some("fix"), Some("fix"));
        state.todos[0].close_on_delete = Some(true);
        let mut p = policy();
        p.close_on_todo_delete = CloseOnTodoDelete::Never;

        let plan = reconcile(
            &[],
            &task_1_open(),
            &state,
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;

        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::Close { reference, .. } if reference == "TASK-1")),
            "{:?}",
            plan.actions
        );
    }

    #[tokio::test]
    async fn per_comment_close_on_delete_false_overrides_always_policy() {
        let mut state = state_with("TASK-1", Some("fix"), Some("fix"));
        state.todos[0].close_on_delete = Some(false);

        let plan = reconcile(
            &[],
            &task_1_open(),
            &state,
            &BTreeMap::new(),
            &close_always(),
            Approval::NonInteractive,
            None,
        )
        .await;

        assert!(
            !plan
                .actions
                .iter()
                .any(|a| matches!(a, Action::Close { .. })),
            "{:?}",
            plan.actions
        );
    }

    #[test]
    fn close_on_delete_attribute_reads_flag_and_explicit_values() {
        let flag = todo_at("a.rs", 1, "// TODO(TASK-1, close_on_delete): x");
        let explicit_false = todo_at("a.rs", 1, "// TODO(TASK-1, close_on_delete=false): x");
        let unset = todo_at("a.rs", 1, "// TODO(TASK-1): x");
        assert_eq!(
            (
                close_on_delete_attribute(&flag),
                close_on_delete_attribute(&explicit_false),
                close_on_delete_attribute(&unset)
            ),
            (Some(true), Some(false), None)
        );
    }

    #[test]
    fn filed_issue_description_links_the_source_and_names_the_section() {
        let todo = todo_at(
            "./src/parser.rs",
            42,
            "// TODO(new, section=\"tokenizer\"): stream it",
        );

        let new = new_issue_for(&todo, None, Some("github.com/acme/app")).unwrap();

        assert_eq!(
            new.description.as_deref(),
            Some(
                "Filed by tudu from [`src/parser.rs:42`](https://github.com/acme/app/blob/HEAD/src/parser.rs#L42).\n\nSection: tokenizer"
            )
        );
    }

    #[test]
    fn filed_issue_description_without_origin_names_the_location() {
        let todo = todo_at("src/parser.rs", 7, "// TODO(new): stream it");

        let new = new_issue_for(&todo, None, None).unwrap();

        assert_eq!(
            new.description.as_deref(),
            Some("Filed by tudu from `src/parser.rs:7`.")
        );
    }

    /// VAL-SYNC-023: Close suppressed by close_on_delete=never.
    #[tokio::test]
    async fn close_suppressed_by_never() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "fix", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let mut p = policy();
        p.close_on_todo_delete = CloseOnTodoDelete::Never;
        let plan = reconcile(
            &[],
            &registry,
            &state_with("TASK-1", Some("fix"), Some("fix")),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .all(|a| !matches!(a, Action::Close { .. }))
        );
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::Warning { .. }))
        );
    }

    /// VAL-SYNC-024: Close under ask defers without approval.
    #[tokio::test]
    async fn close_under_ask_defers_without_approval() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "fix", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let mut p = policy();
        p.close_on_todo_delete = CloseOnTodoDelete::Ask;
        let plan = reconcile(
            &[],
            &registry,
            &state_with("TASK-1", Some("fix"), Some("fix")),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .all(|a| !matches!(a, Action::Close { .. }))
        );
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::Decision { .. }))
        );
    }

    /// VAL-SYNC-025: Conflict when both sides changed.
    #[tokio::test]
    async fn conflict_when_both_sides_changed() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "issue-new", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1): todo-new");
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-1", Some("old"), Some("old")),
            &BTreeMap::new(),
            &policy(),
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::Conflict { .. }))
        );
        assert!(!plan.has_writes());
    }

    /// VAL-SYNC-026: one-sided change is an Update, not Conflict.
    #[tokio::test]
    async fn one_sided_change_is_not_conflict() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "old", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1): new");
        let mut p = policy();
        p.update_from = UpdateFrom::Comment;
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-1", Some("old"), Some("old")),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::UpdateIssue { .. }))
        );
        assert!(
            plan.actions
                .iter()
                .all(|a| !matches!(a, Action::Conflict { .. }))
        );
    }

    /// VAL-SYNC-027: one_way blocks issue→code writes.
    #[tokio::test]
    async fn one_way_blocks_issue_to_comment() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "new", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1): old");
        let mut p = policy();
        p.update_from = UpdateFrom::Issue;
        p.default_direction = SyncDirection::OneWay;
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-1", Some("old"), Some("old")),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .all(|a| !matches!(a, Action::RewriteComment { .. }))
        );
        // comment→issue still allowed.
        let todo2 = todo_at("src/lib.rs", 4, "// TODO(TASK-2): changed");
        let provider2 =
            MockProvider::with_issues("mock", vec![issue("TASK-2", "old", IssueState::Open)]);
        let reg2 = mock_registry_with(provider2);
        let mut p2 = policy();
        p2.update_from = UpdateFrom::Comment;
        p2.default_direction = SyncDirection::OneWay;
        let plan2 = reconcile(
            &[todo2],
            &reg2,
            &state_with("TASK-2", Some("old"), Some("old")),
            &BTreeMap::new(),
            &p2,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan2
                .actions
                .iter()
                .any(|a| matches!(a, Action::UpdateIssue { .. }))
        );
    }

    /// VAL-SYNC-028: bidir allows both directions.
    #[tokio::test]
    async fn bidir_allows_both_directions() {
        // comment→issue under bidir.
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "old", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1): new");
        let mut p = policy();
        p.update_from = UpdateFrom::Comment;
        p.default_direction = SyncDirection::Bidir;
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-1", Some("old"), Some("old")),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::UpdateIssue { .. }))
        );

        // issue→comment under bidir.
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-2", "new", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-2): old");
        let mut p = policy();
        p.update_from = UpdateFrom::Issue;
        p.default_direction = SyncDirection::Bidir;
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-2", Some("old"), Some("old")),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::RewriteComment { .. }))
        );
    }

    /// VAL-SYNC-029: per-comment bidir overrides default one_way.
    #[tokio::test]
    async fn per_comment_bidir_overrides_one_way() {
        let provider = MockProvider::with_issues(
            "mock",
            vec![
                issue("TASK-1", "new", IssueState::Open),
                issue("TASK-2", "old", IssueState::Open),
            ],
        );
        let registry = mock_registry_with(provider);
        let bidir_todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1, bidir): old");
        let plain_todo = todo_at("src/lib.rs", 4, "// TODO(TASK-2): old");
        let mut state = state_with("TASK-1", Some("old"), Some("old"));
        state.upsert(TodoEntry {
            file: "src/lib.rs".to_string(),
            line: 4,
            reference: "TASK-2".to_string(),
            anchor: anchor_entry(),
            etag: None,
            last_modified: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: Some("old".to_string()),
            last_issue_title: Some("old".to_string()),
            close_on_delete: None,
        });
        let mut p = policy();
        p.update_from = UpdateFrom::Issue;
        p.default_direction = SyncDirection::OneWay;
        let plan = reconcile(
            &[bidir_todo, plain_todo],
            &registry,
            &state,
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        // bidir todo gets the rewrite; plain todo does not.
        assert!(plan.actions.iter().any(|a| matches!(a, Action::RewriteComment { target, .. } if target.reference.as_deref() == Some("TASK-1"))));
        assert!(plan.actions.iter().all(|a| !matches!(a, Action::RewriteComment { target, .. } if target.reference.as_deref() == Some("TASK-2"))));
    }

    /// VAL-SYNC-030: per-comment one_way overrides default bidir.
    #[tokio::test]
    async fn per_comment_one_way_overrides_bidir() {
        let provider = MockProvider::with_issues(
            "mock",
            vec![
                issue("TASK-1", "new", IssueState::Open),
                issue("TASK-2", "new", IssueState::Open),
            ],
        );
        let registry = mock_registry_with(provider);
        let one_way_todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1, one_way): old");
        let plain_todo = todo_at("src/lib.rs", 4, "// TODO(TASK-2): old");
        let mut state = state_with("TASK-1", Some("old"), Some("old"));
        state.upsert(TodoEntry {
            file: "src/lib.rs".to_string(),
            line: 4,
            reference: "TASK-2".to_string(),
            anchor: anchor_entry(),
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
        let plan = reconcile(
            &[one_way_todo, plain_todo],
            &registry,
            &state,
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(plan.actions.iter().all(|a| !matches!(a, Action::RewriteComment { target, .. } if target.reference.as_deref() == Some("TASK-1"))));
        assert!(plan.actions.iter().any(|a| matches!(a, Action::RewriteComment { target, .. } if target.reference.as_deref() == Some("TASK-2"))));
    }

    /// VAL-SYNC-031: drift TODO text changed, issue title unchanged.
    #[tokio::test]
    async fn drift_todo_text_changed_issue_unchanged() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "old", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1): new");
        let mut p = policy();
        p.update_from = UpdateFrom::None;
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-1", Some("old"), Some("old")),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(plan.drifts.iter().any(|d| d.kind == DriftKind::TextChanged));
    }

    /// VAL-SYNC-032: drift issue closed, TODO still present.
    #[tokio::test]
    async fn drift_issue_closed_todo_present() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "fix", IssueState::Done)]);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1): fix");
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-1", Some("fix"), Some("fix")),
            &BTreeMap::new(),
            &policy(),
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.drifts
                .iter()
                .any(|d| d.kind == DriftKind::IssueClosedTodoPresent)
        );
    }

    /// VAL-SYNC-033: drift TODO removed, issue still open.
    #[tokio::test]
    async fn drift_todo_removed_issue_open() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "fix", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let plan = reconcile(
            &[],
            &registry,
            &state_with("TASK-1", Some("fix"), Some("fix")),
            &BTreeMap::new(),
            &policy(),
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.drifts
                .iter()
                .any(|d| d.kind == DriftKind::TodoRemovedIssueOpen)
        );
    }

    /// VAL-SYNC-034: reopened issue warns, never recreates TODO.
    #[tokio::test]
    async fn reopened_issue_warns_never_recreates() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "fix", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        // TODO carries the `closed` annotation from a prior run; issue is now open again.
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1, closed): fix");
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-1", Some("fix"), Some("fix")),
            &BTreeMap::new(),
            &policy(),
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .all(|a| !matches!(a, Action::Create { .. }))
        );
        assert!(plan.actions.iter().any(|a| matches!(
            a,
            Action::Warning {
                kind: WarningKind::ReopenedIssue,
                ..
            }
        )));
        assert!(
            plan.drifts
                .iter()
                .any(|d| d.kind == DriftKind::ReopenedIssue)
        );
    }

    /// VAL-SYNC-035: unknown ref (NotFound) surfaces error, no write.
    #[tokio::test]
    async fn unknown_ref_surfaces_error_no_write() {
        let provider = MockProvider::new("mock");
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-404): fix");
        let plan = reconcile(
            &[todo],
            &registry,
            &StateFile::new(),
            &BTreeMap::new(),
            &policy(),
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::Error { .. }))
        );
        assert!(!plan.has_writes());
    }

    /// VAL-SYNC-036: untracked TODO never produces sync writes (outside file).
    #[tokio::test]
    async fn untracked_todo_never_syncs() {
        let registry = mock_registry_with(MockProvider::new("mock"));
        let todo = todo_at("src/lib.rs", 3, "// TODO: do something");
        let plan = reconcile(
            &[todo],
            &registry,
            &StateFile::new(),
            &BTreeMap::new(),
            &policy(),
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(plan.actions.iter().all(|a| !matches!(
            a,
            Action::Create { .. }
                | Action::UpdateIssue { .. }
                | Action::RewriteComment { .. }
                | Action::Annotate { .. }
                | Action::Remove { .. }
                | Action::Close { .. }
        )));
    }

    /// VAL-SYNC-065: plan is deterministic for identical inputs.
    #[tokio::test]
    async fn plan_is_deterministic() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "old", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1): new");
        let mut p = policy();
        p.update_from = UpdateFrom::Comment;
        let state = state_with("TASK-1", Some("old"), Some("old"));
        let plan1 = reconcile(
            std::slice::from_ref(&todo),
            &registry,
            &state,
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        let plan2 = reconcile(
            std::slice::from_ref(&todo),
            &registry,
            &state,
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert_eq!(plan1, plan2);
    }

    /// VAL-SYNC-069: Update/Create carries attributes to issue.
    #[tokio::test]
    async fn update_carries_attributes_to_issue() {
        let registry = mock_registry_with(MockProvider::new("mock"));
        let todo = todo_at(
            "src/lib.rs",
            3,
            "// TODO(new, labels=a,b, assignee=@x, due=2025-09-01): text",
        );
        let plan = reconcile(
            &[todo],
            &registry,
            &StateFile::new(),
            &BTreeMap::new(),
            &policy(),
            Approval::NonInteractive,
            None,
        )
        .await;
        match plan.actions.last() {
            Some(Action::Create { new_issue, .. }) => {
                assert_eq!(new_issue.labels, vec!["a", "b"]);
                assert_eq!(new_issue.assignee.as_deref(), Some("x"));
                assert_eq!(
                    new_issue.due,
                    Some(NaiveDate::from_ymd_opt(2025, 9, 1).unwrap())
                );
            }
            other => panic!("expected Create, got {other:?}"),
        }
    }

    /// VAL-SYNC-067: provider error during reconcile surfaces, no write.
    #[tokio::test]
    async fn provider_error_surfaces_no_write() {
        let mut provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "fix", IssueState::Open)]);
        provider.fail_auth(true);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1): fix");
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-1", Some("fix"), Some("fix")),
            &BTreeMap::new(),
            &policy(),
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::Error { .. }))
        );
        assert!(!plan.actions.iter().any(|a| matches!(
            a,
            Action::RewriteComment { .. } | Action::UpdateIssue { .. }
        )));
    }

    /// VAL-SYNC-068: close_on_delete=ask in CI is non-destructive.
    #[tokio::test]
    async fn close_on_delete_ask_in_ci_non_destructive() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "fix", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let mut p = policy();
        p.close_on_todo_delete = CloseOnTodoDelete::Ask;
        let plan = reconcile(
            &[],
            &registry,
            &state_with("TASK-1", Some("fix"), Some("fix")),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .all(|a| !matches!(a, Action::Close { .. }))
        );
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, Action::Decision { .. }))
        );
    }

    /// Helper: a NotFound via the typed error also surfaces (VAL-SYNC-035).
    #[tokio::test]
    async fn not_found_typed_error_surfaces() {
        let err = ProviderError::NotFound("TASK-1".into());
        assert!(err.is_not_found());
    }

    /// VAL-CMD-032: an invalid `due` date on a `new` TODO surfaces an
    /// `Action::Error` mentioning the bad value instead of a `Create` with
    /// the due silently dropped.
    #[tokio::test]
    async fn invalid_due_date_on_new_ref_surfaces_error() {
        let registry = mock_registry_with(MockProvider::new("mock"));
        let todo = todo_at("src/lib.rs", 3, "// TODO(new, due=not-a-date): fix");
        let plan = reconcile(
            &[todo],
            &registry,
            &StateFile::new(),
            &BTreeMap::new(),
            &policy(),
            Approval::NonInteractive,
            None,
        )
        .await;
        // No Create action is planned for the malformed TODO.
        assert!(
            plan.actions
                .iter()
                .all(|a| !matches!(a, Action::Create { .. })),
            "malformed due date must not produce a Create: {:#?}",
            plan.actions
        );
        let error = plan
            .actions
            .iter()
            .find_map(|a| match a {
                Action::Error { message, .. } => Some(message.clone()),
                _ => None,
            })
            .expect("an Error action is surfaced");
        assert!(
            error.contains("invalid due date"),
            "error should mention the invalid due date: {error}"
        );
        assert!(
            error.contains("not-a-date"),
            "error should quote the offending value: {error}"
        );
    }

    /// VAL-CMD-032: an invalid `due` date on an untracked TODO under
    /// `create_on_missing` surfaces an `Action::Error` instead of a `Create`.
    #[tokio::test]
    async fn invalid_due_date_on_untracked_surfaces_error() {
        let registry = mock_registry_with(MockProvider::new("mock"));
        // `alice` is not a valid tracker id → untracked, with a `due` attr.
        let todo = todo_at("src/lib.rs", 3, "// TODO(alice, due=not-a-date): fix");
        let mut p = policy();
        p.create_on_missing = true;
        let plan = reconcile(
            &[todo],
            &registry,
            &StateFile::new(),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .all(|a| !matches!(a, Action::Create { .. })),
            "malformed due date must not produce a Create: {:#?}",
            plan.actions
        );
        let error = plan
            .actions
            .iter()
            .find_map(|a| match a {
                Action::Error { message, .. } => Some(message.clone()),
                _ => None,
            })
            .expect("an Error action is surfaced");
        assert!(error.contains("invalid due date"), "error: {error}");
        assert!(error.contains("not-a-date"), "error: {error}");
    }

    /// VAL-CMD-032: an invalid `due` date on a tracked TODO whose text drifted
    /// surfaces an `Action::Error` instead of an `UpdateIssue` patch with the
    /// due silently dropped.
    #[tokio::test]
    async fn invalid_due_date_on_patch_surfaces_error() {
        let provider =
            MockProvider::with_issues("mock", vec![issue("TASK-1", "old", IssueState::Open)]);
        let registry = mock_registry_with(provider);
        let todo = todo_at("src/lib.rs", 3, "// TODO(TASK-1, due=not-a-date): new");
        let mut p = policy();
        p.update_from = UpdateFrom::Comment;
        let plan = reconcile(
            &[todo],
            &registry,
            &state_with("TASK-1", Some("old"), Some("old")),
            &BTreeMap::new(),
            &p,
            Approval::NonInteractive,
            None,
        )
        .await;
        assert!(
            plan.actions
                .iter()
                .all(|a| !matches!(a, Action::UpdateIssue { .. })),
            "malformed due date must not produce an UpdateIssue: {:#?}",
            plan.actions
        );
        let error = plan
            .actions
            .iter()
            .find_map(|a| match a {
                Action::Error { message, .. } => Some(message.clone()),
                _ => None,
            })
            .expect("an Error action is surfaced");
        assert!(error.contains("invalid due date"), "error: {error}");
        assert!(error.contains("not-a-date"), "error: {error}");
    }

    /// VAL-CMD-032: `new_issue_for` returns an error for a bad due date and
    /// the error message is actionable.
    #[test]
    fn new_issue_for_invalid_due_date_returns_error() {
        let todo = todo_at("src/lib.rs", 3, "// TODO(new, due=2025-13-40): fix");
        let err = new_issue_for(&todo, None, None).expect_err("bad due date should error");
        assert!(err.contains("invalid due date"), "err: {err}");
        assert!(err.contains("2025-13-40"), "err: {err}");
    }

    /// VAL-CMD-032: `new_issue_for` accepts a valid due date (regression guard
    /// so the new error path does not reject well-formed values).
    #[test]
    fn new_issue_for_valid_due_date_is_ok() {
        let todo = todo_at("src/lib.rs", 3, "// TODO(new, due=2025-09-01): fix");
        let new = new_issue_for(&todo, None, None).expect("valid due date should parse");
        assert_eq!(new.due, Some(NaiveDate::from_ymd_opt(2025, 9, 1).unwrap()));
    }
}
