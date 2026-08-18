//! File-walker integration tests.
//!
//! These exercise the library API ([`tudu::scanner`]) against throwaway trees:
//! ignore rules, configured globs, and the edge cases a real repository throws
//! at a scanner (binary files, empty files, unreadable files, exotic paths).

mod support;

use std::path::{Path, PathBuf};

use support::{TempTree, relative_paths};
use tudu::scanner::{self, ScanOptions};

fn options(ignore: &[&str], include: &[&str]) -> ScanOptions {
    ScanOptions {
        ignore: ignore.iter().map(|value| value.to_string()).collect(),
        include: include.iter().map(|value| value.to_string()).collect(),
        ..ScanOptions::default()
    }
}

fn walked(tree: &TempTree, options: &ScanOptions) -> Vec<String> {
    let files: Vec<PathBuf> = scanner::walk_files(tree.path(), options).expect("walk succeeds");
    relative_paths(tree.path(), &files)
}

/// VAL-SCAN-001
#[test]
fn nested_directories_are_walked_with_correct_paths_and_line_numbers() {
    let tree = TempTree::new("nested");
    tree.write("root.rs", "// TODO(TASK-1): at the root\n");
    tree.write(
        "a/b/c/d/deep.rs",
        "fn deep() {}\n\n    // TODO(TASK-2): four levels down\n",
    );

    let todos = scanner::scan_path(tree.path()).expect("scan succeeds");
    assert_eq!(todos.len(), 2);

    let deep = todos
        .iter()
        .find(|todo| todo.issue_ref() == Some("TASK-2"))
        .expect("the deep TODO is reported");
    assert_eq!(deep.line_number, 3);
    assert_eq!(
        deep.file_path.strip_prefix(tree.path()).unwrap(),
        Path::new("a/b/c/d/deep.rs")
    );
}

/// VAL-SCAN-001
#[test]
fn a_missing_path_is_an_error_instead_of_an_empty_scan() {
    let tree = TempTree::new("missing");
    let error = scanner::scan_path(&tree.join("nope")).expect_err("a missing path fails");
    assert!(error.to_string().contains("does not exist"), "{error}");
}

/// VAL-SCAN-002
#[test]
fn gitignore_directories_files_and_globs_are_respected() {
    let tree = TempTree::new("gitignore");
    tree.write(
        ".gitignore",
        "ignored_dir/\nignored_file.rs\n*.generated.rs\n!keep.generated.rs\n",
    );
    tree.write("kept.rs", "// TODO: kept\n");
    tree.write("ignored_file.rs", "// TODO: ignored by name\n");
    tree.write("ignored_dir/nested.rs", "// TODO: ignored by directory\n");
    tree.write("src/api.generated.rs", "// TODO: ignored by glob\n");
    tree.write("src/keep.generated.rs", "// TODO: restored by negation\n");

    assert_eq!(
        walked(&tree, &ScanOptions::default()),
        ["kept.rs", "src/keep.generated.rs"]
    );
}

/// VAL-SCAN-003
#[test]
fn tuduignore_rules_apply_to_their_own_subtree() {
    let tree = TempTree::new("tuduignore");
    tree.write(".tuduignore", "vendor/\nnotes.rs\n*.tmp.rs\n");
    tree.write("keep.rs", "// TODO: kept\n");
    tree.write("vendor/lib.rs", "// TODO: ignored directory\n");
    tree.write("deep/notes.rs", "// TODO: ignored by name at any depth\n");
    tree.write("deep/scratch.tmp.rs", "// TODO: ignored by glob\n");
    tree.write("deep/keep.rs", "// TODO: kept\n");
    tree.write("sub/.tuduignore", "local.rs\n");
    tree.write("sub/local.rs", "// TODO: ignored by the nested rule\n");
    tree.write(
        "other/local.rs",
        "// TODO: outside the nested rule's scope\n",
    );

    assert_eq!(
        walked(&tree, &ScanOptions::default()),
        ["deep/keep.rs", "keep.rs", "other/local.rs"]
    );
}

