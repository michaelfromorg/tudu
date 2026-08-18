//! Phase two of comment extraction: finding TODO/FIXME markers in comments.
//!
//! Phase one ([`crate::scanner::extractor`]) hands over comment spans with their
//! delimiters stripped. This module locates the markers inside them, so a `TODO`
//! in a string literal or in an identifier can never be reported, and hands each
//! marker to the parser as its own [`TodoItem`].
//!
//! A word that matches `TODO`/`FIXME` counts as a marker when it is
//!
//! - followed by `(`, as in `TODO(TASK-1):`,
//! - followed by `:`, as in `TODO: text`,
//! - the first word of the comment, as in `// TODO fix this`, or
//! - followed by a legacy reference and a colon, as in `TODO TASK-1: text`.
//!
//! Prose that merely mentions the word (`// see the TODO in main.rs`) is not a
//! marker.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::parser::syntax::has_legacy_reference;
use crate::parser::{ParseOptions, TodoItem, TodoMarker, parse_todo_with};
use crate::scanner::extractor::{CommentSpan, extract_comment_spans};
use crate::scanner::languages::CommentSyntax;

/// Matches marker words regardless of case.
static ANY_CASE_MARKER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(todo|fixme)\b").expect("marker pattern is a valid regex"));

/// Matches marker words in their conventional upper case spelling only.
static UPPER_CASE_MARKER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(TODO|FIXME)\b").expect("marker pattern is a valid regex"));

/// Characters that decorate a comment before its text, such as the `*` of a
/// Javadoc block or the third `/` of a Rust doc comment.
const DECORATION: &[char] = &[
    '*', '/', '!', '#', '=', '-', '+', '>', '|', '~', '%', ';', '.', ',',
];

/// A marker found inside a comment span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkerMatch {
    /// Which marker word was found.
    pub marker: TodoMarker,
    /// 1-based line the marker sits on.
    pub line_number: usize,
    /// Byte offset of the marker in its source line.
    pub column: usize,
    /// Leading whitespace of the source line.
    pub indentation: String,
    /// Delimiter that opened the comment on this line, if any.
    pub opener: String,
    /// Comment text from the marker up to the next marker or end of line.
    pub text: String,
    /// First line of the comment the marker belongs to.
    pub comment_start_line: usize,
    /// Last line of the comment the marker belongs to.
    pub comment_end_line: usize,
}

/// Finds every TODO comment in `contents`, using the language of `file_path`.
///
/// Files no language claims are read with [`CommentSyntax::generic`].
pub fn find_todos(contents: &str, file_path: &Path) -> Vec<TodoItem> {
    let syntax = CommentSyntax::for_path(file_path).unwrap_or_else(CommentSyntax::generic);
    find_todos_with(contents, file_path, &syntax, false)
}

/// Finds every TODO comment in `contents` with an explicit comment syntax.
///
/// With `case_sensitive` set, only the conventional `TODO`/`FIXME` spelling is
/// reported; otherwise any casing is. References are parsed with the default
/// [`ParseOptions`]; use [`find_todos_matching`] to relax the case of issue IDs
/// as well.
pub fn find_todos_with(
    contents: &str,
    file_path: &Path,
    syntax: &CommentSyntax,
    case_sensitive: bool,
) -> Vec<TodoItem> {
    find_todos_matching(
        contents,
        file_path,
        syntax,
        case_sensitive,
        &ParseOptions::default(),
    )
}

/// Finds every TODO comment in `contents` with explicit comment syntax, marker
/// case policy, and parser options.
///
/// This is the entry point used by a configured scan, where
/// `scan.match_case_insensitive` governs both the marker spelling and the case
/// of issue IDs.
pub fn find_todos_matching(
    contents: &str,
    file_path: &Path,
    syntax: &CommentSyntax,
    case_sensitive: bool,
    options: &ParseOptions,
) -> Vec<TodoItem> {
    let spans = extract_comment_spans(contents, syntax);
    find_markers(&spans, case_sensitive)
        .iter()
        .map(|marker| to_todo_item(file_path, marker, options))
        .collect()
}

