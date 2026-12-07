//! Parsing of the attribute list inside a TODO reference.
//!
//! The list is split on commas that are neither nested in parentheses nor inside
//! a quoted value, using the same top-level scan as
//! [`super::syntax`]. Three forms are recognized:
//!
//! - a flag, written without `=` (`bidir`), which is always `Flag(true)`;
//! - a scalar, written `key=value`, which keeps its value verbatim except that
//!   surrounding quotes are stripped (`status="In Progress"` → `In Progress`);
//! - a list, written `key=a,b,c`, where every comma that is *not* followed by
//!   whitespace continues the value of the attribute before it.
//!
//! The whitespace rule is what disambiguates `labels=urgent,backend` (one list)
//! from `labels=urgent, close_on_delete` (a list and a flag): a bare comma
//! continues a value, a comma plus a space starts a new attribute. Flag names
//! are never continued, so `TODO(TASK-1,bidir,labels=urgent)` still parses as a
//! flag and a list.

use std::collections::HashMap;

use super::syntax::{TodoSyntax, find_todo, top_level_offsets};
use super::types::{TodoAttributeValue, TodoProblem};

/// Attributes whose value is a list even when it holds a single item.
const LIST_ATTRIBUTES: &[&str] = &["labels"];

/// Quote characters that delimit an attribute value.
const QUOTES: [char; 2] = ['"', '\''];

/// An attribute list, together with whatever was wrong with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedAttributes {
    /// The attributes that could be read, keyed by their name as written.
    pub values: HashMap<String, TodoAttributeValue>,
    /// Malformed entries of the list, in reading order.
    pub problems: Vec<TodoProblem>,
}

/// Parses the attributes of a TODO comment line.
///
/// Returns `None` when the line has no marker or declares no attributes.
pub fn parse_todo_attributes(line: &str) -> Option<HashMap<String, TodoAttributeValue>> {
    Some(attributes_of(&find_todo(line)?)?.values)
}

/// The attributes of an already-split TODO comment.
pub fn attributes_of(syntax: &TodoSyntax<'_>) -> Option<ParsedAttributes> {
    Some(parse_attributes(syntax.attributes()?))
}

/// Parses a comma-separated attribute list, e.g. `bidir, labels=a,b`.
pub fn parse_attributes_from_string(attributes: &str) -> HashMap<String, TodoAttributeValue> {
    parse_attributes(attributes).values
}

/// Parses a comma-separated attribute list, reporting malformed entries.
pub fn parse_attributes(attributes: &str) -> ParsedAttributes {
    let mut parsed = ParsedAttributes::default();
    // The key a bare comma would continue the value of; flags and malformed
    // entries clear it, so only `key=value` can grow into a list.
    let mut open_list: Option<String> = None;

    for entry in split_entries(attributes) {
        let text = entry.text.trim();
        if text.is_empty() {
            continue;
        }

        match text.split_once('=') {
            Some((key, value)) => {
                let key = key.trim();
                if key.is_empty() {
                    parsed.problems.push(TodoProblem::AttributeWithoutKey {
                        value: value.trim().to_string(),
                    });
                    open_list = None;
                    continue;
                }
                parsed.insert(key, value.trim());
                open_list = Some(key.to_string());
            }
            None if !entry.starts_attribute && open_list.is_some() => {
                let key = open_list.clone().expect("the open list has a key");
                parsed.append(&key, text);
            }
            None => {
                parsed
                    .values
                    .insert(text.to_string(), TodoAttributeValue::Flag(true));
                open_list = None;
            }
        }
    }

    parsed.check_values();
    parsed
}

impl ParsedAttributes {
    /// Reports values of known attributes that cannot be used: a `due` that
    /// is not a `YYYY-MM-DD` date and a `close_on_delete` that is neither
    /// `true` nor `false`. Checked here so `scan` flags them, not only the
    /// sync run that would have sent them to a tracker.
    fn check_values(&mut self) {
        let mut keys: Vec<&String> = self.values.keys().collect();
        keys.sort();
        let mut problems = Vec::new();
        for key in keys {
            let TodoAttributeValue::Text(value) = &self.values[key] else {
                continue;
            };
            let expected = match key.as_str() {
                "due" if chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_err() => {
                    "a date as YYYY-MM-DD"
                }
                "close_on_delete" if !matches!(value.as_str(), "true" | "false") => "true or false",
                _ => continue,
            };
            if value.is_empty() {
                continue;
            }
            problems.push(TodoProblem::InvalidAttributeValue {
                key: key.clone(),
                value: value.clone(),
                expected,
            });
        }
        self.problems.extend(problems);
    }

