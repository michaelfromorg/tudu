//! TODO comment grammar: references, attributes, and the resulting types.
//!
//! The parser works on a single line of source at a time. Locating candidate
//! lines (and the comment they live in) is the scanner's job; see
//! [`crate::scanner`].

pub mod attributes;
pub mod reference;
pub mod types;

use std::path::Path;

pub use attributes::{parse_attributes_from_string, parse_todo_attributes};
pub use reference::{is_valid_id, parse_todo_reference};
pub use types::{TodoAttributeValue, TodoItem, TodoMarker, TodoReference};

/// Parses a single TODO line into a [`TodoItem`].
///
/// The comment coordinates of the result (marker kind, indentation and comment
/// span) are derived from `line` alone; the scanner overwrites them with the
/// exact values it collected while extracting the comment.
pub fn parse_todo(file_path: &Path, line_number: usize, line: &str) -> TodoItem {
    TodoItem {
        file_path: file_path.to_path_buf(),
        line_number,
        line_content: line.trim().to_string(),
        marker: marker_of(line),
        comment_text: line.trim().to_string(),
        indentation: line
            .chars()
            .take_while(|character| character.is_whitespace())
            .collect(),
        comment_start_line: line_number,
        comment_end_line: line_number,
        reference: parse_todo_reference(line),
        attributes: parse_todo_attributes(line),
    }
}

/// The marker word that comes first in `line`, defaulting to `TODO`.
fn marker_of(line: &str) -> TodoMarker {
    let lowered = line.to_ascii_lowercase();
    match (lowered.find("todo"), lowered.find("fixme")) {
        (Some(todo), Some(fixme)) if fixme < todo => TodoMarker::Fixme,
        (None, Some(_)) => TodoMarker::Fixme,
        _ => TodoMarker::Todo,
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
