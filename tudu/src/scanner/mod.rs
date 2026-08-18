//! File discovery and TODO extraction.
//!
//! [`scan_path`] accepts either a single file or a directory:
//!
//! - a **directory** is walked by [`walker`], so `.gitignore`, `.tuduignore`,
//!   and the `scan` section of `.tudu.yaml` all apply, and only files claimed by
//!   the language registry in [`languages`] are read;
//! - a **single file** is always read, even when no language claims its
//!   extension, because naming it is an explicit request. The permissive
//!   [`CommentSyntax::generic`] syntax is used in that case.
//!
//! Binary files are skipped with a warning rather than decoded, empty files
//! simply yield nothing, and an unreadable file inside a directory walk is
//! reported through `tracing` without aborting the scan.

pub mod extractor;
pub mod languages;
pub mod markers;
pub mod walker;

use std::fs;
use std::path::Path;

use crate::error::{Result, TuduError, check_scan_path};
use crate::parser::TodoItem;

pub use extractor::{CommentLine, CommentSpan, extract_comment_spans};
pub use languages::{
    BlockComment, CommentSyntax, LANGUAGES, Language, StringLiteral, is_supported_path,
    is_supported_path_with_case, language_for_path, languages_for_path,
    languages_for_path_with_case,
};
pub use markers::{MarkerMatch, find_markers, find_todos, find_todos_matching, find_todos_with};
pub use walker::{ScanOptions, TUDU_IGNORE_FILE, walk_files};

/// Scans a file or directory with the default options.
pub fn scan_path(path: &Path) -> Result<Vec<TodoItem>> {
    scan_path_with(path, &ScanOptions::default())
}

/// Scans a file or directory and returns its TODOs, sorted by file and line.
///
/// A path that does not exist (or is neither a file nor a directory) is an
/// error, so a typo never silently scans nothing.
pub fn scan_path_with(path: &Path, options: &ScanOptions) -> Result<Vec<TodoItem>> {
    check_scan_path(path)?;

    if path.is_file() {
        return scan_file_with(path, options);
    }
    scan_directory(path, options)
}

/// Scans a single file with the default options.
pub fn scan_file(path: &Path) -> Result<Vec<TodoItem>> {
    scan_file_with(path, &ScanOptions::default())
}

/// Scans a single file, regardless of whether its extension is registered.
///
/// Returns no TODOs for an empty or binary file; only an I/O failure (a missing
/// file, a permission error) is reported as an error.
pub fn scan_file_with(path: &Path, options: &ScanOptions) -> Result<Vec<TodoItem>> {
    let Some(contents) = read_text_file(path)? else {
        return Ok(Vec::new());
    };
    Ok(todos_in(&contents, path, options))
}

/// Reads a file as text, returning `None` when it holds binary content.
///
/// A file counts as binary when it contains a NUL byte or is not valid UTF-8.
/// Such a file is never decoded with replacement characters, so it cannot
/// produce phantom TODOs, and the reason is reported through `tracing`.
pub fn read_text_file(path: &Path) -> Result<Option<String>> {
    let bytes = fs::read(path).map_err(|err| TuduError::read_file(path, err))?;

    if bytes.contains(&0) {
        tracing::warn!(path = %path.display(), "skipping binary file: contains NUL bytes");
        return Ok(None);
    }

    match String::from_utf8(bytes) {
        Ok(contents) => Ok(Some(contents)),
        Err(_) => {
            tracing::warn!(path = %path.display(), "skipping binary file: not valid UTF-8");
            Ok(None)
        }
    }
}

/// Extracts the TODOs of one already-read file.
fn todos_in(contents: &str, path: &Path, options: &ScanOptions) -> Vec<TodoItem> {
    let syntax = CommentSyntax::for_path_with_case(path, options.case_insensitive)
        .unwrap_or_else(CommentSyntax::generic);
    find_todos_matching(
        contents,
        path,
        &syntax,
        options.case_sensitive_markers(),
        &options.parse_options(),
    )
}

