//! Reference parsing as it is reached through the scanner.
//!
//! The unit tests in `src/parser/` cover the grammar on a single line. These
//! tests go through `scanner::scan_path*`, so they also pin down which lines a
//! real scan hands to the parser, the 1-based line numbers it reports, and how
//! the `scan.match_case_insensitive` policy reaches the reference parser.

mod support;

use std::path::{Path, PathBuf};

use tudu::parser::ParseOptions;
use tudu::scanner::{self, ScanOptions};
use tudu::{TodoItem, TodoReference};

use support::TempTree;

fn scan(contents: &str, name: &str) -> Vec<TodoItem> {
    let tree = TempTree::new("parser-refs");
    let path = tree.write(name, contents);
    scanner::scan_path(&path).expect("scan succeeds")
}

fn references(contents: &str, name: &str) -> Vec<TodoReference> {
    scan(contents, name)
        .into_iter()
        .map(|todo| todo.reference.expect("a scanned TODO has a reference"))
        .collect()
}

fn tracked(id: &str) -> TodoReference {
    TodoReference::Tracked(id.to_string())
}

fn fixture(name: &str) -> PathBuf {
    Path::new("tests/fixtures/repo").join(name)
}

/// VAL-PARSE-151
#[test]
fn a_todo_after_code_on_the_same_line_is_parsed() {
    let todos = scan(
        "let x = 5; // TODO(TASK-501): inject dependencies\n",
        "app.rs",
    );

    assert_eq!(todos.len(), 1);
    assert_eq!(todos[0].line_number, 1);
    assert_eq!(todos[0].reference, Some(tracked("TASK-501")));
}

/// VAL-PARSE-155, VAL-PARSE-156, VAL-PARSE-191
#[test]
fn markers_outside_comments_are_never_parsed() {
    for (contents, name) in [
        (
            "console.log(\"This TODO is inside a string, not a comment\");\n",
            "app.js",
        ),
        (
            "let TODO = \"this is a variable, not a comment\";\n",
            "app.js",
        ),
        ("let TODO = 5;\n", "app.js"),
        ("function todoApp() {\n}\n", "app.js"),
        ("message = 'TODO: not a comment'\n", "app.py"),
    ] {
        assert!(scan(contents, name).is_empty(), "{contents}");
    }
}

/// VAL-PARSE-158
#[test]
fn a_todo_on_a_block_comment_continuation_line_is_parsed() {
    let todos = scan(
        "/*\n * TODO(TASK-777): multi-line block comment\n * with more prose\n */\n",
        "app.rs",
    );

    assert_eq!(todos.len(), 1);
    assert_eq!(todos[0].line_number, 2);
    assert_eq!(todos[0].reference, Some(tracked("TASK-777")));
    assert_eq!(
        (todos[0].comment_start_line, todos[0].comment_end_line),
        (1, 4)
    );
}

/// VAL-PARSE-190
#[test]
fn every_comment_style_reaches_the_parser() {
    for (contents, name) in [
        ("// TODO(TASK-1): x\n", "app.rs"),
        ("/* TODO(TASK-1): x\n", "app.rs"),
        ("/* TODO(TASK-1): x */\n", "app.rs"),
        ("# TODO(TASK-1): x\n", "app.py"),
        ("<!-- TODO(TASK-1): x\n", "page.html"),
        ("// FIXME(TASK-1): x\n", "app.rs"),
        ("/* FIXME(TASK-1): x */\n", "app.rs"),
        ("# FIXME(TASK-1): x\n", "app.py"),
        ("<!-- FIXME(TASK-1): x -->\n", "page.html"),
    ] {
        assert_eq!(
            references(contents, name),
            [tracked("TASK-1")],
            "{contents}"
        );
    }
}

/// VAL-PARSE-160, VAL-PARSE-161, VAL-PARSE-162, VAL-PARSE-192: a marker in any
/// case still yields the same reference. The scan only reports the unconventional
/// spellings when `scan.match_case_insensitive` is on (VAL-SCAN-032).
#[test]
fn markers_in_any_case_yield_the_same_reference() {
    let relaxed = ScanOptions {
        case_insensitive: true,
        ..ScanOptions::default()
    };

    for marker in ["TODO", "todo", "Todo", "tOdO", "FIXME", "fixme", "Fixme"] {
        let tree = TempTree::new("parser-marker-any-case");
        let path = tree.write("app.rs", &format!("// {marker}(TASK-1): x\n"));
        let todos = scanner::scan_path_with(&path, &relaxed).expect("scan succeeds");

        assert_eq!(todos.len(), 1, "{marker}");
        assert_eq!(todos[0].reference, Some(tracked("TASK-1")), "{marker}");
    }
}

/// VAL-PARSE-193
#[test]
fn line_numbers_are_one_indexed() {
    let todos = scan(
        "fn main() {}\n// TODO(TASK-1): second line\n\n// TODO: fourth line\n",
        "app.rs",
    );

    assert_eq!(todos.len(), 2);
    assert_eq!(todos[0].line_number, 2);
    assert_eq!(todos[1].line_number, 4);
}

