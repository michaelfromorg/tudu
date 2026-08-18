//! Rendering of scan results.
//!
//! All user-facing reporting goes through this module so that the JSON format
//! stays machine-readable: [`render_report`] returns the complete stdout payload
//! and never mixes progress messages into it. Diagnostics belong on `tracing`
//! (stderr) instead.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};

use crate::config::OutputFormat;
use crate::error::Result;
use crate::parser::{TodoAttributeValue, TodoItem, TodoProblem, TodoReference};

/// Separator printed between files in standard output.
const FILE_SEPARATOR: &str = "==========================";

/// The problem type reported for a TODO the parser could not read, as named by
/// the PRD in both output formats.
const MALFORMED: &str = "Malformed TODO";

/// A validation error for a tracked TODO, produced by checking its reference
/// against a configured provider.
#[derive(Debug, Clone)]
pub struct ValidationEntry {
    /// The kind of validation error.
    pub kind: ValidationKind,
    /// File containing the TODO.
    pub file: PathBuf,
    /// 1-based line number of the TODO.
    pub line: usize,
    /// The issue reference that failed validation.
    pub reference: String,
    /// The content of the TODO line.
    pub content: String,
    /// The provider that reported the error.
    pub provider: String,
}

/// The kind of validation error a provider can report.
#[derive(Debug, Clone)]
pub enum ValidationKind {
    /// The issue ID does not exist in the provider.
    NotFound,
    /// The issue exists but is closed.
    Closed,
    /// The provider returned an error (HTTP failure, auth error, etc.).
    ProviderError(String),
}

impl ValidationKind {
    /// The type label used in JSON output, matching the PRD.
    pub fn type_label(&self) -> &'static str {
        match self {
            Self::NotFound => "Issue doesn't exist",
            Self::Closed => "Issue closed",
            Self::ProviderError(_) => "Provider error",
        }
    }

    /// The human-readable message for standard output.
    pub fn message(&self, reference: &str, provider: &str) -> String {
        match self {
            Self::NotFound => format!("issue {reference} not found in {provider}"),
            Self::Closed => format!("issue {reference} is closed in {provider}"),
            Self::ProviderError(msg) => format!("{provider} error: {msg}"),
        }
    }
}

/// A single TODO in JSON output.
#[derive(Debug, Serialize)]
struct TodoRecord {
    #[serde(rename = "type")]
    kind: &'static str,
    filename: String,
    line: usize,
    message: String,
    marker: &'static str,
    content: String,
    reference: Value,
    attributes: BTreeMap<String, Value>,
}

/// A malformed TODO in JSON output, in the shape the PRD documents.
#[derive(Debug, Serialize)]
struct ProblemRecord {
    #[serde(rename = "type")]
    kind: &'static str,
    filename: String,
    line: usize,
    content: String,
    message: String,
}

/// A validation error in JSON output.
#[derive(Debug, Serialize)]
struct ValidationRecord {
    #[serde(rename = "type")]
    kind: String,
    filename: String,
    line: usize,
    metadata: Value,
}

/// Renders scan results in the requested format.
///
/// `no_config` adds a "no configuration file found" notice to standard output;
/// in JSON mode the notice goes to stderr so stdout stays pure JSON.
pub fn render_report(
    todos: &[TodoItem],
    validation: &[ValidationEntry],
    format: OutputFormat,
    verbose: bool,
    no_config: bool,
) -> Result<String> {
    match format {
        OutputFormat::Standard => Ok(render_standard(todos, validation, verbose, no_config)),
        OutputFormat::Json => {
            if no_config {
                tracing::info!("No configuration file found. Using defaults.");
            }
            render_json(todos, validation)
        }
    }
}

/// Renders the human-readable report.
fn render_standard(
    todos: &[TodoItem],
    validation: &[ValidationEntry],
    verbose: bool,
    no_config: bool,
) -> String {
    let mut out = String::new();

    if no_config {
        out.push_str("No configuration file found. Using defaults.\n\n");
    }

    let (tracked, untracked) = count_tracked_untracked(todos);
    out.push_str(&format!("Scanned and found {} TODOs\n", todos.len()));

    if todos.is_empty() && validation.is_empty() {
        out.push_str("No TODOs found.\n");
        return out;
    }

    out.push_str(&format!("\nFound {} TODOs:\n", todos.len()));

    let by_file = group_by_file(todos);
    for (file_path, file_todos) in &by_file {
        out.push_str(&format!("📁 {}:\n", file_path.display()));

        for todo in file_todos {
            if verbose {
                out.push_str(&format!(
                    "  Line {}: {}\n",
                    todo.line_number, todo.line_content
                ));
                out.push_str(&format!("    {}\n", describe_reference(todo)));
                out.push_str(&describe_attributes(todo));
            } else {
                out.push_str(&format!(
                    "  Line {} {}\n",
                    todo.line_number,
                    tracked_label(todo)
                ));
            }
        }

        out.push('\n');
        out.push_str(FILE_SEPARATOR);
        out.push_str("\n\n");
    }

    out.push_str(&format!(
        "Total: {} TODOs across {} file(s)\n",
        todos.len(),
        by_file.len()
    ));
    out.push_str(&format!("Tracked: {tracked}, Untracked: {untracked}\n"));
    out.push_str(&render_problems(todos));
    out.push_str(&render_validation(validation));
    out
}

