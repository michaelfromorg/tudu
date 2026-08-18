//! File discovery and TODO extraction.
//!
//! [`scan_path`] accepts either a single file or a directory. Directories are
//! walked with the `ignore` crate, so `.gitignore` and `.tuduignore` rules are
//! honoured, and only files whose extension is registered in
//! [`languages`] are read.

pub mod extractor;
pub mod languages;
pub mod markers;

use std::fs;
use std::path::Path;

use crate::error::{Result, TuduError, check_scan_path};
use crate::parser::TodoItem;

pub use extractor::{CommentLine, CommentSpan, extract_comment_spans};
pub use languages::{
    BlockComment, CommentSyntax, LANGUAGES, Language, StringLiteral, is_supported_path,
    language_for_path, languages_for_path,
};
pub use markers::{MarkerMatch, find_markers, find_todos, find_todos_with};

/// Scans a file or directory and returns its TODOs, sorted by file and line.
pub fn scan_path(path: &Path) -> Result<Vec<TodoItem>> {
    check_scan_path(path)?;

    let mut todos = if path.is_file() {
        scan_file(path)?
    } else {
        scan_directory(path)
    };

    todos.sort_by(|left, right| {
        left.file_path
            .cmp(&right.file_path)
            .then(left.line_number.cmp(&right.line_number))
    });
    Ok(todos)
}

/// Scans a single file, regardless of whether its extension is registered.
pub fn scan_file(path: &Path) -> Result<Vec<TodoItem>> {
    let contents = fs::read_to_string(path).map_err(|err| TuduError::read_file(path, err))?;
    Ok(find_todos(&contents, path))
}

/// Walks `directory` and scans every supported file inside it.
///
/// Unreadable files and directories are reported through `tracing` and skipped;
/// a single bad file does not abort a whole-tree scan.
fn scan_directory(directory: &Path) -> Vec<TodoItem> {
    let walker = ignore::WalkBuilder::new(directory)
        .add_custom_ignore_filename(".tuduignore")
        .build();

    let mut todos = Vec::new();
    for entry in walker {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(directory = %directory.display(), %error, "skipping unreadable entry");
                continue;
            }
        };

        let path = entry.path();
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        if !languages::is_supported_path(path) {
            tracing::trace!(path = %path.display(), "skipping unsupported file type");
            continue;
        }

        match scan_file(path) {
            Ok(found) => todos.extend(found),
            Err(error) => {
                tracing::warn!(%error, "skipping file");
            }
        }
    }

    todos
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

    #[test]
    fn missing_paths_are_reported() {
        let error = scan_path(Path::new("definitely/not/here")).expect_err("must fail");
        assert!(matches!(error, TuduError::PathNotFound { .. }), "{error:?}");
    }
}
