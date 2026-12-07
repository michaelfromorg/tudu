//! GitHub Issues provider.
//!
//! Implements the [`IssueProvider`] trait over the GitHub REST API. Issues
//! are addressed by their `number` (the project-local issue number, not the
//! global `id`), and references use the qualified form `gh:owner/repo#42`
//! or the hash shorthand `#42` (resolved against the configured repository).
//!
//! Authentication is a [Bearer token] resolved from `GITHUB_TOKEN` (or the
//! config/override chain). Every request carries `Accept:
//! application/vnd.github+json` so the v3 REST surface is used.
//!
//! Closing an issue is a regular update (`PATCH`) with `state: "closed"` and a
//! `state_reason` derived from [`CloseReason`] (`completed`, `not_planned`,
//! `duplicate`).
//!
//! [Bearer token]: https://docs.github.com/rest

use async_trait::async_trait;
use serde::Deserialize;

use super::http::{RetryPolicy, send_with_retry};
use super::{
    CloseReason, FetchOutcome, Issue, IssuePatch, IssueProvider, IssueState, NewIssue,
    ProviderError,
};
use crate::config::{GithubConfig, ProviderKind, resolve_token};

/// The `Accept` header pinned to the GitHub REST API surface.
const GITHUB_ACCEPT: &str = "application/vnd.github+json";

/// The `User-Agent` header GitHub requires on every request.
const GITHUB_USER_AGENT: &str = "tudu";

/// Subset of a GitHub issue response that [`GithubProvider`] needs.
#[derive(Debug, Deserialize, serde::Serialize)]
struct GithubIssueResponse {
    #[serde(default)]
    number: Option<u64>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    state_reason: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    labels: Vec<GithubLabel>,
    #[serde(default)]
    assignee: Option<GithubUser>,
    #[serde(default)]
    assignees: Vec<GithubUser>,
}

#[derive(Debug, Deserialize, serde::Serialize)]
struct GithubLabel {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize, serde::Serialize)]
struct GithubUser {
    #[serde(default)]
    login: String,
}

/// A GitHub-backed issue provider bound to a single repository.
pub struct GithubProvider {
    client: reqwest::Client,
    base_url: String,
    owner: String,
    repo: String,
    /// How rate limits and transient server errors are retried.
    retry: RetryPolicy,
}

/// Seconds from `now` until the Unix time `reset`, zero if it has passed.
fn seconds_until(reset: i64, now: i64) -> u64 {
    u64::try_from(reset - now).unwrap_or(0)
}

impl GithubProvider {
    /// Builds a GitHub provider from a [`GithubConfig`].
    ///
    /// Returns [`ProviderError::Unauthorized`] before any network access when
    /// no token can be resolved.
    pub fn new(config: &GithubConfig) -> Result<Self, ProviderError> {
        let token = resolve_token(config.token.as_deref(), ProviderKind::Github)
            .ok_or_else(|| ProviderError::missing_token(ProviderKind::Github))?;
        Self::build(config, Some(&token))
    }

    /// Builds a provider that sends no credentials (`auth.type: none`), for
    /// public projects. Writes and private projects fail as unauthorized.
    pub fn anonymous(config: &GithubConfig) -> Result<Self, ProviderError> {
        Self::build(config, None)
    }

    fn build(config: &GithubConfig, token: Option<&str>) -> Result<Self, ProviderError> {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(token) = token {
            headers.insert(
                "Authorization",
                format!("Bearer {token}")
                    .parse()
                    .map_err(|_| ProviderError::Unauthorized)?,
            );
        }
        headers.insert(
            "Accept",
            GITHUB_ACCEPT
                .parse()
                .map_err(|_| ProviderError::Unauthorized)?,
        );
        headers.insert(
            "User-Agent",
            GITHUB_USER_AGENT
                .parse()
                .map_err(|_| ProviderError::Unauthorized)?,
        );

        let client = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .map_err(ProviderError::from)?;

        Ok(Self {
            client,
            base_url: config.base_url().trim_end_matches('/').to_string(),
            owner: config.owner.clone(),
            repo: config.repo.clone(),
            retry: RetryPolicy::default(),
        })
    }