/// VAL-SCAN-004
#[test]
fn configured_ignore_globs_are_applied_on_top_of_vcs_rules() {
    let tree = TempTree::new("config-ignore");
    tree.write(".gitignore", "target/\n");
    tree.write("src/lib.rs", "// TODO: kept\n");
    tree.write("vendor/lib/mod.rs", "// TODO: ignored by vendor/**\n");
    tree.write("src/api.generated.rs", "// TODO: ignored by glob\n");
    tree.write("fixtures/ignored.py", "# TODO: ignored by glob\n");
    tree.write("fixtures/kept.py", "# TODO: kept\n");
    tree.write("target/debug/build.rs", "// TODO: ignored by .gitignore\n");

    let options = options(
        &["vendor/**", "**/*.generated.rs", "fixtures/ignored.*"],
        &[],
    );
    assert_eq!(walked(&tree, &options), ["fixtures/kept.py", "src/lib.rs"]);
}

/// VAL-SCAN-005
#[test]
fn an_include_allowlist_narrows_the_scan_without_reviving_ignored_files() {
    let tree = TempTree::new("config-include");
    tree.write(".gitignore", "src/secret.rs\n");
    tree.write("src/lib.rs", "// TODO: allowlisted\n");
    tree.write("src/secret.rs", "// TODO: ignored and allowlisted\n");
    tree.write("notes.md", "<!-- TODO: allowlisted -->\n");
    tree.write("tests/cli.rs", "// TODO: supported but not allowlisted\n");

    let options = options(&[], &["src/**", "*.md"]);
    assert_eq!(walked(&tree, &options), ["notes.md", "src/lib.rs"]);

    // Without an allowlist the same tree yields the non-ignored files.
    assert_eq!(
        walked(&tree, &ScanOptions::default()),
        ["notes.md", "src/lib.rs", "tests/cli.rs"]
    );
}

/// VAL-SCAN-017
#[test]
fn the_case_policy_decides_which_extensions_are_walked() {
    let tree = TempTree::new("case-extensions");
    tree.write("lower.rs", "// TODO: always scanned\n");
    tree.write(
        "upper.RS",
        "// TODO: only with the case-insensitive policy\n",
    );
    tree.write(
        "mixed.Py",
        "# TODO: only with the case-insensitive policy\n",
    );

    assert_eq!(walked(&tree, &ScanOptions::default()), ["lower.rs"]);

    let insensitive = ScanOptions {
        case_insensitive: true,
        ..ScanOptions::default()
    };
    assert_eq!(
        walked(&tree, &insensitive),
        ["lower.rs", "mixed.Py", "upper.RS"]
    );
    assert_eq!(
        scanner::scan_path_with(tree.path(), &insensitive)
            .expect("scan succeeds")
            .len(),
        3
    );
}

