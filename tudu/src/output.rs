//! Rendering of scan results.
//!
//! All user-facing reporting goes through this module so that the JSON format
//! stays machine-readable: [`render_report`] returns the complete stdout payload
//! and never mixes progress messages into it. Diagnostics belong on `tracing`
//! (stderr) instead.

use std::collections::BTreeMap;
use std::path::PathBuf;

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

/// A single TODO in JSON output.
#[derive(Debug, Serialize)]
struct TodoRecord {
    file: String,
    line: usize,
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

/// Renders scan results in the requested format.
pub fn render_report(todos: &[TodoItem], format: OutputFormat, verbose: bool) -> Result<String> {
    match format {
        OutputFormat::Standard => Ok(render_standard(todos, verbose)),
        OutputFormat::Json => render_json(todos),
    }
}

/// Renders the human-readable report.
pub fn render_standard(todos: &[TodoItem], verbose: bool) -> String {
    let mut out = format!("Scanned and found {} TODOs\n", todos.len());

    if todos.is_empty() {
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
                out.push_str(&format!("  Line {}\n", todo.line_number));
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
    out.push_str(&render_problems(todos));
    out
}

/// Renders the malformed TODOs of a scan, in the format the PRD documents:
/// an `ERROR:` heading followed by `<file>:<line>: <content>: <message>`.
///
/// Returns an empty string when nothing is malformed.
pub fn render_problems(todos: &[TodoItem]) -> String {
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

/// Renders the machine-readable report: a JSON array of records, malformed
/// TODOs first.
pub fn render_json(todos: &[TodoItem]) -> Result<String> {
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

    TodoRecord {
        file: todo.file_path.display().to_string(),
        line: todo.line_number,
        marker: todo.marker.as_str(),
        content: todo.line_content.clone(),
        reference,
        attributes,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;

    use super::*;
    use crate::parser::parse_todo;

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

    #[test]
    fn standard_output_groups_by_file_and_totals() {
        let report = render_standard(&sample_todos(), false);
        assert_eq!(
            report,
            "Scanned and found 2 TODOs\n\nFound 2 TODOs:\n📁 src/lib.rs:\n  Line 3\n\n==========================\n\n📁 src/main.rs:\n  Line 7\n\n==========================\n\nTotal: 2 TODOs across 2 file(s)\n"
        );
    }

    #[test]
    fn verbose_output_describes_references_and_attributes() {
        let report = render_standard(&sample_todos(), true);
        assert!(report.contains("  Line 3: // TODO: plain\n    Not synced\n    No attributes\n"));
        assert!(report.contains("    Tracking issue TASK-9\n"));
        assert!(report.contains("    - bidir: true\n"));
        assert!(report.contains("    - labels: [\"a\", \"b\"]\n"));
    }

    #[test]
    fn empty_results_report_no_todos() {
        let report = render_standard(&[], false);
        assert_eq!(report, "Scanned and found 0 TODOs\nNo TODOs found.\n");
    }

    #[test]
    fn json_output_is_valid_json_with_one_record_per_todo() {
        let json = render_json(&sample_todos()).expect("json renders");
        let parsed: Value = serde_json::from_str(&json).expect("valid JSON");

        let records = parsed.as_array().expect("array");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["file"], "src/lib.rs");
        assert_eq!(records[0]["line"], 3);
        assert_eq!(records[0]["reference"]["kind"], "untracked");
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
            serde_json::from_str(&render_json(&todos).expect("json renders")).expect("valid JSON");
        assert_eq!(parsed[0]["marker"], "todo");
        assert_eq!(parsed[1]["marker"], "fixme");
    }

    #[test]
    fn json_output_for_an_empty_scan_is_an_empty_array() {
        let json = render_json(&[]).expect("json renders");
        assert_eq!(json.trim(), "[]");
    }

    #[test]
    fn json_renders_new_references_with_their_title() {
        let mut todo = parse_todo(Path::new("src/lib.rs"), 1, "// TODO(new=\"Ship it\"): soon");
        todo.reference = Some(TodoReference::New {
            title: Some("Ship it".to_string()),
        });
        todo.attributes = Some(HashMap::new());
        let json = render_json(std::slice::from_ref(&todo)).expect("json renders");
        let parsed: Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(parsed[0]["reference"]["kind"], "new");
        assert_eq!(parsed[0]["reference"]["title"], "Ship it");

        let standard = render_standard(std::slice::from_ref(&todo), true);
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
        let report = render_standard(&todos, false);
        assert!(
            report.contains(
                "ERROR: Malformed TODO\nsrc/main.ts:17: // TODO(): missing ref: missing ref; expected TODO(<ref>):\n"
            ),
            "{report}"
        );
    }

    #[test]
    fn well_formed_scans_report_no_errors() {
        assert!(!render_standard(&sample_todos(), false).contains("ERROR"));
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
            serde_json::from_str(&render_json(&todos).expect("json renders")).expect("valid JSON");
        let records = parsed.as_array().expect("array");
        assert_eq!(records.len(), 4);
        assert_eq!(records[0]["type"], "Malformed TODO");
        assert_eq!(records[0]["filename"], "src/main.ts");
        assert_eq!(records[0]["line"], 17);
        assert_eq!(records[0]["message"], "missing ref; expected TODO(<ref>):");
        assert_eq!(records[1]["file"], "src/main.ts");
    }

    #[test]
    fn render_report_dispatches_on_format() {
        let todos = sample_todos();
        assert!(
            render_report(&todos, OutputFormat::Standard, false)
                .unwrap()
                .starts_with("Scanned and found")
        );
        assert!(
            render_report(&todos, OutputFormat::Json, false)
                .unwrap()
                .starts_with('[')
        );
    }
}
