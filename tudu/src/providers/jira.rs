//! Jira (Cloud REST API v3) provider.
//!
//! Implements the [`IssueProvider`] trait over the Jira REST API v3. Issues
//! are addressed by their key (`PROJ-456`), and references use the qualified
//! form `jira:PROJ-456` or the shorthand `PROJ-456` (resolved against the
//! configured project).
//!
//! Authentication is HTTP Basic with the user's email and API token
//! (`Authorization: Basic base64(email:api_token)`), resolved from
//! `JIRA_API_TOKEN` (or `JIRA_TOKEN`) plus the configured `email`.
//!
//! Descriptions are encoded as Atlassian Document Format (ADF) — structured
//! JSON (`type: doc`, `version: 1`, paragraph/text content) — never plain
//! strings. Assignee changes go through the separate `/assignee` endpoint
//! with an `accountId` (and the `-1` sentinel to unassign). Closing is a
//! two-step transition: `GET /issue/{key}/transitions`, select a transition
//! whose target `statusCategory.key` is `done`, then
//! `POST /issue/{key}/transitions`.

use async_trait::async_trait;
use serde::Deserialize;

use super::http::{RetryPolicy, send_with_retry};
use super::{CloseReason, Issue, IssuePatch, IssueProvider, IssueState, NewIssue, ProviderError};
use crate::config::{JiraConfig, ProviderKind, resolve_token};

/// The default issue type used when `NewIssue.properties` does not specify
/// an `issuetype`.
const DEFAULT_ISSUE_TYPE: &str = "Task";

/// Subset of a Jira `IssueBean` response that [`JiraProvider`] needs.
#[derive(Debug, Deserialize, serde::Serialize)]
struct IssueBean {
    #[serde(default)]
    id: String,
    #[serde(default)]
    key: String,
    #[serde(default, rename = "self")]
    self_url: Option<String>,
    #[serde(default)]
    fields: IssueFields,
}

/// The `fields` object of a Jira issue.
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct IssueFields {
    #[serde(default)]
    summary: String,
    #[serde(default)]
    status: Option<Status>,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    assignee: Option<Assignee>,
    #[serde(default)]
    duedate: Option<String>,
}

/// A Jira status, with its status category.
#[derive(Debug, Deserialize, serde::Serialize)]
struct Status {
    #[serde(default)]
    name: String,
    #[serde(default, rename = "statusCategory")]
    status_category: StatusCategory,
}

#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct StatusCategory {
    #[serde(default)]
    key: String,
}

/// A Jira assignee.
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct Assignee {
    #[serde(default, rename = "accountId")]
    account_id: Option<String>,
    #[serde(default, rename = "displayName")]
    display_name: String,
}

/// One issue type's statuses, from `GET /project/{key}/statuses`.
#[derive(Debug, Deserialize)]
struct IssueTypeStatuses {
    #[serde(default)]
    name: String,
    #[serde(default)]
    statuses: Vec<NamedStatus>,
}

#[derive(Debug, Deserialize)]
struct NamedStatus {
    #[serde(default)]
    name: String,
}

/// A transitions list response.
#[derive(Debug, Deserialize)]
struct TransitionsResponse {
    #[serde(default)]
    transitions: Vec<Transition>,
}

/// A single available transition.
#[derive(Debug, Deserialize)]
struct Transition {
    id: String,
    #[serde(default)]
    to: TransitionTarget,
}

/// The `to` status of a transition.
#[derive(Debug, Default, Deserialize)]
struct TransitionTarget {
    /// The status the issue lands in, e.g. `In Progress`.
    #[serde(default)]
    name: String,
    #[serde(default, rename = "statusCategory")]
    status_category: StatusCategory,
}

/// A Jira-backed issue provider bound to a single project.
pub struct JiraProvider {
    client: reqwest::Client,
    base_url: String,
    server: String,
    project: String,
    /// How rate limits and transient server errors are retried.
    retry: RetryPolicy,
}