/// Renders the malformed TODOs of a scan, in the format the PRD documents:
/// an `ERROR:` heading followed by `<file>:<line>: <content>: <message>`.
///
/// Returns an empty string when nothing is malformed.
fn render_problems(todos: &[TodoItem]) -> String {
    let mut out = String::new();
    for (todo, problem) in problems(todos) {
        out.push_str(&format!(
            "\nERROR: {MALFORMED}\n{}:{}: {}: {}\n",
            todo.file_path.display(),
            todo.line_number,
            todo.line_content,
            problem.message()
        ));
    }
    out
}

/// Renders validation errors in standard output.
fn render_validation(validation: &[ValidationEntry]) -> String {
    let mut out = String::new();
    for entry in validation {
        out.push_str(&format!(
            "\nERROR: {}\n{}:{}: {}: {}\n",
            entry.kind.type_label(),
            entry.file.display(),
            entry.line,
            entry.content,
            entry.kind.message(&entry.reference, &entry.provider)
        ));
    }
    out
}

/// Renders the machine-readable report: a JSON array of records, malformed
/// TODOs first, then validation errors, then regular TODOs.
fn render_json(todos: &[TodoItem], validation: &[ValidationEntry]) -> Result<String> {
    let mut records: Vec<Value> = Vec::new();

    for (todo, problem) in problems(todos) {
        records.push(serde_json::to_value(ProblemRecord {
            kind: MALFORMED,
            filename: todo.file_path.display().to_string(),
            line: todo.line_number,
            content: todo.line_content.clone(),
            message: problem.message(),
        })?);
    }

    for entry in validation {
        records.push(serde_json::to_value(ValidationRecord {
            kind: entry.kind.type_label().to_string(),
            filename: entry.file.display().to_string(),
            line: entry.line,
            metadata: json!({ "ref": entry.reference }),
        })?);
    }

    for todo in todos {
        records.push(serde_json::to_value(to_record(todo))?);
    }

    let mut json = serde_json::to_string_pretty(&records)?;
    json.push('\n');
    Ok(json)
}

/// Every problem of a scan, paired with the TODO it belongs to.
fn problems(todos: &[TodoItem]) -> Vec<(&TodoItem, &TodoProblem)> {
    todos
        .iter()
        .flat_map(|todo| todo.problems.iter().map(move |problem| (todo, problem)))
        .collect()
}

fn group_by_file(todos: &[TodoItem]) -> BTreeMap<&PathBuf, Vec<&TodoItem>> {
    let mut by_file: BTreeMap<&PathBuf, Vec<&TodoItem>> = BTreeMap::new();
    for todo in todos {
        by_file.entry(&todo.file_path).or_default().push(todo);
    }
    by_file
}

/// Counts tracked and untracked TODOs.
fn count_tracked_untracked(todos: &[TodoItem]) -> (usize, usize) {
    let tracked = todos.iter().filter(|todo| todo.is_tracked()).count();
    (tracked, todos.len() - tracked)
}

/// The tracked/untracked label for non-verbose standard output.
fn tracked_label(todo: &TodoItem) -> String {
    match &todo.reference {
        Some(TodoReference::Tracked(id)) => format!("[tracked: {id}]"),
        Some(TodoReference::New { title }) => match title {
            Some(title) => format!("[new: {title}]"),
            None => "[new]".to_string(),
        },
        _ => "[untracked]".to_string(),
    }
}

fn describe_reference(todo: &TodoItem) -> String {
    match &todo.reference {
        Some(TodoReference::Untracked) => "Not synced".to_string(),
        Some(TodoReference::Tracked(id)) => format!("Tracking issue {id}"),
        Some(TodoReference::New { title }) => format!("Will create: {title:?}"),
        None => "No reference found".to_string(),
    }
}

fn describe_attributes(todo: &TodoItem) -> String {
    let Some(attributes) = &todo.attributes else {
        return "    No attributes\n".to_string();
    };

    let mut keys: Vec<&String> = attributes.keys().collect();
    keys.sort();

    let mut out = String::new();
    for key in keys {
        let rendered = match &attributes[key] {
            TodoAttributeValue::Flag(flag) => flag.to_string(),
            TodoAttributeValue::Text(text) => text.clone(),
            TodoAttributeValue::List(items) => format!("{items:?}"),
        };
        out.push_str(&format!("    - {key}: {rendered}\n"));
    }
    out
}