/// Walks `directory` and scans every file the walker yields.
///
/// Files are read in parallel; results are grouped per file and the groups are
/// sorted by path afterwards, so the output of a scan does not depend on how the
/// walk was scheduled. Within a file, TODOs stay in source order.
fn scan_directory(directory: &Path, options: &ScanOptions) -> Result<Vec<TodoItem>> {
    let mut per_file = walker::for_each_file(directory, options, |path| {
        match scan_file_with(path, options) {
            Ok(todos) if todos.is_empty() => None,
            Ok(todos) => Some((path.to_path_buf(), todos)),
            Err(error) => {
                tracing::warn!(%error, "skipping file");
                None
            }
        }
    })?;

    per_file.sort_by(|(left, _), (right, _)| left.cmp(right));
    Ok(per_file.into_iter().flat_map(|(_, todos)| todos).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_a_single_file() {
        let todos = scan_path(Path::new("tests/fixtures/repo/test.rs")).expect("scan succeeds");
        assert_eq!(todos.len(), 5);
        assert_eq!(todos[0].line_number, 3);
        assert_eq!(todos.last().unwrap().issue_ref(), Some("TASK-1"));
    }

    /// VAL-SCAN-036
    #[test]
    fn scanning_a_file_ignores_its_siblings() {
        let todos = scan_path(Path::new("tests/fixtures/repo/app.py")).expect("scan succeeds");
        assert_eq!(todos.len(), 1);
        assert!(
            todos.iter().all(|todo| todo.file_path.ends_with("app.py")),
            "{todos:?}"
        );
    }

    /// VAL-SCAN-036
    #[test]
    fn an_explicitly_named_file_is_scanned_even_when_unsupported() {
        let todos =
            scan_path(Path::new("tests/fixtures/edge/notes.unknownext")).expect("scan succeeds");
        assert_eq!(todos.len(), 1);
        assert_eq!(todos[0].line_number, 2);
    }

    /// VAL-SCAN-018
    #[test]
    fn a_walked_unsupported_file_is_skipped() {
        let files = walk_files(Path::new("tests/fixtures/edge"), &ScanOptions::default())
            .expect("walk succeeds");
        assert!(
            !files.iter().any(|path| path.ends_with("notes.unknownext")),
            "{files:?}"
        );
    }

    /// VAL-SCAN-020
    #[test]
    fn empty_files_yield_nothing() {
        assert!(
            scan_path(Path::new("tests/fixtures/edge/empty.rs"))
                .expect("scan succeeds")
                .is_empty()
        );
    }

    /// VAL-SCAN-021
    #[test]
    fn binary_files_are_skipped_without_error() {
        for fixture in ["binary.rs", "latin1.rs"] {
            let path = format!("tests/fixtures/edge/{fixture}");
            let todos = scan_path(Path::new(&path)).expect("scan succeeds");
            assert!(todos.is_empty(), "{fixture}: {todos:?}");
        }
    }

    /// VAL-SCAN-021
    #[test]
    fn read_text_file_reports_binary_content_as_absent() {
        assert!(
            read_text_file(Path::new("tests/fixtures/edge/binary.rs"))
                .expect("read succeeds")
                .is_none()
        );
        assert!(
            read_text_file(Path::new("tests/fixtures/edge/plain.rs"))
                .expect("read succeeds")
                .is_some()
        );
    }

    #[test]
    fn unreadable_files_are_reported_as_errors() {
        let error = read_text_file(Path::new("tests/fixtures/edge/missing.rs"))
            .expect_err("a missing file cannot be read");
        assert!(matches!(error, TuduError::ReadFile { .. }), "{error:?}");
    }

    /// VAL-SCAN-019
    #[test]
    fn extensionless_names_use_their_registered_language() {
        for (fixture, line) in [("Makefile", 2), ("Dockerfile", 2)] {
            let path = format!("tests/fixtures/edge/{fixture}");
            let todos = scan_path(Path::new(&path)).expect("scan succeeds");
            assert_eq!(todos.len(), 1, "{fixture}");
            assert_eq!(todos[0].line_number, line, "{fixture}");
        }
    }

    /// VAL-SCAN-019
    #[test]
    fn arbitrary_extensionless_files_are_not_walked() {
        let files = walk_files(Path::new("tests/fixtures/edge"), &ScanOptions::default())
            .expect("walk succeeds");
        assert!(files.iter().any(|path| path.ends_with("Makefile")));
        assert!(files.iter().any(|path| path.ends_with("Dockerfile")));
        assert!(
            !files.iter().any(|path| path.ends_with("NOTES")),
            "{files:?}"
        );
    }

    #[test]
    fn scans_a_directory_and_honours_tuduignore() {
        let todos = scan_path(Path::new("tests/fixtures/repo")).expect("scan succeeds");

        let files: Vec<String> = todos
            .iter()
            .map(|todo| todo.file_path.display().to_string())
            .collect();
        assert!(files.iter().any(|file| file.ends_with("app.py")));
        assert!(files.iter().any(|file| file.ends_with("index.html")));
        assert!(files.iter().any(|file| file.ends_with("main.js")));
        assert!(files.iter().any(|file| file.ends_with("test.rs")));
        assert!(
            !files.iter().any(|file| file.ends_with("ignore.py")),
            "ignore.py is listed in .tuduignore"
        );
    }

    #[test]
    fn results_are_sorted_by_file_then_line() {
        let todos = scan_path(Path::new("tests/fixtures/repo")).expect("scan succeeds");
        let keys: Vec<_> = todos
            .iter()
            .map(|todo| (todo.file_path.clone(), todo.line_number))
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
    }

    /// VAL-SCAN-006
    #[test]
    fn directory_scans_are_deterministic_across_thread_counts() {
        let single = scan_path_with(
            Path::new("tests/fixtures/repo"),
            &ScanOptions::default().with_threads(1),
        )
        .expect("scan succeeds");
        let many = scan_path_with(
            Path::new("tests/fixtures/repo"),
            &ScanOptions::default().with_threads(8),
        )
        .expect("scan succeeds");

        assert_eq!(single, many);
        assert!(!single.is_empty());
    }

    /// VAL-SCAN-032
    #[test]
    fn the_case_policy_decides_which_markers_are_reported() {
        let contents = "// TODO: upper\n// todo: lower\n";
        let path = Path::new("a.rs");

        let sensitive = todos_in(contents, path, &ScanOptions::default());
        assert_eq!(sensitive.len(), 1);
        assert_eq!(sensitive[0].line_number, 1);

        let insensitive = todos_in(
            contents,
            path,
            &ScanOptions {
                case_insensitive: true,
                ..ScanOptions::default()
            },
        );
        assert_eq!(insensitive.len(), 2);
    }

    /// VAL-SCAN-017
    #[test]
    fn the_case_policy_decides_which_extensions_are_read() {
        let contents = "// TODO: fix\n";
        let path = Path::new("a.RS");

        // Without a language, the generic syntax still finds a `//` comment,
        // but the walker never offers the file in the first place.
        assert!(!is_supported_path_with_case(path, false));
        assert!(is_supported_path_with_case(path, true));
        assert_eq!(todos_in(contents, path, &ScanOptions::default()).len(), 1);
    }

    #[test]
    fn missing_paths_are_reported() {
        let error = scan_path(Path::new("definitely/not/here")).expect_err("must fail");
        assert!(matches!(error, TuduError::PathNotFound { .. }), "{error:?}");
    }
}