    /// The `/repos/{owner}/{repo}` path segment for the configured repository.
    fn repo_path(&self) -> String {
        format!("/repos/{}/{}", self.owner, self.repo)
    }

    /// Parses a reference into the issue number, requiring the configured
    /// repository when a qualified `gh:owner/repo#N` form is used.
    ///
    /// Accepts `gh:owner/repo#N` (only when owner/repo match this provider),
    /// `#N` (resolved against the configured repository), and a bare `N`
    /// (used internally by `update`/`close`).
    fn resolve_number(&self, reference: &str) -> Option<u64> {
        let reference = reference.trim();
        if let Some(rest) = reference.strip_prefix("gh:") {
            let (full, number) = rest.rsplit_once('#')?;
            let (owner, repo) = full.split_once('/')?;
            if owner == self.owner && repo == self.repo {
                number.parse().ok()
            } else {
                None
            }
        } else if let Some(number) = reference.strip_prefix('#') {
            number.parse().ok()
        } else {
            reference.parse().ok()
        }
    }

    /// Maps a GitHub issue response into the normalized [`Issue`] type.
    fn issue_from_response(&self, payload: GithubIssueResponse) -> Issue {
        let raw = serde_json::to_value(&payload).unwrap_or(serde_json::Value::Null);
        let number = payload.number.unwrap_or_default();
        let identifier = format!("gh:{}/{}#{number}", self.owner, self.repo);
        let state = match payload.state.as_str() {
            "closed" => IssueState::Done,
            _ => IssueState::Open,
        };
        let labels = payload
            .labels
            .into_iter()
            .map(|label| label.name)
            .filter(|name| !name.is_empty())
            .collect();
        // GitHub may populate `assignees` even when the singular `assignee`
        // is null; prefer the array and fall back to the singular assignee.
        let mut assignees: Vec<String> = payload
            .assignees
            .into_iter()
            .map(|user| user.login)
            .filter(|login| !login.is_empty())
            .collect();
        if assignees.is_empty()
            && let Some(assignee) = payload.assignee
            && !assignee.login.is_empty()
        {
            assignees.push(assignee.login);
        }

        Issue {
            id: number.to_string(),
            identifier,
            title: payload.title,
            state,
            labels,
            assignees,
            due: None,
            url: payload.html_url,
            raw,
        }
    }