/// Finds every marker inside `spans`, in source order.
pub fn find_markers(spans: &[CommentSpan], case_sensitive: bool) -> Vec<MarkerMatch> {
    let mut markers = Vec::new();

    for span in spans {
        for line in &span.lines {
            let accepted = accepted_markers(&line.text, case_sensitive);
            for (index, (start, marker)) in accepted.iter().enumerate() {
                let text_end = accepted
                    .get(index + 1)
                    .map_or(line.text.len(), |(next, _)| *next);
                markers.push(MarkerMatch {
                    marker: *marker,
                    line_number: line.line_number,
                    column: line.column + start,
                    indentation: line.indentation.clone(),
                    opener: line.opener.clone(),
                    text: line.text[*start..text_end].trim_end().to_string(),
                    comment_start_line: span.start_line,
                    comment_end_line: span.end_line,
                });
            }
        }
    }

    markers.sort_by_key(|marker| (marker.line_number, marker.column));
    markers
}

/// The offsets and kinds of the markers in one line of comment text.
fn accepted_markers(text: &str, case_sensitive: bool) -> Vec<(usize, TodoMarker)> {
    let pattern: &Regex = if case_sensitive {
        &UPPER_CASE_MARKER
    } else {
        &ANY_CASE_MARKER
    };

    pattern
        .find_iter(text)
        .filter(|found| is_marker(text, found.start(), found.end()))
        .map(|found| (found.start(), marker_kind(found.as_str())))
        .collect()
}

fn marker_kind(word: &str) -> TodoMarker {
    if word.eq_ignore_ascii_case("fixme") {
        TodoMarker::Fixme
    } else {
        TodoMarker::Todo
    }
}

/// Whether the marker word between `start` and `end` introduces a TODO.
fn is_marker(text: &str, start: usize, end: usize) -> bool {
    let tail = &text[end..];

    if tail.starts_with('(') {
        return true;
    }
    if tail.trim_start_matches([' ', '\t']).starts_with(':') {
        return true;
    }
    if text[..start]
        .chars()
        .all(|character| character.is_whitespace() || DECORATION.contains(&character))
    {
        return true;
    }

    has_legacy_reference(tail)
}