impl JiraProvider {
    /// Builds a Jira provider from a [`JiraConfig`].
    ///
    /// Returns [`ProviderError::MissingCredential`] before any network access
    /// when no token or account email can be resolved. The email comes from
    /// `email:` in config, else `JIRA_EMAIL`.
    pub fn new(config: &JiraConfig) -> Result<Self, ProviderError> {
        let token = resolve_token(config.token.as_deref(), ProviderKind::Jira)
            .ok_or_else(|| ProviderError::missing_token(ProviderKind::Jira))?;
        let email = config
            .email
            .clone()
            .filter(|e| !e.is_empty())
            .or_else(|| std::env::var("JIRA_EMAIL").ok().filter(|e| !e.is_empty()))
            .ok_or_else(|| ProviderError::MissingCredential {
                provider: "jira",
                what: "account email",
                hint: "set `email:` on the provider in .tudu.yaml or `JIRA_EMAIL`".to_string(),
            })?;

        let credentials = format!("{email}:{token}");
        let encoded = base64_standard(credentials.as_bytes());
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "Authorization",
            format!("Basic {encoded}")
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
            server: config.server.trim_end_matches('/').to_string(),
            project: config.project.clone(),
            retry: RetryPolicy::default(),
        })
    }

    /// The web URL for an issue key (`{server}/browse/{key}`).
    fn browse_url(&self, key: &str) -> String {
        format!("{}/browse/{key}", self.server)
    }

    /// Validates that `key` is a well-formed Jira key (`PROJ-123`) whose
    /// project prefix matches the configured project.
    fn validate_key(&self, key: &str) -> Option<String> {
        let key = key.trim();
        let (prefix, number) = key.split_once('-')?;
        if prefix.is_empty() || number.is_empty() {
            return None;
        }
        if !prefix
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        {
            return None;
        }
        if !number.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        if prefix != self.project {
            return None;
        }
        Some(key.to_string())
    }

    /// Parses a reference into the Jira key, requiring the configured
    /// project.
    ///
    /// Accepts `jira:PROJ-456` and shorthand `PROJ-456` (only when the
    /// project matches this provider), and a bare key (used internally).
    fn resolve_key(&self, reference: &str) -> Option<String> {
        let reference = reference.trim();
        let key = if let Some(rest) = reference.strip_prefix("jira:") {
            rest.trim()
        } else {
            reference
        };
        self.validate_key(key)
    }

    /// Maps a Jira `IssueBean` into the normalized [`Issue`] type.
    fn issue_from_response(&self, payload: IssueBean) -> Issue {
        let raw = serde_json::to_value(&payload).unwrap_or(serde_json::Value::Null);
        let state = payload
            .fields
            .status
            .as_ref()
            .map(|status| match status.status_category.key.as_str() {
                "done" => IssueState::Done,
                "indeterminate" => IssueState::InProgress,
                _ => IssueState::Open,
            })
            .unwrap_or(IssueState::Open);
        let labels = payload
            .fields
            .labels
            .into_iter()
            .filter(|name| !name.is_empty())
            .collect();
        let assignees = payload
            .fields
            .assignee
            .as_ref()
            .into_iter()
            .filter_map(|assignee| {
                assignee
                    .account_id
                    .clone()
                    .filter(|id| !id.is_empty())
                    .or_else(|| {
                        if !assignee.display_name.is_empty() {
                            Some(assignee.display_name.clone())
                        } else {
                            None
                        }
                    })
            })
            .collect();
        let due = payload
            .fields
            .duedate
            .as_deref()
            .and_then(|date| chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok());

        Issue {
            id: payload.id,
            identifier: payload.key.clone(),
            title: payload.fields.summary,
            state,
            labels,
            assignees,
            due,
            url: Some(self.browse_url(&payload.key)),
            raw,
        }
    }

    /// The account ID for an assignee. A display name or email (as in
    /// `assignee=@alice`) is looked up among the users assignable in the
    /// project; an account ID is used as is.
    async fn account_id(&self, assignee: &str) -> Result<String, ProviderError> {
        if is_account_id(assignee) {
            return Ok(assignee.to_string());
        }
        let url = format!("{}/user/assignable/search", self.base_url);
        let request = self
            .client
            .get(&url)
            .query(&[("project", self.project.as_str()), ("query", assignee)]);
        let response = self.send(request, reqwest::StatusCode::OK).await?;
        let users: Vec<JiraUser> = response.json().await.map_err(ProviderError::from)?;
        pick_user(assignee, &users, &self.project)
    }

    /// Fails unless `status` (any case) is a status issues of `issue_type`
    /// can have in the project. Checked before creating, so a typo cannot
    /// leave behind an issue whose TODO was never rewritten.
    async fn check_status_exists(
        &self,
        issue_type: &str,
        status: &str,
    ) -> Result<(), ProviderError> {
        let url = format!("{}/project/{}/statuses", self.base_url, self.project);
        let response = self
            .send(self.client.get(&url), reqwest::StatusCode::OK)
            .await?;
        let types: Vec<IssueTypeStatuses> = response.json().await.map_err(ProviderError::from)?;
        let statuses: Vec<&str> = types
            .iter()
            .filter(|kind| kind.name.eq_ignore_ascii_case(issue_type))
            .flat_map(|kind| kind.statuses.iter().map(|status| status.name.as_str()))
            .collect();
        if statuses
            .iter()
            .any(|name| name.to_lowercase() == status.to_lowercase())
        {
            return Ok(());
        }
        Err(ProviderError::UnknownName(format!(
            "no jira status '{status}' for {issue_type} issues in project {}; known: {}",
            self.project,
            statuses.join(", ")
        )))
    }

    /// The transitions available from the issue's current status.
    async fn transitions(&self, key: &str) -> Result<Vec<Transition>, ProviderError> {
        let url = format!("{}/issue/{key}/transitions", self.base_url);
        let response = self
            .send(self.client.get(&url), reqwest::StatusCode::OK)
            .await?;
        let list: TransitionsResponse = response.json().await.map_err(ProviderError::from)?;
        Ok(list.transitions)
    }

    async fn apply_transition(&self, key: &str, transition_id: &str) -> Result<(), ProviderError> {
        let url = format!("{}/issue/{key}/transitions", self.base_url);
        let body = serde_json::json!({ "transition": { "id": transition_id } });
        self.send(
            self.client.post(&url).json(&body),
            reqwest::StatusCode::NO_CONTENT,
        )
        .await?;
        Ok(())
    }

    /// Moves the issue to the status called `status` (any case). Jira has no
    /// "set status" field: the change must follow a workflow transition, so
    /// this takes the available transition that lands in that status. An
    /// issue already in it is left alone.
    async fn move_to_status(&self, key: &str, status: &str) -> Result<(), ProviderError> {
        let transitions = self.transitions(key).await?;
        let wanted = status.to_lowercase();
        if let Some(transition) = transitions
            .iter()
            .find(|transition| transition.to.name.to_lowercase() == wanted)
        {
            return self.apply_transition(key, &transition.id).await;
        }
        let current = self.fetch_by_key(key).await?;
        let current_status = current
            .raw
            .pointer("/fields/status/name")
            .and_then(|name| name.as_str())
            .unwrap_or_default();
        if current_status.to_lowercase() == wanted {
            return Ok(());
        }
        let reachable: Vec<&str> = transitions
            .iter()
            .map(|transition| transition.to.name.as_str())
            .collect();
        Err(ProviderError::UnknownName(format!(
            "jira issue {key} cannot move from '{current_status}' to '{status}'; reachable: {}",
            reachable.join(", ")
        )))
    }

    /// Sends a request and maps the response status to a [`ProviderError`]
    /// when it is not `expected`. A 204 response is allowed when `expected`
    /// is `NO_CONTENT`.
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
                ProviderError::NotFound(format!("jira issue not found ({status})"))
            }
            reqwest::StatusCode::UNAUTHORIZED => ProviderError::Unauthorized,
            reqwest::StatusCode::FORBIDDEN => ProviderError::Forbidden,
            reqwest::StatusCode::TOO_MANY_REQUESTS => {
                let retry_after = response
                    .headers()
                    .get("Retry-After")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok());
                ProviderError::RateLimited { retry_after }
            }
            status if status.is_server_error() => {
                ProviderError::Network(format!("jira server error ({status})"))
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

    /// Fetches an issue by key, mapping the response to [`Issue`].
    async fn fetch_by_key(&self, key: &str) -> Result<Issue, ProviderError> {
        let url = format!("{}/issue/{key}", self.base_url);
        let request = self.client.get(&url);
        let response = self.send(request, reqwest::StatusCode::OK).await?;
        let payload: IssueBean = response.json().await.map_err(ProviderError::from)?;
        Ok(self.issue_from_response(payload))
    }

    /// Converts a plain-text description into Atlassian Document Format.
    ///
    /// Each line becomes a paragraph containing a single text node. An empty
    /// description becomes a single empty paragraph.
    fn adf_description(description: &str) -> serde_json::Value {
        let paragraphs: Vec<serde_json::Value> = description
            .split('\n')
            .map(|line| serde_json::json!({ "type": "paragraph", "content": adf_inline(line) }))
            .collect();
        serde_json::json!({
            "type": "doc",
            "version": 1,
            "content": paragraphs,
        })
    }
}