/// VAL-PARSE-010, VAL-PARSE-011, VAL-PARSE-040, VAL-PARSE-046,
/// VAL-PARSE-060: every reference form survives a full scan.
#[test]
fn every_reference_form_is_classified_by_a_scan() {
    let contents = concat!(
        "// TODO: untracked\n",
        "// TODO(alice): a person\n",
        "// TODO(TASK-1): shorthand\n",
        "// TODO(#42): project-local\n",
        "// TODO(gh:org/repo#7): github\n",
        "// TODO(jira:PROJ-9): jira\n",
        "// TODO TASK-2: legacy\n",
        "// FIXME BUG-3: legacy fixme\n",
        "// TODO(new=\"Create the service\"): new\n",
        "// TODO(new): new without a title\n",
    );

    assert_eq!(
        references(contents, "app.rs"),
        [
            TodoReference::Untracked,
            TodoReference::Untracked,
            tracked("TASK-1"),
            tracked("#42"),
            tracked("gh:org/repo#7"),
            tracked("jira:PROJ-9"),
            tracked("TASK-2"),
            tracked("BUG-3"),
            TodoReference::New {
                title: Some("Create the service".to_string())
            },
            TodoReference::New { title: None },
        ]
    );
}

/// VAL-PARSE-059: the configured case policy reaches the reference parser.
#[test]
fn the_scan_case_policy_relaxes_id_matching() {
    let tree = TempTree::new("parser-case");
    let path = tree.write("app.rs", "// todo(task-123): lowercase everything\n");

    let strict = scanner::scan_path_with(&path, &ScanOptions::default()).expect("scan succeeds");
    assert!(strict.is_empty(), "{strict:?}");

    let relaxed = ScanOptions {
        case_insensitive: true,
        ..ScanOptions::default()
    };
    assert_eq!(
        relaxed.parse_options(),
        ParseOptions {
            case_insensitive: true
        }
    );

    let todos = scanner::scan_path_with(&path, &relaxed).expect("scan succeeds");
    assert_eq!(todos.len(), 1);
    assert_eq!(todos[0].reference, Some(tracked("task-123")));
}

/// VAL-PARSE-163: a lower-case marker does not relax the ID on its own.
#[test]
fn a_lowercase_marker_keeps_the_uppercase_id_requirement() {
    let relaxed_markers = ScanOptions {
        case_insensitive: false,
        ..ScanOptions::default()
    };
    let tree = TempTree::new("parser-marker-case");
    let path = tree.write("app.rs", "// TODO(task-123): lowercase ID only\n");

    let todos = scanner::scan_path_with(&path, &relaxed_markers).expect("scan succeeds");
    assert_eq!(todos.len(), 1);
    assert_eq!(todos[0].reference, Some(TodoReference::Untracked));
}

/// VAL-PARSE-183: the legacy forms in the committed fixture are tracked, and the
/// deliberately invalid references next to them are not.
#[test]
fn the_fixture_repo_classifies_its_references() {
    let todos = scanner::scan_path(&fixture("main.js")).expect("scan succeeds");

    let by_line = |line: usize| {
        todos
            .iter()
            .find(|todo| todo.line_number == line)
            .unwrap_or_else(|| panic!("a TODO on line {line}"))
    };

    assert_eq!(by_line(28).reference, Some(tracked("TASK-567")));
    assert_eq!(by_line(29).reference, Some(tracked("BUG-890")));
    assert_eq!(by_line(22).reference, Some(TodoReference::Untracked));
    assert_eq!(by_line(23).reference, Some(TodoReference::Untracked));
    assert_eq!(by_line(40).reference, Some(tracked("TASK-777")));
}

/// VAL-PARSE-030, VAL-PARSE-031, VAL-PARSE-032, VAL-PARSE-033: FIXME behaves
/// exactly like TODO through a scan.
#[test]
fn fixme_is_parsed_exactly_like_todo() {
    for template in [
        "// {}: untracked\n",
        "// {}(BUG-456): tracked\n",
        "// {} BUG-456: legacy\n",
        "/* {}(BUG-456): block */\n",
        "// {}(new=\"Fix crash on startup\"): new\n",
        "// {}(BUG-456, labels=critical,urgent): attributes\n",
    ] {
        let todo = scan(&template.replace("{}", "TODO"), "app.rs");
        let fixme = scan(&template.replace("{}", "FIXME"), "app.rs");

        assert_eq!(todo.len(), 1, "{template}");
        assert_eq!(fixme.len(), 1, "{template}");
        assert_eq!(todo[0].reference, fixme[0].reference, "{template}");
        assert_eq!(todo[0].attributes, fixme[0].attributes, "{template}");
    }
}

/// VAL-PARSE-122, VAL-PARSE-123: a malformed TODO is reported as untracked and
/// never aborts the scan of the file it sits in.
#[test]
fn malformed_todos_do_not_disturb_their_neighbours() {
    let contents = concat!(
        "// TODO(TASK-1: missing close paren\n",
        "// TODO)TASK-2(: reversed parens\n",
        "// TODO(, bidir): no ID\n",
        "// TODO(TASK-3): well formed\n",
    );

    let todos = scan(contents, "app.rs");
    assert_eq!(todos.len(), 4);
    assert_eq!(
        todos
            .iter()
            .map(|todo| todo.reference.clone().expect("a reference"))
            .collect::<Vec<_>>(),
        [
            TodoReference::Untracked,
            TodoReference::Untracked,
            TodoReference::Untracked,
            tracked("TASK-3"),
        ]
    );
}
