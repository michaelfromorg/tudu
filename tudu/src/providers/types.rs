//! Core types shared by every issue tracker provider.
//!
//! These types form the provider contract: each [`super::IssueProvider`]
//! implementation reads and writes them, and the rest of `tudu` (the
//! reconciler, writer, and CLI) consumes them without knowing which tracker
//! produced them.
//!
//! The shapes mirror the `architecture.md` "Core Types" section so that every
//! provider maps onto the same fields:
//!
//! | Type | Role |
//! |---|---|
//! | [`Issue`] | A fetched or just-created issue |
//! | [`NewIssue`] | The input to `create` |
//! | [`IssuePatch`] | A partial update for `update` |
//! | [`CloseReason`] | Why an issue is being closed |
//! | [`IssueState`] | The lifecycle state of an issue |
//! | [`ProviderError`] | Every failure mode a provider can report |

use std::collections::BTreeMap;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The lifecycle state of an issue, normalized across providers.
///
/// Each provider maps its native status onto one of these variants:
/// - GitHub `open`/`closed` → `Open`/`Done`
/// - GitLab `opened`/`closed` → `Open`/`Done`
/// - Jira `statusCategory` `new`/`indeterminate`/`done` → `Open`/`InProgress`/`Done`
/// - Linear `WorkflowState.type` `backlog`/`unstarted`/`started`/`completed`/`canceled`
///   → `Open`/`Open`/`InProgress`/`Done`/`Canceled`
/// - Notion `done_statuses` → `Done`; everything else stays `Open` unless the
///   configured status names an in-progress state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueState {
    /// The issue is open and not yet being worked on.
    #[default]
    Open,
    /// The issue is open and actively being worked on.
    InProgress,
    /// The issue is finished (completed, closed, resolved).
    Done,
    /// The issue was canceled, won't be done, or is a duplicate.
    Canceled,
}

impl IssueState {
    /// Whether the issue is no longer active.
    pub fn is_closed(&self) -> bool {
        matches!(self, Self::Done | Self::Canceled)
    }

    /// Whether the issue is still open (open or in progress).
    pub fn is_open(&self) -> bool {
        matches!(self, Self::Open | Self::InProgress)
    }
}

/// A fetched or just-created issue, normalized across providers.
///
/// `id` is the provider-specific internal identifier (a UUID, a number, a
/// page ID) used in API paths. `identifier` is the human-readable form shown
/// in TODO comments (`TASK-123`, `#42`, `PROJ-456`, `LIN-123`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Issue {
    /// Provider-specific internal ID (used in API paths).
    pub id: String,
    /// Human-readable identifier (`TASK-123`, `#42`, `PROJ-456`).
    pub identifier: String,
    /// Issue title or summary.
    pub title: String,
    /// Normalized lifecycle state.
    pub state: IssueState,
    /// Labels or tags applied to the issue.
    #[serde(default)]
    pub labels: Vec<String>,
    /// Assignee identifiers (logins, names, or IDs depending on provider).
    #[serde(default)]
    pub assignees: Vec<String>,
    /// Due date, when the provider tracks one.
    #[serde(default)]
    pub due: Option<NaiveDate>,
    /// Web URL of the issue, when available.
    #[serde(default)]
    pub url: Option<String>,
    /// The full provider payload, for provider-specific fields not normalized.
    #[serde(default)]
    pub raw: serde_json::Value,
}

impl Issue {
    /// Builds a minimal issue with the given ID and identifier, defaulting
    /// every other field.
    pub fn new(id: impl Into<String>, identifier: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            identifier: identifier.into(),
            title: String::new(),
            state: IssueState::Open,
            labels: Vec::new(),
            assignees: Vec::new(),
            due: None,
            url: None,
            raw: serde_json::Value::Null,
        }
    }
}

/// The input to [`super::IssueProvider::create`].
///
/// `properties` carries provider-specific overrides (Notion `prop.*` values,
/// Jira `issuetype`, Linear `teamId`) that don't fit the normalized fields.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NewIssue {
    /// Issue title (required).
    pub title: String,
    /// Markdown description, when provided.
    #[serde(default)]
    pub description: Option<String>,
    /// Labels to apply.
    #[serde(default)]
    pub labels: Vec<String>,
    /// Single assignee identifier.
    #[serde(default)]
    pub assignee: Option<String>,
    /// Due date.
    #[serde(default)]
    pub due: Option<NaiveDate>,
    /// Provider-specific properties (e.g. Notion `prop.X`, Jira `project`).
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
    /// Where in the repository the TODO that asked for this issue lives.
    #[serde(default)]
    pub source: Option<IssueSource>,
}

