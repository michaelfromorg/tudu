//! Parsing of the reference portion of a TODO comment.

use std::sync::LazyLock;

use regex::Regex;

use super::types::TodoReference;

/// Matches shorthand issue IDs such as `TASK-123`.
static ID_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Z]+-\d+$").expect("shorthand issue ID pattern is a valid regex")
});

/// Parses the reference of a TODO comment line.
///
/// Returns `None` when the line carries no TODO/FIXME marker at all.
pub fn parse_todo_reference(line: &str) -> Option<TodoReference> {
    if !line.contains("TODO") && !line.contains("FIXME") {
        return None;
    }

    if let Some(open_paren) = line.find('(')
        && let Some(close_paren) = line.find(')')
        && close_paren > open_paren
    {
        let inside = line[open_paren + 1..close_paren].trim();

        if let Some(comma_pos) = inside.find(',') {
            let id_part = inside[..comma_pos].trim();
            if is_valid_id(id_part) {
                return Some(TodoReference::Tracked(id_part.to_string()));
            }
        } else if is_valid_id(inside) {
            return Some(TodoReference::Tracked(inside.to_string()));
        }

        // Parenthesized but not an issue ID: `TODO(john)`, `TODO(wip)`, `TODO()`.
        return Some(TodoReference::Untracked);
    }

    Some(TodoReference::Untracked)
}

/// Whether `value` is a shorthand issue ID of the form `ABC-123`.
pub fn is_valid_id(value: &str) -> bool {
    ID_PATTERN.is_match(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_untracked_todo() {
        assert_eq!(
            parse_todo_reference("// TODO: Refactor this function"),
            Some(TodoReference::Untracked)
        );
    }

    #[test]
    fn parses_tracked_todo() {
        assert_eq!(
            parse_todo_reference("// TODO(BUG-123): Refactor this function"),
            Some(TodoReference::Tracked("BUG-123".to_string()))
        );
    }

    #[test]
    fn parses_tracked_todo_with_attributes() {
        assert_eq!(
            parse_todo_reference("// TODO(TASK-123, bidir): Implement feature"),
            Some(TodoReference::Tracked("TASK-123".to_string()))
        );
    }

    #[test]
    fn empty_parens_are_untracked() {
        assert_eq!(
            parse_todo_reference("// TODO(): Empty parens"),
            Some(TodoReference::Untracked)
        );
    }

    #[test]
    fn person_names_are_untracked() {
        assert_eq!(
            parse_todo_reference("// TODO(alice): Review this"),
            Some(TodoReference::Untracked)
        );
    }

    #[test]
    fn lines_without_a_marker_have_no_reference() {
        assert_eq!(parse_todo_reference("// just a comment"), None);
    }

    #[test]
    fn accepts_shorthand_ids() {
        for id in ["TASK-1", "BUG-123", "FEATURE-4567"] {
            assert!(is_valid_id(id), "expected '{id}' to be valid");
        }
    }

    #[test]
    fn rejects_non_shorthand_ids() {
        for id in ["task-1", "BUG123", "FEATURE_", "123-ABC", "BUG-"] {
            assert!(!is_valid_id(id), "expected '{id}' to be invalid");
        }
    }
}
