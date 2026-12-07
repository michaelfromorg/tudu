//! GitLab Issues provider.
//!
//! Implements the [`IssueProvider`] trait over the GitLab REST API v4. Issues
//! are addressed by their `iid` (the project-internal issue ID, not the global
//! `id`), and references use the qualified form `gl:group/project#77` or the
//! hash shorthand `#77` (resolved against the configured project).
//!
//! Authentication is a `PRIVATE-TOKEN` header resolved from `GITLAB_TOKEN` (or
//! the config/override chain).
//!
//! The configured `project` may be a numeric ID (`42`) or a URL-encodable
//! `group/project` path; paths are percent-encoded (`/` → `%2F`) in API URLs.
//!
//! Closing an issue is an update (`PUT`) with `state_event=close` sent as a
//! query parameter, per the GitLab API.

use async_trait::async_trait;
use serde::Deserialize;

use super::http::{RetryPolicy, send_with_retry};
use super::{CloseReason, Issue, IssuePatch, IssueProvider, IssueState, NewIssue, ProviderError};
use crate::config::{GitlabConfig, ProviderKind, resolve_token};

/// Subset of a GitLab issue response that [`GitlabProvider`] needs.
#[derive(Debug, Deserialize, serde::Serialize)]
struct GitlabIssueResponse {
    /// Global issue ID (integer). Not used in API paths.
    #[serde(default)]
    id: Option<i64>,
    /// Project-internal issue ID (used in API paths).
    #[serde(default)]
    iid: Option<i64>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: Option<String>,
    /// `"opened"` or `"closed"`.
    #[serde(default)]
    state: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    assignee: Option<GitlabUser>,
    #[serde(default)]
    assignees: Vec<GitlabUser>,
    #[serde(default)]
    web_url: Option<String>,
    /// ISO date string (`YYYY-MM-DD`) when a due date is set.
    #[serde(default)]
    due_date: Option<String>,
}

#[derive(Debug, Deserialize, serde::Serialize)]
struct GitlabUser {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    username: String,
}

/// A GitLab-backed issue provider bound to a single project.
pub struct GitlabProvider {
    client: reqwest::Client,
    base_url: String,
    /// The configured project (numeric ID or `group/project` path), raw form.
    project: String,
    /// How rate limits and transient server errors are retried.
    retry: RetryPolicy,
}

impl GitlabProvider {
    /// Builds a GitLab provider from a [`GitlabConfig`].
    ///
    /// Returns [`ProviderError::Unauthorized`] before any network access when
    /// no token can be resolved.
    pub fn new(config: &GitlabConfig) -> Result<Self, ProviderError> {
        let token = resolve_token(config.token.as_deref(), ProviderKind::Gitlab)
            .ok_or_else(|| ProviderError::missing_token(ProviderKind::Gitlab))?;
        Self::build(config, Some(&token))
    }

    /// Builds a provider that sends no credentials (`auth.type: none`), for
    /// public projects. Writes and private projects fail as unauthorized.
    pub fn anonymous(config: &GitlabConfig) -> Result<Self, ProviderError> {
        Self::build(config, None)
    }

    fn build(config: &GitlabConfig, token: Option<&str>) -> Result<Self, ProviderError> {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(token) = token {
            headers.insert(
                "PRIVATE-TOKEN",
                token.parse().map_err(|_| ProviderError::Unauthorized)?,
            );
        }

        let client = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .map_err(ProviderError::from)?;

        Ok(Self {
            client,
            base_url: config.base_url().trim_end_matches('/').to_string(),
            project: config.project.clone(),
            retry: RetryPolicy::default(),
        })
    }

    /// The percent-encoded project segment for API URLs.
    ///
    /// Numeric IDs are returned as-is; `group/project` paths have their `/`
    /// encoded as `%2F` (and any other reserved characters percent-encoded).
    fn url_project(&self) -> String {
        if self.project.chars().all(|c| c.is_ascii_digit()) && !self.project.is_empty() {
            return self.project.clone();
        }
        self.project
            .split('/')
            .map(urlencoding)
            .collect::<Vec<_>>()
            .join("%2F")
    }

