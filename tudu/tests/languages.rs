//! Language coverage and comment extraction across every registered language.
//!
//! Covers VAL-SCAN-006 through VAL-SCAN-016, VAL-SCAN-023 through
//! VAL-SCAN-029, and VAL-SCAN-034.

use std::path::{Path, PathBuf};

use tudu::TodoMarker;
use tudu::scanner::languages::{LANGUAGES, Language};
use tudu::scanner::{find_todos, scan_path};

/// The TODOs of an in-memory file, read with the language of `path`.
fn todos(path: &str, contents: &str) -> Vec<tudu::TodoItem> {
    find_todos(contents, Path::new(path))
}

/// Asserts that `contents` yields markers on exactly `expected_lines`.
fn assert_marker_lines(path: &str, contents: &str, expected_lines: &[usize]) {
    let found: Vec<usize> = todos(path, contents)
        .iter()
        .map(|todo| todo.line_number)
        .collect();
    assert_eq!(found, expected_lines, "{path}\n{contents}");
}

/// A sample file name for a language, by extension or by registered name.
fn sample_path(language: &Language) -> String {
    match (language.extensions.first(), language.filenames.first()) {
        (Some(extension), _) => format!("sample.{extension}"),
        (None, Some(filename)) => (*filename).to_string(),
        (None, None) => unreachable!("every language is selectable"),
    }
}

// --- Registry coverage -----------------------------------------------------

/// VAL-SCAN-007 .. VAL-SCAN-016: every registered language extracts a marker
/// from each of its comment styles, and never from plain code.
#[test]
fn every_registered_language_extracts_todos_from_its_own_comment_styles() {
    for language in LANGUAGES {
        let path = sample_path(language);

        if let Some(prefix) = language.line_comments.first() {
            let contents = format!("{prefix} TODO: fix\n");
            assert_marker_lines(&path, &contents, &[1]);
        }

        if let Some(block) = language.block_comments.first() {
            let contents = format!("{}\nTODO: fix\n{}\n", block.open, block.close);
            assert_marker_lines(&path, &contents, &[2]);
        }

        assert!(
            todos(&path, "just plain TODO text here\n").is_empty(),
            "{} reported a marker outside a comment",
            language.name
        );
    }
}

#[test]
fn registry_covers_at_least_fifty_languages() {
    assert!(
        LANGUAGES.len() >= 50,
        "expected 50+ languages, found {}",
        LANGUAGES.len()
    );
}

// --- Comment style families ------------------------------------------------

/// VAL-SCAN-007
#[test]
fn slash_comment_languages_extract_markers() {
    let contents = "code();  // TODO: fix\n/* FIXME: block */\nlet s = \"// TODO: nope\";\n";
    for extension in [
        "rs", "c", "cpp", "java", "js", "ts", "go", "swift", "kt", "scala", "cs", "d", "dart", "m",
        "zig", "odin", "v", "sol", "proto", "graphql",
    ] {
        assert_marker_lines(&format!("sample.{extension}"), contents, &[1, 2]);
    }
}

/// VAL-SCAN-008
#[test]
fn hash_comment_languages_extract_markers() {
    let contents = "value = 1  # TODO: fix\ntext = \"# FIXME: nope\"\n";
    for path in [
        "sample.py",
        "sample.rb",
        "sample.sh",
        "sample.bash",
        "sample.zsh",
        "sample.yaml",
        "sample.toml",
        "sample.pl",
        "sample.r",
        "sample.mk",
        "sample.tf",
        "sample.nim",
        "sample.cr",
        "Makefile",
        "Dockerfile",
    ] {
        assert_marker_lines(path, contents, &[1]);
    }
}

/// VAL-SCAN-009
#[test]
fn dash_comment_languages_extract_markers() {
    let contents = "value -- TODO: fix\n{- FIXME: block -}\nstr = \"-- TODO: nope\"\n";
    for extension in ["hs", "sql", "lua", "adb"] {
        assert_marker_lines(&format!("sample.{extension}"), contents, &[1, 2]);
    }

    assert_marker_lines("sample.lua", "--[[\nTODO: long block\n]]\n", &[2]);
}