fn to_record(todo: &TodoItem) -> TodoRecord {
    let reference = match &todo.reference {
        Some(TodoReference::Untracked) => json!({ "kind": "untracked" }),
        Some(TodoReference::Tracked(id)) => json!({ "kind": "tracked", "id": id }),
        Some(TodoReference::New { title }) => json!({ "kind": "new", "title": title }),
        None => Value::Null,
    };

    let attributes = todo
        .attributes
        .iter()
        .flatten()
        .map(|(key, value)| {
            let value = match value {
                TodoAttributeValue::Flag(flag) => json!(flag),
                TodoAttributeValue::Text(text) => json!(text),
                TodoAttributeValue::List(items) => json!(items),
            };
            (key.clone(), value)
        })
        .collect();

    let kind = match todo.marker {
        crate::parser::TodoMarker::Todo => "TODO",
        crate::parser::TodoMarker::Fixme => "FIXME",
    };

    TodoRecord {
        kind,
        filename: todo.file_path.display().to_string(),
        line: todo.line_number,
        message: todo.comment_text.clone(),
        marker: todo.marker.as_str(),
        content: todo.line_content.clone(),
        reference,
        attributes,
    }
}

/// Normalizes a file path for comparison, stripping a basepath prefix.
fn normalize_path(path: &Path, basepath: Option<&Path>) -> String {
    match basepath {
        Some(base) => path
            .strip_prefix(base)
            .unwrap_or(path)
            .display()
            .to_string(),
        None => path.display().to_string(),
    }
}

/// Renders scan results with paths relative to `basepath`.
///
/// When `basepath` is `Some`, file paths in the output are stripped of the
/// basepath prefix so they read as relative paths.
pub fn render_report_with_basepath(
    todos: &[TodoItem],
    validation: &[ValidationEntry],
    format: OutputFormat,
    verbose: bool,
    no_config: bool,
    basepath: Option<&Path>,
) -> Result<String> {
    if basepath.is_none() {
        return render_report(todos, validation, format, verbose, no_config);
    }

    let stripped_todos: Vec<TodoItem> = todos
        .iter()
        .map(|todo| {
            let mut stripped = todo.clone();
            stripped.file_path = PathBuf::from(normalize_path(&todo.file_path, basepath));
            stripped
        })
        .collect();

    let stripped_validation: Vec<ValidationEntry> = validation
        .iter()
        .map(|entry| {
            let mut stripped = entry.clone();
            stripped.file = PathBuf::from(normalize_path(&entry.file, basepath));
            stripped
        })
        .collect();

    render_report(
        &stripped_todos,
        &stripped_validation,
        format,
        verbose,
        no_config,
    )
}

// ===========================================================================
// `tudu sync` and `tudu file` output rendering.
// ===========================================================================

/// Renders a sync result for the CLI.
///
/// `apply` controls the wording: dry-run uses "planned" language, apply uses
/// "applied"/"updated" language (VAL-CMD-006).
pub fn render_sync_report(
    result: &crate::sync::SyncResult,
    format: OutputFormat,
    verbose: bool,
    apply: bool,
) -> Result<String> {
    match format {
        OutputFormat::Standard => Ok(render_sync_standard(result, verbose, apply)),
        OutputFormat::Json => render_sync_json(result, apply),
    }
}

/// Renders a file result for the CLI.
pub fn render_file_report(
    result: &crate::sync::FileResult,
    format: OutputFormat,
    verbose: bool,
    apply: bool,
) -> Result<String> {
    match format {
        OutputFormat::Standard => Ok(render_file_standard(result, verbose, apply)),
        OutputFormat::Json => render_file_json(result, apply),
    }
}

/// The action label for an [`crate::reconciler::Action`].
fn action_label(action: &crate::reconciler::Action) -> &'static str {
    match action {
        crate::reconciler::Action::Noop { .. } => "no-op",
        crate::reconciler::Action::Create { .. } => "create",
        crate::reconciler::Action::UpdateIssue { .. } => "update",
        crate::reconciler::Action::RewriteComment { .. } => "rewrite",
        crate::reconciler::Action::Annotate { .. } => "annotate",
        crate::reconciler::Action::Remove { .. } => "remove",
        crate::reconciler::Action::Close { .. } => "close",
        crate::reconciler::Action::Conflict { .. } => "conflict",
        crate::reconciler::Action::Error { .. } => "error",
        crate::reconciler::Action::Decision { .. } => "decision",
        crate::reconciler::Action::Warning { .. } => "warning",
    }
}

