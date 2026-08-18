//! Core types produced by the TODO parser.

use std::collections::HashMap;
use std::path::PathBuf;

/// How a TODO comment refers (or fails to refer) to a tracker issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoReference {
    /// A plain `TODO:` with no issue ID.
    Untracked,
    /// A TODO carrying an issue reference, e.g. `TODO(TASK-123):`.
    Tracked(String),
    /// A TODO asking for a new issue, e.g. `TODO(new="Create user service"):`.
    New {
        /// Title supplied inline, when present.
        title: Option<String>,
    },
}

/// The value of a single TODO attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoAttributeValue {
    /// A bare flag such as `bidir`.
    Flag(bool),
    /// A scalar value such as `assignee=alice`.
    Text(String),
    /// A comma-separated value such as `labels=urgent,backend`.
    List(Vec<String>),
}

/// A TODO comment found in a source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoItem {
    /// File the TODO was found in.
    pub file_path: PathBuf,
    /// 1-based line number of the TODO.
    pub line_number: usize,
    /// The original line, trimmed of surrounding whitespace.
    pub line_content: String,
    /// The parsed reference, when the line looks like a TODO.
    pub reference: Option<TodoReference>,
    /// Parsed attributes, when the TODO declares any.
    pub attributes: Option<HashMap<String, TodoAttributeValue>>,
}

impl TodoItem {
    /// Whether this TODO points at an existing tracker issue.
    pub fn is_tracked(&self) -> bool {
        matches!(self.reference, Some(TodoReference::Tracked(_)))
    }

    /// The issue reference, for tracked TODOs.
    pub fn issue_ref(&self) -> Option<&str> {
        match &self.reference {
            Some(TodoReference::Tracked(id)) => Some(id.as_str()),
            _ => None,
        }
    }
}