    /// Records `key=value`, unquoting the value and reporting what is wrong
    /// with it.
    fn insert(&mut self, key: &str, value: &str) {
        if value.is_empty() {
            self.problems.push(TodoProblem::AttributeWithoutValue {
                key: key.to_string(),
            });
        }

        let quoted = unquote(value);
        if quoted.unterminated {
            self.problems.push(TodoProblem::UnterminatedQuote {
                key: key.to_string(),
            });
        }

        let value = if LIST_ATTRIBUTES.contains(&key) {
            let items = if quoted.text.is_empty() {
                Vec::new()
            } else {
                vec![quoted.text]
            };
            TodoAttributeValue::List(items)
        } else {
            TodoAttributeValue::Text(quoted.text)
        };
        self.values.insert(key.to_string(), value);
    }

    /// Adds another item to the value of `key`, turning a scalar into a list.
    fn append(&mut self, key: &str, item: &str) {
        let item = unquote(item).text;
        match self.values.get_mut(key) {
            Some(TodoAttributeValue::List(items)) => items.push(item),
            Some(value @ TodoAttributeValue::Text(_)) => {
                let TodoAttributeValue::Text(first) = value.clone() else {
                    unreachable!("the value was just matched as text");
                };
                *value = TodoAttributeValue::List(vec![first, item]);
            }
            _ => {
                self.values
                    .insert(key.to_string(), TodoAttributeValue::List(vec![item]));
            }
        }
    }
}

/// One entry of an attribute list.
struct Entry<'a> {
    /// The entry text, still carrying its surrounding whitespace.
    text: &'a str,
    /// Whether the entry is preceded by whitespace (or opens the list), which is
    /// what makes it a new attribute rather than one more list item.
    starts_attribute: bool,
}

/// Splits an attribute list on its top-level commas.
fn split_entries(attributes: &str) -> Vec<Entry<'_>> {
    let mut entries = Vec::new();
    let mut start = 0;
    let mut starts_attribute = true;

    for comma in top_level_offsets(attributes, ',') {
        entries.push(Entry {
            text: &attributes[start..comma],
            starts_attribute,
        });
        start = comma + ','.len_utf8();
        starts_attribute = attributes[start..].starts_with([' ', '\t']);
    }

    entries.push(Entry {
        text: &attributes[start..],
        starts_attribute,
    });
    entries
}

/// An attribute value with its surrounding quotes removed.
struct Unquoted {
    /// The value itself.
    text: String,
    /// Whether the value opened a quote it never closed.
    unterminated: bool,
}

