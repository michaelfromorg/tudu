//! Parsing of the attribute list inside a TODO reference.

use std::collections::HashMap;

use super::syntax::{TodoSyntax, find_todo};
use super::types::TodoAttributeValue;

/// Attributes whose value is a list even when it holds a single item.
const LIST_ATTRIBUTES: &[&str] = &["labels"];

/// Parses the attributes of a TODO comment line.
///
/// Returns `None` when the line has no marker or declares no attributes.
pub fn parse_todo_attributes(line: &str) -> Option<HashMap<String, TodoAttributeValue>> {
    attributes_of(&find_todo(line)?)
}

/// The attributes of an already-split TODO comment.
pub fn attributes_of(syntax: &TodoSyntax<'_>) -> Option<HashMap<String, TodoAttributeValue>> {
    Some(parse_attributes_from_string(syntax.attributes()?))
}

/// Parses a comma-separated attribute list, e.g. `bidir, labels=a,b`.
pub fn parse_attributes_from_string(attributes: &str) -> HashMap<String, TodoAttributeValue> {
    let mut parsed = HashMap::new();

    for attribute in attributes.split(", ") {
        let attribute = attribute.trim();
        if attribute.is_empty() {
            continue;
        }

        match attribute.split_once('=') {
            Some((key, value)) => {
                let key = key.trim().to_string();
                let value = value.trim();
                if value.contains(',') || LIST_ATTRIBUTES.contains(&key.as_str()) {
                    let items = value
                        .split(',')
                        .map(|item| item.trim().to_string())
                        .filter(|item| !item.is_empty())
                        .collect();
                    parsed.insert(key, TodoAttributeValue::List(items));
                } else {
                    parsed.insert(key, TodoAttributeValue::Text(value.to_string()));
                }
            }
            None => {
                parsed.insert(attribute.to_string(), TodoAttributeValue::Flag(true));
            }
        }
    }

    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flags_lists_and_text() {
        let line = "// TODO(TASK-123, bidir, labels=urgent,backend, assignee=alice): Fix bug";
        let attributes = parse_todo_attributes(line).expect("attributes present");

        assert_eq!(
            attributes.get("bidir"),
            Some(&TodoAttributeValue::Flag(true))
        );
        assert_eq!(
            attributes.get("labels"),
            Some(&TodoAttributeValue::List(vec![
                "urgent".to_string(),
                "backend".to_string()
            ]))
        );
        assert_eq!(
            attributes.get("assignee"),
            Some(&TodoAttributeValue::Text("alice".to_string()))
        );
    }

    #[test]
    fn reference_only_todos_have_no_attributes() {
        assert!(parse_todo_attributes("// TODO(TASK-123): no attributes").is_none());
        assert!(parse_todo_attributes("// TODO: no parens").is_none());
        assert!(parse_todo_attributes("// not a marker").is_none());
    }

    /// VAL-PARSE-003
    #[test]
    fn parses_a_full_attribute_list() {
        let attributes = parse_todo_attributes(
            "// TODO(TASK-1000, bidir, labels=api,rest,graphql, assignee=charlie, due=2025-12-31, close_on_delete=true): full attribute test",
        )
        .expect("attributes present");

        assert_eq!(
            attributes.get("bidir"),
            Some(&TodoAttributeValue::Flag(true))
        );
        assert_eq!(
            attributes.get("labels"),
            Some(&TodoAttributeValue::List(vec![
                "api".to_string(),
                "rest".to_string(),
                "graphql".to_string()
            ]))
        );
        assert_eq!(
            attributes.get("assignee"),
            Some(&TodoAttributeValue::Text("charlie".to_string()))
        );
        assert_eq!(
            attributes.get("due"),
            Some(&TodoAttributeValue::Text("2025-12-31".to_string()))
        );
        assert_eq!(
            attributes.get("close_on_delete"),
            Some(&TodoAttributeValue::Text("true".to_string()))
        );
    }

    /// VAL-PARSE-031, VAL-PARSE-045, VAL-PARSE-063, VAL-PARSE-133: `labels`
    /// always parses as a list, even with a single value.
    #[test]
    fn labels_are_always_a_list() {
        for (line, expected) in [
            (
                "// FIXME(ISSUE-321, labels=critical,urgent): remove deprecated API calls",
                vec!["critical", "urgent"],
            ),
            (
                "// TODO(gh:org/repo#999, bidir, labels=backend): implement feature",
                vec!["backend"],
            ),
            (
                "// TODO(new=\"Fix bug\", labels=urgent, db=tasks): fix the login bug",
                vec!["urgent"],
            ),
            ("// TODO(TASK-100, bidir, labels=urgent):", vec!["urgent"]),
        ] {
            let attributes = parse_todo_attributes(line).expect("attributes present");
            let expected: Vec<String> = expected.iter().map(|item| item.to_string()).collect();
            assert_eq!(
                attributes.get("labels"),
                Some(&TodoAttributeValue::List(expected)),
                "{line}"
            );
        }
    }

    /// VAL-PARSE-063
    #[test]
    fn a_new_reference_keeps_its_attributes() {
        let attributes = parse_todo_attributes(
            "// TODO(new=\"Fix bug\", labels=urgent, db=tasks): fix the login",
        )
        .expect("attributes present");
        assert_eq!(
            attributes.get("db"),
            Some(&TodoAttributeValue::Text("tasks".to_string()))
        );
        assert_eq!(attributes.len(), 2, "{attributes:?}");
    }

    /// VAL-PARSE-202: a quoted value keeps nested parentheses and stays attached
    /// to its key. Stripping the quotes is the attribute parser's own concern.
    #[test]
    fn nested_parens_in_a_quoted_value_do_not_truncate_the_attributes() {
        let attributes =
            parse_todo_attributes("// TODO(TASK-100, status=\"In Progress (Review)\"): set status")
                .expect("attributes present");
        let status = attributes.get("status").expect("status is attached");
        assert!(
            matches!(status, TodoAttributeValue::Text(text) if text.contains("In Progress (Review)")),
            "{status:?}"
        );
    }

    /// VAL-PARSE-201
    #[test]
    fn parens_before_the_marker_do_not_become_attributes() {
        let attributes = parse_todo_attributes("// (note) TODO(TASK-123, bidir): fix this")
            .expect("attributes present");
        assert_eq!(
            attributes.get("bidir"),
            Some(&TodoAttributeValue::Flag(true))
        );
        assert_eq!(attributes.len(), 1, "{attributes:?}");
    }

    /// VAL-PARSE-124, VAL-PARSE-126, VAL-PARSE-127: malformed attribute lists
    /// never panic.
    #[test]
    fn malformed_attribute_lists_are_tolerated() {
        assert_eq!(
            parse_todo_attributes("// TODO(TASK-123, ): empty attr after comma"),
            Some(HashMap::new())
        );
        for line in [
            "// TODO(TASK-123, =value): missing key",
            "// TODO(TASK-123, assignee=): missing value",
            "// TODO(TASK-123, labels=): empty list",
            "// TODO(",
            "// TODO(new=\"unterminated",
        ] {
            let _ = parse_todo_attributes(line);
        }
    }

    #[test]
    fn property_overrides_keep_their_dotted_key() {
        let attributes =
            parse_todo_attributes("// TODO(BUG-999, prop.priority=high): custom property")
                .expect("attributes present");
        assert_eq!(
            attributes.get("prop.priority"),
            Some(&TodoAttributeValue::Text("high".to_string()))
        );
    }
}
