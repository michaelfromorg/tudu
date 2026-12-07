//! TODO comment grammar: references, attributes, and the resulting types.
//!
//! The parser works on a single line of source at a time. Locating candidate
//! lines (and the comment they live in) is the scanner's job; see
//! [`crate::scanner`].

pub mod attributes;
pub mod reference;
pub mod syntax;
pub mod types;

use std::path::Path;

pub use attributes::{
    ParsedAttributes, attributes_of, parse_attributes, parse_attributes_from_string,
    parse_todo_attributes,
};
pub use reference::{
    is_valid_id, is_valid_id_with, parse_reference, parse_todo_reference,
    parse_todo_reference_with, reference_of,
};
pub use syntax::{TodoSyntax, find_todo};
pub use types::{
    ParseOptions, TodoAttributeValue, TodoItem, TodoMarker, TodoProblem, TodoReference,
};

/// Parses a single TODO line into a [`TodoItem`] with the default options.
pub fn parse_todo(file_path: &Path, line_number: usize, line: &str) -> TodoItem {
    parse_todo_with(file_path, line_number, line, &ParseOptions::default())
}

/// Parses a single TODO line into a [`TodoItem`].
///
/// The comment coordinates of the result (marker kind, indentation and comment
/// span) are derived from `line` alone; the scanner overwrites them with the
/// exact values it collected while extracting the comment. The line number is
/// stored as given, and the scanner counts lines from 1.
pub fn parse_todo_with(
    file_path: &Path,
    line_number: usize,
    line: &str,
    options: &ParseOptions,
) -> TodoItem {
    let syntax = find_todo(line);
    let attributes = syntax.as_ref().and_then(attributes_of);
    let problems = syntax
        .as_ref()
        .map(|syntax| problems_of(syntax, attributes.as_ref()))
        .unwrap_or_default();

    TodoItem {
        file_path: file_path.to_path_buf(),
        line_number,
        line_content: line.trim().to_string(),
        marker: syntax
            .as_ref()
            .map(|syntax| syntax.marker)
            .unwrap_or_default(),
        comment_text: line.trim().to_string(),
        indentation: line
            .chars()
            .take_while(|character| character.is_whitespace())
            .collect(),
        comment_start_line: line_number,
        comment_end_line: line_number,
        reference: syntax.as_ref().map(|syntax| reference_of(syntax, options)),
        attributes: attributes.map(|attributes| attributes.values),
        problems,
    }
}