/// Converts the inline Markdown tudu writes into descriptions and comments
/// (`` `code` `` and `[label](url)`, whose label may itself be code) into
/// ADF text nodes, since Jira shows Markdown literally. Anything else is
/// plain text.
fn adf_inline(line: &str) -> Vec<serde_json::Value> {
    let mut nodes = Vec::new();
    let mut plain = String::new();
    let mut rest = line;
    while let Some(c) = rest.chars().next() {
        let parsed = match c {
            '`' => rest[1..].find('`').map(|end| {
                let code = &rest[1..1 + end];
                (adf_text(code, true, None), 2 + end)
            }),
            '[' => rest.find("](").and_then(|middle| {
                let end = rest[middle + 2..].find(')')?;
                let label = &rest[1..middle];
                let url = &rest[middle + 2..middle + 2 + end];
                let (label, code) = match label.strip_prefix('`').and_then(|l| l.strip_suffix('`'))
                {
                    Some(inner) => (inner, true),
                    None => (label, false),
                };
                Some((adf_text(label, code, Some(url)), middle + 3 + end))
            }),
            _ => None,
        };
        match parsed {
            Some((node, consumed)) if consumed > 2 => {
                if !plain.is_empty() {
                    nodes.push(adf_text(&std::mem::take(&mut plain), false, None));
                }
                nodes.push(node);
                rest = &rest[consumed..];
            }
            _ => {
                plain.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    if !plain.is_empty() {
        nodes.push(adf_text(&plain, false, None));
    }
    nodes
}

fn adf_text(text: &str, code: bool, link: Option<&str>) -> serde_json::Value {
    let mut marks = Vec::new();
    if code {
        marks.push(serde_json::json!({ "type": "code" }));
    }
    if let Some(href) = link {
        marks.push(serde_json::json!({ "type": "link", "attrs": { "href": href } }));
    }
    let mut node = serde_json::json!({ "type": "text", "text": text });
    if !marks.is_empty() {
        node["marks"] = serde_json::Value::Array(marks);
    }
    node
}

/// Standard-base64 encodes a byte slice (RFC 4648, `+`/`/` alphabet, padded).
///
/// This is a minimal implementation to avoid adding a `base64` crate
/// dependency for the single Jira Basic-auth header.
fn base64_standard(input: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((triple >> 18) & 0x3F) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[async_trait]
impl IssueProvider for JiraProvider {
    async fn fetch(&self, id: &str) -> Result<Issue, ProviderError> {
        let key = self.resolve_key(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a jira issue key"))
        })?;
        self.fetch_by_key(&key).await
    }

    async fn create(&self, new: NewIssue) -> Result<Issue, ProviderError> {
        let mut fields = serde_json::Map::new();
        fields.insert(
            "project".to_string(),
            serde_json::json!({ "key": self.project }),
        );
        fields.insert("summary".to_string(), serde_json::Value::String(new.title));
        let issue_type = new
            .properties
            .get("prop.issuetype")
            .or_else(|| new.properties.get("issuetype"))
            .cloned()
            .unwrap_or_else(|| DEFAULT_ISSUE_TYPE.to_string());
        if let Some(status) = new.properties.get("status") {
            self.check_status_exists(&issue_type, status).await?;
        }
        fields.insert(
            "issuetype".to_string(),
            serde_json::json!({ "name": issue_type }),
        );
        if !new.labels.is_empty() {
            fields.insert(
                "labels".to_string(),
                serde_json::to_value(&new.labels).unwrap_or(serde_json::Value::Null),
            );
        }
        if let Some(assignee) = new.assignee {
            fields.insert(
                "assignee".to_string(),
                serde_json::json!({ "accountId": self.account_id(&assignee).await? }),
            );
        }
        if let Some(description) = new.description {
            fields.insert(
                "description".to_string(),
                Self::adf_description(&description),
            );
        }
        if let Some(due) = new.due {
            fields.insert(
                "duedate".to_string(),
                serde_json::Value::String(due.format("%Y-%m-%d").to_string()),
            );
        }
        insert_prop_fields(&mut fields, &new.properties);

        let body = serde_json::json!({ "fields": serde_json::Value::Object(fields) });
        let url = format!("{}/issue", self.base_url);
        let request = self.client.post(&url).json(&body);
        let response = self.send(request, reqwest::StatusCode::CREATED).await?;
        let created: CreatedIssue = response.json().await.map_err(ProviderError::from)?;
        // Every issue starts in the workflow's first status; `status=` asks
        // for another.
        if let Some(status) = new.properties.get("status") {
            self.move_to_status(&created.key, status).await?;
        }
        // Fetch the full issue so the returned Issue has all fields.
        self.fetch_by_key(&created.key).await
    }

    async fn update(&self, id: &str, patch: IssuePatch) -> Result<Issue, ProviderError> {
        let key = self.resolve_key(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a jira issue key"))
        })?;

        let mut fields = serde_json::Map::new();
        if let Some(title) = patch.title {
            fields.insert("summary".to_string(), serde_json::Value::String(title));
        }
        if let Some(labels) = patch.labels {
            fields.insert(
                "labels".to_string(),
                serde_json::to_value(&labels).unwrap_or(serde_json::Value::Null),
            );
        }
        if let Some(due) = patch.due {
            fields.insert(
                "duedate".to_string(),
                serde_json::Value::String(due.format("%Y-%m-%d").to_string()),
            );
        }
        // Description updates are not exposed via IssuePatch today.
        insert_prop_fields(&mut fields, &patch.properties);

        if !fields.is_empty() {
            let body = serde_json::json!({ "fields": serde_json::Value::Object(fields) });
            let url = format!("{}/issue/{key}", self.base_url);
            let request = self.client.put(&url).json(&body);
            // Jira returns 204 No Content for a plain update.
            self.send(request, reqwest::StatusCode::NO_CONTENT).await?;
        }

        if let Some(assignee) = patch.assignee {
            let account_id = if assignee.is_empty() {
                // The documented unassign sentinel.
                "-1".to_string()
            } else {
                self.account_id(&assignee).await?
            };
            let url = format!("{}/issue/{key}/assignee", self.base_url);
            let body = serde_json::json!({ "accountId": account_id });
            let request = self.client.put(&url).json(&body);
            // Assignee endpoint returns 204 No Content.
            self.send(request, reqwest::StatusCode::NO_CONTENT).await?;
        }

        if let Some(status) = patch.status {
            self.move_to_status(&key, &status).await?;
        }

        // Fetch the updated issue so the returned Issue reflects all changes.
        self.fetch_by_key(&key).await
    }

    async fn close(&self, id: &str, _reason: CloseReason) -> Result<Issue, ProviderError> {
        let key = self.resolve_key(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a jira issue key"))
        })?;

        let done = self
            .transitions(&key)
            .await?
            .into_iter()
            .find(|transition| transition.to.status_category.key == "done")
            .ok_or_else(|| {
                ProviderError::Unsupported(format!("no 'done' transition available for {key}"))
            })?;
        self.apply_transition(&key, &done.id).await?;
        self.fetch_by_key(&key).await
    }

    async fn comment(&self, id: &str, body: &str) -> Result<(), ProviderError> {
        let key = self.resolve_key(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a jira issue key"))
        })?;
        let url = format!("{}/issue/{key}/comment", self.base_url);
        let request = self
            .client
            .post(&url)
            .json(&serde_json::json!({ "body": Self::adf_description(body) }));
        self.send(request, reqwest::StatusCode::CREATED).await?;
        Ok(())
    }

    fn parse_ref(&self, s: &str) -> Option<String> {
        self.resolve_key(s)
    }

    fn to_ref(&self, issue: &Issue) -> String {
        format!("jira:{}", issue.identifier)
    }
}