/// The code location a filed issue came from.
///
/// An issue's title is only the TODO's comment text, which says nothing about
/// where the TODO is. Providers that can record the location do; the rest
/// ignore it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueSource {
    /// Repository-relative path of the file holding the TODO.
    pub file: String,
    /// 1-based line number of the TODO.
    pub line: usize,
    /// Web URL for the line, when the repository origin is known.
    #[serde(default)]
    pub url: Option<String>,
}

impl IssueSource {
    /// Builds the source for a TODO at `file`:`line`, linking into `origin`
    /// (`github.com/org/repo`) when one is configured.
    ///
    /// The link targets `HEAD` rather than a branch name so it follows the
    /// repository's default branch without needing to be told which it is.
    pub fn new(file: &std::path::Path, line: usize, origin: Option<&str>) -> Self {
        let file = file.to_string_lossy().trim_start_matches("./").to_string();
        let url = origin.filter(|o| !o.is_empty()).map(|origin| {
            let origin = origin.trim_end_matches('/');
            let scheme = if origin.starts_with("http") {
                ""
            } else {
                "https://"
            };
            format!("{scheme}{origin}/blob/HEAD/{file}#L{line}")
        });
        Self { file, line, url }
    }

    /// The location as `path:line`, the form an editor can jump to.
    pub fn label(&self) -> String {
        format!("{}:{}", self.file, self.line)
    }
}

impl NewIssue {
    /// Builds a `NewIssue` with just a title.
    pub fn from_title(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            ..Self::default()
        }
    }
}

/// A partial update applied via [`super::IssueProvider::update`].
///
/// Every field is optional: `None` means "leave unchanged". For `labels`, an
/// explicit `Some(vec![])` replaces the label set with an empty one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IssuePatch {
    /// New title, when changing it.
    #[serde(default)]
    pub title: Option<String>,
    /// Replacement label set (not an additive delta).
    #[serde(default)]
    pub labels: Option<Vec<String>>,
    /// New assignee; `Some(None)`-style clearing is provider-specific.
    #[serde(default)]
    pub assignee: Option<String>,
    /// New due date.
    #[serde(default)]
    pub due: Option<NaiveDate>,
    /// Provider-specific status name to transition to.
    #[serde(default)]
    pub status: Option<String>,
    /// Provider-specific property overrides.
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
}

impl IssuePatch {
    /// Whether the patch carries no changes at all.
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.labels.is_none()
            && self.assignee.is_none()
            && self.due.is_none()
            && self.status.is_none()
            && self.properties.is_empty()
    }
}

/// Why an issue is being closed.
///
/// Each provider maps this onto its native close semantics:
/// - GitHub: `state_reason` (`completed`, `not_planned`, `duplicate`)
/// - GitLab: only `close` is supported; the reason is not sent
/// - Jira: selects a transition whose target `statusCategory` is `done`
/// - Linear: selects a `completed` or `canceled` workflow state
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    /// The work is finished.
    #[default]
    Completed,
    /// The issue won't be done.
    NotPlanned,
    /// The issue duplicates another.
    Duplicate,
}

/// The result of a conditional fetch, used by
/// [`super::IssueProvider::fetch_conditional`].
///
/// When the tracker answers `304 Not Modified`, the issue's state is unchanged
/// since the last run and no body was transferred; the caller can reuse the
/// previously observed state. When the tracker answers `200`, the fresh
/// [`Issue`] is returned along with any new caching metadata (ETag,
/// `Last-Modified`) the response carried, so the caller can persist it for
/// the next conditional request.
#[derive(Debug, Clone)]
pub enum FetchOutcome {
    /// The tracker reported the issue unchanged (HTTP `304`). The caller
    /// reuses the last-known state and keeps the existing cache metadata.
    NotModified,
    /// The tracker returned a fresh representation. `etag` and
    /// `last_modified` are the response's caching headers, when present.
    /// The issue is boxed to keep the enum small (the `Issue` struct is
    /// large enough that an unboxed variant would dominate the enum size).
    Updated {
        /// The freshly fetched issue.
        issue: Box<Issue>,
        /// The response `ETag` header, when the tracker returned one.
        etag: Option<String>,
        /// The response `Last-Modified` header, when present.
        last_modified: Option<String>,
    },
}

