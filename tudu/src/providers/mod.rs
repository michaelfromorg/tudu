//! Issue tracker providers.
//!
//! Each provider talks to one tracker. The trait is intentionally small for now
//! (existence checks only) and grows into full CRUD with the provider milestone.

pub mod notion;

use std::error::Error;

pub use notion::{NotionError, NotionProvider};

/// Behaviour every issue tracker integration must provide.
#[async_trait::async_trait]
pub trait IssueProvider {
    /// Provider-specific error type.
    type Error: Error + Send + Sync + 'static;

    /// Whether the tracker still knows about `id`.
    async fn issue_exists(&self, id: &str) -> Result<bool, Self::Error>;
}