    /// Parses a reference into the issue IID, requiring the configured
    /// project when a qualified `gl:group/project#N` form is used.
    ///
    /// Accepts `gl:<project>#N` (only when the project matches this provider),
    /// `#N` (resolved against the configured project), and a bare `N`
    /// (used internally by `update`/`close`).
    fn resolve_iid(&self, reference: &str) -> Option<i64> {
        let reference = reference.trim();
        if let Some(rest) = reference.strip_prefix("gl:") {
            let (full, number) = rest.rsplit_once('#')?;
            if full == self.project {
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

    /// Maps a GitLab issue response into the normalized [`Issue`] type.
    fn issue_from_response(&self, payload: GitlabIssueResponse) -> Issue {
        let raw = serde_json::to_value(&payload).unwrap_or(serde_json::Value::Null);
        let iid = payload.iid.unwrap_or_default();
        let identifier = format!("gl:{}#{iid}", self.project);
        let state = match payload.state.as_str() {
            "closed" => IssueState::Done,
            _ => IssueState::Open,
        };
        let labels = payload
            .labels
            .into_iter()
            .filter(|name| !name.is_empty())
            .collect();
        // GitLab may populate `assignees` even when the singular `assignee`
        // is null; prefer the array and fall back to the singular assignee.
        let mut assignees: Vec<String> = payload
            .assignees
            .into_iter()
            .map(|user| user.username)
            .filter(|login| !login.is_empty())
            .collect();
        if assignees.is_empty()
            && let Some(assignee) = payload.assignee
            && !assignee.username.is_empty()
        {
            assignees.push(assignee.username);
        }
        let due = payload
            .due_date
            .as_deref()
            .and_then(|date| chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok());

        Issue {
            id: iid.to_string(),
            identifier,
            title: payload.title,
            state,
            labels,
            assignees,
            due,
            url: payload.web_url,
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
                ProviderError::NotFound(format!("gitlab issue not found ({status})"))
            }
            // GitLab hides authorization failures for private projects as 404;
            // map both 401 and 403 to Unauthorized per the validation contract.
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                ProviderError::Unauthorized
            }
            reqwest::StatusCode::TOO_MANY_REQUESTS => {
                let retry_after = response
                    .headers()
                    .get("Retry-After")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .or_else(|| {
                        response
                            .headers()
                            .get("RateLimit-Reset")
                            .and_then(|value| value.to_str().ok())
                            .and_then(|s| s.parse::<u64>().ok())
                    });
                ProviderError::RateLimited { retry_after }
            }
            status if status.is_server_error() => {
                ProviderError::Network(format!("gitlab server error ({status})"))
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

    /// Fetches an issue by IID, mapping the response to [`Issue`].
    async fn fetch_by_iid(&self, iid: i64) -> Result<Issue, ProviderError> {
        let url = format!(
            "{}/projects/{}/issues/{iid}",
            self.base_url,
            self.url_project()
        );
        let request = self.client.get(&url);
        let response = self.send(request, reqwest::StatusCode::OK).await?;
        let payload: GitlabIssueResponse = response.json().await.map_err(ProviderError::from)?;
        Ok(self.issue_from_response(payload))
    }

    /// The user ID for an assignee: a username (`alice`, as in
    /// `assignee=@alice`) is looked up; a numeric user ID is used as is.
    async fn assignee_id(&self, assignee: &str) -> Result<i64, ProviderError> {
        if let Ok(id) = assignee.parse::<i64>() {
            return Ok(id);
        }
        let url = format!("{}/users", self.base_url);
        let request = self.client.get(&url).query(&[("username", assignee)]);
        let response = self.send(request, reqwest::StatusCode::OK).await?;
        let users: Vec<GitlabUser> = response.json().await.map_err(ProviderError::from)?;
        users.first().and_then(|user| user.id).ok_or_else(|| {
            ProviderError::UnknownName(format!("no gitlab user with username '{assignee}'"))
        })
    }
}

/// Percent-encodes a path segment for use in a URL, leaving unreserved
/// characters intact. This is a minimal encoder sufficient for `group/project`
/// paths (encoding `/` is handled by the caller, which joins on `%2F`).
fn urlencoding(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            other => {
                out.push('%');
                out.push_str(&format!("{other:02X}"));
            }
        }
    }
    out
}

#[async_trait]
impl IssueProvider for GitlabProvider {
    async fn fetch(&self, id: &str) -> Result<Issue, ProviderError> {
        let iid = self.resolve_iid(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a gitlab issue iid"))
        })?;
        self.fetch_by_iid(iid).await
    }

    async fn create(&self, new: NewIssue) -> Result<Issue, ProviderError> {
        let mut body = serde_json::json!({ "title": new.title });
        if let Some(description) = new.description {
            body["description"] = serde_json::Value::String(description);
        }
        if !new.labels.is_empty() {
            // GitLab expects labels as a comma-separated string.
            body["labels"] = serde_json::Value::String(new.labels.join(","));
        }
        if let Some(assignee) = new.assignee {
            let id = self.assignee_id(&assignee).await?;
            body["assignee_ids"] = serde_json::Value::Array(vec![serde_json::Value::Number(
                serde_json::Number::from(id),
            )]);
        }
        if let Some(due) = new.due {
            body["due_date"] = serde_json::Value::String(due.format("%Y-%m-%d").to_string());
        }

        let url = format!("{}/projects/{}/issues", self.base_url, self.url_project());
        let request = self.client.post(&url).json(&body);
        let response = self.send(request, reqwest::StatusCode::CREATED).await?;
        let payload: GitlabIssueResponse = response.json().await.map_err(ProviderError::from)?;
        Ok(self.issue_from_response(payload))
    }

    async fn update(&self, id: &str, patch: IssuePatch) -> Result<Issue, ProviderError> {
        let iid = self.resolve_iid(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a gitlab issue iid"))
        })?;

        let mut body = serde_json::Map::new();
        if let Some(title) = patch.title {
            body.insert("title".to_string(), serde_json::Value::String(title));
        }
        if let Some(labels) = patch.labels {
            // An explicit empty list clears labels (GitLab accepts "").
            body.insert(
                "labels".to_string(),
                serde_json::Value::String(labels.join(",")),
            );
        }
        if let Some(assignee) = patch.assignee {
            if assignee.is_empty() {
                // Clearing an assignee: GitLab uses `[0]` to unassign.
                body.insert(
                    "assignee_ids".to_string(),
                    serde_json::Value::Array(vec![serde_json::Value::Number(
                        serde_json::Number::from(0),
                    )]),
                );
            } else {
                let assignee_id = self.assignee_id(&assignee).await?;
                body.insert(
                    "assignee_ids".to_string(),
                    serde_json::Value::Array(vec![serde_json::Value::Number(
                        serde_json::Number::from(assignee_id),
                    )]),
                );
            }
        }
        if let Some(due) = patch.due {
            body.insert(
                "due_date".to_string(),
                serde_json::Value::String(due.format("%Y-%m-%d").to_string()),
            );
        }
        if let Some(status) = patch.status {
            let event = match status.to_ascii_lowercase().as_str() {
                "done" | "completed" | "closed" => "close",
                _ => "reopen",
            };
            body.insert(
                "state_event".to_string(),
                serde_json::Value::String(event.to_string()),
            );
        }

        let url = format!(
            "{}/projects/{}/issues/{iid}",
            self.base_url,
            self.url_project()
        );
        let request = self.client.put(&url).json(&serde_json::Value::Object(body));
        let response = self.send(request, reqwest::StatusCode::OK).await?;
        let payload: GitlabIssueResponse = response.json().await.map_err(ProviderError::from)?;
        Ok(self.issue_from_response(payload))
    }