/// VAL-SCAN-010
#[test]
fn parenthesized_block_comment_languages_extract_markers() {
    let contents = "(* TODO: fix *)\n(*\n FIXME: inner\n*)\nlet p = \"(* TODO: nope *)\"\n";
    for extension in ["ml", "pas", "wl", "applescript"] {
        assert_marker_lines(&format!("sample.{extension}"), contents, &[1, 3]);
    }
}

/// VAL-SCAN-011
#[test]
fn semicolon_comment_languages_extract_markers() {
    let contents = "(setq x 1) ; TODO: fix\n(print \"; FIXME: nope\")\n";
    for extension in ["lisp", "scm", "clj", "el", "asm"] {
        assert_marker_lines(&format!("sample.{extension}"), contents, &[1]);
    }

    assert!(todos("sample.lisp", "(char= c #\\;) (list \"TODO\")\n").is_empty());
}

/// VAL-SCAN-012
#[test]
fn percent_comment_languages_extract_markers() {
    let contents = "X = 1, % TODO: fix\nS = \"% FIXME: nope\".\n";
    for extension in ["erl", "pl", "m"] {
        assert_marker_lines(&format!("sample.{extension}"), contents, &[1]);
    }

    // LaTeX has no string literals; an escaped percent is not a comment.
    assert_marker_lines(
        "sample.tex",
        "% TODO: cite this\n100\\% FIXME: nope\n",
        &[1],
    );
}

/// VAL-SCAN-013
#[test]
fn markup_languages_extract_markers() {
    let contents = "<!-- TODO: fix -->\n<p>TODO: visible text</p>\n<!--\n FIXME: inner\n-->\n";
    for extension in ["html", "xml", "md", "twig", "vue", "svelte"] {
        assert_marker_lines(&format!("sample.{extension}"), contents, &[1, 4]);
    }
}

/// VAL-SCAN-014
#[test]
fn docstring_block_comments_extract_markers() {
    assert_marker_lines(
        "sample.py",
        "\"\"\"\nTODO(TASK-1): document me\n\"\"\"\n",
        &[2],
    );
    assert_marker_lines("sample.py", "'''\nFIXME: document me\n'''\n", &[2]);
    assert!(todos("sample.py", "sql = \"\"\"SELECT 1 TODO: nope\"\"\"\n").is_empty());
}

/// VAL-SCAN-015
#[test]
fn apostrophe_comment_languages_extract_markers() {
    let contents = "Dim s As String = \"it's TODO free\" ' TODO: fix\n' FIXME: rewrite\n";
    for extension in ["vb", "vbs", "bas"] {
        assert_marker_lines(&format!("sample.{extension}"), contents, &[1, 2]);
    }
}

/// VAL-SCAN-016
#[test]
fn equals_delimited_block_comments_extract_markers() {
    assert_marker_lines(
        "sample.rb",
        "=begin\nTODO(TASK-1): notes\n=end\nputs 1\n",
        &[2],
    );
    assert_marker_lines("sample.pl", "=pod\nFIXME: notes\n=cut\n", &[2]);

    // Indented delimiters are not valid block comments.
    assert!(todos("sample.rb", "  =begin\n  TODO: nope\n  =end\n").is_empty());
}

// --- Extraction behavior ---------------------------------------------------

/// VAL-SCAN-023
#[test]
fn inline_comments_after_code_exclude_the_code() {
    let found = todos(
        "sample.rs",
        "let total = sum(a, b); // TODO(TASK-1): rename\n",
    );
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].line_number, 1);
    assert_eq!(found[0].comment_text, "TODO(TASK-1): rename");
    assert_eq!(found[0].issue_ref(), Some("TASK-1"));
    assert!(!found[0].line_content.contains("sum(a, b)"));
}

/// VAL-SCAN-024
#[test]
fn single_line_block_comments_produce_exactly_one_record() {
    for (path, contents) in [
        ("sample.rs", "/* TODO: fix */"),
        ("sample.hs", "{- TODO: fix -}"),
        ("sample.ml", "(* TODO: fix *)"),
        ("sample.html", "<!-- TODO: fix -->"),
    ] {
        let found = todos(path, contents);
        assert_eq!(found.len(), 1, "{path}");
        assert_eq!(found[0].comment_text, "TODO: fix", "{path}");
        assert!(!found[0].comment_text.contains("*/"), "{path}");
    }
}

