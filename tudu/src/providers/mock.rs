//! An in-process [`IssueProvider`] for tests and E2E workflows.
//!
//! [`MockProvider`] never touches the network. It is configured up front with
//! the issues it knows about and records every call so a test can assert what
//! `tudu` asked it to do. It is the provider used by the sync engine and CLI
//! integration tests, so the rest of `tudu` can exercise the full
//! fetch → create → update → close lifecycle without a wiremock server.

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;

use super::{CloseReason, Issue, IssuePatch, IssueProvider, IssueState, NewIssue, ProviderError};

/// A recorded call against a [`MockProvider`].
#[derive(Debug, Clone, PartialEq)]
pub enum MockCall {
    /// `fetch(id)`.
    Fetch(String),
    /// `create(new_issue)`.
    Create(NewIssue),
    /// `update(id, patch)`.
    Update {
        /// The issue identifier the call targeted.
        id: String,
        /// The patch that was applied.
        patch: IssuePatch,
    },
    /// `close(id, reason)`.
    Close {
        /// The issue identifier the call targeted.
        id: String,
        /// The close reason supplied.
        reason: CloseReason,
    },
    /// `comment(id, body)`.
    Comment {
        /// The issue identifier the call targeted.
        id: String,
        /// The comment text.
        body: String,
    },
}

/// A configurable in-memory provider for tests.
///
/// Issues are stored keyed by their identifier (the `to_ref` form). `fetch`
/// looks up by identifier; `create` inserts a new issue using the provider's
/// `to_ref` to mint an identifier; `update` and `close` mutate the stored
/// issue. Every call is appended to [`Self::calls`] so tests can assert the
/// exact sequence of operations.
pub struct MockProvider {
    /// The provider name, used as a prefix for generated identifiers.
    name: String,
    /// Issues keyed by identifier.
    issues: Mutex<BTreeMap<String, Issue>>,
    /// Every call the provider received, in order.
    calls: Mutex<Vec<MockCall>>,
    /// The next number to hand out when an issue is created.
    next_number: Mutex<u64>,
    /// Whether the provider should reject the next auth attempt.
    fail_auth: bool,
}

impl MockProvider {
    /// Builds a new mock provider with the given name and no issues.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            issues: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(Vec::new()),
            next_number: Mutex::new(1),
            fail_auth: false,
        }
    }

    /// Builds a mock provider preloaded with `issues`.
    pub fn with_issues(name: impl Into<String>, issues: Vec<Issue>) -> Self {
        let map = issues
            .into_iter()
            .map(|issue| (issue.identifier.clone(), issue))
            .collect();
        Self {
            name: name.into(),
            issues: Mutex::new(map),
            calls: Mutex::new(Vec::new()),
            next_number: Mutex::new(1),
            fail_auth: false,
        }
    }

    /// The provider's configured name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Inserts or replaces an issue, keyed by its identifier.
    pub fn insert(&self, issue: Issue) {
        self.issues
            .lock()
            .expect("issues mutex poisoned")
            .insert(issue.identifier.clone(), issue);
    }

    /// Removes an issue by identifier, returning it if it was present.
    pub fn remove(&self, identifier: &str) -> Option<Issue> {
        self.issues
            .lock()
            .expect("issues mutex poisoned")
            .remove(identifier)
    }

    /// Configures the provider to reject every call with `Unauthorized`.
    pub fn fail_auth(&mut self, fail: bool) {
        self.fail_auth = fail;
    }

    /// A snapshot of every call recorded so far, in order.
    pub fn calls(&self) -> Vec<MockCall> {
        self.calls.lock().expect("calls mutex poisoned").clone()
    }

    /// Whether the provider has recorded any calls.
    pub fn was_called(&self) -> bool {
        !self.calls.lock().expect("calls mutex poisoned").is_empty()
    }

    /// The number of issues currently stored.
    pub fn issue_count(&self) -> usize {
        self.issues.lock().expect("issues mutex poisoned").len()
    }

    /// Returns a clone of the stored issue with `identifier`, if any.
    pub fn get(&self, identifier: &str) -> Option<Issue> {
        self.issues
            .lock()
            .expect("issues mutex poisoned")
            .get(identifier)
            .cloned()
    }

    /// Records a call.
    fn record(&self, call: MockCall) {
        self.calls.lock().expect("calls mutex poisoned").push(call);
    }

    /// Returns `Unauthorized` when auth is configured to fail.
    fn check_auth(&self) -> Result<(), ProviderError> {
        if self.fail_auth {
            Err(ProviderError::Unauthorized)
        } else {
            Ok(())
        }
    }

    /// Mints the next sequential identifier for a newly created issue.
    fn mint_identifier(&self) -> String {
        let mut next = self.next_number.lock().expect("next_number mutex poisoned");
        let number = *next;
        *next += 1;
        format!("{}-{}", self.name.to_ascii_uppercase(), number)
    }
}