    async fn close(&self, id: &str, _reason: CloseReason) -> Result<Issue, ProviderError> {
        let iid = self.resolve_iid(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a gitlab issue iid"))
        })?;

        // GitLab closes via a PUT with `state_event=close` as a query parameter.
        let url = format!(
            "{}/projects/{}/issues/{iid}?state_event=close",
            self.base_url,
            self.url_project()
        );
        let request = self.client.put(&url);
        let response = self.send(request, reqwest::StatusCode::OK).await?;
        let payload: GitlabIssueResponse = response.json().await.map_err(ProviderError::from)?;
        Ok(self.issue_from_response(payload))
    }

    async fn comment(&self, id: &str, body: &str) -> Result<(), ProviderError> {
        let iid = self.resolve_iid(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a gitlab issue iid"))
        })?;
        let url = format!(
            "{}/projects/{}/issues/{iid}/notes",
            self.base_url,
            self.url_project()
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
        if let Some(rest) = s.strip_prefix("gl:") {
            let (full, number) = rest.rsplit_once('#')?;
            if full == self.project {
                number.parse::<i64>().ok().map(|n| n.to_string())
            } else {
                None
            }
        } else if let Some(number) = s.strip_prefix('#') {
            number.parse::<i64>().ok().map(|n| n.to_string())
        } else {
            None
        }
    }

    fn to_ref(&self, issue: &Issue) -> String {
        format!("gl:{}#{}", self.project, issue.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GitlabConfig;
    use chrono::NaiveDate;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::{body_partial_json, header, method, path, query_param};

    fn config_at(server: &MockServer, project: &str) -> GitlabConfig {
        GitlabConfig {
            project: project.to_string(),
            token: Some("gl-secret".to_string()),
            base_url: Some(format!("{}/", server.uri())),
        }
    }

    fn provider_at(server: &MockServer) -> GitlabProvider {
        let mut provider =
            GitlabProvider::new(&config_at(server, "group/project")).expect("provider builds");
        provider.retry = RetryPolicy::NEVER;
        provider
    }

    fn issue_response(iid: i64, state: &str) -> serde_json::Value {
        serde_json::json!({
            "id": 41 + iid,
            "iid": iid,
            "project_id": 4,
            "title": "Issue title",
            "description": "Issue description in markdown",
            "state": state,
            "labels": ["bug", "backend"],
            "assignee": { "id": 9, "username": "lennie", "name": "Dr. Luella Kovacek" },
            "assignees": [ { "id": 9, "username": "lennie" } ],
            "author": { "id": 1, "username": "root", "name": "Administrator" },
            "closed_at": if state == "closed" { serde_json::json!("2016-01-04T15:31:46.176Z") } else { serde_json::Value::Null },
            "created_at": "2016-01-04T15:31:46.176Z",
            "updated_at": "2016-01-04T15:31:46.176Z",
            "web_url": format!("http://gitlab.example.com/group/project/issues/{iid}"),
            "due_date": "2025-12-31",
            "references": {
                "short": format!("#{iid}"),
                "relative": format!("project#{iid}"),
                "full": format!("group/project#{iid}")
            }
        })
    }

    #[tokio::test]
    async fn requests_carry_private_token_header_and_use_project_path() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/projects/group%2Fproject/issues/77"))
            .and(header("PRIVATE-TOKEN", "gl-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_response(77, "opened")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let issue = provider.fetch("gl:group/project#77").await.unwrap();
        assert_eq!(issue.id, "77");
        assert_eq!(issue.identifier, "gl:group/project#77");
        assert_eq!(issue.title, "Issue title");
        assert_eq!(issue.state, IssueState::Open);
        assert_eq!(issue.labels, vec!["bug", "backend"]);
        assert_eq!(issue.assignees, vec!["lennie"]);
        assert_eq!(
            issue.url.as_deref(),
            Some("http://gitlab.example.com/group/project/issues/77")
        );
        assert_eq!(
            issue.due,
            Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap())
        );
    }

    #[tokio::test]
    async fn numeric_project_id_is_used_unencoded_in_paths() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/projects/42/issues/77"))
            .and(header("PRIVATE-TOKEN", "gl-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_response(77, "opened")))
            .mount(&server)
            .await;

        let provider = GitlabProvider::new(&config_at(&server, "42")).expect("provider builds");
        let issue = provider.fetch("#77").await.unwrap();
        assert_eq!(issue.id, "77");
        assert_eq!(issue.identifier, "gl:42#77");
    }

    #[tokio::test]
    async fn missing_token_fails_before_network_access() {
        let server = MockServer::start().await;
        let config = GitlabConfig {
            project: "group/project".to_string(),
            token: None,
            base_url: Some(format!("{}/", server.uri())),
        };
        let saved_token = std::env::var("GITLAB_TOKEN").ok();
        let saved_override = std::env::var(crate::config::TOKEN_OVERRIDE_ENV).ok();
        unsafe {
            std::env::remove_var("GITLAB_TOKEN");
            std::env::remove_var(crate::config::TOKEN_OVERRIDE_ENV);
        }
        let result = GitlabProvider::new(&config);
        unsafe {
            if let Some(token) = saved_token {
                std::env::set_var("GITLAB_TOKEN", token);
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

    fn offline_provider(project: &str) -> GitlabProvider {
        let config = GitlabConfig {
            project: project.to_string(),
            token: Some("gl-secret".to_string()),
            base_url: Some("http://127.0.0.1:1/".to_string()),
        };
        GitlabProvider::new(&config).expect("provider builds")
    }

    #[test]
    fn parse_ref_accepts_qualified_form_for_configured_project() {
        let provider = offline_provider("group/project");
        assert_eq!(
            provider.parse_ref("gl:group/project#77"),
            Some("77".to_string())
        );
        assert_eq!(
            provider.parse_ref("gl:group/project#1"),
            Some("1".to_string())
        );
    }

    #[test]
    fn parse_ref_accepts_hash_shorthand() {
        let provider = offline_provider("group/project");
        assert_eq!(provider.parse_ref("#77"), Some("77".to_string()));
        assert_eq!(provider.parse_ref("#1"), Some("1".to_string()));
    }

    #[test]
    fn parse_ref_rejects_other_projects() {
        let provider = offline_provider("group/project");
        assert_eq!(provider.parse_ref("gl:other/proj#77"), None);
        assert_eq!(provider.parse_ref("gl:group/other#77"), None);
    }

    #[test]
    fn parse_ref_rejects_bare_numbers_and_garbage() {
        let provider = offline_provider("group/project");
        assert_eq!(provider.parse_ref("77"), None);
        assert_eq!(provider.parse_ref("TASK-1"), None);
        assert_eq!(provider.parse_ref("gl:group/project"), None);
        assert_eq!(provider.parse_ref(""), None);
    }

    #[test]
    fn to_ref_formats_the_qualified_reference() {
        let provider = offline_provider("group/project");
        let issue = Issue::new("77", "gl:group/project#77");
        assert_eq!(provider.to_ref(&issue), "gl:group/project#77");
    }

    #[test]
    fn to_ref_uses_numeric_project_when_configured() {
        let provider = offline_provider("42");
        let issue = Issue::new("77", "gl:42#77");
        assert_eq!(provider.to_ref(&issue), "gl:42#77");
    }

    #[tokio::test]
    async fn fetch_maps_closed_state() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/projects/group%2Fproject/issues/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_response(77, "closed")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let issue = provider.fetch("#77").await.unwrap();
        assert_eq!(issue.state, IssueState::Done);
    }

    #[tokio::test]
    async fn fetch_preserves_assignees_when_singular_assignee_is_null() {
        let server = MockServer::start().await;
        let body = serde_json::json!({
            "iid": 7,
            "title": "With array only",
            "state": "opened",
            "web_url": "http://gitlab.example.com/group/project/issues/7",
            "labels": [],
            "assignee": null,
            "assignees": [ { "id": 1, "username": "alice" }, { "id": 2, "username": "bob" } ],
        });
        Mock::given(method("GET"))
            .and(path("/projects/group%2Fproject/issues/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let issue = provider.fetch("gl:group/project#7").await.unwrap();
        assert_eq!(issue.assignees, vec!["alice", "bob"]);
    }

    #[tokio::test]
    async fn create_posts_title_description_labels_assignee_ids_and_due_date() {
        let server = MockServer::start().await;
        let expected = serde_json::json!({
            "title": "Issue title",
            "description": "Issue description in markdown",
            "labels": "bug,backend",
            "assignee_ids": [9],
            "due_date": "2025-12-31",
        });
        Mock::given(method("POST"))
            .and(path("/projects/group%2Fproject/issues"))
            .and(body_partial_json(expected))
            .respond_with(ResponseTemplate::new(201).set_body_json(issue_response(1347, "opened")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let new = NewIssue {
            title: "Issue title".to_string(),
            description: Some("Issue description in markdown".to_string()),
            labels: vec!["bug".to_string(), "backend".to_string()],
            assignee: Some("9".to_string()),
            due: Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap()),
            ..NewIssue::default()
        };
        let created = provider.create(new).await.unwrap();
        assert_eq!(created.id, "1347");
        assert_eq!(created.identifier, "gl:group/project#1347");
        assert_eq!(created.title, "Issue title");
        assert_eq!(created.state, IssueState::Open);
    }

    #[tokio::test]
    async fn create_assigns_the_user_a_username_names() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/users"))
            .and(query_param("username", "alice"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([{ "id": 42, "username": "alice" }])),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/projects/group%2Fproject/issues"))
            .and(body_partial_json(
                serde_json::json!({ "assignee_ids": [42] }),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(issue_response(1, "opened")))
            .expect(1)
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let new = NewIssue {
            title: "With assignee".to_string(),
            assignee: Some("alice".to_string()),
            ..NewIssue::default()
        };

        provider.create(new).await.unwrap();

        server.verify().await;
    }

    #[tokio::test]
    async fn create_reports_an_unknown_username() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/users"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let new = NewIssue {
            title: "With assignee".to_string(),
            assignee: Some("nobody".to_string()),
            ..NewIssue::default()
        };

        let error = provider.create(new).await.unwrap_err();

        assert_eq!(error.to_string(), "no gitlab user with username 'nobody'");
    }

    #[tokio::test]
    async fn update_puts_title_labels_and_assignee_ids() {
        let server = MockServer::start().await;
        let expected = serde_json::json!({
            "title": "Updated title",
            "labels": "bug,urgent",
            "assignee_ids": [9],
        });
        Mock::given(method("PUT"))
            .and(path("/projects/group%2Fproject/issues/77"))
            .and(body_partial_json(expected))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_response(77, "opened")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let patch = IssuePatch {
            title: Some("Updated title".to_string()),
            labels: Some(vec!["bug".to_string(), "urgent".to_string()]),
            assignee: Some("9".to_string()),
            ..IssuePatch::default()
        };
        let updated = provider.update("gl:group/project#77", patch).await.unwrap();
        assert_eq!(updated.title, "Issue title");
    }

    #[tokio::test]
    async fn update_clears_assignee_with_zero_sentinel() {
        let server = MockServer::start().await;
        let expected = serde_json::json!({
            "assignee_ids": [0],
        });
        Mock::given(method("PUT"))
            .and(path("/projects/group%2Fproject/issues/77"))
            .and(body_partial_json(expected))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_response(77, "opened")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let patch = IssuePatch {
            assignee: Some(String::new()),
            ..IssuePatch::default()
        };
        let updated = provider.update("#77", patch).await.unwrap();
        assert_eq!(updated.title, "Issue title");
    }

    #[tokio::test]
    async fn update_clears_labels_with_empty_list() {
        let server = MockServer::start().await;
        let expected = serde_json::json!({
            "labels": "",
        });
        Mock::given(method("PUT"))
            .and(path("/projects/group%2Fproject/issues/77"))
            .and(body_partial_json(expected))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_response(77, "opened")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let patch = IssuePatch {
            labels: Some(Vec::new()),
            ..IssuePatch::default()
        };
        provider.update("gl:group/project#77", patch).await.unwrap();
    }

    #[tokio::test]
    async fn close_puts_state_event_close_query_param() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/projects/group%2Fproject/issues/77"))
            .and(query_param("state_event", "close"))
            .and(header("PRIVATE-TOKEN", "gl-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_response(77, "closed")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let closed = provider
            .close("gl:group/project#77", CloseReason::Completed)
            .await
            .unwrap();
        assert_eq!(closed.state, IssueState::Done);
    }

    #[tokio::test]
    async fn not_found_maps_to_not_found() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/projects/group%2Fproject/issues/404"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "message": "404 Not Found",
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("gl:group/project#404").await.unwrap_err();
        assert!(matches!(error, ProviderError::NotFound(_)));
    }

    #[tokio::test]
    async fn unauthorized_maps_to_unauthorized() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/projects/group%2Fproject/issues/77"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "message": "401 Unauthorized",
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("gl:group/project#77").await.unwrap_err();
        assert!(matches!(error, ProviderError::Unauthorized));
    }

    #[tokio::test]
    async fn forbidden_maps_to_unauthorized() {
        // GitLab hides private-project authorization as 404, but a real 403
        // (e.g. issues feature disabled) still maps to Unauthorized per the
        // validation contract.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/projects/group%2Fproject/issues/77"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "message": "403 Forbidden",
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("gl:group/project#77").await.unwrap_err();
        assert!(matches!(error, ProviderError::Unauthorized));
    }

    #[tokio::test]
    async fn rate_limited_maps_to_rate_limited_with_retry_after() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/projects/group%2Fproject/issues/77"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "30")
                    .set_body_json(serde_json::json!({
                        "message": "429 Too Many Requests",
                    })),
            )
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("gl:group/project#77").await.unwrap_err();
        match error {
            ProviderError::RateLimited { retry_after } => assert_eq!(retry_after, Some(30)),
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn server_error_maps_to_network() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/projects/group%2Fproject/issues/77"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("gl:group/project#77").await.unwrap_err();
        assert!(matches!(error, ProviderError::Network(_)));
    }

    #[tokio::test]
    async fn transport_failure_maps_to_network() {
        let config = GitlabConfig {
            project: "group/project".to_string(),
            token: Some("gl-secret".to_string()),
            base_url: Some("http://127.0.0.1:1/".to_string()),
        };
        let provider = GitlabProvider::new(&config).expect("provider builds");
        let error = provider.fetch("gl:group/project#77").await.unwrap_err();
        assert!(matches!(error, ProviderError::Network(_)));
    }

    #[test]
    fn urlencoding_leaves_unreserved_intact() {
        assert_eq!(urlencoding("group"), "group");
        assert_eq!(urlencoding("my-project_1.2"), "my-project_1.2");
        assert_eq!(urlencoding("a b"), "a%20b");
        assert_eq!(urlencoding("a/b"), "a%2Fb");
    }

    #[tokio::test]
    async fn comment_posts_a_note_on_the_issue() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/projects/group%2Fproject/issues/77/notes"))
            .and(body_partial_json(
                serde_json::json!({ "body": "Closed by tudu." }),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({ "id": 1 })))
            .expect(1)
            .mount(&server)
            .await;

        let result = provider_at(&server).comment("#77", "Closed by tudu.").await;

        assert!(result.is_ok(), "{result:?}");
    }
}
