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

pub use attributes::{attributes_of, parse_attributes_from_string, parse_todo_attributes};
pub use reference::{
    is_valid_id, is_valid_id_with, parse_reference, parse_todo_reference,
    parse_todo_reference_with, reference_of,
};
pub use syntax::{TodoSyntax, find_todo};
pub use types::{ParseOptions, TodoAttributeValue, TodoItem, TodoMarker, TodoReference};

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
        attributes: syntax.as_ref().and_then(attributes_of),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn untracked_todos_have_no_issue_reference() {
        let todo = parse_todo(Path::new("src/lib.rs"), 1, "# TODO: someday");
        assert_eq!(todo.reference, Some(TodoReference::Untracked));
        assert!(!todo.is_tracked());
        assert_eq!(todo.issue_ref(), None);
        assert!(todo.attributes.is_none());
    }
}