#[async_trait]
impl IssueProvider for MockProvider {
    async fn fetch(&self, id: &str) -> Result<Issue, ProviderError> {
        self.record(MockCall::Fetch(id.to_string()));
        self.check_auth()?;
        self.issues
            .lock()
            .expect("issues mutex poisoned")
            .get(id)
            .cloned()
            .ok_or_else(|| ProviderError::NotFound(id.to_string()))
    }

    async fn create(&self, new: NewIssue) -> Result<Issue, ProviderError> {
        self.record(MockCall::Create(new.clone()));
        self.check_auth()?;

        let identifier = self.mint_identifier();
        let id = identifier.clone();
        let issue = Issue {
            id,
            identifier: identifier.clone(),
            title: new.title,
            state: IssueState::Open,
            labels: new.labels,
            assignees: new.assignee.into_iter().collect(),
            due: new.due,
            url: None,
            raw: serde_json::Value::Null,
        };
        self.issues
            .lock()
            .expect("issues mutex poisoned")
            .insert(identifier, issue.clone());
        Ok(issue)
    }

    async fn update(&self, id: &str, patch: IssuePatch) -> Result<Issue, ProviderError> {
        self.record(MockCall::Update {
            id: id.to_string(),
            patch: patch.clone(),
        });
        self.check_auth()?;

        let mut issues = self.issues.lock().expect("issues mutex poisoned");
        let issue = issues
            .get_mut(id)
            .ok_or_else(|| ProviderError::NotFound(id.to_string()))?;

        if let Some(title) = patch.title {
            issue.title = title;
        }
        if let Some(labels) = patch.labels {
            issue.labels = labels;
        }
        if let Some(assignee) = patch.assignee {
            issue.assignees = vec![assignee];
        }
        if let Some(due) = patch.due {
            issue.due = Some(due);
        }
        if let Some(status) = patch.status {
            issue.state = match status.to_ascii_lowercase().as_str() {
                "done" | "completed" | "closed" => IssueState::Done,
                "canceled" | "cancelled" | "not_planned" | "won't do" => IssueState::Canceled,
                "in_progress" | "in-progress" | "started" => IssueState::InProgress,
                _ => IssueState::Open,
            };
        }
        Ok(issue.clone())
    }

    async fn close(&self, id: &str, reason: CloseReason) -> Result<Issue, ProviderError> {
        self.record(MockCall::Close {
            id: id.to_string(),
            reason,
        });
        self.check_auth()?;

        let mut issues = self.issues.lock().expect("issues mutex poisoned");
        let issue = issues
            .get_mut(id)
            .ok_or_else(|| ProviderError::NotFound(id.to_string()))?;
        issue.state = match reason {
            CloseReason::Completed => IssueState::Done,
            CloseReason::NotPlanned | CloseReason::Duplicate => IssueState::Canceled,
        };
        Ok(issue.clone())
    }