    /// Sends a request and maps the response status to a [`ProviderError`]
    /// when it is not `expected`.
    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        expected: reqwest::StatusCode,
    ) -> Result<reqwest::Response, ProviderError> {
        let response = send_with_retry(&self.retry, request).await?;
        let status = response.status();
        if status == expected {
            return Ok(response);
        }
        Err(self.map_error(status, response).await)
    }

    /// Maps a non-success response to a [`ProviderError`].
    async fn map_error(
        &self,
        status: reqwest::StatusCode,
        response: reqwest::Response,
    ) -> ProviderError {
        match status {
            reqwest::StatusCode::NOT_FOUND => {
                ProviderError::NotFound(format!("github issue not found ({status})"))
            }
            reqwest::StatusCode::UNAUTHORIZED => ProviderError::Unauthorized,
            reqwest::StatusCode::FORBIDDEN => {
                // A 403 with a depleted rate-limit is a rate-limit error.
                let remaining = response
                    .headers()
                    .get("X-RateLimit-Remaining")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok());
                if remaining == Some(0) {
                    // X-RateLimit-Reset is a Unix time, not a delay.
                    let retry_after = response
                        .headers()
                        .get("X-RateLimit-Reset")
                        .and_then(|value| value.to_str().ok())
                        .and_then(|s| s.parse::<i64>().ok())
                        .map(|reset| seconds_until(reset, chrono::Utc::now().timestamp()));
                    ProviderError::RateLimited { retry_after }
                } else {
                    ProviderError::Forbidden
                }
            }
            reqwest::StatusCode::TOO_MANY_REQUESTS => {
                let retry_after = response
                    .headers()
                    .get("Retry-After")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok());
                ProviderError::RateLimited { retry_after }
            }
            status if status.is_server_error() => {
                ProviderError::Network(format!("github server error ({status})"))
            }
            status => {
                let message = response.text().await.unwrap_or_default();
                ProviderError::ApiError {
                    status: status.as_u16(),
                    message,
                }
            }
        }
    }

    /// Fetches an issue by number, mapping the response to [`Issue`].
    async fn fetch_by_number(&self, number: u64) -> Result<Issue, ProviderError> {
        let url = format!("{}{}/issues/{number}", self.base_url, self.repo_path());
        let request = self.client.get(&url);
        let response = self.send(request, reqwest::StatusCode::OK).await?;
        let payload: GithubIssueResponse = response.json().await.map_err(ProviderError::from)?;
        Ok(self.issue_from_response(payload))
    }

    /// Rejects a requested due date — GitHub Issues has no native due field.
    fn reject_due(due: Option<&chrono::NaiveDate>) -> Result<(), ProviderError> {
        if due.is_some() {
            Err(ProviderError::Unsupported(
                "github issues do not support a due date".to_string(),
            ))
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl IssueProvider for GithubProvider {
    async fn fetch(&self, id: &str) -> Result<Issue, ProviderError> {
        let number = self.resolve_number(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a github issue number"))
        })?;
        self.fetch_by_number(number).await
    }

    /// Sends `If-None-Match`/`If-Modified-Since` from the cached metadata.
    /// GitHub answers `304 Not Modified` for an unchanged issue; for an
    /// authenticated request that response does not count against the rate
    /// limit (anonymous 304s still do).
    async fn fetch_conditional(
        &self,
        id: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<FetchOutcome, ProviderError> {
        let number = self.resolve_number(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a github issue number"))
        })?;
        let url = format!("{}{}/issues/{number}", self.base_url, self.repo_path());
        let mut request = self.client.get(&url);
        if let Some(etag) = etag {
            request = request.header("If-None-Match", etag);
        }
        if let Some(last_modified) = last_modified {
            request = request.header("If-Modified-Since", last_modified);
        }
        let response = send_with_retry(&self.retry, request).await?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(FetchOutcome::NotModified);
        }
        if status != reqwest::StatusCode::OK {
            return Err(self.map_error(status, response).await);
        }
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        let (etag, last_modified) = (header("ETag"), header("Last-Modified"));
        let payload: GithubIssueResponse = response.json().await.map_err(ProviderError::from)?;
        Ok(FetchOutcome::Updated {
            issue: Box::new(self.issue_from_response(payload)),
            etag,
            last_modified,
        })
    }

    async fn create(&self, new: NewIssue) -> Result<Issue, ProviderError> {
        Self::reject_due(new.due.as_ref())?;

        let mut body = serde_json::json!({ "title": new.title });
        if let Some(description) = new.description {
            body["body"] = serde_json::Value::String(description);
        }
        if !new.labels.is_empty() {
            body["labels"] = serde_json::to_value(&new.labels).unwrap_or(serde_json::Value::Null);
        }
        if let Some(assignee) = new.assignee {
            body["assignees"] = serde_json::Value::Array(vec![serde_json::Value::String(assignee)]);
        }

        let url = format!("{}{}/issues", self.base_url, self.repo_path());
        let request = self.client.post(&url).json(&body);
        let response = self.send(request, reqwest::StatusCode::CREATED).await?;
        let payload: GithubIssueResponse = response.json().await.map_err(ProviderError::from)?;
        Ok(self.issue_from_response(payload))
    }

    async fn update(&self, id: &str, patch: IssuePatch) -> Result<Issue, ProviderError> {
        Self::reject_due(patch.due.as_ref())?;

        let number = self.resolve_number(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a github issue number"))
        })?;

        let mut body = serde_json::Map::new();
        if let Some(title) = patch.title {
            body.insert("title".to_string(), serde_json::Value::String(title));
        }
        if let Some(labels) = patch.labels {
            body.insert(
                "labels".to_string(),
                serde_json::to_value(&labels).unwrap_or(serde_json::Value::Null),
            );
        }
        if let Some(assignee) = patch.assignee {
            body.insert(
                "assignees".to_string(),
                serde_json::Value::Array(vec![serde_json::Value::String(assignee)]),
            );
        }
        if let Some(status) = patch.status {
            let state = match status.to_ascii_lowercase().as_str() {
                "done" | "completed" | "closed" => "closed",
                _ => "open",
            };
            body.insert(
                "state".to_string(),
                serde_json::Value::String(state.to_string()),
            );
        }

        let url = format!("{}{}/issues/{number}", self.base_url, self.repo_path());
        let request = self
            .client
            .patch(&url)
            .json(&serde_json::Value::Object(body));
        let response = self.send(request, reqwest::StatusCode::OK).await?;
        let payload: GithubIssueResponse = response.json().await.map_err(ProviderError::from)?;
        Ok(self.issue_from_response(payload))
    }

    async fn close(&self, id: &str, reason: CloseReason) -> Result<Issue, ProviderError> {
        let number = self.resolve_number(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a github issue number"))
        })?;

        let state_reason = match reason {
            CloseReason::Completed => "completed",
            CloseReason::NotPlanned => "not_planned",
            CloseReason::Duplicate => "duplicate",
        };
        let body = serde_json::json!({
            "state": "closed",
            "state_reason": state_reason,
        });

        let url = format!("{}{}/issues/{number}", self.base_url, self.repo_path());
        let request = self.client.patch(&url).json(&body);
        let response = self.send(request, reqwest::StatusCode::OK).await?;
        let payload: GithubIssueResponse = response.json().await.map_err(ProviderError::from)?;
        Ok(self.issue_from_response(payload))
    }

    async fn comment(&self, id: &str, body: &str) -> Result<(), ProviderError> {
        let number = self.resolve_number(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a github issue number"))
        })?;
        let url = format!(
            "{}{}/issues/{number}/comments",
            self.base_url,
            self.repo_path()
        );
        let request = self
            .client
            .post(&url)
            .json(&serde_json::json!({ "body": body }));
        self.send(request, reqwest::StatusCode::CREATED).await?;
        Ok(())
    }

    fn parse_ref(&self, s: &str) -> Option<String> {
        let s = s.trim();
        if let Some(rest) = s.strip_prefix("gh:") {
            let (full, number) = rest.rsplit_once('#')?;
            let (owner, repo) = full.split_once('/')?;
            if owner == self.owner && repo == self.repo {
                Some(number.to_string())
            } else {
                None
            }
        } else if let Some(number) = s.strip_prefix('#') {
            number.parse::<u64>().ok().map(|n| n.to_string())
        } else {
            None
        }
    }

    fn to_ref(&self, issue: &Issue) -> String {
        format!("gh:{}/{}#{}", self.owner, self.repo, issue.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GithubConfig;
    use chrono::NaiveDate;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::{body_partial_json, header, method, path};

    fn config_at(server: &MockServer) -> GithubConfig {
        GithubConfig {
            owner: "acme".to_string(),
            repo: "app".to_string(),
            token: Some("gh-secret".to_string()),
            base_url: Some(format!("{}/", server.uri())),
        }
    }

    fn provider_at(server: &MockServer) -> GithubProvider {
        let mut provider = GithubProvider::new(&config_at(server)).expect("provider builds");
        provider.retry = RetryPolicy::NEVER;
        provider
    }

    fn issue_response(number: u64, state: &str) -> serde_json::Value {
        serde_json::json!({
            "id": 123456 + number,
            "node_id": "MDU6SXNzdWUx",
            "number": number,
            "title": "Found a bug",
            "body": "I'm having a problem with this.",
            "state": state,
            "state_reason": if state == "closed" { serde_json::json!("completed") } else { serde_json::Value::Null },
            "html_url": format!("https://github.com/acme/app/issues/{number}"),
            "user": { "login": "octocat", "id": 1 },
            "labels": [
                { "id": 208045946, "name": "bug" },
                { "id": 208045947, "name": "urgent" }
            ],
            "assignee": { "login": "octocat", "id": 1 },
            "assignees": [ { "login": "octocat", "id": 1 } ],
            "closed_at": if state == "closed" { serde_json::json!("2025-01-01T00:00:00Z") } else { serde_json::Value::Null },
            "created_at": "2011-04-22T13:33:48Z",
            "updated_at": "2011-04-22T13:33:48Z",
        })
    }

    #[tokio::test]
    async fn requests_carry_bearer_token_and_accept_header() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/issues/42"))
            .and(header("Authorization", "Bearer gh-secret"))
            .and(header("Accept", "application/vnd.github+json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_response(42, "open")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let issue = provider.fetch("gh:acme/app#42").await.unwrap();
        assert_eq!(issue.id, "42");
        assert_eq!(issue.identifier, "gh:acme/app#42");
        assert_eq!(issue.title, "Found a bug");
        assert_eq!(issue.state, IssueState::Open);
        assert_eq!(issue.labels, vec!["bug", "urgent"]);
        assert_eq!(issue.assignees, vec!["octocat"]);
        assert_eq!(
            issue.url.as_deref(),
            Some("https://github.com/acme/app/issues/42")
        );
    }

    #[tokio::test]
    async fn missing_token_fails_before_network_access() {
        let server = MockServer::start().await;
        let config = GithubConfig {
            owner: "acme".to_string(),
            repo: "app".to_string(),
            token: None,
            base_url: Some(format!("{}/", server.uri())),
        };
        // Clear env vars so the test is deterministic.
        let saved_token = std::env::var("GITHUB_TOKEN").ok();
        let saved_override = std::env::var(crate::config::TOKEN_OVERRIDE_ENV).ok();
        unsafe {
            std::env::remove_var("GITHUB_TOKEN");
            std::env::remove_var(crate::config::TOKEN_OVERRIDE_ENV);
        }
        let result = GithubProvider::new(&config);
        unsafe {
            if let Some(token) = saved_token {
                std::env::set_var("GITHUB_TOKEN", token);
            }
            if let Some(token) = saved_override {
                std::env::set_var(crate::config::TOKEN_OVERRIDE_ENV, token);
            }
        }
        match result {
            Err(ProviderError::MissingCredential { .. }) => {}
            Ok(_) => panic!("expected MissingCredential when no token is available"),
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    fn offline_provider() -> GithubProvider {
        // Build a provider whose client is never used for the sync tests.
        let config = GithubConfig {
            owner: "acme".to_string(),
            repo: "app".to_string(),
            token: Some("gh-secret".to_string()),
            base_url: Some("http://127.0.0.1:1/".to_string()),
        };
        GithubProvider::new(&config).expect("provider builds")
    }

    #[test]
    fn parse_ref_accepts_qualified_form_for_configured_repo() {
        let provider = offline_provider();
        assert_eq!(provider.parse_ref("gh:acme/app#42"), Some("42".to_string()));
        assert_eq!(provider.parse_ref("gh:acme/app#1"), Some("1".to_string()));
    }

    #[test]
    fn parse_ref_accepts_hash_shorthand() {
        let provider = offline_provider();
        assert_eq!(provider.parse_ref("#42"), Some("42".to_string()));
        assert_eq!(provider.parse_ref("#1"), Some("1".to_string()));
    }

    #[test]
    fn parse_ref_rejects_other_owner_repo() {
        let provider = offline_provider();
        assert_eq!(provider.parse_ref("gh:other/repo#42"), None);
        assert_eq!(provider.parse_ref("gh:acme/other#42"), None);
    }

    #[test]
    fn parse_ref_rejects_bare_numbers_and_garbage() {
        let provider = offline_provider();
        assert_eq!(provider.parse_ref("42"), None);
        assert_eq!(provider.parse_ref("TASK-1"), None);
        assert_eq!(provider.parse_ref("gh:acme/app"), None);
        assert_eq!(provider.parse_ref(""), None);
    }

    #[test]
    fn to_ref_formats_the_qualified_reference() {
        let provider = offline_provider();
        let issue = Issue::new("42", "gh:acme/app#42");
        assert_eq!(provider.to_ref(&issue), "gh:acme/app#42");
    }

    #[tokio::test]
    async fn fetch_maps_state_and_assignees() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/issues/42"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_response(42, "closed")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let issue = provider.fetch("#42").await.unwrap();
        assert_eq!(issue.state, IssueState::Done);
        assert_eq!(issue.assignees, vec!["octocat"]);
    }

    #[tokio::test]
    async fn fetch_preserves_assignees_when_singular_assignee_is_null() {
        let server = MockServer::start().await;
        let body = serde_json::json!({
            "number": 7,
            "title": "With array only",
            "state": "open",
            "html_url": "https://github.com/acme/app/issues/7",
            "labels": [],
            "assignee": null,
            "assignees": [ { "login": "alice" }, { "login": "bob" } ],
        });
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/issues/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let issue = provider.fetch("gh:acme/app#7").await.unwrap();
        assert_eq!(issue.assignees, vec!["alice", "bob"]);
    }

    #[tokio::test]
    async fn create_posts_title_body_labels_and_assignees() {
        let server = MockServer::start().await;
        let expected = serde_json::json!({
            "title": "Found a bug",
            "body": "I'm having a problem with this.",
            "labels": ["bug", "urgent"],
            "assignees": ["octocat"],
        });
        Mock::given(method("POST"))
            .and(path("/repos/acme/app/issues"))
            .and(body_partial_json(expected))
            .respond_with(ResponseTemplate::new(201).set_body_json(issue_response(1347, "open")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let new = NewIssue {
            title: "Found a bug".to_string(),
            description: Some("I'm having a problem with this.".to_string()),
            labels: vec!["bug".to_string(), "urgent".to_string()],
            assignee: Some("octocat".to_string()),
            ..NewIssue::default()
        };
        let created = provider.create(new).await.unwrap();
        assert_eq!(created.id, "1347");
        assert_eq!(created.identifier, "gh:acme/app#1347");
        assert_eq!(created.title, "Found a bug");
        assert_eq!(created.state, IssueState::Open);
    }

    #[tokio::test]
    async fn create_rejects_due_date_with_unsupported_error() {
        let server = MockServer::start().await;
        let provider = provider_at(&server);
        let new = NewIssue {
            title: "With due".to_string(),
            due: Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap()),
            ..NewIssue::default()
        };
        let error = provider.create(new).await.unwrap_err();
        assert!(matches!(error, ProviderError::Unsupported(_)));
    }

    #[tokio::test]
    async fn update_patches_title_labels_assignees_and_state() {
        let server = MockServer::start().await;
        let expected = serde_json::json!({
            "title": "Updated title",
            "labels": ["bug", "urgent"],
            "assignees": ["octocat"],
            "state": "closed",
        });
        Mock::given(method("PATCH"))
            .and(path("/repos/acme/app/issues/42"))
            .and(body_partial_json(expected))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_response(42, "closed")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let patch = IssuePatch {
            title: Some("Updated title".to_string()),
            labels: Some(vec!["bug".to_string(), "urgent".to_string()]),
            assignee: Some("octocat".to_string()),
            status: Some("done".to_string()),
            ..IssuePatch::default()
        };
        let updated = provider.update("gh:acme/app#42", patch).await.unwrap();
        assert_eq!(updated.title, "Found a bug");
        assert_eq!(updated.state, IssueState::Done);
    }

    #[tokio::test]
    async fn close_sends_state_closed_and_state_reason_completed() {
        let server = MockServer::start().await;
        let expected = serde_json::json!({
            "state": "closed",
            "state_reason": "completed",
        });
        Mock::given(method("PATCH"))
            .and(path("/repos/acme/app/issues/42"))
            .and(body_partial_json(expected))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_response(42, "closed")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let closed = provider
            .close("gh:acme/app#42", CloseReason::Completed)
            .await
            .unwrap();
        assert_eq!(closed.state, IssueState::Done);
    }

    #[tokio::test]
    async fn close_maps_other_reasons_to_state_reason() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/repos/acme/app/issues/42"))
            .and(body_partial_json(
                serde_json::json!({ "state_reason": "not_planned" }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_response(42, "closed")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let closed = provider
            .close("#42", CloseReason::NotPlanned)
            .await
            .unwrap();
        assert_eq!(closed.state, IssueState::Done);
    }

    #[tokio::test]
    async fn not_found_maps_to_not_found() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/issues/404"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "message": "Not Found",
                "documentation_url": "https://docs.github.com/rest",
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("gh:acme/app#404").await.unwrap_err();
        assert!(matches!(error, ProviderError::NotFound(_)));
    }

    #[tokio::test]
    async fn unauthorized_maps_to_unauthorized() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/issues/42"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "message": "Bad credentials",
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("gh:acme/app#42").await.unwrap_err();
        assert!(matches!(error, ProviderError::Unauthorized));
    }

    #[tokio::test]
    async fn forbidden_with_depleted_rate_limit_maps_to_rate_limited() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/issues/42"))
            .respond_with(
                ResponseTemplate::new(403)
                    .insert_header("X-RateLimit-Remaining", "0")
                    .insert_header("X-RateLimit-Reset", "1690000000")
                    .set_body_json(serde_json::json!({
                        "message": "API rate limit exceeded",
                    })),
            )
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("gh:acme/app#42").await.unwrap_err();
        match error {
            // The reset is in the past, so there is nothing left to wait.
            ProviderError::RateLimited { retry_after } => assert_eq!(retry_after, Some(0)),
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn server_error_maps_to_network() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/issues/42"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("gh:acme/app#42").await.unwrap_err();
        assert!(matches!(error, ProviderError::Network(_)));
    }

    #[tokio::test]
    async fn transport_failure_maps_to_network() {
        // Point the provider at a port nothing is listening on.
        let config = GithubConfig {
            owner: "acme".to_string(),
            repo: "app".to_string(),
            token: Some("gh-secret".to_string()),
            base_url: Some("http://127.0.0.1:1/".to_string()),
        };
        let provider = GithubProvider::new(&config).expect("provider builds");
        let error = provider.fetch("gh:acme/app#42").await.unwrap_err();
        assert!(matches!(error, ProviderError::Network(_)));
    }

    #[tokio::test]
    async fn comment_posts_the_body_to_the_issue_comments() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/repos/acme/app/issues/42/comments"))
            .and(body_partial_json(
                serde_json::json!({ "body": "Closed by tudu." }),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({ "id": 1 })))
            .expect(1)
            .mount(&server)
            .await;

        let result = provider_at(&server).comment("#42", "Closed by tudu.").await;

        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn conditional_fetch_sends_the_cached_etag_and_maps_304_to_not_modified() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/issues/42"))
            .and(header("If-None-Match", "\"abc\""))
            .respond_with(ResponseTemplate::new(304))
            .mount(&server)
            .await;

        let outcome = provider_at(&server)
            .fetch_conditional("#42", Some("\"abc\""), None)
            .await
            .unwrap();

        assert!(matches!(outcome, FetchOutcome::NotModified), "{outcome:?}");
    }

    #[tokio::test]
    async fn conditional_fetch_returns_the_fresh_etag() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/issues/42"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("ETag", "\"fresh\"")
                    .set_body_json(issue_response(42, "open")),
            )
            .mount(&server)
            .await;

        let outcome = provider_at(&server)
            .fetch_conditional("#42", None, None)
            .await
            .unwrap();

        match outcome {
            FetchOutcome::Updated { etag, .. } => assert_eq!(etag.as_deref(), Some("\"fresh\"")),
            other => panic!("expected Updated, got {other:?}"),
        }
    }

    #[test]
    fn seconds_until_a_future_reset() {
        assert_eq!(seconds_until(1_700_000_900, 1_700_000_000), 900);
    }

    #[test]
    fn seconds_until_a_past_reset_is_zero() {
        assert_eq!(seconds_until(1_700_000_000, 1_700_000_900), 0);
    }
}
