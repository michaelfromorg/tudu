//! Issue tracker providers.
//!
//! Each provider talks to one tracker. The trait is intentionally small for now
//! (existence checks and validation) and grows into full CRUD with the provider
//! milestone.

pub mod notion;

use std::error::Error;

pub use notion::{NotionError, NotionProvider};

/// The outcome of validating a tracked TODO against a provider.
///
/// `tudu scan` uses this to decide whether a tracked reference is clean
/// ([`IssueStatus::Open`]), points at a finished issue
/// ([`IssueStatus::Closed`]), or names no issue the provider knows about
/// ([`IssueStatus::NotFound`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueStatus {
    /// The issue exists and is still open.
    Open,
    /// The issue exists but has been closed.
    Closed,
    /// The provider does not know about this issue ID.
    NotFound,
}

/// Behaviour every issue tracker integration must provide.
#[async_trait::async_trait]
pub trait IssueProvider {
    /// Provider-specific error type.
    type Error: Error + Send + Sync + 'static;

    /// Whether the tracker still knows about `id`.
    async fn issue_exists(&self, id: &str) -> Result<bool, Self::Error>;

    /// Validates `id` against the tracker, returning its status.
    ///
    /// The default implementation falls back to [`Self::issue_exists`], which
    /// can only distinguish "found" from "not found"; providers that can also
    /// report whether an issue is closed override this.
    async fn validate_issue(&self, id: &str) -> Result<IssueStatus, Self::Error> {
        match self.issue_exists(id).await {
            Ok(true) => Ok(IssueStatus::Open),
            Ok(false) => Ok(IssueStatus::NotFound),
            Err(error) => Err(error),
        }
    }
}
