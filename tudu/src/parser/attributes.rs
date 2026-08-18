//! Parsing of the attribute list inside a TODO reference.

use std::collections::HashMap;

use super::types::TodoAttributeValue;

/// Parses the attributes of a TODO comment line.
///
/// Returns `None` when the line has no marker or declares no attributes.
pub fn parse_todo_attributes(line: &str) -> Option<HashMap<String, TodoAttributeValue>> {
    if !line.contains("TODO") && !line.contains("FIXME") {
        return None;
    }

    if let Some(open_paren) = line.find('(')
        && let Some(close_paren) = line.find(')')
        && close_paren > open_paren
    {
        let inside = line[open_paren + 1..close_paren].trim();
        let comma_pos = inside.find(',')?;
        return Some(parse_attributes_from_string(inside[comma_pos + 1..].trim()));
    }

    None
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
                if value.contains(',') {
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
