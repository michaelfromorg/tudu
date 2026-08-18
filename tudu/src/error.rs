//! Error types shared across the `tudu` library.
//!
//! Library code returns [`TuduError`] instead of exiting the process, so the CLI
//! layer decides how to report failures and which exit code to use. Every
//! variant carries the context a user needs to fix the problem (a path, a line,
//! the offending value) and may provide an extra [`TuduError::hint`].

use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Convenience alias for results produced by the `tudu` library.
pub type Result<T> = std::result::Result<T, TuduError>;

/// Every failure mode of the `tudu` library.
#[derive(Debug, Error)]
pub enum TuduError {
    /// A path passed on the command line does not exist.
    #[error("path '{path}' does not exist")]
    PathNotFound {
        /// The path that could not be found.
        path: PathBuf,
    },

    /// A path exists but is neither a regular file nor a directory.
    #[error("'{path}' is neither a file nor a directory")]
    UnsupportedPath {
        /// The path with the unsupported file type.
        path: PathBuf,
    },

    /// A file could not be read.
    ///
    /// The I/O failure is chained as the error source rather than inlined, so
    /// callers that print the whole chain do not repeat it.
    #[error("cannot read '{path}'")]
    ReadFile {
        /// The file that could not be read.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// A file could not be written.
    #[error("cannot write '{path}'")]
    WriteFile {
        /// The file that could not be written.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// A configuration file was explicitly requested but does not exist.
    #[error("configuration file '{path}' not found")]
    ConfigNotFound {
        /// The requested configuration path.
        path: PathBuf,
    },

    /// A configuration file exists but is not valid YAML (or has the wrong shape).
    #[error("cannot parse configuration file '{path}'")]
    ConfigParse {
        /// The configuration file being parsed.
        path: PathBuf,
        /// The underlying YAML error.
        #[source]
        source: serde_yaml::Error,
    },

    /// A configuration file parsed but contains values that cannot be used.
    #[error("invalid configuration: {message}")]
    ConfigInvalid {
        /// A description of what is wrong and, where possible, how to fix it.
        message: String,
    },

    /// The requested output format is not supported.
    #[error("unknown output format '{value}'; expected 'standard' or 'json'")]
    InvalidOutputFormat {
        /// The format string supplied by the user.
        value: String,
    },

    /// A TODO comment could not be parsed.
    #[error("malformed TODO at {path}:{line}: {message}")]
    MalformedTodo {
        /// The file containing the malformed TODO.
        path: PathBuf,
        /// The 1-based line number of the malformed TODO.
        line: usize,
        /// What was wrong with the TODO and what was expected instead.
        message: String,
    },

    /// An issue provider failed.
    #[error("{provider} provider error: {message}")]
    Provider {
        /// The provider name as configured (for example `notion`).
        provider: String,
        /// The provider-specific failure description.
        message: String,
    },

    /// JSON serialization or deserialization failed.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl TuduError {
    /// Wraps an I/O error that occurred while reading `path`.
    pub fn read_file(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::ReadFile {
            path: path.into(),
            source,
        }
    }

    /// Wraps an I/O error that occurred while writing `path`.
    pub fn write_file(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::WriteFile {
            path: path.into(),
            source,
        }
    }

    /// Builds an [`TuduError::ConfigInvalid`] from any displayable message.
    pub fn config_invalid(message: impl Into<String>) -> Self {
        Self::ConfigInvalid {
            message: message.into(),
        }
    }

    /// Builds a [`TuduError::Provider`] error for the named provider.
    pub fn provider(provider: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Provider {
            provider: provider.into(),
            message: message.into(),
        }
    }

    /// Extra guidance shown after the error message, when it helps the user.
    pub fn hint(&self) -> Option<String> {
        match self {
            Self::PathNotFound { .. } => {
                Some("check the path, or run `tudu` from the repository root".to_string())
            }
            Self::ReadFile { path, source } if source.kind() == io::ErrorKind::PermissionDenied => {
                Some(format!(
                    "check the file permissions on '{}'",
                    path.display()
                ))
            }
            Self::ConfigNotFound { path } => Some(format!(
                "create '{}' or pass an existing file with --config",
                path.display()
            )),
            Self::ConfigParse { .. } => {
                Some("see docs/PRD.md for the .tudu.yaml reference".to_string())
            }
            Self::Provider { provider, .. } => Some(format!(
                "verify the '{provider}' section of .tudu.yaml and the provider API token"
            )),
            _ => None,
        }
    }
}

/// Maps a path to an [`TuduError`] describing why it cannot be scanned.
///
/// Returns `Ok(())` when the path is a readable file or directory.
pub fn check_scan_path(path: &Path) -> Result<()> {
    if !path.exists() {
        return Err(TuduError::PathNotFound {
            path: path.to_path_buf(),
        });
    }
    if !path.is_file() && !path.is_dir() {
        return Err(TuduError::UnsupportedPath {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_not_found_names_the_path_and_hints() {
        let err = TuduError::PathNotFound {
            path: PathBuf::from("missing/dir"),
        };
        assert_eq!(err.to_string(), "path 'missing/dir' does not exist");
        assert!(err.hint().unwrap().contains("check the path"));
    }

    #[test]
    fn read_file_error_preserves_the_io_source() {
        let err = TuduError::read_file(
            "src/lib.rs",
            io::Error::new(io::ErrorKind::PermissionDenied, "permission denied"),
        );
        assert_eq!(err.to_string(), "cannot read 'src/lib.rs'");
        assert_eq!(
            std::error::Error::source(&err).map(ToString::to_string),
            Some("permission denied".to_string())
        );
        assert!(err.hint().unwrap().contains("permissions"));
    }

    #[test]
    fn malformed_todo_reports_file_line_and_expectation() {
        let err = TuduError::MalformedTodo {
            path: PathBuf::from("src/main.ts"),
            line: 17,
            message: "missing ref; expected TODO(<ref>):".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "malformed TODO at src/main.ts:17: missing ref; expected TODO(<ref>):"
        );
    }

    #[test]
    fn invalid_output_format_lists_the_supported_values() {
        let err = TuduError::InvalidOutputFormat {
            value: "yaml".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "unknown output format 'yaml'; expected 'standard' or 'json'"
        );
    }

    #[test]
    fn check_scan_path_accepts_files_and_directories() {
        assert!(check_scan_path(Path::new("src")).is_ok());
        assert!(check_scan_path(Path::new("Cargo.toml")).is_ok());
        assert!(matches!(
            check_scan_path(Path::new("definitely/not/here")),
            Err(TuduError::PathNotFound { .. })
        ));
    }
}