/// A user from Jira's user search.
#[derive(Debug, Deserialize)]
struct JiraUser {
    #[serde(rename = "accountId")]
    account_id: String,
    #[serde(default, rename = "displayName")]
    display_name: String,
    /// Hidden unless the user's privacy settings allow it.
    #[serde(default, rename = "emailAddress")]
    email: Option<String>,
}

/// Whether `value` is an Atlassian account ID: `<digits>:<uuid>`, or the
/// older 24 hex digits.
fn is_account_id(value: &str) -> bool {
    let new_form = value.split_once(':').is_some_and(|(site, id)| {
        !site.is_empty() && site.bytes().all(|b| b.is_ascii_digit()) && id.len() == 36
    });
    let old_form = value.len() == 24 && value.bytes().all(|b| b.is_ascii_hexdigit());
    new_form || old_form
}

/// Chooses the user `assignee` means from a search, which matches prefixes
/// of names and emails: an exact display name or email wins, and otherwise
/// the search must have found exactly one user.
fn pick_user(assignee: &str, users: &[JiraUser], project: &str) -> Result<String, ProviderError> {
    let wanted = assignee.to_lowercase();
    let exact = users.iter().find(|user| {
        user.display_name.to_lowercase() == wanted
            || user
                .email
                .as_deref()
                .is_some_and(|email| email.to_lowercase() == wanted)
    });
    match (exact, users) {
        (Some(user), _) => Ok(user.account_id.clone()),
        (None, [only]) => Ok(only.account_id.clone()),
        (None, []) => Err(ProviderError::UnknownName(format!(
            "no jira user '{assignee}' can be assigned in project {project}"
        ))),
        (None, many) => {
            let names: Vec<&str> = many.iter().map(|user| user.display_name.as_str()).collect();
            Err(ProviderError::UnknownName(format!(
                "jira user '{assignee}' is ambiguous in project {project}: {}",
                names.join(", ")
            )))
        }
    }
}

/// The minimal 201 response from `POST /rest/api/3/issue`.
#[derive(Debug, Deserialize)]
struct CreatedIssue {
    #[serde(default)]
    key: String,
}