/// Builds a [`TodoItem`] from a marker, letting the parser read the reference
/// and attributes from the comment text alone.
fn to_todo_item(file_path: &Path, marker: &MarkerMatch, options: &ParseOptions) -> TodoItem {
    let line = if marker.opener.is_empty() {
        marker.text.clone()
    } else {
        format!("{} {}", marker.opener, marker.text)
    };

    let mut todo = parse_todo_with(file_path, marker.line_number, &line, options);
    todo.marker = marker.marker;
    todo.comment_text = marker.text.clone();
    todo.indentation = marker.indentation.clone();
    todo.comment_start_line = marker.comment_start_line;
    todo.comment_end_line = marker.comment_end_line;
    todo
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::TodoReference;

    fn todos(path: &str, contents: &str) -> Vec<TodoItem> {
        find_todos(contents, Path::new(path))
    }

    fn contents_of(todos: &[TodoItem]) -> Vec<&str> {
        todos
            .iter()
            .map(|todo| todo.comment_text.as_str())
            .collect()
    }

    #[test]
    fn finds_todos_with_line_numbers() {
        let todos = todos(
            "src/main.rs",
            "fn main() {\n    // TODO(TASK-1): do it\n}\n// FIXME: broken\n",
        );

        assert_eq!(todos.len(), 2);
        assert_eq!(todos[0].line_number, 2);
        assert_eq!(todos[0].issue_ref(), Some("TASK-1"));
        assert_eq!(todos[1].line_number, 4);
        assert_eq!(todos[1].reference, Some(TodoReference::Untracked));
    }

    /// VAL-SCAN-023
    #[test]
    fn inline_comments_exclude_the_code_before_them() {
        let todos = todos("src/main.rs", "let x = compute(1); // TODO: fix this\n");
        assert_eq!(todos.len(), 1);
        assert_eq!(todos[0].line_number, 1);
        assert_eq!(todos[0].comment_text, "TODO: fix this");
        assert_eq!(todos[0].line_content, "// TODO: fix this");
        assert!(!todos[0].line_content.contains("compute"));
    }

    /// VAL-SCAN-023
    #[test]
    fn inline_comments_work_for_every_line_comment_style() {
        for (path, contents) in [
            ("a.rs", "let x = 1; // TODO: fix"),
            ("a.py", "x = 1  # TODO: fix"),
            ("a.sql", "SELECT 1; -- TODO: fix"),
            ("a.lisp", "(setq x 1) ; TODO: fix"),
            ("a.erl", "X = 1, % TODO: fix"),
            ("a.vb", "Dim x = 1 ' TODO: fix"),
            ("a.f90", "x = 1 ! TODO: fix"),
        ] {
            let todos = todos(path, contents);
            assert_eq!(todos.len(), 1, "{path}: {contents}");
            assert_eq!(todos[0].comment_text, "TODO: fix", "{path}");
        }
    }

    /// VAL-SCAN-024
    #[test]
    fn single_line_block_comments_produce_one_record() {
        for (path, contents) in [
            ("a.rs", "/* TODO: fix */"),
            ("a.hs", "{- TODO: fix -}"),
            ("a.ml", "(* TODO: fix *)"),
            ("a.html", "<!-- TODO: fix -->"),
            ("a.lua", "--[[ TODO: fix ]]"),
            ("a.jl", "#= TODO: fix =#"),
        ] {
            let todos = todos(path, contents);
            assert_eq!(todos.len(), 1, "{path}: {contents}");
            assert_eq!(todos[0].comment_text, "TODO: fix", "{path}");
            assert_eq!(todos[0].comment_start_line, 1, "{path}");
            assert_eq!(todos[0].comment_end_line, 1, "{path}");
        }
    }

    /// VAL-SCAN-025
    #[test]
    fn multiline_block_comments_report_every_marker_once() {
        let contents = "/*\n * TODO(TASK-1): first\n * some prose\n * FIXME(BUG-2): second\n */\n";
        let todos = todos("src/lib.rs", contents);

        assert_eq!(todos.len(), 2);
        assert_eq!(todos[0].line_number, 2);
        assert_eq!(todos[0].marker, TodoMarker::Todo);
        assert_eq!(todos[0].issue_ref(), Some("TASK-1"));
        assert_eq!(todos[1].line_number, 4);
        assert_eq!(todos[1].marker, TodoMarker::Fixme);
        assert_eq!(todos[1].issue_ref(), Some("BUG-2"));

        for todo in &todos {
            assert_eq!((todo.comment_start_line, todo.comment_end_line), (1, 5));
        }
    }

    /// VAL-SCAN-025
    #[test]
    fn markup_block_comments_span_multiple_lines() {
        let todos = todos("page.html", "<p>ok</p>\n<!--\n  TODO: rewrite\n-->\n");
        assert_eq!(todos.len(), 1);
        assert_eq!(todos[0].line_number, 3);
        assert_eq!(
            (todos[0].comment_start_line, todos[0].comment_end_line),
            (2, 4)
        );
    }

    /// VAL-SCAN-026
    #[test]
    fn multiple_markers_on_one_line_are_reported_in_order() {
        let todos = todos("a.rs", "/* TODO: a */ x(); /* FIXME: b */ // TODO: c\n");
        assert_eq!(contents_of(&todos), ["TODO: a", "FIXME: b", "TODO: c"]);
        assert!(todos.iter().all(|todo| todo.line_number == 1));
    }

    /// VAL-SCAN-026
    #[test]
    fn two_markers_in_one_comment_do_not_share_text() {
        let todos = todos("a.rs", "// TODO(TASK-1): first FIXME(BUG-2): second\n");
        assert_eq!(todos.len(), 2);
        assert_eq!(todos[0].comment_text, "TODO(TASK-1): first");
        assert_eq!(todos[0].issue_ref(), Some("TASK-1"));
        assert_eq!(todos[1].comment_text, "FIXME(BUG-2): second");
        assert_eq!(todos[1].issue_ref(), Some("BUG-2"));
    }

    /// VAL-PARSE-140, VAL-PARSE-141, VAL-PARSE-142: every marker on a line is
    /// parsed on its own, so neighbouring TODOs never share a reference.
    #[test]
    fn several_todos_on_one_line_are_parsed_independently() {
        for (contents, expected) in [
            (
                "// TODO(TASK-1): first thing // TODO(TASK-2): second thing",
                vec![
                    TodoReference::Tracked("TASK-1".to_string()),
                    TodoReference::Tracked("TASK-2".to_string()),
                ],
            ),
            (
                "// TODO(TASK-1): first // FIXME(BUG-2): second",
                vec![
                    TodoReference::Tracked("TASK-1".to_string()),
                    TodoReference::Tracked("BUG-2".to_string()),
                ],
            ),
            (
                "// TODO(TASK-1): tracked // TODO: untracked",
                vec![
                    TodoReference::Tracked("TASK-1".to_string()),
                    TodoReference::Untracked,
                ],
            ),
        ] {
            let todos = todos("a.rs", contents);
            let references: Vec<TodoReference> = todos
                .iter()
                .map(|todo| todo.reference.clone().expect("a reference"))
                .collect();
            assert_eq!(references, expected, "{contents}");
            assert!(todos.iter().all(|todo| todo.line_number == 1), "{contents}");
        }
    }

    /// VAL-PARSE-140: attributes stay with the marker that declares them.
    #[test]
    fn attributes_are_not_shared_between_markers_on_one_line() {
        let todos = todos(
            "a.rs",
            "// TODO(TASK-1, bidir): first // TODO(TASK-2, labels=urgent,backend): second\n",
        );

        assert_eq!(todos.len(), 2);
        let first = todos[0].attributes.as_ref().expect("attributes");
        assert_eq!(first.len(), 1, "{first:?}");
        assert!(first.contains_key("bidir"));

        let second = todos[1].attributes.as_ref().expect("attributes");
        assert_eq!(
            second.get("labels"),
            Some(&crate::parser::TodoAttributeValue::List(vec![
                "urgent".to_string(),
                "backend".to_string()
            ]))
        );
    }

    /// VAL-PARSE-143
    #[test]
    fn an_inline_todo_after_code_is_found() {
        let todos = todos("a.js", "this.cache = null; // TODO: add Redis cache here\n");
        assert_eq!(todos.len(), 1);
        assert_eq!(todos[0].reference, Some(TodoReference::Untracked));
        assert_eq!(todos[0].comment_text, "TODO: add Redis cache here");
    }

    /// VAL-SCAN-027
    #[test]
    fn markers_in_strings_and_identifiers_are_not_reported() {
        assert!(todos("a.rs", "let todo = \"TODO: not a comment\";\n").is_empty());
        assert!(todos("a.rs", "let TODO_COUNT: usize = 1;\n").is_empty());
        assert!(todos("a.py", "message = 'TODO: not a comment'\n").is_empty());
        assert!(todos("a.js", "const re = /TODO:/;\n").is_empty());
        assert!(todos("a.c", "char c = 'T'; /* nothing here */\n").is_empty());
    }

    /// VAL-SCAN-028
    #[test]
    fn markers_are_matched_case_insensitively() {
        for spelling in ["TODO", "todo", "ToDo", "Todo", "tOdO"] {
            let todos = todos("a.rs", &format!("// {spelling}: fix\n"));
            assert_eq!(todos.len(), 1, "{spelling}");
        }
        for spelling in ["FIXME", "fixme", "FixMe", "Fixme"] {
            let todos = todos("a.rs", &format!("// {spelling}: fix\n"));
            assert_eq!(todos.len(), 1, "{spelling}");
            assert_eq!(todos[0].marker, TodoMarker::Fixme, "{spelling}");
        }
    }

    /// VAL-SCAN-028
    #[test]
    fn longer_words_are_not_markers() {
        for line in [
            "// TODOING: not a marker",
            "// FIXME2: not a marker",
            "// TODOS: not a marker",
            "// XTODO: not a marker",
            "// TODO_LIST: not a marker",
        ] {
            assert!(todos("a.rs", line).is_empty(), "{line}");
        }
    }

    /// VAL-SCAN-028
    #[test]
    fn prose_mentions_are_not_markers() {
        for line in [
            "// This is just text with TODO in it but not a comment marker",
            "// see the TODO list: it is long",
        ] {
            assert!(todos("a.rs", line).is_empty(), "{line}");
        }
    }

    #[test]
    fn case_sensitive_mode_reports_only_upper_case_markers() {
        let syntax = CommentSyntax::generic();
        let path = Path::new("a.rs");
        let contents = "// TODO: upper\n// todo: lower\n";

        let sensitive = find_todos_with(contents, path, &syntax, true);
        assert_eq!(sensitive.len(), 1);
        assert_eq!(sensitive[0].line_number, 1);

        let insensitive = find_todos_with(contents, path, &syntax, false);
        assert_eq!(insensitive.len(), 2);
    }

    /// VAL-SCAN-029
    #[test]
    fn fixme_goes_through_the_same_path_as_todo() {
        let todo = todos("a.rs", "    // TODO(TASK-1, bidir): sync me\n");
        let fixme = todos("a.rs", "    // FIXME(TASK-1, bidir): sync me\n");

        assert_eq!(todo.len(), 1);
        assert_eq!(fixme.len(), 1);
        assert_eq!(todo[0].marker, TodoMarker::Todo);
        assert_eq!(fixme[0].marker, TodoMarker::Fixme);
        assert_eq!(todo[0].reference, fixme[0].reference);
        assert_eq!(todo[0].attributes, fixme[0].attributes);
        assert_eq!(todo[0].line_number, fixme[0].line_number);
        assert_eq!(todo[0].indentation, fixme[0].indentation);
        assert_eq!(
            todo[0].comment_text.trim_start_matches("TODO"),
            fixme[0].comment_text.trim_start_matches("FIXME")
        );
    }

    /// VAL-SCAN-029
    #[test]
    fn fixme_is_recognized_in_every_form() {
        let cases = [
            ("a.rs", "// FIXME: untracked"),
            ("a.rs", "// FIXME(BUG-1): tracked"),
            ("a.rs", "// FIXME BUG-1: legacy"),
            ("a.rs", "let x = 1; // FIXME: inline"),
            ("a.rs", "/*\n FIXME: multiline\n*/"),
        ];
        for (path, contents) in cases {
            let found = todos(path, contents);
            assert_eq!(found.len(), 1, "{contents}");
            assert_eq!(found[0].marker, TodoMarker::Fixme, "{contents}");
        }
    }

    #[test]
    fn markers_without_a_colon_are_reported_when_they_open_the_comment() {
        let todos = todos("a.rs", "// TODO fix this later\n");
        assert_eq!(todos.len(), 1);
        assert_eq!(todos[0].reference, Some(TodoReference::Untracked));
    }

    #[test]
    fn legacy_references_are_reported_mid_comment() {
        let todos = todos("a.rs", "// see also TODO TASK-9: legacy reference\n");
        assert_eq!(todos.len(), 1);
        assert_eq!(todos[0].comment_text, "TODO TASK-9: legacy reference");
    }

    #[test]
    fn doc_comment_decorations_are_stripped() {
        for contents in [
            "/// TODO: document me\n",
            "//! TODO: document me\n",
            "/**\n * TODO: document me\n */\n",
        ] {
            let todos = todos("a.rs", contents);
            assert_eq!(todos.len(), 1, "{contents}");
            assert_eq!(todos[0].comment_text, "TODO: document me", "{contents}");
        }
    }

    #[test]
    fn indentation_is_preserved() {
        let todos = todos("a.rs", "        // TODO: indented\n");
        assert_eq!(todos[0].indentation, "        ");
    }

    #[test]
    fn files_without_markers_produce_no_todos() {
        assert!(todos("a.rs", "// a normal comment\nlet x = 1;\n").is_empty());
        assert!(todos("a.rs", "").is_empty());
    }

    /// VAL-SCAN-006
    #[test]
    fn extraction_is_deterministic() {
        let contents = "// TODO: a\n/* FIXME: b */\n/*\n * TODO: c\n */\n";
        let first = todos("a.rs", contents);
        for _ in 0..5 {
            assert_eq!(todos("a.rs", contents), first);
        }
    }
}