impl FetchOutcome {
    /// The issue carried by an `Updated` outcome, or `None` for `NotModified`.
    pub fn issue(&self) -> Option<&Issue> {
        match self {
            Self::Updated { issue, .. } => Some(issue),
            Self::NotModified => None,
        }
    }

    /// The owned issue carried by an `Updated` outcome, or `None` for
    /// `NotModified`.
    pub fn into_issue(self) -> Option<Issue> {
        match self {
            Self::Updated { issue, .. } => Some(*issue),
            Self::NotModified => None,
        }
    }
}

/// Every failure mode a provider can report.
///
/// This is the single error type of the [`super::IssueProvider`] trait, so
/// callers can match on it without knowing which provider produced it.
#[derive(Debug, Error)]
pub enum ProviderError {
    /// The referenced issue does not exist in the tracker.
    #[error("issue not found: {0}")]
    NotFound(String),

    /// The tracker rejected the token (expired, revoked, or wrong).
    #[error("unauthorized; check the API token for this provider")]
    Unauthorized,

    /// A credential (token, account email) was not found anywhere, so no
    /// request was sent.
    #[error("no {what} for {provider}; {hint}")]
    MissingCredential {
        /// The provider kind, e.g. `github`.
        provider: &'static str,
        /// What is missing, e.g. `API token`.
        what: &'static str,
        /// Where it can be supplied.
        hint: String,
    },

    /// The token is valid but the account lacks permission for the action.
    #[error("forbidden; the account lacks permission for this action")]
    Forbidden,

    /// The tracker is rate-limiting the client.
    #[error("rate limited; retry after {retry_after:?} seconds")]
    RateLimited {
        /// Seconds to wait before retrying, when the tracker reports it.
        retry_after: Option<u64>,
    },

    /// A transport-level failure (DNS, connection reset, timeout).
    #[error("network error: {0}")]
    Network(String),

    /// The tracker answered with an unexpected status and body.
    #[error("API error ({status}): {message}")]
    ApiError {
        /// HTTP status code returned by the tracker.
        status: u16,
        /// Response body or error message, when available.
        message: String,
    },

    /// The tracker's response could not be parsed into the expected shape.
    #[error("parse error: {0}")]
    Parse(String),

    /// A name in a TODO (label, assignee, status, team) matches nothing in
    /// the tracker, so no request was sent. The message says what was looked
    /// for and what exists.
    #[error("{0}")]
    UnknownName(String),

    /// The provider was asked to do something it does not support yet.
    #[error("not implemented for this provider: {0}")]
    Unsupported(String),
}

impl ProviderError {
    /// Whether the error means the issue is definitely gone (404).
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound(_))
    }

    /// Whether the error is an authentication or permission problem.
    pub fn is_auth_error(&self) -> bool {
        matches!(
            self,
            Self::Unauthorized | Self::Forbidden | Self::MissingCredential { .. }
        )
    }

    /// The error for a provider of `kind` that found no token.
    pub fn missing_token(kind: crate::config::ProviderKind) -> Self {
        let env_vars = kind
            .token_env_vars()
            .iter()
            .chain(std::iter::once(&crate::config::TOKEN_OVERRIDE_ENV))
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(" or ");
        Self::MissingCredential {
            provider: kind.as_str(),
            what: "API token",
            hint: format!(
                "set {env_vars}, add `token:` to the provider in .tudu.yaml, or run `tudu auth set <provider>`"
            ),
        }
    }
}