/// VAL-SCAN-025
#[test]
fn multiline_block_comments_report_each_marker_once_with_the_full_span() {
    let contents = "code();\n/*\n * TODO(TASK-1): first\n * prose\n * FIXME(BUG-2): second\n */\n";
    let found = todos("sample.rs", contents);

    assert_eq!(found.len(), 2);
    assert_eq!(found[0].line_number, 3);
    assert_eq!(found[1].line_number, 5);
    assert_eq!(found[0].marker, TodoMarker::Todo);
    assert_eq!(found[1].marker, TodoMarker::Fixme);
    for todo in &found {
        assert_eq!((todo.comment_start_line, todo.comment_end_line), (2, 6));
        assert!(todo.spans_multiple_lines());
    }
}

/// VAL-SCAN-026
#[test]
fn multiple_comments_on_one_line_keep_source_order() {
    let found = todos(
        "sample.rs",
        "/* TODO: a */ work(); /* FIXME: b */ // TODO: c\n",
    );
    let texts: Vec<&str> = found
        .iter()
        .map(|todo| todo.comment_text.as_str())
        .collect();
    assert_eq!(texts, ["TODO: a", "FIXME: b", "TODO: c"]);
}

/// VAL-SCAN-027
#[test]
fn comment_like_literals_are_never_reported() {
    for (path, contents) in [
        ("sample.rs", "let s = \"// TODO: nope\";\n"),
        ("sample.rs", "let s = r#\"/* TODO: nope */\"#;\n"),
        ("sample.rs", "let c = '/'; let d = '/';\n"),
        ("sample.py", "s = '# TODO: nope'\n"),
        ("sample.py", "s = \"\"\"# TODO: nope\"\"\"\n"),
        ("sample.js", "const re = /\\/\\/ TODO: nope/;\n"),
        ("sample.js", "const s = `// TODO: nope`;\n"),
        ("sample.sql", "SELECT '-- TODO: nope';\n"),
        ("sample.lisp", "(print \"; TODO: nope\")\n"),
        ("sample.erl", "io:format(\"% TODO: nope\").\n"),
        ("sample.vb", "Dim s = \"' TODO: nope\"\n"),
        ("sample.html", "<p>TODO: nope</p>\n"),
        ("sample.rs", "let todo_count = 1; let TODO: u8 = 2;\n"),
    ] {
        assert!(
            todos(path, contents).is_empty(),
            "{path} reported a marker for: {contents}"
        );
    }
}

/// VAL-SCAN-028
#[test]
fn markers_are_case_insensitive_but_respect_word_boundaries() {
    for spelling in ["TODO", "todo", "ToDo", "FIXME", "fixme", "FixMe"] {
        assert_marker_lines("sample.rs", &format!("// {spelling}: fix\n"), &[1]);
    }

    for line in [
        "// TODOING: nope",
        "// FIXME2: nope",
        "// TODOS: nope",
        "// aTODO: nope",
        "// TODO_LIST: nope",
    ] {
        assert!(todos("sample.rs", line).is_empty(), "{line}");
    }
}

/// VAL-SCAN-029
#[test]
fn fixme_behaves_exactly_like_todo() {
    let cases = [
        ("// {}: untracked", None),
        ("// {}(TASK-1): tracked", Some("TASK-1")),
        ("// {} TASK-1: legacy", Some("TASK-1")),
        ("code(); // {}(TASK-1): inline", Some("TASK-1")),
    ];

    for (template, expected_ref) in cases {
        let todo = todos("sample.rs", &template.replace("{}", "TODO"));
        let fixme = todos("sample.rs", &template.replace("{}", "FIXME"));

        assert_eq!(todo.len(), 1, "{template}");
        assert_eq!(fixme.len(), 1, "{template}");
        assert_eq!(todo[0].marker, TodoMarker::Todo, "{template}");
        assert_eq!(fixme[0].marker, TodoMarker::Fixme, "{template}");
        assert_eq!(todo[0].reference, fixme[0].reference, "{template}");
        assert_eq!(todo[0].issue_ref(), expected_ref, "{template}");
        assert_eq!(fixme[0].issue_ref(), expected_ref, "{template}");
    }

    let block = todos("sample.rs", "/*\n FIXME(TASK-1): multiline\n*/\n");
    assert_eq!(block.len(), 1);
    assert_eq!(block[0].line_number, 2);
    assert_eq!(block[0].issue_ref(), Some("TASK-1"));
}

