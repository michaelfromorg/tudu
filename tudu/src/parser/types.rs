//! Core types produced by the TODO parser.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;

/// Options that change how a TODO comment is parsed.
///
/// Built from the `scan` section of `.tudu.yaml`; the default is the documented
/// configuration default (upper-case issue IDs only).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParseOptions {
    /// Whether issue references may be spelled in lower case, mirroring
    /// `scan.match_case_insensitive`. A reference is always reported with the
    /// spelling it has in the source.
    pub case_insensitive: bool,
}

/// The marker word that introduced a TODO comment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TodoMarker {
    /// A `TODO` marker.
    #[default]
    Todo,
    /// A `FIXME` marker, treated exactly like `TODO`.
    Fixme,
}

impl TodoMarker {
    /// The lower-case name of the marker, as used in machine-readable output.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::Fixme => "fixme",
        }
    }
}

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

/// Something wrong with the syntax of a TODO comment.
///
/// A problem never stops a scan: the TODO is still reported with whatever could
/// be read from it, and the problem is rendered next to it so the author can fix
/// the comment. Constructs the grammar simply does not claim — `TODO(alice)`,
/// `TODO(not-an-id)`, reversed parentheses — are untracked TODOs rather than
/// problems.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoProblem {
    /// `TODO():` — parentheses that name no issue.
    MissingReference,
    /// `TODO(TASK-1:` — an opening parenthesis that is never closed.
    UnclosedParenthesis,
    /// `TODO(TASK-1, =value):` — an attribute with a value but no name.
    AttributeWithoutKey {
        /// The value that was written without a key.
        value: String,
    },
    /// `TODO(TASK-1, assignee=):` — an attribute with a name but no value.
    AttributeWithoutValue {
        /// The name of the attribute whose value is missing.
        key: String,
    },
    /// `TODO(TASK-1, status="In Progress):` — a quote that is never closed.
    UnterminatedQuote {
        /// The name of the attribute holding the unterminated value.
        key: String,
    },
    /// `TODO(TASK-1, due=2025-13-40):` — a known attribute with a value it
    /// cannot take.
    InvalidAttributeValue {
        /// The attribute's name.
        key: String,
        /// The value as written.
        value: String,
        /// What the attribute accepts.
        expected: &'static str,
    },
}

impl TodoProblem {
    /// What is wrong and what was expected instead.
    pub fn message(&self) -> String {
        match self {
            Self::MissingReference => "missing ref; expected TODO(<ref>):".to_string(),
            Self::UnclosedParenthesis => {
                "missing closing parenthesis; expected TODO(<ref>):".to_string()
            }
            Self::AttributeWithoutKey { value } => {
                format!("attribute '={value}' has no name; expected <key>={value}")
            }
            Self::AttributeWithoutValue { key } => {
                format!("attribute '{key}=' has no value; expected {key}=<value>")
            }
            Self::UnterminatedQuote { key } => {
                format!("attribute '{key}' has an unterminated quote; expected {key}=\"<value>\"")
            }
            Self::InvalidAttributeValue {
                key,
                value,
                expected,
            } => format!("attribute '{key}={value}' is invalid; expected {expected}"),
        }
    }
}

impl fmt::Display for TodoProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message())
    }
}

/// A TODO comment found in a source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoItem {
    /// File the TODO was found in.
    pub file_path: PathBuf,
    /// 1-based line number of the TODO.
    pub line_number: usize,
    /// The comment slice the TODO was parsed from: its comment delimiter, when
    /// the marker sits on the line that opens the comment, followed by the
    /// comment text from the marker onwards. Code before an inline comment and
    /// the text of neighbouring markers are never part of it.
    pub line_content: String,
    /// Which marker word introduced the TODO.
    pub marker: TodoMarker,
    /// The comment text from the marker onwards, without comment delimiters.
    pub comment_text: String,
    /// Leading whitespace of the source line the marker sits on.
    pub indentation: String,
    /// First line of the comment the TODO belongs to.
    pub comment_start_line: usize,
    /// Last line of the comment the TODO belongs to; larger than
    /// [`Self::comment_start_line`] for multi-line block comments.
    pub comment_end_line: usize,
    /// The parsed reference, when the line looks like a TODO.
    pub reference: Option<TodoReference>,
    /// Parsed attributes, when the TODO declares any.
    pub attributes: Option<HashMap<String, TodoAttributeValue>>,
    /// Everything the parser found wrong with the comment, in reading order.
    pub problems: Vec<TodoProblem>,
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

    /// Whether the TODO sits inside a comment that spans several lines.
    pub fn spans_multiple_lines(&self) -> bool {
        self.comment_end_line > self.comment_start_line
    }

    /// Whether the comment has syntax the parser could not make sense of.
    pub fn is_malformed(&self) -> bool {
        !self.problems.is_empty()
    }
}