impl From<reqwest::Error> for ProviderError {
    fn from(error: reqwest::Error) -> Self {
        if error.is_timeout() || error.is_connect() {
            Self::Network(error.to_string())
        } else if error.is_decode() {
            Self::Parse(error.to_string())
        } else {
            Self::Network(error.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_state_open_and_closed_helpers() {
        assert!(IssueState::Open.is_open());
        assert!(IssueState::InProgress.is_open());
        assert!(!IssueState::Open.is_closed());
        assert!(IssueState::Done.is_closed());
        assert!(IssueState::Canceled.is_closed());
        assert!(!IssueState::Done.is_open());
    }

    #[test]
    fn issue_new_defaults_to_open_state() {
        let issue = Issue::new("42", "#42");
        assert_eq!(issue.id, "42");
        assert_eq!(issue.identifier, "#42");
        assert_eq!(issue.state, IssueState::Open);
        assert!(issue.labels.is_empty());
        assert!(issue.assignees.is_empty());
        assert!(issue.due.is_none());
        assert!(issue.url.is_none());
        assert_eq!(issue.raw, serde_json::Value::Null);
    }

    #[test]
    fn new_issue_from_title_leaves_other_fields_default() {
        let new = NewIssue::from_title("Fix the bug");
        assert_eq!(new.title, "Fix the bug");
        assert!(new.description.is_none());
        assert!(new.labels.is_empty());
        assert!(new.assignee.is_none());
        assert!(new.due.is_none());
        assert!(new.properties.is_empty());
    }

    #[test]
    fn issue_patch_is_empty_when_nothing_is_set() {
        assert!(IssuePatch::default().is_empty());
        let patch = IssuePatch {
            title: Some("new title".to_string()),
            ..IssuePatch::default()
        };
        assert!(!patch.is_empty());
    }

    #[test]
    fn close_reason_defaults_to_completed() {
        assert_eq!(CloseReason::default(), CloseReason::Completed);
    }

    #[test]
    fn provider_error_classifies_not_found_and_auth() {
        assert!(ProviderError::NotFound("TASK-1".into()).is_not_found());
        assert!(!ProviderError::Unauthorized.is_not_found());
        assert!(ProviderError::Unauthorized.is_auth_error());
        assert!(ProviderError::Forbidden.is_auth_error());
        assert!(!ProviderError::NotFound("x".into()).is_auth_error());
    }

    #[test]
    fn provider_error_display_messages_are_actionable() {
        assert_eq!(
            ProviderError::NotFound("TASK-1".into()).to_string(),
            "issue not found: TASK-1"
        );
        assert_eq!(
            ProviderError::Unauthorized.to_string(),
            "unauthorized; check the API token for this provider"
        );
        assert_eq!(
            ProviderError::missing_token(crate::config::ProviderKind::Github).to_string(),
            "no API token for github; set `GITHUB_TOKEN` or `TUDU_AUTH_TOKEN`, add `token:` to the provider in .tudu.yaml, or run `tudu auth set <provider>`"
        );
        assert_eq!(
            ProviderError::RateLimited {
                retry_after: Some(30)
            }
            .to_string(),
            "rate limited; retry after Some(30) seconds"
        );
        assert_eq!(
            ProviderError::ApiError {
                status: 422,
                message: "validation failed".into()
            }
            .to_string(),
            "API error (422): validation failed"
        );
    }

    #[test]
    fn issue_round_trips_through_json() {
        let issue = Issue {
            id: "42".to_string(),
            identifier: "gh:acme/app#42".to_string(),
            title: "Found a bug".to_string(),
            state: IssueState::InProgress,
            labels: vec!["bug".to_string(), "urgent".to_string()],
            assignees: vec!["alice".to_string()],
            due: Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap()),
            url: Some("https://example.com/42".to_string()),
            raw: serde_json::json!({"extra": "field"}),
        };
        let json = serde_json::to_string(&issue).unwrap();
        let back: Issue = serde_json::from_str(&json).unwrap();
        assert_eq!(issue, back);
    }

    #[test]
    fn issue_state_serializes_as_snake_case() {
        assert_eq!(
            serde_json::to_string(&IssueState::InProgress).unwrap(),
            "\"in_progress\""
        );
        assert_eq!(
            serde_json::to_string(&IssueState::Canceled).unwrap(),
            "\"canceled\""
        );
        assert_eq!(
            serde_json::to_string(&IssueState::Done).unwrap(),
            "\"done\""
        );
        assert_eq!(
            serde_json::to_string(&IssueState::Open).unwrap(),
            "\"open\""
        );
    }
}