/// Collects everything malformed about a TODO comment.
///
/// Only syntax the grammar claims and then fails to complete is a problem:
/// `TODO(alice)` and `TODO(not-an-id)` name no issue but are perfectly valid
/// untracked TODOs, whereas `TODO()` promises a reference and supplies none.
fn problems_of(syntax: &TodoSyntax<'_>, attributes: Option<&ParsedAttributes>) -> Vec<TodoProblem> {
    let mut problems = Vec::new();

    if syntax.unclosed {
        problems.push(TodoProblem::UnclosedParenthesis);
    }
    if syntax.reference().is_some_and(str::is_empty) {
        problems.push(TodoProblem::MissingReference);
    }
    if let Some(attributes) = attributes {
        problems.extend(attributes.problems.iter().cloned());
    }

    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn leading_attributes_leave_the_todo_untracked() {
        let todo = parse_todo(
            Path::new("a.rs"),
            1,
            "// TODO(labels=perf,cleanup): speed up",
        );

        assert_eq!(todo.reference, Some(TodoReference::Untracked));
    }

    #[test]
    fn leading_attributes_are_kept() {
        let todo = parse_todo(
            Path::new("a.rs"),
            1,
            "// TODO(labels=perf,cleanup, due=2026-01-02): speed up",
        );

        assert_eq!(
            todo.attributes,
            Some(HashMap::from([
                (
                    "labels".to_string(),
                    TodoAttributeValue::List(vec!["perf".to_string(), "cleanup".to_string()])
                ),
                (
                    "due".to_string(),
                    TodoAttributeValue::Text("2026-01-02".to_string())
                ),
            ]))
        );
    }

    #[test]
    fn a_new_title_with_an_equals_sign_is_still_a_reference() {
        let todo = parse_todo(Path::new("a.rs"), 1, "// TODO(new=\"a=b\"): x");

        assert_eq!(
            todo.reference,
            Some(TodoReference::New {
                title: Some("a=b".to_string())
            })
        );
    }

    #[test]
    fn builds_a_todo_item_from_a_line() {
        let todo = parse_todo(
            Path::new("src/lib.rs"),
            42,
            "    // TODO(TASK-7, bidir): wire this up  ",
        );

        assert_eq!(todo.file_path, Path::new("src/lib.rs"));
        assert_eq!(todo.line_number, 42);
        assert_eq!(todo.line_content, "// TODO(TASK-7, bidir): wire this up");
        assert_eq!(todo.issue_ref(), Some("TASK-7"));
        assert!(todo.is_tracked());
        assert_eq!(
            todo.attributes.as_ref().unwrap().get("bidir"),
            Some(&TodoAttributeValue::Flag(true))
        );
    }

    #[test]
    fn records_the_marker_word() {
        assert_eq!(
            parse_todo(Path::new("a.rs"), 1, "// TODO: x").marker,
            TodoMarker::Todo
        );
        assert_eq!(
            parse_todo(Path::new("a.rs"), 1, "// FIXME: x").marker,
            TodoMarker::Fixme
        );
        assert_eq!(
            parse_todo(Path::new("a.rs"), 1, "// FIXME: see the TODO above").marker,
            TodoMarker::Fixme
        );
    }

    /// VAL-PARSE-120, VAL-PARSE-125: parentheses that promise a reference and
    /// supply none are malformed, while the TODO itself is still reported as
    /// untracked.
    #[test]
    fn empty_parentheses_are_malformed() {
        for line in ["// TODO(): missing ref", "// TODO(, bidir): no ID"] {
            let todo = parse_todo(Path::new("src/main.ts"), 17, line);
            assert_eq!(todo.reference, Some(TodoReference::Untracked), "{line}");
            assert_eq!(todo.problems, vec![TodoProblem::MissingReference], "{line}");
            assert_eq!(
                todo.problems[0].message(),
                "missing ref; expected TODO(<ref>):"
            );
        }
    }

    /// VAL-PARSE-122: an opening parenthesis that is never closed is malformed.
    #[test]
    fn an_unclosed_parenthesis_is_malformed() {
        let todo = parse_todo(
            Path::new("src/lib.rs"),
            3,
            "// TODO(TASK-123: missing close paren",
        );
        assert_eq!(todo.reference, Some(TodoReference::Untracked));
        assert_eq!(todo.problems, vec![TodoProblem::UnclosedParenthesis]);
        assert!(todo.problems[0].message().contains("closing parenthesis"));
    }

    /// VAL-PARSE-121, VAL-PARSE-123, VAL-PARSE-124, VAL-PARSE-128: syntax the
    /// grammar does not claim is an untracked TODO, not an error.
    #[test]
    fn tolerated_syntax_reports_no_problem() {
        for (line, reference) in [
            ("// TODO(not-an-id): lowercase", TodoReference::Untracked),
            ("// TODO(alice): a person", TodoReference::Untracked),
            (
                "// TODO)TASK-123(: reversed parens",
                TodoReference::Untracked,
            ),
            (
                "// TODO(TASK-123, ): empty attr after comma",
                TodoReference::Tracked("TASK-123".to_string()),
            ),
            (
                "// TODO(TASK-123) no colon here",
                TodoReference::Tracked("TASK-123".to_string()),
            ),
        ] {
            let todo = parse_todo(Path::new("src/lib.rs"), 1, line);
            assert_eq!(todo.reference, Some(reference), "{line}");
            assert!(!todo.is_malformed(), "{line}: {:?}", todo.problems);
        }
    }

    /// VAL-PARSE-126, VAL-PARSE-127: an attribute problem reaches the TODO it
    /// was found in.
    #[test]
    fn attribute_problems_reach_the_todo() {
        let todo = parse_todo(
            Path::new("src/lib.rs"),
            9,
            "// TODO(TASK-123, assignee=): missing value",
        );
        assert!(todo.is_tracked());
        assert_eq!(
            todo.problems,
            vec![TodoProblem::AttributeWithoutValue {
                key: "assignee".to_string()
            }]
        );
        assert_eq!(
            todo.problems[0].to_string(),
            "attribute 'assignee=' has no value; expected assignee=<value>"
        );
    }

    #[test]
    fn well_formed_todos_have_no_problems() {
        for line in [
            "// TODO: someday",
            "// TODO(TASK-1): tracked",
            "// TODO(TASK-1, bidir, labels=a,b, status=\"In Progress\"): full",
            "// TODO(new=\"Ship it\"): new issue",
            "// FIXME TASK-9: legacy",
        ] {
            let todo = parse_todo(Path::new("src/lib.rs"), 1, line);
            assert!(!todo.is_malformed(), "{line}: {:?}", todo.problems);
        }
    }

    #[test]
    fn untracked_todos_have_no_issue_reference() {
        let todo = parse_todo(Path::new("src/lib.rs"), 1, "# TODO: someday");
        assert_eq!(todo.reference, Some(TodoReference::Untracked));
        assert!(!todo.is_tracked());
        assert_eq!(todo.issue_ref(), None);
        assert!(todo.attributes.is_none());
    }
}