/// Extracts the reference from an action, when it has one.
fn action_reference(action: &crate::reconciler::Action) -> Option<&str> {
    match action {
        crate::reconciler::Action::Create { target, .. } => target.reference.as_deref(),
        crate::reconciler::Action::UpdateIssue { target, .. } => target.reference.as_deref(),
        crate::reconciler::Action::RewriteComment { target, .. } => target.reference.as_deref(),
        crate::reconciler::Action::Annotate { reference, .. }
        | crate::reconciler::Action::Remove { reference, .. }
        | crate::reconciler::Action::Close { reference, .. }
        | crate::reconciler::Action::Conflict { reference, .. }
        | crate::reconciler::Action::Decision { reference, .. } => Some(reference.as_str()),
        crate::reconciler::Action::Error { reference, .. } => reference.as_deref(),
        crate::reconciler::Action::Warning { reference, .. } => reference.as_deref(),
        crate::reconciler::Action::Noop { target, .. } => target.reference.as_deref(),
    }
}

/// Extracts the file/line from an action, when it has one.
fn action_location(action: &crate::reconciler::Action) -> Option<(String, usize)> {
    match action {
        crate::reconciler::Action::Noop { target }
        | crate::reconciler::Action::Create { target, .. }
        | crate::reconciler::Action::UpdateIssue { target, .. }
        | crate::reconciler::Action::RewriteComment { target, .. }
        | crate::reconciler::Action::Annotate { target, .. }
        | crate::reconciler::Action::Remove { target, .. } => {
            Some((target.file.display().to_string(), target.line))
        }
        _ => None,
    }
}

/// Renders the human-readable sync report.
fn render_sync_standard(result: &crate::sync::SyncResult, verbose: bool, apply: bool) -> String {
    let mut out = String::new();
    let mode = if apply { "applied" } else { "dry-run" };

    out.push_str(&format!("Sync ({mode})\n"));
    out.push_str(&format!(
        "{} action(s) planned\n",
        result.plan.actions.len()
    ));

    for action in &result.plan.actions {
        let label = action_label(action);
        let reference = action_reference(action).unwrap_or("");
        let (file, line) = action_location(action).unwrap_or((String::new(), 0));

        let detail = match action {
            crate::reconciler::Action::Noop { .. } => {
                format!("  {label}: {file}:{line} {reference}")
            }
            crate::reconciler::Action::Create { new_issue, .. } => {
                format!(
                    "  {label}: {file}:{line} → \"{title}\"",
                    title = new_issue.title
                )
            }
            crate::reconciler::Action::UpdateIssue { patch, .. } => {
                let title = patch.title.as_deref().unwrap_or("");
                format!("  {label}: {reference} → \"{title}\"")
            }
            crate::reconciler::Action::RewriteComment { new_text, .. } => {
                format!("  {label}: {file}:{line} {reference} → \"{new_text}\"")
            }
            crate::reconciler::Action::Annotate { .. } => {
                format!("  {label}: {file}:{line} {reference} (mark closed)")
            }
            crate::reconciler::Action::Remove { .. } => {
                format!("  {label}: {file}:{line} {reference} (delete TODO)")
            }
            crate::reconciler::Action::Close { reason, .. } => {
                format!("  {label}: {reference} ({reason:?})")
            }
            crate::reconciler::Action::Conflict { reason, .. } => {
                format!("  {label}: {reference} — {reason}")
            }
            crate::reconciler::Action::Error { message, .. } => {
                format!("  {label}: {reference} — {message}")
            }
            crate::reconciler::Action::Decision { prompt, .. } => {
                format!("  {label}: {reference} — {prompt}")
            }
            crate::reconciler::Action::Warning { message, .. } => {
                format!("  {label}: {reference} — {message}")
            }
        };
        out.push_str(&detail);
        out.push('\n');

        if verbose && let crate::reconciler::Action::Create { new_issue, .. } = action {
            if !new_issue.labels.is_empty() {
                out.push_str(&format!("    labels: {}\n", new_issue.labels.join(", ")));
            }
            if let Some(assignee) = &new_issue.assignee {
                out.push_str(&format!("    assignee: {assignee}\n"));
            }
            if let Some(due) = &new_issue.due {
                out.push_str(&format!("    due: {due}\n"));
            }
        }
    }

    // Report completed actions (apply mode).
    if apply {
        if !result.created.is_empty() {
            out.push_str(&format!("\nCreated {} issue(s)\n", result.created.len()));
            for issue in &result.created {
                out.push_str(&format!("  {} → {}\n", issue.identifier, issue.title));
            }
        }
        if !result.updated.is_empty() {
            out.push_str(&format!("\nUpdated {} issue(s)\n", result.updated.len()));
            for reference in &result.updated {
                out.push_str(&format!("  {reference}\n"));
            }
        }
        if !result.closed.is_empty() {
            out.push_str(&format!("\nClosed {} issue(s)\n", result.closed.len()));
            for reference in &result.closed {
                out.push_str(&format!("  {reference}\n"));
            }
        }
    }

    // Patches written (dry-run).
    if !apply && !result.writes.patches.is_empty() {
        out.push_str(&format!(
            "\n{} patch(es) written\n",
            result.writes.patches.len()
        ));
        for patch in &result.writes.patches {
            out.push_str(&format!("  {}\n", patch.path.display()));
        }
    }

    // Files edited (apply).
    if apply && !result.writes.applied.is_empty() {
        out.push_str(&format!(
            "\n{} file(s) edited\n",
            result.writes.applied.len()
        ));
        for file in &result.writes.applied {
            out.push_str(&format!("  {}\n", file.display()));
        }
    }

    // Skipped edits (lost anchors).
    if !result.writes.skipped.is_empty() {
        out.push_str(&format!(
            "\n{} edit(s) skipped (lost anchor)\n",
            result.writes.skipped.len()
        ));
        for edit in &result.writes.skipped {
            out.push_str(&format!("  {}:{}\n", edit.file.display(), edit.line));
        }
    }

    // Errors.
    if !result.errors.is_empty() {
        out.push_str(&format!("\n{} error(s)\n", result.errors.len()));
        for error in &result.errors {
            out.push_str(&format!("  {error}\n"));
        }
    }

    out
}