// --- Mixed language trees --------------------------------------------------

fn language_fixture() -> PathBuf {
    PathBuf::from("tests/fixtures/languages")
}

/// The expected `(file, line)` records of the mixed-language fixture tree.
const EXPECTED_MIXED_RECORDS: &[(&str, usize)] = &[
    ("Dockerfile", 1),
    ("Makefile", 1),
    ("app.kt", 1),
    ("app.kt", 5),
    ("app.rs", 6),
    ("app.rs", 7),
    ("app.rs", 12),
    ("broken.c", 1),
    ("core.lisp", 1),
    ("job.scala", 1),
    ("job.scala", 5),
    ("legacy.vb", 1),
    ("legacy.vb", 2),
    ("lib.ml", 1),
    ("lib.ml", 4),
    ("main.zig", 1),
    ("main.zig", 5),
    ("notes.rb", 2),
    ("notes.rb", 5),
    ("page.html", 1),
    ("page.html", 4),
    ("parser.hs", 1),
    ("parser.hs", 4),
    ("parser.hs", 7),
    ("pod.pl", 2),
    ("query.sql", 1),
    ("report.tex", 1),
    ("service.py", 2),
    ("service.py", 8),
    ("service.py", 9),
    ("utils.lua", 1),
    ("utils.lua", 3),
    ("view.swift", 1),
    ("view.swift", 5),
    ("worker.erl", 1),
    ("worker.erl", 5),
];

fn mixed_records() -> Vec<(String, usize)> {
    scan_path(&language_fixture())
        .expect("scan succeeds")
        .iter()
        .map(|todo| {
            let name = todo
                .file_path
                .file_name()
                .expect("file name")
                .to_string_lossy()
                .to_string();
            (name, todo.line_number)
        })
        .collect()
}

/// VAL-SCAN-034
#[test]
fn mixed_language_tree_dispatches_each_file_to_its_own_language() {
    let expected: Vec<(String, usize)> = EXPECTED_MIXED_RECORDS
        .iter()
        .map(|(file, line)| ((*file).to_string(), *line))
        .collect();
    assert_eq!(mixed_records(), expected);
}

/// VAL-SCAN-034: an unterminated block comment stays inside its own file.
#[test]
fn block_comment_state_does_not_leak_between_files() {
    let records = mixed_records();
    let broken: Vec<&(String, usize)> = records
        .iter()
        .filter(|(file, _)| file == "broken.c")
        .collect();
    assert_eq!(broken.len(), 1);

    // Every other file still reports its own markers.
    assert!(
        records
            .iter()
            .any(|(file, line)| file == "core.lisp" && *line == 1)
    );
    assert!(
        records
            .iter()
            .any(|(file, line)| file == "legacy.vb" && *line == 2)
    );
}

/// VAL-SCAN-006
#[test]
fn repeated_scans_of_the_mixed_tree_are_identical() {
    let first = scan_path(&language_fixture()).expect("scan succeeds");
    for _ in 0..4 {
        let again = scan_path(&language_fixture()).expect("scan succeeds");
        assert_eq!(again, first);
    }

    let mut keys: Vec<(PathBuf, usize, String)> = first
        .iter()
        .map(|todo| {
            (
                todo.file_path.clone(),
                todo.line_number,
                todo.comment_text.clone(),
            )
        })
        .collect();
    let sorted = keys.clone();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), first.len(), "no duplicate records");
    assert_eq!(sorted, keys, "records are emitted in sorted order");
}