    async fn comment(&self, id: &str, body: &str) -> Result<(), ProviderError> {
        self.record(MockCall::Comment {
            id: id.to_string(),
            body: body.to_string(),
        });
        self.check_auth()?;
        if self
            .issues
            .lock()
            .expect("issues mutex poisoned")
            .contains_key(id)
        {
            Ok(())
        } else {
            Err(ProviderError::NotFound(id.to_string()))
        }
    }

    fn parse_ref(&self, s: &str) -> Option<String> {
        // The mock accepts its own identifier form (`NAME-123`) and any
        // reference that already matches a stored issue's identifier.
        if self
            .issues
            .lock()
            .expect("issues mutex poisoned")
            .contains_key(s)
        {
            return Some(s.to_string());
        }
        let prefix = format!("{}-", self.name.to_ascii_uppercase());
        s.strip_prefix(&prefix).map(|_| s.to_string())
    }

    fn to_ref(&self, issue: &Issue) -> String {
        issue.identifier.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn issue(id: &str, state: IssueState) -> Issue {
        Issue {
            id: id.to_string(),
            identifier: id.to_string(),
            title: format!("Issue {id}"),
            state,
            labels: vec![],
            assignees: vec![],
            due: None,
            url: None,
            raw: serde_json::Value::Null,
        }
    }

    #[tokio::test]
    async fn fetch_returns_a_known_issue() {
        let provider = MockProvider::with_issues("mock", vec![issue("MOCK-1", IssueState::Open)]);
        let fetched = provider.fetch("MOCK-1").await.unwrap();
        assert_eq!(fetched.identifier, "MOCK-1");
        assert_eq!(fetched.state, IssueState::Open);
        assert_eq!(provider.calls(), vec![MockCall::Fetch("MOCK-1".into())]);
    }

    #[tokio::test]
    async fn fetch_returns_not_found_for_unknown_issues() {
        let provider = MockProvider::new("mock");
        let error = provider.fetch("MOCK-404").await.unwrap_err();
        assert!(matches!(error, ProviderError::NotFound(_)));
    }

    #[tokio::test]
    async fn create_mints_a_new_identifier_and_stores_the_issue() {
        let provider = MockProvider::new("mock");
        let new = NewIssue {
            title: "Do the thing".to_string(),
            labels: vec!["urgent".to_string()],
            assignee: Some("alice".to_string()),
            due: Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap()),
            ..NewIssue::default()
        };
        let created = provider.create(new.clone()).await.unwrap();
        assert_eq!(created.identifier, "MOCK-1");
        assert_eq!(created.title, "Do the thing");
        assert_eq!(created.labels, vec!["urgent"]);
        assert_eq!(created.assignees, vec!["alice"]);
        assert_eq!(created.state, IssueState::Open);

        // A second create advances the counter.
        let second = provider
            .create(NewIssue::from_title("Another"))
            .await
            .unwrap();
        assert_eq!(second.identifier, "MOCK-2");

        assert_eq!(provider.issue_count(), 2);
        assert!(matches!(provider.calls()[0], MockCall::Create(_)));
    }

    #[tokio::test]
    async fn update_mutates_only_requested_fields() {
        let provider = MockProvider::with_issues(
            "mock",
            vec![Issue {
                id: "MOCK-1".into(),
                identifier: "MOCK-1".into(),
                title: "Old title".into(),
                state: IssueState::Open,
                labels: vec!["old".into()],
                assignees: vec!["bob".into()],
                due: None,
                url: None,
                raw: serde_json::Value::Null,
            }],
        );
        let patch = IssuePatch {
            title: Some("New title".into()),
            labels: Some(vec!["new".into()]),
            ..IssuePatch::default()
        };
        let updated = provider.update("MOCK-1", patch).await.unwrap();
        assert_eq!(updated.title, "New title");
        assert_eq!(updated.labels, vec!["new"]);
        // Untouched fields stay.
        assert_eq!(updated.assignees, vec!["bob"]);
        assert_eq!(updated.state, IssueState::Open);
    }