/// A JSON record for a sync action.
#[derive(Serialize)]
struct SyncActionRecord {
    #[serde(rename = "type")]
    kind: String,
    action: String,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

/// Renders the JSON sync report.
fn render_sync_json(result: &crate::sync::SyncResult, apply: bool) -> Result<String> {
    let status = if apply { "applied" } else { "planned" };
    let records: Vec<SyncActionRecord> = result
        .plan
        .actions
        .iter()
        .map(|action| {
            let label = action_label(action);
            let reference = action_reference(action).map(str::to_string);
            let (file, line) = match action_location(action) {
                Some((f, l)) => (Some(f), Some(l)),
                None => (None, None),
            };
            let file_str = file.filter(|s: &String| !s.is_empty());
            let message = match action {
                crate::reconciler::Action::Conflict { reason, .. } => Some(reason.clone()),
                crate::reconciler::Action::Error { message, .. } => Some(message.clone()),
                crate::reconciler::Action::Decision { prompt, .. } => Some(prompt.clone()),
                crate::reconciler::Action::Warning { message, .. } => Some(message.clone()),
                _ => None,
            };
            SyncActionRecord {
                kind: label.to_string(),
                action: label.to_string(),
                status,
                reference,
                file: file_str,
                line: line.filter(|&l| l > 0),
                message,
            }
        })
        .collect();

    // Include errors as records too.
    let mut all_records: Vec<Value> = records
        .iter()
        .map(serde_json::to_value)
        .collect::<std::result::Result<_, _>>()
        .map_err(crate::error::TuduError::Json)?;

    for error in &result.errors {
        all_records.push(json!({
            "type": "error",
            "action": "error",
            "status": if apply { "failed" } else { "planned" },
            "message": error,
        }));
    }

    let json = serde_json::to_string_pretty(&all_records).map_err(crate::error::TuduError::Json)?;
    Ok(format!("{json}\n"))
}

/// Renders the human-readable file report.
fn render_file_standard(result: &crate::sync::FileResult, _verbose: bool, apply: bool) -> String {
    let mut out = String::new();
    let mode = if apply { "applied" } else { "dry-run" };

    out.push_str(&format!("File ({mode})\n"));

    if !result.filed.is_empty() {
        out.push_str(&format!("{} issue(s) filed\n", result.filed.len()));
        for filed in &result.filed {
            let ref_str = if filed.issue.identifier.is_empty() {
                "(planned)".to_string()
            } else {
                filed.issue.identifier.clone()
            };
            out.push_str(&format!(
                "  Filed {ref_str} for TODO in {}:{}\n",
                filed.file.display(),
                filed.line
            ));
            if apply && !filed.title.is_empty() {
                out.push_str(&format!("    title: \"{}\"\n", filed.title));
            }
        }
    }

    if !result.skipped.is_empty() {
        out.push_str(&format!("\n{} TODO(s) skipped\n", result.skipped.len()));
        for (file, line) in &result.skipped {
            out.push_str(&format!("  {}:{}\n", file.display(), line));
        }
    }

    if !apply && !result.writes.patches.is_empty() {
        out.push_str(&format!(
            "\n{} patch(es) written\n",
            result.writes.patches.len()
        ));
        for patch in &result.writes.patches {
            out.push_str(&format!("  {}\n", patch.path.display()));
        }
    }

    if apply && !result.writes.applied.is_empty() {
        out.push_str(&format!(
            "\n{} file(s) edited\n",
            result.writes.applied.len()
        ));
        for file in &result.writes.applied {
            out.push_str(&format!("  {}\n", file.display()));
        }
    }

    if !result.errors.is_empty() {
        out.push_str(&format!("\n{} error(s)\n", result.errors.len()));
        for error in &result.errors {
            out.push_str(&format!(
                "  {}:{} — {}\n",
                error.file.display(),
                error.line,
                error.error
            ));
        }
    }

    out
}

/// A JSON record for a filed issue.
#[derive(Serialize)]
struct FileRecord {
    #[serde(rename = "type")]
    kind: &'static str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Renders the JSON file report.
fn render_file_json(result: &crate::sync::FileResult, apply: bool) -> Result<String> {
    let status = if apply { "filed" } else { "planned" };
    let mut records: Vec<FileRecord> = Vec::new();

    for filed in &result.filed {
        let reference = if filed.issue.identifier.is_empty() {
            None
        } else {
            Some(filed.issue.identifier.clone())
        };
        records.push(FileRecord {
            kind: "filed",
            status,
            file: Some(filed.file.display().to_string()),
            line: Some(filed.line),
            reference,
            title: Some(filed.title.clone()),
            error: None,
        });
    }

    for (file, line) in &result.skipped {
        records.push(FileRecord {
            kind: "skipped",
            status: "skipped",
            file: Some(file.display().to_string()),
            line: Some(*line),
            reference: None,
            title: None,
            error: None,
        });
    }

    for error in &result.errors {
        records.push(FileRecord {
            kind: "error",
            status: "failed",
            file: Some(error.file.display().to_string()),
            line: Some(error.line),
            reference: None,
            title: None,
            error: Some(error.error.clone()),
        });
    }

    let json = serde_json::to_string_pretty(&records).map_err(crate::error::TuduError::Json)?;
    Ok(format!("{json}\n"))
}

// ===========================================================================
// `tudu link` output rendering.
// ===========================================================================

/// Renders the `tudu link` result for the CLI.
pub fn render_link_report(result: &crate::link::LinkResult) -> String {
    let action = if result.inserted { "Linked" } else { "Updated" };
    format!(
        "{action} TODO({}) at {}:{}\n",
        result.reference,
        result.file.display(),
        result.line
    )
}

// ===========================================================================
// `tudu status` output rendering.
// ===========================================================================

/// Renders the `tudu status` result for the CLI.
pub fn render_status_report(
    result: &crate::status::StatusResult,
    format: OutputFormat,
    _verbose: bool,
) -> Result<String> {
    match format {
        OutputFormat::Standard => Ok(render_status_standard(result)),
        OutputFormat::Json => render_status_json(result),
    }
}

/// The human-readable heading for a status category.
fn status_category_heading(category: &str) -> &'static str {
    match category {
        "unlinked_created_issue" => "Unlinked created issues",
        "closed_with_active_todo" => "Closed issues with active TODOs",
        "text_drift" => "TODO text drift",
        "reopened_issue" => "Reopened issues",
        "unknown_ref" => "Unknown references",
        _ => "Drift",
    }
}

/// Renders the human-readable status report.
fn render_status_standard(result: &crate::status::StatusResult) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Status: {} drift record(s)\n",
        result.records.len()
    ));

    if result.records.is_empty() {
        out.push_str("No drift detected.\n");
        return out;
    }

    let mut current_category = "";
    for record in &result.records {
        if record.category != current_category {
            current_category = record.category;
            out.push_str(&format!("\n{}\n", status_category_heading(record.category)));
        }
        let file = record
            .file
            .as_ref()
            .map(|f| f.display().to_string())
            .unwrap_or_default();
        let line = record.line.map(|l| format!(":{l}")).unwrap_or_default();
        let reference = record.reference.as_deref().unwrap_or("");
        out.push_str(&format!(
            "  {file}{line} {reference} — {message}\n",
            message = record.message
        ));
        out.push_str(&format!("    date: {}\n", record.date));
    }

    out
}

