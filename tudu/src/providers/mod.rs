//! Issue tracker providers.
//!
//! Each provider implements the [`IssueProvider`] trait, a small async CRUD
//! surface over a tracker's API. The shared types in [`types`] normalize the
//! fields every tracker has in common, so the rest of `tudu` can treat issues
//! uniformly.
//!
//! Routing a TODO reference to the right provider is [`registry`]'s job:
//! qualified references (`gh:`, `gl:`, `jira:`, `nt:`, `lin:`) go to the
//! matching provider kind, and shorthand references (`TASK-123`) go to the
//! provider whose configured prefix matches.
//!
//! Tokens are resolved by [`tokens`], which consults the config, per-provider
//! environment variables, the override variable, and the on-disk cache.

pub mod github;
pub mod gitlab;
mod http;
pub mod jira;
pub mod linear;
pub mod mock;
pub mod notion;
pub mod registry;
pub mod tokens;
pub mod types;

pub use github::GithubProvider;
pub use gitlab::GitlabProvider;
pub use jira::JiraProvider;
pub use linear::LinearProvider;
pub use mock::{MockCall, MockProvider};
pub use notion::NotionProvider;
pub use registry::{ProviderEntry, ProviderRegistry, Route};
pub use tokens::{TokenCache, TokenCacheError};
pub use types::{
    CloseReason, FetchOutcome, Issue, IssuePatch, IssueSource, IssueState, NewIssue, ProviderError,
};

/// The behaviour every issue tracker integration must provide.
///
/// All methods are async so a provider can talk to a remote API. The trait
/// uses the shared [`ProviderError`] so callers can match on errors without
/// knowing which provider produced them.
///
/// `parse_ref` and `to_ref` are synchronous because they only translate
/// between a reference string and an [`Issue`] identifier, with no network
/// access.
#[async_trait::async_trait]
pub trait IssueProvider: Send + Sync {
    /// Fetches the issue identified by `id`.
    ///
    /// `id` is the form returned by [`Self::parse_ref`] (for example
    /// `TASK-123`, `gh:acme/app#42`, `PROJ-456`).
    async fn fetch(&self, id: &str) -> Result<Issue, ProviderError>;

    /// Fetches the issue identified by `id`, sending conditional request
    /// headers (`If-None-Match` / `If-Modified-Since`) derived from the
    /// caller's cached `etag` and `last_modified` so the tracker can answer
    /// `304 Not Modified` when the issue is unchanged.
    ///
    /// The default implementation ignores the cache metadata and falls back
    /// to an unconditional [`Self::fetch`], returning an `Updated` outcome
    /// with no new caching metadata. Providers that support conditional
    /// requests override this to send the headers and translate a `304`
    /// response into [`FetchOutcome::NotModified`].
    async fn fetch_conditional(
        &self,
        id: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<FetchOutcome, ProviderError> {
        let _ = (etag, last_modified);
        let issue = self.fetch(id).await?;
        Ok(FetchOutcome::Updated {
            issue: Box::new(issue),
            etag: None,
            last_modified: None,
        })
    }

    /// Creates a new issue from `new`.
    ///
    /// The returned [`Issue`] carries the provider-assigned identifier so the
    /// caller can rewrite the TODO comment with it.
    async fn create(&self, new: NewIssue) -> Result<Issue, ProviderError>;

    /// Applies `patch` to the issue identified by `id`.
    ///
    /// Only fields present in `patch` are changed; the rest stay as they
    /// were. Returns the updated issue.
    async fn update(&self, id: &str, patch: IssuePatch) -> Result<Issue, ProviderError>;

    /// Closes the issue identified by `id` for `reason`.
    ///
    /// Returns the issue in its final (closed) state.
    async fn close(&self, id: &str, reason: CloseReason) -> Result<Issue, ProviderError>;

    /// Posts `body` (Markdown, or plain text where the tracker has no
    /// Markdown) as a comment on the issue identified by `id`.
    async fn comment(&self, id: &str, body: &str) -> Result<(), ProviderError>;

    /// Parses `s` into a provider-specific issue identifier, when `s` is a
    /// reference this provider owns.
    ///
    /// Returns `None` when `s` does not belong to this provider (wrong prefix,
    /// wrong shape). This is the routing primitive: the registry asks each
    /// provider whether it can parse a reference.
    fn parse_ref(&self, s: &str) -> Option<String>;

    /// Formats `issue` back into the reference form used in TODO comments.
    ///
    /// This is the inverse of [`Self::parse_ref`]: `to_ref(parse_ref(s))`
    /// should round-trip to `s` for a reference this provider owns.
    fn to_ref(&self, issue: &Issue) -> String;
}
