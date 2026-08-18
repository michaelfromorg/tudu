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
pub use types::{TodoAttributeValue, TodoItem, TodoReference};

/// Parses a single TODO line into a [`TodoItem`].
pub fn parse_todo(file_path: &Path, line_number: usize, line: &str) -> TodoItem {
    TodoItem {
        file_path: file_path.to_path_buf(),
        line_number,
        line_content: line.trim().to_string(),
        reference: parse_todo_reference(line),
        attributes: parse_todo_attributes(line),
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
    fn untracked_todos_have_no_issue_reference() {
        let todo = parse_todo(Path::new("src/lib.rs"), 1, "# TODO: someday");
        assert_eq!(todo.reference, Some(TodoReference::Untracked));
        assert!(!todo.is_tracked());
        assert_eq!(todo.issue_ref(), None);
        assert!(todo.attributes.is_none());
    }
}
