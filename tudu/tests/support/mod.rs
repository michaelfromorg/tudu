//! Shared helpers for the integration tests.
//!
//! The scanner has to be tested against trees that cannot live in the
//! repository: a fixture `.gitignore` would make git itself ignore the fixture
//! files it mentions. [`TempTree`] therefore builds such trees in the system
//! temporary directory and removes them again when the test ends.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;

/// A throwaway directory tree that deletes itself on drop.
pub struct TempTree {
    root: PathBuf,
}

impl TempTree {
    /// Creates an empty tree whose name contains `label`.
    pub fn new(label: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("tudu-{label}-{}-{unique}", std::process::id()));

        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("temporary directory can be created");
        Self { root }
    }

    /// The root of the tree.
    pub fn path(&self) -> &Path {
        &self.root
    }

    /// The absolute path of `relative` inside the tree.
    pub fn join(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    /// Writes a text file, creating parent directories as needed.
    pub fn write(&self, relative: &str, contents: &str) -> PathBuf {
        self.write_bytes(relative, contents.as_bytes())
    }

    /// Writes a file from raw bytes, creating parent directories as needed.
    pub fn write_bytes(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent directory can be created");
        }
        fs::write(&path, bytes).expect("fixture file can be written");
        path
    }

    /// Creates a directory inside the tree.
    pub fn create_dir(&self, relative: &str) -> PathBuf {
        let path = self.join(relative);
        fs::create_dir_all(&path).expect("directory can be created");
        path
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// The file names (without directories) of a set of scanned paths.
pub fn file_names(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| {
            path.file_name()
                .expect("scanned paths have a file name")
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// The paths of `paths` relative to `root`, slash-separated and sorted.
pub fn relative_paths(root: &Path, paths: &[PathBuf]) -> Vec<String> {
    let mut relative: Vec<String> = paths
        .iter()
        .map(|path| {
            path.strip_prefix(root)
                .unwrap_or(path)
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/")
        })
        .collect();
    relative.sort();
    relative
}

/// Parses `tudu scan --format json` output.
pub fn json_records(stdout: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(stdout)
        .expect("stdout is valid JSON")
        .as_array()
        .expect("JSON output is an array")
        .clone()
}

/// The `filename` field of every JSON record, reduced to its file name.
pub fn json_file_names(stdout: &str) -> Vec<String> {
    json_records(stdout)
        .iter()
        .map(|record| {
            // Regular TODO records use "filename", validation/malformed records
            // also use "filename".
            let file = record["filename"]
                .as_str()
                .or_else(|| record["file"].as_str())
                .expect("filename is a string");
            Path::new(file)
                .file_name()
                .expect("records have a file name")
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}
