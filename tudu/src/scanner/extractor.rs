//! Extraction of TODO comments from file contents.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::parser::{TodoItem, parse_todo};

/// Matches a TODO/FIXME marker that follows a comment opener.
static TODO_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(//|/\*|#|<!--)\s*(TODO|FIXME).*").expect("TODO pattern is a valid regex")
});

/// Finds every TODO comment in `contents`.
pub fn find_todos(contents: &str, file_path: &Path) -> Vec<TodoItem> {
    contents
        .lines()
        .enumerate()
        .filter(|(_, line)| TODO_PATTERN.is_match(line))
        .map(|(index, line)| parse_todo(file_path, index + 1, line))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::TodoReference;

    #[test]
    fn finds_todos_with_line_numbers() {
        let contents = "fn main() {\n    // TODO(TASK-1): do it\n}\n// FIXME: broken\n";
        let todos = find_todos(contents, Path::new("src/main.rs"));

        assert_eq!(todos.len(), 2);
        assert_eq!(todos[0].line_number, 2);
        assert_eq!(todos[0].issue_ref(), Some("TASK-1"));
        assert_eq!(todos[1].line_number, 4);
        assert_eq!(todos[1].reference, Some(TodoReference::Untracked));
    }

    #[test]
    fn recognizes_every_comment_opener() {
        let contents = "// TODO: slashes\n# TODO: hash\n/* TODO: block */\n<!-- TODO: markup -->\n";
        assert_eq!(find_todos(contents, Path::new("mixed.txt")).len(), 4);
    }

    #[test]
    fn ignores_lines_without_a_marker() {
        let contents = "let x = 1;\n// a normal comment\n";
        assert!(find_todos(contents, Path::new("src/main.rs")).is_empty());
    }

    #[test]
    fn markers_are_matched_case_insensitively() {
        let todos = find_todos("// todo: lowercase\n", Path::new("src/main.rs"));
        assert_eq!(todos.len(), 1);
    }
}