    #[tokio::test]
    async fn update_status_transitions_state() {
        let provider = MockProvider::with_issues("mock", vec![issue("MOCK-1", IssueState::Open)]);

        let patch = IssuePatch {
            status: Some("in_progress".into()),
            ..IssuePatch::default()
        };
        let updated = provider.update("MOCK-1", patch).await.unwrap();
        assert_eq!(updated.state, IssueState::InProgress);

        let patch = IssuePatch {
            status: Some("done".into()),
            ..IssuePatch::default()
        };
        let updated = provider.update("MOCK-1", patch).await.unwrap();
        assert_eq!(updated.state, IssueState::Done);
    }

    #[tokio::test]
    async fn close_sets_done_or_canceled_based_on_reason() {
        let provider = MockProvider::with_issues(
            "mock",
            vec![
                issue("MOCK-1", IssueState::Open),
                issue("MOCK-2", IssueState::Open),
            ],
        );

        let closed = provider
            .close("MOCK-1", CloseReason::Completed)
            .await
            .unwrap();
        assert_eq!(closed.state, IssueState::Done);

        let canceled = provider
            .close("MOCK-2", CloseReason::NotPlanned)
            .await
            .unwrap();
        assert_eq!(canceled.state, IssueState::Canceled);
    }

    #[tokio::test]
    async fn close_on_unknown_issue_is_not_found() {
        let provider = MockProvider::new("mock");
        let error = provider
            .close("MOCK-404", CloseReason::Completed)
            .await
            .unwrap_err();
        assert!(matches!(error, ProviderError::NotFound(_)));
    }

    #[tokio::test]
    async fn fail_auth_makes_every_call_unauthorized() {
        let mut provider =
            MockProvider::with_issues("mock", vec![issue("MOCK-1", IssueState::Open)]);
        provider.fail_auth(true);
        assert!(matches!(
            provider.fetch("MOCK-1").await.unwrap_err(),
            ProviderError::Unauthorized
        ));
        assert!(matches!(
            provider
                .create(NewIssue::from_title("x"))
                .await
                .unwrap_err(),
            ProviderError::Unauthorized
        ));
    }

    #[test]
    fn parse_ref_accepts_the_provider_prefix_and_known_identifiers() {
        let provider = MockProvider::with_issues("mock", vec![issue("MOCK-1", IssueState::Open)]);
        assert_eq!(provider.parse_ref("MOCK-1"), Some("MOCK-1".to_string()));
        assert_eq!(provider.parse_ref("MOCK-42"), Some("MOCK-42".to_string()));
        assert_eq!(provider.parse_ref("OTHER-1"), None);
    }

    #[test]
    fn to_ref_returns_the_issue_identifier() {
        let provider = MockProvider::new("mock");
        let issue = issue("MOCK-7", IssueState::Open);
        assert_eq!(provider.to_ref(&issue), "MOCK-7");
    }

    #[tokio::test]
    async fn calls_are_recorded_in_order() {
        let provider = MockProvider::with_issues("mock", vec![issue("MOCK-1", IssueState::Open)]);
        let _ = provider.fetch("MOCK-1").await;
        let _ = provider
            .update("MOCK-1", IssuePatch::default())
            .await
            .unwrap();
        let _ = provider.close("MOCK-1", CloseReason::Completed).await;

        let calls = provider.calls();
        assert_eq!(calls.len(), 3);
        assert!(matches!(&calls[0], MockCall::Fetch(id) if id == "MOCK-1"));
        assert!(matches!(&calls[1], MockCall::Update { id, .. } if id == "MOCK-1"));
        assert!(
            matches!(&calls[2], MockCall::Close { id, reason } if id == "MOCK-1" && *reason == CloseReason::Completed)
        );
    }
}