/// Strips the quotes around `value`, if it is quoted.
///
/// A value that opens a quote without closing it keeps its text as written, so
/// nothing is lost while the problem is reported.
fn unquote(value: &str) -> Unquoted {
    let Some(quote) = value.chars().next().filter(|first| QUOTES.contains(first)) else {
        return Unquoted {
            text: value.to_string(),
            unterminated: false,
        };
    };

    let rest = &value[quote.len_utf8()..];
    match rest.strip_suffix(quote) {
        Some(inner) => Unquoted {
            text: inner.to_string(),
            unterminated: false,
        },
        None => Unquoted {
            text: value.to_string(),
            unterminated: true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The attributes of `line`, which must declare some.
    fn attributes(line: &str) -> HashMap<String, TodoAttributeValue> {
        parse_todo_attributes(line).unwrap_or_else(|| panic!("attributes present in {line}"))
    }

    /// The problems of the attribute list of `line`.
    fn problems(line: &str) -> Vec<TodoProblem> {
        let syntax = find_todo(line).unwrap_or_else(|| panic!("a marker in {line}"));
        attributes_of(&syntax)
            .map(|parsed| parsed.problems)
            .unwrap_or_default()
    }

    fn flag() -> TodoAttributeValue {
        TodoAttributeValue::Flag(true)
    }

    fn text(value: &str) -> TodoAttributeValue {
        TodoAttributeValue::Text(value.to_string())
    }

    fn list(items: &[&str]) -> TodoAttributeValue {
        TodoAttributeValue::List(items.iter().map(|item| item.to_string()).collect())
    }

    /// Asserts that `line` declares exactly `expected`.
    fn assert_attributes(line: &str, expected: &[(&str, TodoAttributeValue)]) {
        let parsed = attributes(line);
        for (key, value) in expected {
            assert_eq!(parsed.get(*key), Some(value), "{key} of {line}");
        }
        assert_eq!(parsed.len(), expected.len(), "{line}: {parsed:?}");
    }

    /// VAL-PARSE-070, VAL-PARSE-071, VAL-PARSE-072, VAL-PARSE-073: a flag is
    /// written without `=` and is always `Flag(true)`.
    #[test]
    fn flag_attributes_are_true() {
        assert_attributes(
            "// TODO(TASK-100, bidir): implement two-way sync",
            &[("bidir", flag())],
        );
        assert_attributes(
            "// TODO(TASK-100, one_way): one-way sync only",
            &[("one_way", flag())],
        );
        assert_attributes(
            "// TODO(TASK-123, close_on_delete): implement RBAC",
            &[("close_on_delete", flag())],
        );
        assert_attributes(
            "// TODO(TASK-100, bidir, one_way, close_on_delete): conflicting flags",
            &[
                ("bidir", flag()),
                ("one_way", flag()),
                ("close_on_delete", flag()),
            ],
        );
    }

    /// VAL-PARSE-074: flag names are taken as written, so `BIDIR` is not
    /// `bidir`.
    #[test]
    fn flag_attributes_are_case_sensitive() {
        let parsed = attributes("// TODO(TASK-100, BIDIR): uppercase flag");
        assert_eq!(parsed.get("bidir"), None);
        assert_eq!(parsed.get("BIDIR"), Some(&flag()));
    }

    /// VAL-PARSE-080, VAL-PARSE-081, VAL-PARSE-082, VAL-PARSE-083,
    /// VAL-PARSE-084, VAL-PARSE-087: `key=value` keeps its value verbatim.
    #[test]
    fn text_attributes_keep_their_value() {
        for (line, key, value) in [
            (
                "// TODO(TASK-300, assignee=alice): implement OAuth2 flow",
                "assignee",
                "alice",
            ),
            (
                "// TODO(TASK-300, due=2025-09-01): implement OAuth2 flow",
                "due",
                "2025-09-01",
            ),
            (
                "// TODO(BUG-999, status=Todo): set status",
                "status",
                "Todo",
            ),
            (
                "// TODO(TASK-2000, section=parser): set section",
                "section",
                "parser",
            ),
            (
                "// TODO(TASK-2000, db=tasks): specify database",
                "db",
                "tasks",
            ),
            (
                "// TODO(TASK-100, assignee=@alice): assign to alice",
                "assignee",
                "@alice",
            ),
        ] {
            assert_attributes(line, &[(key, text(value))]);
        }
    }

    /// VAL-PARSE-085, VAL-PARSE-086: `close_on_delete=<value>` is text, so the
    /// explicit form is distinguishable from the flag form.
    #[test]
    fn close_on_delete_with_an_explicit_value_is_text() {
        assert_attributes(
            "// TODO(TASK-1000, close_on_delete=true): explicit value",
            &[("close_on_delete", text("true"))],
        );
        assert_attributes(
            "// TODO(TASK-1000, close_on_delete=false): explicit false",
            &[("close_on_delete", text("false"))],
        );
    }

    /// VAL-PARSE-090, VAL-PARSE-091, VAL-PARSE-092, VAL-PARSE-093: a bare comma
    /// continues a value, and `labels` is a list even with one item.
    #[test]
    fn list_attributes_collect_their_items() {
        assert_attributes(
            "// TODO(BUG-200, labels=urgent,backend): fix database connection pool",
            &[("labels", list(&["urgent", "backend"]))],
        );
        assert_attributes(
            "// TODO(TASK-1000, labels=api,rest,graphql): multiple labels",
            &[("labels", list(&["api", "rest", "graphql"]))],
        );
        assert_attributes(
            "// TODO(TASK-701, labels=performance): single label",
            &[("labels", list(&["performance"]))],
        );
        assert_attributes(
            "// TODO(FEAT-400, bidir, labels=frontend,performance, assignee=bob): optimize renders",
            &[
                ("bidir", flag()),
                ("labels", list(&["frontend", "performance"])),
                ("assignee", text("bob")),
            ],
        );
    }

    /// VAL-PARSE-094, VAL-PARSE-095: an empty value yields an empty list and a
    /// trailing comma is dropped.
    #[test]
    fn empty_and_trailing_list_items_are_dropped() {
        assert_attributes(
            "// TODO(TASK-100, labels=): empty labels",
            &[("labels", list(&[]))],
        );
        assert_attributes(
            "// TODO(TASK-100, labels=urgent,backend,): trailing comma",
            &[("labels", list(&["urgent", "backend"]))],
        );
    }

    /// VAL-PARSE-100, VAL-PARSE-101, VAL-PARSE-102, VAL-PARSE-104: quotes are
    /// stripped and protect whatever they surround.
    #[test]
    fn quoted_values_lose_their_quotes() {
        for (line, key, value) in [
            (
                "// TODO(BUG-999, status=\"In Progress\"): set status",
                "status",
                "In Progress",
            ),
            (
                "// TODO(TASK-2000, section=\"parser\"): set section",
                "section",
                "parser",
            ),
            (
                "// TODO(TASK-100, status=\"In Progress (Review)\"): complex status",
                "status",
                "In Progress (Review)",
            ),
            (
                "// TODO(TASK-100, status='In Progress'): single quotes",
                "status",
                "In Progress",
            ),
        ] {
            assert_attributes(line, &[(key, text(value))]);
        }
    }

    /// VAL-PARSE-103: a quoted comma is part of the value, not a separator.
    #[test]
    fn quotes_protect_commas_from_list_splitting() {
        assert_attributes(
            "// TODO(TASK-100, section=\"a,b,c\"): comma in quotes",
            &[("section", text("a,b,c"))],
        );
    }

    /// VAL-PARSE-105, VAL-PARSE-110, VAL-PARSE-111, VAL-PARSE-112,
    /// VAL-PARSE-113, VAL-PARSE-114: `prop.*` keys keep their dotted name and
    /// take every value form.
    #[test]
    fn property_overrides_keep_their_dotted_key() {
        assert_attributes(
            "// TODO(BUG-999, prop.priority=high): custom Notion properties",
            &[("prop.priority", text("high"))],
        );
        assert_attributes(
            "// TODO(TASK-100, prop.estimated.hours=8): set property",
            &[("prop.estimated.hours", text("8"))],
        );
        assert_attributes(
            "// TODO(TASK-100, prop.priority=high, prop.estimate=8, prop.sprint=24): multiple props",
            &[
                ("prop.priority", text("high")),
                ("prop.estimate", text("8")),
                ("prop.sprint", text("24")),
            ],
        );
        assert_attributes(
            "// TODO(TASK-100, prop.description=\"A long description here\"): set property",
            &[("prop.description", text("A long description here"))],
        );
        assert_attributes(
            "// TODO(TASK-100, prop.tags=frontend,backend): set property list",
            &[("prop.tags", list(&["frontend", "backend"]))],
        );
    }

    /// VAL-PARSE-171, VAL-PARSE-173, VAL-PARSE-174: the separator is a comma;
    /// the whitespace around it only decides whether a bare word continues a
    /// value or starts a new attribute.
    #[test]
    fn attribute_separators_tolerate_whitespace() {
        assert_attributes(
            "// TODO(TASK-100 , bidir): space before comma",
            &[("bidir", flag())],
        );
        assert_attributes(
            "// TODO(TASK-100,  bidir,  labels=urgent): extra spaces",
            &[("bidir", flag()), ("labels", list(&["urgent"]))],
        );
        assert_attributes(
            "// TODO(TASK-100,bidir,labels=urgent): no spaces after commas",
            &[("bidir", flag()), ("labels", list(&["urgent"]))],
        );
        assert_attributes(
            "// TODO(TASK-100,\tbidir,\tlabels=urgent,backend): tabs after commas",
            &[("bidir", flag()), ("labels", list(&["urgent", "backend"]))],
        );
    }

    /// VAL-PARSE-124, VAL-PARSE-126, VAL-PARSE-127: a malformed entry is
    /// reported and never stops the rest of the list from parsing.
    #[test]
    fn malformed_entries_are_reported() {
        assert!(problems("// TODO(TASK-123, ): empty attr after comma").is_empty());

        let parsed = attributes("// TODO(TASK-123, =value, bidir): missing key");
        assert_eq!(parsed.get("bidir"), Some(&flag()));
        assert_eq!(parsed.len(), 1, "{parsed:?}");
        assert_eq!(
            problems("// TODO(TASK-123, =value, bidir): missing key"),
            vec![TodoProblem::AttributeWithoutKey {
                value: "value".to_string()
            }]
        );

        assert_attributes(
            "// TODO(TASK-123, assignee=): missing value",
            &[("assignee", text(""))],
        );
        assert_eq!(
            problems("// TODO(TASK-123, assignee=): missing value"),
            vec![TodoProblem::AttributeWithoutValue {
                key: "assignee".to_string()
            }]
        );
        assert_eq!(
            problems("// TODO(TASK-100, labels=): empty labels"),
            vec![TodoProblem::AttributeWithoutValue {
                key: "labels".to_string()
            }]
        );
    }

    /// A quote that is never closed keeps the value as written and is reported.
    #[test]
    fn an_unterminated_quote_is_reported() {
        assert_attributes(
            "// TODO(TASK-100, status=\"In Progress): oops",
            &[("status", text("\"In Progress"))],
        );
        assert_eq!(
            problems("// TODO(TASK-100, status=\"In Progress): oops"),
            vec![TodoProblem::UnterminatedQuote {
                key: "status".to_string()
            }]
        );
    }

    /// An apostrophe in a value is prose, not a quote.
    #[test]
    fn an_apostrophe_does_not_open_a_quoted_value() {
        assert_attributes(
            "// TODO(TASK-100, note=it's fine, bidir): apostrophe",
            &[("note", text("it's fine")), ("bidir", flag())],
        );
        assert!(problems("// TODO(TASK-100, note=it's fine, bidir): apostrophe").is_empty());
    }

    /// Every well-formed list in the contract parses without a problem.
    #[test]
    fn an_impossible_due_date_is_a_problem() {
        assert_eq!(
            problems("// TODO(TASK-5, due=2025-13-40): bad date"),
            vec![TodoProblem::InvalidAttributeValue {
                key: "due".to_string(),
                value: "2025-13-40".to_string(),
                expected: "a date as YYYY-MM-DD",
            }]
        );
    }

    #[test]
    fn a_valid_due_date_is_not_a_problem() {
        assert!(problems("// TODO(TASK-5, due=2025-02-28): ok").is_empty());
    }

    #[test]
    fn a_non_boolean_close_on_delete_is_a_problem() {
        assert_eq!(
            problems("// TODO(TASK-5, close_on_delete=maybe): hmm"),
            vec![TodoProblem::InvalidAttributeValue {
                key: "close_on_delete".to_string(),
                value: "maybe".to_string(),
                expected: "true or false",
            }]
        );
    }

    #[test]
    fn well_formed_lists_report_no_problems() {
        for line in [
            "// TODO(TASK-100, bidir, one_way, close_on_delete): flags",
            "// TODO(BUG-200, labels=urgent,backend): lists",
            "// TODO(TASK-100, status=\"In Progress\", prop.priority=high): quoted",
            "// TODO(TASK-100,bidir,labels=urgent): no spaces",
        ] {
            assert!(problems(line).is_empty(), "{line}");
        }
    }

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
}
