//! `tudu` keeps TODO comments in a codebase in sync with an issue tracker.
//!
//! The library is organized around the scan pipeline:
//!
//! 1. [`scanner`] walks files, extracts comment spans, and locates the
//!    TODO/FIXME markers inside them.
//! 2. [`parser`] turns those lines into [`parser::TodoItem`]s.
//! 3. [`providers`] talk to issue trackers.
//! 4. [`output`] renders results as human-readable text or JSON.
//!
//! [`config`] parses `.tudu.yaml`, [`error`] defines the shared [`TuduError`],
//! and [`cli`] wires everything together for the binary.

pub mod anchor;
pub mod cli;
pub mod config;
pub mod error;
pub mod link;
pub mod origin;
pub mod output;
pub mod parser;
pub mod providers;
pub mod reconciler;
pub mod scanner;
pub mod state;
pub mod status;
pub mod sync;
pub mod writer;

pub use anchor::{Anchor, DEFAULT_CONTEXT_LINES, DEFAULT_NEARBY_RADIUS, Relocation};
pub use cli::{Args, Command, ScanArgs};
pub use config::Config;
pub use error::{Result, TuduError};
pub use parser::{TodoAttributeValue, TodoItem, TodoMarker, TodoReference};
pub use providers::{
    CloseReason, GithubProvider, GitlabProvider, Issue, IssuePatch, IssueProvider, IssueState,
    JiraProvider, LinearProvider, MockProvider, NewIssue, NotionProvider, ProviderEntry,
    ProviderError, ProviderRegistry, Route, TokenCache,
};
pub use state::{AnchorEntry, IncrementalPlan, STATE_VERSION, StateFile, TodoEntry};