/// A JSON record for a status drift entry.
#[derive(Serialize)]
struct StatusRecordJson {
    #[serde(rename = "type")]
    kind: &'static str,
    category: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<usize>,
    message: String,
    date: String,
}

/// Renders the JSON status report.
fn render_status_json(result: &crate::status::StatusResult) -> Result<String> {
    let records: Vec<StatusRecordJson> = result
        .records
        .iter()
        .map(|record| StatusRecordJson {
            kind: "drift",
            category: record.category.to_string(),
            reference: record.reference.clone(),
            file: record.file.as_ref().map(|f| f.display().to_string()),
            line: record.line,
            message: record.message.clone(),
            date: record.date.clone(),
        })
        .collect();

    let json = serde_json::to_string_pretty(&records).map_err(crate::error::TuduError::Json)?;
    Ok(format!("{json}\n"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;

    use super::*;
    use crate::parser::parse_todo;

    // Placeholder so the module compiles when the status tests below are
    // added; the real status tests live in `src/status.rs`.

    fn sample_todos() -> Vec<TodoItem> {
        vec![
            parse_todo(Path::new("src/lib.rs"), 3, "// TODO: plain"),
            parse_todo(
                Path::new("src/main.rs"),
                7,
                "// TODO(TASK-9, bidir, labels=a,b): tracked",
            ),
        ]
    }

    fn no_validation() -> Vec<ValidationEntry> {
        Vec::new()
    }

    #[test]
    fn standard_output_groups_by_file_and_totals() {
        let report = render_standard(&sample_todos(), &no_validation(), false, false);
        assert!(report.contains("Scanned and found 2 TODOs\n"), "{report}");
        assert!(report.contains("📁 src/lib.rs:\n"), "{report}");
        assert!(report.contains("📁 src/main.rs:\n"), "{report}");
        assert!(
            report.contains("Total: 2 TODOs across 2 file(s)\n"),
            "{report}"
        );
        assert!(report.contains("Tracked: 1, Untracked: 1\n"), "{report}");
        assert!(report.contains(FILE_SEPARATOR), "{report}");
    }

    #[test]
    fn standard_output_shows_tracked_untracked_labels() {
        let report = render_standard(&sample_todos(), &no_validation(), false, false);
        assert!(report.contains("[untracked]"), "{report}");
        assert!(report.contains("[tracked: TASK-9]"), "{report}");
    }

    #[test]
    fn verbose_output_describes_references_and_attributes() {
        let report = render_standard(&sample_todos(), &no_validation(), true, false);
        assert!(report.contains("  Line 3: // TODO: plain\n    Not synced\n    No attributes\n"));
        assert!(report.contains("    Tracking issue TASK-9\n"));
        assert!(report.contains("    - bidir: true\n"));
        assert!(report.contains("    - labels: [\"a\", \"b\"]\n"));
    }

    #[test]
    fn empty_results_report_no_todos() {
        let report = render_standard(&[], &no_validation(), false, false);
        assert_eq!(report, "Scanned and found 0 TODOs\nNo TODOs found.\n");
    }

    #[test]
    fn no_config_notice_appears_in_standard_output() {
        let report = render_standard(&[], &no_validation(), false, true);
        assert!(
            report.contains("No configuration file found. Using defaults.\n"),
            "{report}"
        );
    }

    #[test]
    fn json_output_is_valid_json_with_one_record_per_todo() {
        let json = render_json(&sample_todos(), &no_validation()).expect("json renders");
        let parsed: Value = serde_json::from_str(&json).expect("valid JSON");

        let records = parsed.as_array().expect("array");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["type"], "TODO");
        assert_eq!(records[0]["filename"], "src/lib.rs");
        assert_eq!(records[0]["line"], 3);
        assert!(records[0]["message"].as_str().is_some());
        assert_eq!(records[0]["reference"]["kind"], "untracked");
        assert_eq!(records[1]["type"], "TODO");
        assert_eq!(records[1]["filename"], "src/main.rs");
        assert_eq!(records[1]["reference"]["kind"], "tracked");
        assert_eq!(records[1]["reference"]["id"], "TASK-9");
        assert_eq!(records[1]["attributes"]["bidir"], true);
        assert_eq!(records[1]["attributes"]["labels"][1], "b");
    }

    #[test]
    fn json_records_the_marker_word() {
        let todos = vec![
            parse_todo(Path::new("src/lib.rs"), 1, "// TODO: plain"),
            parse_todo(Path::new("src/lib.rs"), 2, "// FIXME: broken"),
        ];
        let parsed: Value =
            serde_json::from_str(&render_json(&todos, &no_validation()).expect("json renders"))
                .expect("valid JSON");
        assert_eq!(parsed[0]["marker"], "todo");
        assert_eq!(parsed[1]["marker"], "fixme");
        assert_eq!(parsed[0]["type"], "TODO");
        assert_eq!(parsed[1]["type"], "FIXME");
    }

    #[test]
    fn json_output_for_an_empty_scan_is_an_empty_array() {
        let json = render_json(&[], &no_validation()).expect("json renders");
        assert_eq!(json.trim(), "[]");
    }

    #[test]
    fn json_renders_new_references_with_their_title() {
        let mut todo = parse_todo(Path::new("src/lib.rs"), 1, "// TODO(new=\"Ship it\"): soon");
        todo.reference = Some(TodoReference::New {
            title: Some("Ship it".to_string()),
        });
        todo.attributes = Some(HashMap::new());
        let json =
            render_json(std::slice::from_ref(&todo), &no_validation()).expect("json renders");
        let parsed: Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(parsed[0]["reference"]["kind"], "new");
        assert_eq!(parsed[0]["reference"]["title"], "Ship it");

        let standard = render_standard(std::slice::from_ref(&todo), &no_validation(), true, false);
        assert!(standard.contains("Will create: Some(\"Ship it\")"));
    }

    /// VAL-PARSE-129: `ERROR: Malformed TODO` followed by
    /// `<file>:<line>: <content>: <message>`.
    #[test]
    fn standard_output_reports_malformed_todos() {
        let todos = vec![parse_todo(
            Path::new("src/main.ts"),
            17,
            "// TODO(): missing ref",
        )];
        let report = render_standard(&todos, &no_validation(), false, false);
        assert!(
            report.contains(
                "ERROR: Malformed TODO\nsrc/main.ts:17: // TODO(): missing ref: missing ref; expected TODO(<ref>):\n"
            ),
            "{report}"
        );
    }

    #[test]
    fn well_formed_scans_report_no_errors() {
        assert!(
            !render_standard(&sample_todos(), &no_validation(), false, false).contains("ERROR")
        );
        assert!(render_problems(&sample_todos()).is_empty());
    }

    /// VAL-PARSE-129: the JSON record of a malformed TODO carries `type`,
    /// `filename`, `line` and `message`.
    #[test]
    fn json_output_reports_malformed_todos_first() {
        let mut todos = vec![parse_todo(
            Path::new("src/main.ts"),
            17,
            "// TODO(): missing ref",
        )];
        todos.extend(sample_todos());

        let parsed: Value =
            serde_json::from_str(&render_json(&todos, &no_validation()).expect("json renders"))
                .expect("valid JSON");
        let records = parsed.as_array().expect("array");
        assert_eq!(records.len(), 4);
        assert_eq!(records[0]["type"], "Malformed TODO");
        assert_eq!(records[0]["filename"], "src/main.ts");
        assert_eq!(records[0]["line"], 17);
        assert_eq!(records[0]["message"], "missing ref; expected TODO(<ref>):");
        assert_eq!(records[1]["type"], "TODO");
        assert_eq!(records[1]["filename"], "src/main.ts");
    }

    #[test]
    fn json_output_includes_validation_errors() {
        let validation = vec![ValidationEntry {
            kind: ValidationKind::NotFound,
            file: PathBuf::from("src/main.rs"),
            line: 42,
            reference: "TASK-999".to_string(),
            content: "// TODO(TASK-999): fix".to_string(),
            provider: "notion".to_string(),
        }];

        let parsed: Value =
            serde_json::from_str(&render_json(&[], &validation).expect("json renders"))
                .expect("valid JSON");
        let records = parsed.as_array().expect("array");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["type"], "Issue doesn't exist");
        assert_eq!(records[0]["filename"], "src/main.rs");
        assert_eq!(records[0]["line"], 42);
        assert_eq!(records[0]["metadata"]["ref"], "TASK-999");
    }

    #[test]
    fn standard_output_includes_validation_errors() {
        let validation = vec![ValidationEntry {
            kind: ValidationKind::Closed,
            file: PathBuf::from("src/main.rs"),
            line: 10,
            reference: "TASK-123".to_string(),
            content: "// TODO(TASK-123): fix".to_string(),
            provider: "notion".to_string(),
        }];

        let report = render_standard(&[], &validation, false, false);
        assert!(report.contains("ERROR: Issue closed\n"), "{report}");
        assert!(report.contains("src/main.rs:10"), "{report}");
        assert!(report.contains("TASK-123"), "{report}");
    }

    #[test]
    fn render_report_dispatches_on_format() {
        let todos = sample_todos();
        assert!(
            render_report(
                &todos,
                &no_validation(),
                OutputFormat::Standard,
                false,
                false
            )
            .unwrap()
            .starts_with("Scanned and found")
        );
        assert!(
            render_report(&todos, &no_validation(), OutputFormat::Json, false, false)
                .unwrap()
                .starts_with('[')
        );
    }

    #[test]
    fn basepath_strips_path_prefix() {
        let todos = vec![parse_todo(
            Path::new("/home/user/repo/src/lib.rs"),
            1,
            "// TODO: test",
        )];
        let report = render_report_with_basepath(
            &todos,
            &no_validation(),
            OutputFormat::Standard,
            false,
            false,
            Some(Path::new("/home/user/repo")),
        )
        .unwrap();
        assert!(report.contains("src/lib.rs"), "{report}");
        assert!(!report.contains("/home/user/repo"), "{report}");
    }
}