/// Copies `prop.<field>` overrides into a Jira `fields` object as plain
/// string values, keyed by the field name without the `prop.` prefix (e.g.
/// `prop.customfield_10010`). `prop.issuetype` is handled by `create` and other
/// property keys belong to tudu, not Jira.
fn insert_prop_fields(
    fields: &mut serde_json::Map<String, serde_json::Value>,
    properties: &std::collections::BTreeMap<String, String>,
) {
    for (key, value) in properties {
        if let Some(field) = key.strip_prefix("prop.")
            && field != "issuetype"
        {
            fields.insert(field.to_string(), serde_json::Value::String(value.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::JiraConfig;
    use chrono::NaiveDate;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::{body_partial_json, header, method, path, query_param};

    fn config_at(server: &MockServer) -> JiraConfig {
        JiraConfig {
            server: "https://jira.example.test".to_string(),
            project: "PROJ".to_string(),
            email: Some("dev@example.com".to_string()),
            token: Some("jira-secret".to_string()),
            base_url: Some(format!("{}/rest/api/3", server.uri())),
        }
    }

    fn provider_at(server: &MockServer) -> JiraProvider {
        let mut provider = JiraProvider::new(&config_at(server)).expect("provider builds");
        provider.retry = RetryPolicy::NEVER;
        provider
    }

    fn issue_bean(key: &str, status_category: &str) -> serde_json::Value {
        serde_json::json!({
            "id": "10001",
            "key": key,
            "self": "https://jira.example.test/rest/api/3/issue/10001",
            "fields": {
                "summary": "Issue title",
                "status": {
                    "name": "To Do",
                    "id": "10000",
                    "statusCategory": {
                        "key": status_category,
                        "name": "To Do",
                        "colorName": "blue-gray",
                        "id": 2
                    }
                },
                "labels": ["bug", "backend"],
                "assignee": {
                    "accountId": "5b10a2844c20165700ede21g",
                    "displayName": "Mia Krystof",
                    "emailAddress": "mia@example.com"
                },
                "issuetype": { "name": "Bug", "id": "10000" },
                "project": { "key": "PROJ", "id": "10000", "name": "Project Name" },
                "duedate": "2025-12-31",
                "created": "2023-01-01T10:00:00.000+0000",
                "updated": "2023-01-02T12:00:00.000+0000"
            }
        })
    }

    #[tokio::test]
    async fn requests_use_basic_auth_and_rest_api_v3_paths() {
        let server = MockServer::start().await;
        let expected_auth = format!("Basic {}", base64_standard(b"dev@example.com:jira-secret"));
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-456"))
            .and(header("Authorization", expected_auth))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_bean("PROJ-456", "new")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let issue = provider.fetch("jira:PROJ-456").await.unwrap();
        assert_eq!(issue.id, "10001");
        assert_eq!(issue.identifier, "PROJ-456");
        assert_eq!(issue.title, "Issue title");
        assert_eq!(issue.state, IssueState::Open);
        assert_eq!(issue.labels, vec!["bug", "backend"]);
        assert_eq!(issue.assignees, vec!["5b10a2844c20165700ede21g"]);
        assert_eq!(
            issue.url.as_deref(),
            Some("https://jira.example.test/browse/PROJ-456")
        );
        assert_eq!(
            issue.due,
            Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap())
        );
    }

    #[tokio::test]
    async fn fetch_maps_indeterminate_to_in_progress_and_done_to_done() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-100"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(issue_bean("PROJ-100", "indeterminate")),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-200"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_bean("PROJ-200", "done")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        assert_eq!(
            provider.fetch("jira:PROJ-100").await.unwrap().state,
            IssueState::InProgress
        );
        assert_eq!(
            provider.fetch("jira:PROJ-200").await.unwrap().state,
            IssueState::Done
        );
    }

    #[tokio::test]
    async fn fetch_falls_back_to_display_name_when_account_id_absent() {
        let server = MockServer::start().await;
        let body = serde_json::json!({
            "id": "10002",
            "key": "PROJ-7",
            "fields": {
                "summary": "No account id",
                "status": { "statusCategory": { "key": "new" } },
                "labels": [],
                "assignee": { "displayName": "Mia Krystof" },
            }
        });
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let issue = provider.fetch("jira:PROJ-7").await.unwrap();
        assert_eq!(issue.assignees, vec!["Mia Krystof"]);
    }

    #[tokio::test]
    async fn missing_token_fails_before_network_access() {
        let server = MockServer::start().await;
        let config = JiraConfig {
            server: "https://jira.example.test".to_string(),
            project: "PROJ".to_string(),
            email: Some("dev@example.com".to_string()),
            token: None,
            base_url: Some(format!("{}/rest/api/3", server.uri())),
        };
        let saved_token = std::env::var("JIRA_API_TOKEN").ok();
        let saved_token2 = std::env::var("JIRA_TOKEN").ok();
        let saved_override = std::env::var(crate::config::TOKEN_OVERRIDE_ENV).ok();
        unsafe {
            std::env::remove_var("JIRA_API_TOKEN");
            std::env::remove_var("JIRA_TOKEN");
            std::env::remove_var(crate::config::TOKEN_OVERRIDE_ENV);
        }
        let result = JiraProvider::new(&config);
        unsafe {
            if let Some(token) = saved_token {
                std::env::set_var("JIRA_API_TOKEN", token);
            }
            if let Some(token) = saved_token2 {
                std::env::set_var("JIRA_TOKEN", token);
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

    #[tokio::test]
    async fn missing_email_fails_before_network_access() {
        let server = MockServer::start().await;
        let config = JiraConfig {
            server: "https://jira.example.test".to_string(),
            project: "PROJ".to_string(),
            email: None,
            token: Some("jira-secret".to_string()),
            base_url: Some(format!("{}/rest/api/3", server.uri())),
        };
        let saved_email = std::env::var("JIRA_EMAIL").ok();
        unsafe {
            std::env::remove_var("JIRA_EMAIL");
        }
        let result = JiraProvider::new(&config);
        unsafe {
            if let Some(email) = saved_email {
                std::env::set_var("JIRA_EMAIL", email);
            }
        }
        match result {
            Err(ProviderError::MissingCredential { what, .. }) => assert_eq!(what, "account email"),
            Ok(_) => panic!("expected MissingCredential when no email is configured"),
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    fn offline_provider() -> JiraProvider {
        let config = JiraConfig {
            server: "https://jira.example.test".to_string(),
            project: "PROJ".to_string(),
            email: Some("dev@example.com".to_string()),
            token: Some("jira-secret".to_string()),
            base_url: Some("http://127.0.0.1:1/rest/api/3".to_string()),
        };
        JiraProvider::new(&config).expect("provider builds")
    }

    #[test]
    fn parse_ref_accepts_qualified_form_for_configured_project() {
        let provider = offline_provider();
        assert_eq!(
            provider.parse_ref("jira:PROJ-456"),
            Some("PROJ-456".to_string())
        );
        assert_eq!(
            provider.parse_ref("jira:PROJ-1"),
            Some("PROJ-1".to_string())
        );
    }

    #[test]
    fn parse_ref_accepts_shorthand_for_configured_project() {
        let provider = offline_provider();
        assert_eq!(provider.parse_ref("PROJ-456"), Some("PROJ-456".to_string()));
        assert_eq!(provider.parse_ref("PROJ-1"), Some("PROJ-1".to_string()));
    }

    #[test]
    fn parse_ref_rejects_disallowed_project() {
        let provider = offline_provider();
        assert_eq!(provider.parse_ref("jira:OTHER-456"), None);
        assert_eq!(provider.parse_ref("OTHER-456"), None);
    }

    #[test]
    fn parse_ref_rejects_malformed_keys() {
        let provider = offline_provider();
        assert_eq!(provider.parse_ref("jira:PROJ"), None);
        assert_eq!(provider.parse_ref("jira:proj-456"), None);
        assert_eq!(provider.parse_ref("jira:PROJ-abc"), None);
        assert_eq!(provider.parse_ref("PROJ-"), None);
        assert_eq!(provider.parse_ref(""), None);
        assert_eq!(provider.parse_ref("jira:"), None);
    }

    #[test]
    fn to_ref_formats_the_qualified_reference() {
        let provider = offline_provider();
        let issue = Issue::new("10001", "PROJ-456");
        assert_eq!(provider.to_ref(&issue), "jira:PROJ-456");
    }

    #[tokio::test]
    async fn create_posts_adf_description_and_mapped_fields() {
        let server = MockServer::start().await;
        let expected = serde_json::json!({
            "fields": {
                "project": { "key": "PROJ" },
                "summary": "Issue title",
                "issuetype": { "name": "Bug" },
                "labels": ["bugfix", "backend"],
                "assignee": { "accountId": "5b109f2e9729b51b54dc274d" },
                "duedate": "2025-12-31",
                "description": {
                    "type": "doc",
                    "version": 1,
                    "content": [
                        {
                            "type": "paragraph",
                            "content": [{ "type": "text", "text": "Issue description" }]
                        }
                    ]
                }
            }
        });
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_partial_json(expected))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "10045",
                "key": "PROJ-124",
                "self": "https://jira.example.test/rest/api/3/issue/10045"
            })))
            .mount(&server)
            .await;
        // The create fetches the full issue after creation.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-124"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_bean("PROJ-124", "new")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let new = NewIssue {
            title: "Issue title".to_string(),
            description: Some("Issue description".to_string()),
            labels: vec!["bugfix".to_string(), "backend".to_string()],
            assignee: Some("5b109f2e9729b51b54dc274d".to_string()),
            due: Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap()),
            properties: {
                let mut props = std::collections::BTreeMap::new();
                props.insert("issuetype".to_string(), "Bug".to_string());
                props
            },
            source: None,
        };
        let created = provider.create(new).await.unwrap();
        assert_eq!(created.identifier, "PROJ-124");
        assert_eq!(created.title, "Issue title");
        assert_eq!(created.state, IssueState::Open);
    }

    #[tokio::test]
    async fn create_uses_default_issue_type_when_unspecified() {
        let server = MockServer::start().await;
        let expected = serde_json::json!({
            "fields": {
                "project": { "key": "PROJ" },
                "issuetype": { "name": "Task" },
            }
        });
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_partial_json(expected))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "10046",
                "key": "PROJ-125",
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-125"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_bean("PROJ-125", "new")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let created = provider
            .create(NewIssue::from_title("Just a title"))
            .await
            .unwrap();
        assert_eq!(created.identifier, "PROJ-125");
    }

    #[tokio::test]
    async fn create_maps_prop_attributes_to_jira_fields() {
        let server = MockServer::start().await;
        let expected = serde_json::json!({
            "fields": {
                "issuetype": { "name": "Bug" },
                "customfield_10010": "high",
            }
        });
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_partial_json(expected))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "10047",
                "key": "PROJ-126",
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-126"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_bean("PROJ-126", "new")))
            .mount(&server)
            .await;
        let mut new = NewIssue::from_title("Typed");
        new.properties
            .insert("prop.issuetype".to_string(), "Bug".to_string());
        new.properties
            .insert("prop.customfield_10010".to_string(), "high".to_string());

        let created = provider_at(&server).create(new).await;

        assert_eq!(created.unwrap().identifier, "PROJ-126");
    }

    #[tokio::test]
    async fn update_sends_prop_attributes_without_the_prefix() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-456"))
            .and(body_partial_json(serde_json::json!({
                "fields": { "customfield_10010": "high" }
            })))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-456"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(issue_bean("PROJ-456", "indeterminate")),
            )
            .mount(&server)
            .await;
        let mut patch = IssuePatch::default();
        patch
            .properties
            .insert("prop.customfield_10010".to_string(), "high".to_string());

        let updated = provider_at(&server).update("jira:PROJ-456", patch).await;

        assert_eq!(updated.unwrap().identifier, "PROJ-456");
    }

    fn user(account_id: &str, display_name: &str, email: Option<&str>) -> JiraUser {
        JiraUser {
            account_id: account_id.to_string(),
            display_name: display_name.to_string(),
            email: email.map(str::to_string),
        }
    }

    #[test]
    fn pick_user_prefers_an_exact_display_name() {
        let users = [user("a1", "Alice Smith", None), user("a2", "Alice", None)];

        assert_eq!(pick_user("alice", &users, "PROJ").unwrap(), "a2");
    }

    #[test]
    fn pick_user_matches_an_email() {
        let users = [
            user("a1", "Alice Smith", Some("alice@example.com")),
            user("a2", "Alicia", None),
        ];

        assert_eq!(
            pick_user("Alice@Example.com", &users, "PROJ").unwrap(),
            "a1"
        );
    }

    #[test]
    fn pick_user_takes_a_single_prefix_match() {
        let users = [user("a1", "Alice Smith", None)];

        assert_eq!(pick_user("alice", &users, "PROJ").unwrap(), "a1");
    }

    #[test]
    fn pick_user_lists_candidates_when_ambiguous() {
        let users = [
            user("a1", "Alice Smith", None),
            user("a2", "Alice Jones", None),
        ];

        let error = pick_user("alice", &users, "PROJ").unwrap_err();

        assert_eq!(
            error.to_string(),
            "jira user 'alice' is ambiguous in project PROJ: Alice Smith, Alice Jones"
        );
    }

    #[test]
    fn pick_user_reports_no_match() {
        let error = pick_user("nobody", &[], "PROJ").unwrap_err();

        assert_eq!(
            error.to_string(),
            "no jira user 'nobody' can be assigned in project PROJ"
        );
    }

    #[test]
    fn current_account_ids_are_recognized() {
        assert!(is_account_id("712020:0d691410-c426-49db-b709-cf4a71e34c58"));
    }

    #[test]
    fn legacy_account_ids_are_recognized() {
        assert!(is_account_id("5b109f2e9729b51b54dc274d"));
    }

    #[test]
    fn names_are_not_account_ids() {
        assert!(!is_account_id("alice"));
    }

    #[tokio::test]
    async fn update_assigns_the_user_a_name_finds() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/assignable/search"))
            .and(query_param("project", "PROJ"))
            .and(query_param("query", "Alice"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "accountId": "712020:0d691410-c426-49db-b709-cf4a71e34c58", "displayName": "Alice" }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-456/assignee"))
            .and(body_partial_json(serde_json::json!({
                "accountId": "712020:0d691410-c426-49db-b709-cf4a71e34c58"
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-456"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(issue_bean("PROJ-456", "indeterminate")),
            )
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let patch = IssuePatch {
            assignee: Some("Alice".to_string()),
            ..IssuePatch::default()
        };

        provider.update("jira:PROJ-456", patch).await.unwrap();

        server.verify().await;
    }

    #[tokio::test]
    async fn update_puts_fields_and_assignee_through_separate_endpoints() {
        let server = MockServer::start().await;
        let fields_body = serde_json::json!({
            "fields": {
                "summary": "Updated title",
                "labels": ["bug", "urgent"]
            }
        });
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-456"))
            .and(body_partial_json(fields_body))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let assignee_body = serde_json::json!({ "accountId": "5b109f2e9729b51b54dc274d" });
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-456/assignee"))
            .and(body_partial_json(assignee_body))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        // Final fetch after update.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-456"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(issue_bean("PROJ-456", "indeterminate")),
            )
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let patch = IssuePatch {
            title: Some("Updated title".to_string()),
            labels: Some(vec!["bug".to_string(), "urgent".to_string()]),
            assignee: Some("5b109f2e9729b51b54dc274d".to_string()),
            ..IssuePatch::default()
        };
        let updated = provider.update("jira:PROJ-456", patch).await.unwrap();
        assert_eq!(updated.title, "Issue title");
        assert_eq!(updated.state, IssueState::InProgress);
    }

    #[tokio::test]
    async fn update_clears_assignee_with_negative_one_sentinel() {
        let server = MockServer::start().await;
        let assignee_body = serde_json::json!({ "accountId": "-1" });
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-456/assignee"))
            .and(body_partial_json(assignee_body))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-456"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_bean("PROJ-456", "new")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let patch = IssuePatch {
            assignee: Some(String::new()),
            ..IssuePatch::default()
        };
        provider.update("PROJ-456", patch).await.unwrap();
    }

    /// Answers PROJ-456's transitions: to In Progress (21) and Done (31).
    async fn mount_transitions(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-456/transitions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transitions": [
                    { "id": "21", "name": "Start work", "to": { "name": "In Progress", "statusCategory": { "key": "indeterminate" } } },
                    { "id": "31", "name": "Finish", "to": { "name": "Done", "statusCategory": { "key": "done" } } }
                ]
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-456"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_bean("PROJ-456", "new")))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn update_follows_the_transition_into_the_named_status() {
        let server = MockServer::start().await;
        mount_transitions(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-456/transitions"))
            .and(body_partial_json(
                serde_json::json!({ "transition": { "id": "21" } }),
            ))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let patch = IssuePatch {
            status: Some("in progress".to_string()),
            ..IssuePatch::default()
        };

        provider.update("PROJ-456", patch).await.unwrap();

        server.verify().await;
    }

    #[tokio::test]
    async fn update_leaves_an_issue_already_in_the_status() {
        let server = MockServer::start().await;
        mount_transitions(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-456/transitions"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let patch = IssuePatch {
            status: Some("To Do".to_string()),
            ..IssuePatch::default()
        };

        provider.update("PROJ-456", patch).await.unwrap();

        server.verify().await;
    }

    #[tokio::test]
    async fn update_lists_reachable_statuses_for_an_unreachable_one() {
        let server = MockServer::start().await;
        mount_transitions(&server).await;
        let provider = provider_at(&server);
        let patch = IssuePatch {
            status: Some("Blocked".to_string()),
            ..IssuePatch::default()
        };

        let error = provider.update("PROJ-456", patch).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "jira issue PROJ-456 cannot move from 'To Do' to 'Blocked'; reachable: In Progress, Done"
        );
    }

    #[tokio::test]
    async fn create_moves_the_new_issue_to_its_status() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "10001", "key": "PROJ-456", "self": "x"
            })))
            .mount(&server)
            .await;
        mount_transitions(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-456/transitions"))
            .and(body_partial_json(
                serde_json::json!({ "transition": { "id": "21" } }),
            ))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        mount_project_statuses(&server).await;
        let provider = provider_at(&server);
        let new = NewIssue {
            properties: [("status".to_string(), "In Progress".to_string())].into(),
            ..NewIssue::from_title("Title")
        };

        provider.create(new).await.unwrap();

        server.verify().await;
    }

    async fn mount_project_statuses(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ/statuses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "name": "Task", "statuses": [ { "name": "To Do" }, { "name": "In Progress" }, { "name": "Done" } ] },
                { "name": "Bug", "statuses": [ { "name": "Triage" } ] }
            ])))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn create_rejects_an_unknown_status_before_creating() {
        let server = MockServer::start().await;
        mount_project_statuses(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let new = NewIssue {
            properties: [("status".to_string(), "Triage".to_string())].into(),
            ..NewIssue::from_title("Title")
        };

        let error = provider.create(new).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "no jira status 'Triage' for Task issues in project PROJ; known: To Do, In Progress, Done"
        );
    }

    #[tokio::test]
    async fn close_selects_done_transition_and_posts_it() {
        let server = MockServer::start().await;
        // Step 1: list transitions.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-456/transitions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transitions": [
                    {
                        "id": "11",
                        "name": "To Do",
                        "to": { "id": "10000", "name": "To Do", "statusCategory": { "key": "new", "id": 2 } },
                        "hasScreen": false
                    },
                    {
                        "id": "21",
                        "name": "In Progress",
                        "to": { "id": "10001", "name": "In Progress", "statusCategory": { "key": "indeterminate", "id": 4 } },
                        "hasScreen": true
                    },
                    {
                        "id": "31",
                        "name": "Done",
                        "to": { "id": "10002", "name": "Done", "statusCategory": { "key": "done", "id": 3 } },
                        "hasScreen": true
                    }
                ]
            })))
            .mount(&server)
            .await;
        // Step 2: perform the transition with the done transition id.
        let close_body = serde_json::json!({ "transition": { "id": "31" } });
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-456/transitions"))
            .and(body_partial_json(close_body))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        // Step 3: final fetch confirms Done.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-456"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_bean("PROJ-456", "done")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let closed = provider
            .close("jira:PROJ-456", CloseReason::Completed)
            .await
            .unwrap();
        assert_eq!(closed.state, IssueState::Done);
    }

    #[tokio::test]
    async fn close_returns_unsupported_when_no_done_transition() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-456/transitions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transitions": [
                    {
                        "id": "11",
                        "name": "To Do",
                        "to": { "statusCategory": { "key": "new" } }
                    }
                ]
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider
            .close("jira:PROJ-456", CloseReason::Completed)
            .await
            .unwrap_err();
        assert!(matches!(error, ProviderError::Unsupported(_)));
    }

    #[tokio::test]
    async fn not_found_maps_to_not_found() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-404"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "errorMessages": ["Issue Does Not Exist"],
                "errors": {},
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("jira:PROJ-404").await.unwrap_err();
        assert!(matches!(error, ProviderError::NotFound(_)));
    }

    #[tokio::test]
    async fn unauthorized_maps_to_unauthorized() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-456"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "errorMessages": ["Unauthorized"],
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("jira:PROJ-456").await.unwrap_err();
        assert!(matches!(error, ProviderError::Unauthorized));
    }

    #[tokio::test]
    async fn forbidden_maps_to_forbidden() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-456"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("jira:PROJ-456").await.unwrap_err();
        assert!(matches!(error, ProviderError::Forbidden));
    }

    #[tokio::test]
    async fn rate_limited_maps_to_rate_limited_with_retry_after() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-456"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "45")
                    .set_body_json(serde_json::json!({
                        "errorMessages": ["Too many requests"],
                    })),
            )
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("jira:PROJ-456").await.unwrap_err();
        match error {
            ProviderError::RateLimited { retry_after } => assert_eq!(retry_after, Some(45)),
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn server_error_maps_to_network() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-456"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("jira:PROJ-456").await.unwrap_err();
        assert!(matches!(error, ProviderError::Network(_)));
    }

    #[tokio::test]
    async fn transport_failure_maps_to_network() {
        let config = JiraConfig {
            server: "https://jira.example.test".to_string(),
            project: "PROJ".to_string(),
            email: Some("dev@example.com".to_string()),
            token: Some("jira-secret".to_string()),
            base_url: Some("http://127.0.0.1:1/rest/api/3".to_string()),
        };
        let provider = JiraProvider::new(&config).expect("provider builds");
        let error = provider.fetch("jira:PROJ-456").await.unwrap_err();
        assert!(matches!(error, ProviderError::Network(_)));
    }

    #[test]
    fn base64_encodes_known_vectors() {
        assert_eq!(base64_standard(b""), "");
        assert_eq!(base64_standard(b"f"), "Zg==");
        assert_eq!(base64_standard(b"fo"), "Zm8=");
        assert_eq!(base64_standard(b"foo"), "Zm9v");
        assert_eq!(
            base64_standard(b"dev@example.com:jira-secret"),
            "ZGV2QGV4YW1wbGUuY29tOmppcmEtc2VjcmV0"
        );
    }

    #[test]
    fn adf_description_wraps_each_line_in_a_paragraph() {
        let adf = JiraProvider::adf_description("line one\nline two");
        assert_eq!(adf["type"], "doc");
        assert_eq!(adf["version"], 1);
        let content = adf["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "paragraph");
        assert_eq!(content[0]["content"][0]["text"], "line one");
        assert_eq!(content[1]["content"][0]["text"], "line two");
    }

    #[test]
    fn adf_inline_marks_code_spans() {
        assert_eq!(
            serde_json::json!(adf_inline("removed as of `abc123`.")),
            serde_json::json!([
                { "type": "text", "text": "removed as of " },
                { "type": "text", "text": "abc123", "marks": [{ "type": "code" }] },
                { "type": "text", "text": "." }
            ])
        );
    }

    #[test]
    fn adf_inline_turns_a_code_label_link_into_a_code_link() {
        assert_eq!(
            serde_json::json!(adf_inline("from [`lib.rs:3`](https://x.test/lib.rs#L3).")),
            serde_json::json!([
                { "type": "text", "text": "from " },
                { "type": "text", "text": "lib.rs:3", "marks": [
                    { "type": "code" },
                    { "type": "link", "attrs": { "href": "https://x.test/lib.rs#L3" } }
                ] },
                { "type": "text", "text": "." }
            ])
        );
    }

    #[test]
    fn adf_inline_keeps_an_unclosed_backtick_as_text() {
        assert_eq!(
            serde_json::json!(adf_inline("a ` b")),
            serde_json::json!([{ "type": "text", "text": "a ` b" }])
        );
    }

    #[test]
    fn adf_inline_gives_an_empty_line_no_nodes() {
        assert_eq!(adf_inline(""), Vec::<serde_json::Value>::new());
    }

    #[tokio::test]
    async fn comment_posts_an_adf_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-456/comment"))
            .and(body_partial_json(serde_json::json!({
                "body": {
                    "type": "doc",
                    "content": [{
                        "type": "paragraph",
                        "content": [{ "type": "text", "text": "Closed by tudu." }]
                    }]
                }
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({ "id": "1" })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let result = provider_at(&server)
            .comment("jira:PROJ-456", "Closed by tudu.")
            .await;

        assert!(result.is_ok(), "{result:?}");
    }
}