/// VAL-SCAN-032
#[test]
fn the_case_policy_decides_which_markers_are_reported() {
    let tree = TempTree::new("case-markers");
    tree.write(
        "app.rs",
        "// TODO: upper case\n// todo: lower case\n/* FixMe: mixed case */\n",
    );

    let strict = scanner::scan_path(tree.path()).expect("scan succeeds");
    assert_eq!(strict.len(), 1);
    assert_eq!(strict[0].line_number, 1);

    let relaxed = scanner::scan_path_with(
        tree.path(),
        &ScanOptions {
            case_insensitive: true,
            ..ScanOptions::default()
        },
    )
    .expect("scan succeeds");
    assert_eq!(
        relaxed
            .iter()
            .map(|todo| todo.line_number)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
}

/// VAL-SCAN-018, VAL-SCAN-019
#[test]
fn only_recognized_file_types_are_walked() {
    let tree = TempTree::new("file-types");
    tree.write("app.rs", "// TODO: supported\n");
    tree.write("notes.unknownext", "// TODO: unsupported extension\n");
    tree.write("Makefile", "# TODO: recognized name\nall:\n");
    tree.write("Dockerfile", "# TODO: recognized name\n");
    tree.write("NOTES", "TODO: arbitrary extensionless file\n");

    assert_eq!(
        walked(&tree, &ScanOptions::default()),
        ["Dockerfile", "Makefile", "app.rs"]
    );

    let todos = scanner::scan_path(tree.path()).expect("scan succeeds");
    assert_eq!(todos.len(), 3);
    assert!(
        !todos
            .iter()
            .any(|todo| todo.file_path.ends_with("notes.unknownext")),
        "{todos:?}"
    );
}

/// VAL-SCAN-020, VAL-SCAN-021
#[test]
fn empty_and_binary_files_do_not_disturb_their_neighbours() {
    let tree = TempTree::new("binary");
    tree.write("control.rs", "// TODO(TASK-1): the text control\n");
    tree.write("empty.rs", "");
    tree.write("blank.py", "\n\n\n");
    tree.write_bytes(
        "payload.rs",
        b"// TODO: never reported\n\x00\x01\x02binary\x00payload\n",
    );
    tree.write_bytes("latin1.rs", b"// TODO: never reported\n// caf\xe9\n");

    let todos = scanner::scan_path(tree.path()).expect("scan succeeds");
    assert_eq!(todos.len(), 1, "{todos:?}");
    assert_eq!(todos[0].issue_ref(), Some("TASK-1"));
    assert!(todos[0].file_path.ends_with("control.rs"));
}

/// VAL-SCAN-033
#[test]
fn an_unterminated_block_comment_stays_inside_its_own_file() {
    let tree = TempTree::new("unterminated");
    tree.write(
        "broken.c",
        "int main() { return 0; }\n/* TODO(TASK-7): the block is never closed\nstill inside the comment\n",
    );
    tree.write(
        "neighbour.rs",
        "let message = \"TODO: inside a string\";\n// TODO(TASK-8): a real marker\n",
    );

    let todos = scanner::scan_path(tree.path()).expect("scan succeeds");
    let refs: Vec<Option<&str>> = todos.iter().map(|todo| todo.issue_ref()).collect();
    assert_eq!(refs, [Some("TASK-7"), Some("TASK-8")]);
    assert!(todos[0].spans_multiple_lines());
    assert_eq!(todos[0].comment_end_line, 3);
}

/// VAL-SCAN-006
#[test]
fn parallel_walks_produce_identical_records() {
    let tree = TempTree::new("parallel");
    for directory in 0..6 {
        for file in 0..10 {
            tree.write(
                &format!("pkg{directory}/mod{file}.rs"),
                &format!(
                    "// TODO(TASK-{directory}{file}): first\nfn main() {{}}\n// FIXME: second\n/* TODO: third */\n"
                ),
            );
        }
    }

    let baseline = scanner::scan_path_with(tree.path(), &ScanOptions::default().with_threads(1))
        .expect("scan succeeds");
    assert_eq!(baseline.len(), 180);

    for threads in [1, 2, 4, 8] {
        for _ in 0..2 {
            let repeated =
                scanner::scan_path_with(tree.path(), &ScanOptions::default().with_threads(threads))
                    .expect("scan succeeds");
            assert_eq!(repeated, baseline, "threads={threads}");
        }
    }
}

/// VAL-SCAN-030, VAL-SCAN-031
#[test]
fn records_keep_their_text_attributes_and_coordinates() {
    let tree = TempTree::new("records");
    tree.write(
        "app.rs",
        concat!(
            "fn main() {\n",
            "    // TODO: plain and untracked\n",
            "    // TODO(alice): a person is not a reference\n",
            "        // TODO(TASK-1, labels=api,rest, status=\"In Progress\"): tracked\n",
            "    // TODO TASK-2: legacy form\n",
            "}\n",
        ),
    );

    let todos = scanner::scan_path(tree.path()).expect("scan succeeds");
    assert_eq!(todos.len(), 4);

    assert_eq!(todos[0].comment_text, "TODO: plain and untracked");
    assert_eq!(todos[0].indentation, "    ");
    assert_eq!(todos[0].line_number, 2);
    assert!(!todos[0].is_tracked());
    assert!(!todos[1].is_tracked(), "{:?}", todos[1].reference);

    let tracked = &todos[2];
    assert_eq!(tracked.line_number, 4);
    assert_eq!(tracked.indentation, "        ");
    assert_eq!(tracked.issue_ref(), Some("TASK-1"));
    let attributes = tracked
        .attributes
        .as_ref()
        .expect("the tracked TODO has attributes");
    assert_eq!(
        attributes.get("labels"),
        Some(&tudu::TodoAttributeValue::List(vec![
            "api".to_string(),
            "rest".to_string()
        ]))
    );
    // Quote stripping itself belongs to the attribute parser; what matters here
    // is that the value stays attached to this comment.
    let status = attributes.get("status").expect("status is attached");
    assert!(
        matches!(status, tudu::TodoAttributeValue::Text(text) if text.contains("In Progress")),
        "{status:?}"
    );

    // Attributes never leak into the neighbouring comments.
    assert!(
        todos[0]
            .attributes
            .as_ref()
            .is_none_or(|map| map.is_empty())
    );
    assert!(
        todos[3]
            .attributes
            .as_ref()
            .is_none_or(|map| map.is_empty())
    );
}

/// VAL-SCAN-036
#[test]
fn naming_a_file_scans_only_that_file() {
    let tree = TempTree::new("single-file");
    let target = tree.write("app.rs", "// TODO(TASK-1): the requested file\n");
    tree.write("sibling.rs", "// TODO(TASK-2): an unrelated sibling\n");
    tree.write(".tuduignore", "app.rs\n");

    let todos = scanner::scan_path(&target).expect("scan succeeds");
    assert_eq!(todos.len(), 1);
    assert_eq!(todos[0].issue_ref(), Some("TASK-1"));
}

/// VAL-SCAN-036
#[test]
fn naming_a_binary_file_reports_nothing_rather_than_failing() {
    let tree = TempTree::new("single-binary");
    let target = tree.write_bytes("payload.rs", b"// TODO: never reported\n\x00\x00\n");
    assert!(
        scanner::scan_path(&target)
            .expect("scan succeeds")
            .is_empty()
    );
}

/// VAL-SCAN-022
#[cfg(unix)]
#[test]
fn a_non_utf8_path_neither_panics_nor_corrupts_other_records() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let tree = TempTree::new("non-utf8");
    tree.write("control.rs", "// TODO(TASK-1): the text control\n");

    let exotic = tree.path().join(OsStr::from_bytes(b"caf\xe9.rs"));
    if std::fs::write(&exotic, "// TODO(TASK-2): a path that is not UTF-8\n").is_err() {
        // APFS and other filesystems reject non-UTF-8 file names outright.
        eprintln!("skipped: this filesystem rejects non-UTF-8 file names");
        return;
    }

    let todos = scanner::scan_path(tree.path()).expect("scan succeeds");
    assert_eq!(todos.len(), 2, "{todos:?}");

    let control = todos
        .iter()
        .find(|todo| todo.file_path.ends_with("control.rs"))
        .expect("the control record survives");
    assert_eq!(control.issue_ref(), Some("TASK-1"));

    let exotic_todo = todos
        .iter()
        .find(|todo| todo.file_path.to_str().is_none())
        .expect("the non-UTF-8 path is reported");
    assert_eq!(exotic_todo.issue_ref(), Some("TASK-2"));
    assert!(
        exotic_todo.file_path.display().to_string().contains("caf"),
        "{}",
        exotic_todo.file_path.display()
    );
}

/// An unreadable file is skipped with a warning instead of failing the scan.
#[cfg(unix)]
#[test]
fn an_unreadable_file_does_not_abort_a_directory_scan() {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    let tree = TempTree::new("unreadable");
    tree.write("control.rs", "// TODO(TASK-1): the text control\n");
    let locked = tree.write("locked.rs", "// TODO(TASK-2): unreadable\n");
    fs::set_permissions(&locked, Permissions::from_mode(0o000)).expect("permissions can be set");

    if fs::read(&locked).is_ok() {
        // Running as a user that bypasses permissions (root, or a filesystem
        // that does not enforce them).
        eprintln!("skipped: the unreadable file is still readable here");
        return;
    }

    let todos = scanner::scan_path(tree.path()).expect("scan succeeds");
    fs::set_permissions(&locked, Permissions::from_mode(0o644)).expect("permissions can be reset");

    assert_eq!(todos.len(), 1, "{todos:?}");
    assert_eq!(todos[0].issue_ref(), Some("TASK-1"));
}
