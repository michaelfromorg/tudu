//! Linear (GraphQL API) provider.
//!
//! Implements the [`IssueProvider`] trait over Linear's single GraphQL
//! endpoint. All operations — the `issue` query and the `issueCreate` /
//! `issueUpdate` mutations — are JSON `POST /graphql` requests.
//!
//! Authentication uses a personal API key sent as `Authorization: <key>` (no
//! `Bearer` prefix), resolved from `LINEAR_API_KEY` (or the config `token`).
//!
//! Linear returns HTTP 200 even for partial failures, so every response is
//! inspected for a non-empty `errors` array before `data` is trusted. Rate
//! limits surface as HTTP 400 with `errors[].extensions.code == "RATELIMITED"`
//! and are mapped to [`ProviderError::RateLimited`].
//!
//! Closing is not a dedicated mutation: it is an `issueUpdate` whose
//! `stateId` points at a workflow state of type `completed` (for
//! [`CloseReason::Completed`]/`Duplicate`) or `canceled` (for
//! [`CloseReason::NotPlanned`]). The provider discovers a suitable state by
//! querying the issue's team workflow states, or uses a state ID supplied via
//! `NewIssue.properties` / `IssuePatch.properties` under `stateId`.

use async_trait::async_trait;
use serde::Deserialize;

use super::http::{RetryPolicy, send_with_retry};
use super::{CloseReason, Issue, IssuePatch, IssueProvider, IssueState, NewIssue, ProviderError};
use crate::config::{LinearConfig, ProviderKind, resolve_token};

/// The GraphQL query used by [`LinearProvider::fetch`].
const GET_ISSUE_QUERY: &str = "\
query GetIssue($id: String!) {
  issue(id: $id) {
    id
    identifier
    title
    description
    url
    dueDate
    state { id name type }
    assignee { id name email }
    labels { nodes { id name } }
    team { id key }
  }
}";

/// The GraphQL mutation used by [`LinearProvider::create`].
const ISSUE_CREATE_MUTATION: &str = "\
mutation IssueCreate($input: IssueCreateInput!) {
  issueCreate(input: $input) {
    success
    issue {
      id
      identifier
      title
      description
      url
      dueDate
      state { id name type }
      assignee { id name email }
      labels { nodes { id name } }
      team { id key }
    }
  }
}";

/// The GraphQL mutation used by [`LinearProvider::update`] and
/// [`LinearProvider::close`].
const ISSUE_UPDATE_MUTATION: &str = "\
mutation IssueUpdate($id: String!, $input: IssueUpdateInput!) {
  issueUpdate(id: $id, input: $input) {
    success
    issue {
      id
      identifier
      title
      description
      url
      dueDate
      state { id name type }
      assignee { id name email }
      labels { nodes { id name } }
      team { id key }
    }
  }
}";

/// Fetches what a team's names resolve against: its workflow states, the
/// labels its issues can carry (workspace labels included) and its members.
/// `team(id:)` accepts a team key (`ENG`) or a UUID.
const TEAM_DIRECTORY_QUERY: &str = "\
query TeamDirectory($id: String!) {
  team(id: $id) {
    id
    key
    states { nodes { id name type } }
    labels(first: 250) { nodes { id name } }
    members(first: 250) { nodes { id name displayName email } }
  }
}";

/// A GraphQL error entry, as Linear returns in the `errors` array.
#[derive(Debug, Deserialize, serde::Serialize)]
struct GraphQLError {
    #[serde(default)]
    message: String,
    #[serde(default)]
    extensions: GraphQLErrorExtensions,
}

/// The `extensions` object on a GraphQL error.
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct GraphQLErrorExtensions {
    #[serde(default)]
    code: String,
}

/// The shape of every Linear GraphQL response.
#[derive(Debug, Deserialize, serde::Serialize)]
struct GraphQlResponse {
    #[serde(default)]
    data: serde_json::Value,
    #[serde(default)]
    errors: Vec<GraphQLError>,
}

/// A Linear issue, as returned by the `issue` query / mutations.
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct LinearIssue {
    #[serde(default)]
    id: String,
    #[serde(default)]
    identifier: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default, rename = "dueDate")]
    due_date: Option<String>,
    #[serde(default)]
    state: Option<LinearState>,
    #[serde(default)]
    assignee: Option<LinearAssignee>,
    #[serde(default)]
    labels: LinearLabelConnection,
    #[serde(default)]
    team: Option<LinearTeam>,
}

/// A workflow state on a Linear issue.
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct LinearState {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    r#type: String,
}

/// A Linear assignee.
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct LinearAssignee {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

/// A paginated connection of labels (`labels { nodes { ... } }`).
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct LinearLabelConnection {
    #[serde(default)]
    nodes: Vec<LinearLabel>,
}

/// A single Linear label.
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct LinearLabel {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
}

/// The team an issue belongs to.
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct LinearTeam {
    #[serde(default)]
    id: String,
    #[serde(default)]
    key: String,
}

/// The `data` object of the `issueCreate` mutation.
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct IssueCreateData {
    #[serde(default, rename = "issueCreate")]
    issue_create: IssueCreatePayload,
}

/// The `issueCreate` mutation payload.
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct IssueCreatePayload {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    issue: Option<LinearIssue>,
}

const COMMENT_CREATE_MUTATION: &str = "\
mutation CommentCreate($input: CommentCreateInput!) {
  commentCreate(input: $input) { success }
}";

/// The `data` object of the `commentCreate` mutation.
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct CommentCreateData {
    #[serde(default, rename = "commentCreate")]
    comment_create: CommentCreatePayload,
}

/// The `commentCreate` mutation payload.
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct CommentCreatePayload {
    #[serde(default)]
    success: bool,
}

/// The `data` object of the `issueUpdate` mutation.
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct IssueUpdateData {
    #[serde(default, rename = "issueUpdate")]
    issue_update: IssueUpdatePayload,
}

/// The `issueUpdate` mutation payload.
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct IssueUpdatePayload {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    issue: Option<LinearIssue>,
}

/// The payload of [`TEAM_DIRECTORY_QUERY`].
#[derive(Debug, Default, Deserialize)]
struct TeamDirectoryPayload {
    #[serde(default)]
    team: Option<TeamDirectory>,
}

/// A GraphQL connection's `nodes`.
#[derive(Debug, Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

impl<T> Default for Nodes<T> {
    fn default() -> Self {
        Self { nodes: Vec::new() }
    }
}

/// A member of a team, as an assignee is matched against.
#[derive(Debug, Default, Deserialize)]
struct LinearMember {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default, rename = "displayName")]
    display_name: String,
    #[serde(default)]
    email: String,
}

/// A team and the names its issues use. Linear's mutations take UUIDs for
/// the team, labels, assignee and state, while TODOs name them
/// (`labels=Bug`, `assignee=@alice`, `status="In Progress"`); this is where
/// one becomes the other.
#[derive(Debug, Default, Deserialize)]
struct TeamDirectory {
    id: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    states: Nodes<LinearState>,
    #[serde(default)]
    labels: Nodes<LinearLabel>,
    #[serde(default)]
    members: Nodes<LinearMember>,
}

impl TeamDirectory {
    /// The UUID of the label called `name` (any case), or `name` itself when
    /// it is already a UUID.
    fn label_id(&self, name: &str) -> Result<String, ProviderError> {
        self.resolve("label", name, &self.labels.nodes, |label| {
            (&label.id, vec![&label.name])
        })
    }

    /// The UUID of the member whose display name, full name or email is
    /// `who` (any case), or `who` itself when it is already a UUID.
    fn member_id(&self, who: &str) -> Result<String, ProviderError> {
        self.resolve("member", who, &self.members.nodes, |member| {
            (
                &member.id,
                vec![&member.display_name, &member.name, &member.email],
            )
        })
    }

    /// The UUID of the workflow state called `name` (any case), or `name`
    /// itself when it is already a UUID.
    fn state_id(&self, name: &str) -> Result<String, ProviderError> {
        self.resolve("workflow state", name, &self.states.nodes, |state| {
            (&state.id, vec![&state.name])
        })
    }

    /// The UUID of the first workflow state of `state_type` (`completed`,
    /// `canceled`, ...).
    fn state_of_type(&self, state_type: &str) -> Result<String, ProviderError> {
        self.states
            .nodes
            .iter()
            .find(|state| state.r#type == state_type)
            .map(|state| state.id.clone())
            .ok_or_else(|| {
                ProviderError::Unsupported(format!(
                    "no '{state_type}' workflow state for linear team '{}'",
                    self.key
                ))
            })
    }

    /// Finds the item one of whose names is `value`. `fields` gives an
    /// item's id and its names, the first name being the one listed when
    /// nothing matches.
    fn resolve<T>(
        &self,
        what: &str,
        value: &str,
        items: &[T],
        fields: impl Fn(&T) -> (&String, Vec<&String>),
    ) -> Result<String, ProviderError> {
        if is_uuid(value) {
            return Ok(value.to_string());
        }
        let wanted = value.to_lowercase();
        if let Some(item) = items.iter().find(|item| {
            fields(item)
                .1
                .iter()
                .any(|name| name.to_lowercase() == wanted)
        }) {
            return Ok(fields(item).0.clone());
        }
        let known: Vec<&str> = items
            .iter()
            .map(|item| fields(item).1[0].as_str())
            .collect();
        Err(ProviderError::UnknownName(format!(
            "no linear {what} '{value}' in team {}; known: {}",
            self.key,
            known.join(", ")
        )))
    }
}

/// Whether `value` is a UUID (`8-4-4-4-12` hex digits), the form Linear's
/// mutations take for every id.
fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.char_indices().all(|(index, c)| match index {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// A Linear-backed issue provider bound to a single team.
pub struct LinearProvider {
    client: reqwest::Client,
    base_url: String,
    team: Option<String>,
    /// Team directories by team key and by UUID, so filing many TODOs looks
    /// each team up once.
    teams: std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<TeamDirectory>>>,
    /// How rate limits and transient server errors are retried.
    retry: RetryPolicy,
}

impl LinearProvider {
    /// Builds a Linear provider from a [`LinearConfig`].
    ///
    /// Returns [`ProviderError::Unauthorized`] before any network access when
    /// no API key can be resolved.
    pub fn new(config: &LinearConfig) -> Result<Self, ProviderError> {
        let key = resolve_token(config.token.as_deref(), ProviderKind::Linear)
            .ok_or_else(|| ProviderError::missing_token(ProviderKind::Linear))?;

        let mut headers = reqwest::header::HeaderMap::new();
        // Linear uses a bare API key (no `Bearer` prefix).
        headers.insert(
            "Authorization",
            key.parse().map_err(|_| ProviderError::Unauthorized)?,
        );
        headers.insert(
            "Content-Type",
            "application/json"
                .parse()
                .map_err(|_| ProviderError::Parse("invalid Content-Type header".into()))?,
        );

        let client = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .map_err(ProviderError::from)?;

        Ok(Self {
            client,
            base_url: config.base_url().trim_end_matches('/').to_string(),
            team: config.team.clone(),
            teams: Default::default(),
            retry: RetryPolicy::default(),
        })
    }

    /// The web URL for an issue identifier (`https://linear.app/.../issue/LIN-123`).
    ///
    /// Linear's `issue.url` field is authoritative when present; this is a
    /// fallback for responses that omit it.
    fn issue_url(&self, identifier: &str) -> Option<String> {
        if identifier.is_empty() {
            return None;
        }
        Some(format!("https://linear.app/issue/{identifier}"))
    }

    /// Parses a reference into the identifier Linear's `issue` query accepts.
    ///
    /// Linear's `issue(id:)` query accepts either the human-readable
    /// identifier (`LIN-123`) or the UUID. Both are accepted here. The
    /// qualified form `lin:LIN-123` is unwrapped. Malformed references (empty,
    /// lowercase team key, no dash) return `None`.
    fn resolve_identifier(&self, reference: &str) -> Option<String> {
        let reference = reference.trim();
        if reference.is_empty() {
            return None;
        }
        let identifier = if let Some(rest) = reference.strip_prefix("lin:") {
            rest.trim()
        } else {
            reference
        };
        if identifier.is_empty() {
            return None;
        }
        // UUIDs (8-4-4-4-12 hex) are accepted verbatim.
        if is_linear_uuid(identifier) {
            return Some(identifier.to_string());
        }
        // Otherwise require the `TEAM-123` shape.
        if is_linear_identifier(identifier) {
            return Some(identifier.to_string());
        }
        None
    }

    /// Maps a [`LinearIssue`] into the normalized [`Issue`] type.
    fn issue_from_response(&self, payload: LinearIssue) -> Issue {
        let raw = serde_json::to_value(&payload).unwrap_or(serde_json::Value::Null);
        let state = payload
            .state
            .as_ref()
            .map(|state| match state.r#type.as_str() {
                "completed" => IssueState::Done,
                "canceled" => IssueState::Canceled,
                "started" => IssueState::InProgress,
                _ => IssueState::Open,
            })
            .unwrap_or(IssueState::Open);
        let labels = payload
            .labels
            .nodes
            .into_iter()
            .map(|label| label.name)
            .filter(|name| !name.is_empty())
            .collect();
        let assignees = payload
            .assignee
            .as_ref()
            .into_iter()
            .filter_map(|assignee| {
                assignee
                    .name
                    .clone()
                    .filter(|name| !name.is_empty())
                    .or_else(|| assignee.email.clone().filter(|email| !email.is_empty()))
                    .or_else(|| assignee.id.clone().filter(|id| !id.is_empty()))
            })
            .collect();
        let due = payload
            .due_date
            .as_deref()
            .and_then(|date| chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok());
        let url = payload
            .url
            .clone()
            .filter(|url| !url.is_empty())
            .or_else(|| self.issue_url(&payload.identifier));

        Issue {
            id: payload.id,
            identifier: payload.identifier,
            title: payload.title,
            state,
            labels,
            assignees,
            due,
            url,
            raw,
        }
    }

    /// The directory of the team named by `team`, a key (`ENG`) or a UUID.
    async fn team_directory(
        &self,
        team: &str,
    ) -> Result<std::sync::Arc<TeamDirectory>, ProviderError> {
        if let Some(directory) = self.teams.lock().unwrap().get(team) {
            return Ok(directory.clone());
        }
        let unknown = |detail: &str| {
            ProviderError::UnknownName(format!(
                "no linear team '{team}'; check `team` in the config ({detail})"
            ))
        };
        let payload: TeamDirectoryPayload = match self
            .graphql(TEAM_DIRECTORY_QUERY, serde_json::json!({ "id": team }))
            .await
        {
            Ok(payload) => payload,
            // Linear answers an unknown key or UUID with "Entity not found: Team".
            Err(ProviderError::ApiError { message, .. }) => return Err(unknown(&message)),
            Err(error) => return Err(error),
        };
        let directory =
            std::sync::Arc::new(payload.team.ok_or_else(|| unknown("no team in response"))?);
        let mut teams = self.teams.lock().unwrap();
        teams.insert(team.to_string(), directory.clone());
        teams.insert(directory.id.clone(), directory.clone());
        Ok(directory)
    }

    /// The directory of the team an existing issue belongs to, which may not
    /// be the configured team.
    async fn issue_team_directory(
        &self,
        identifier: &str,
    ) -> Result<std::sync::Arc<TeamDirectory>, ProviderError> {
        let issue = self.fetch_issue(identifier).await?;
        let team_id = issue
            .raw
            .get("team")
            .and_then(|team| team.get("id"))
            .and_then(|id| id.as_str())
            .ok_or_else(|| {
                ProviderError::Unsupported(format!(
                    "cannot resolve team for linear issue '{identifier}'"
                ))
            })?;
        self.team_directory(team_id).await
    }

    /// Sends a GraphQL request and maps the response.
    ///
    /// On a non-200 status, maps to the appropriate [`ProviderError`]. On a
    /// 200 response, inspects the `errors` array before deserializing `data`.
    async fn graphql<T>(
        &self,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<T, ProviderError>
    where
        T: serde::de::DeserializeOwned,
    {
        let body = serde_json::json!({
            "query": query,
            "variables": variables,
        });
        let request = self.client.post(&self.base_url).json(&body);
        let response = send_with_retry(&self.retry, request).await?;
        let status = response.status();

        // Linear returns HTTP 400 for rate-limit errors (with a GraphQL
        // `errors` array carrying `extensions.code == "RATELIMITED"`). Parse
        // the body for those before falling back to the HTTP status mapping.
        if status == reqwest::StatusCode::OK || status == reqwest::StatusCode::BAD_REQUEST {
            // Preserve rate-limit headers before consuming the body.
            let retry_after = response
                .headers()
                .get("X-RateLimit-Requests-Reset")
                .and_then(|value| value.to_str().ok())
                .and_then(parse_reset_to_seconds)
                .or_else(|| {
                    response
                        .headers()
                        .get("Retry-After")
                        .and_then(|value| value.to_str().ok())
                        .and_then(|s| s.parse::<u64>().ok())
                });
            let text = response.text().await.map_err(ProviderError::from)?;
            let envelope: GraphQlResponse =
                serde_json::from_str(&text).map_err(|err| ProviderError::Parse(err.to_string()))?;

            if !envelope.errors.is_empty() {
                return Err(self.map_graphql_errors(envelope.errors, retry_after));
            }

            // A 400 with no GraphQL errors is still a failure.
            if status == reqwest::StatusCode::BAD_REQUEST {
                return Err(ProviderError::ApiError {
                    status: 400,
                    message: "linear returned 400 with no GraphQL errors".to_string(),
                });
            }

            return serde_json::from_value::<T>(envelope.data)
                .map_err(|err| ProviderError::Parse(err.to_string()));
        }

        Err(self.map_http_error(status, response).await)
    }

    /// Maps a non-200 HTTP status to a [`ProviderError`].
    async fn map_http_error(
        &self,
        status: reqwest::StatusCode,
        response: reqwest::Response,
    ) -> ProviderError {
        match status {
            reqwest::StatusCode::UNAUTHORIZED => ProviderError::Unauthorized,
            reqwest::StatusCode::FORBIDDEN => ProviderError::Forbidden,
            reqwest::StatusCode::NOT_FOUND => {
                ProviderError::NotFound(format!("linear endpoint not found ({status})"))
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
                ProviderError::Network(format!("linear server error ({status})"))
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

    /// Maps a GraphQL `errors` array to a [`ProviderError`].
    ///
    /// `RATELIMITED` extension codes map to [`ProviderError::RateLimited`];
    /// authentication/permission messages map to `Unauthorized`/`Forbidden`;
    /// everything else becomes an `ApiError` carrying the first message.
    fn map_graphql_errors(
        &self,
        errors: Vec<GraphQLError>,
        retry_after: Option<u64>,
    ) -> ProviderError {
        for error in &errors {
            match error.extensions.code.as_str() {
                "RATELIMITED" => return ProviderError::RateLimited { retry_after },
                "AUTHENTICATION_ERROR" | "AUTHENTICATION_FAILED" => {
                    return ProviderError::Unauthorized;
                }
                "FORBIDDEN" | "PERMISSION_ERROR" => return ProviderError::Forbidden,
                _ => {}
            }
            let message = error.message.to_ascii_lowercase();
            if message.contains("unauthenticated") || message.contains("authentication") {
                return ProviderError::Unauthorized;
            }
            if message.contains("forbidden") || message.contains("permission") {
                return ProviderError::Forbidden;
            }
        }
        let message = errors
            .first()
            .map(|error| error.message.clone())
            .unwrap_or_else(|| "unknown GraphQL error".to_string());
        ProviderError::ApiError {
            status: 200,
            message,
        }
    }

    /// Fetches an issue by identifier or UUID.
    async fn fetch_issue(&self, identifier: &str) -> Result<Issue, ProviderError> {
        let variables = serde_json::json!({ "id": identifier });
        let payload: LinearIssueData = self.graphql(GET_ISSUE_QUERY, variables).await?;
        // The `issue` field is nullable: a `null` with no errors means the
        // issue does not exist.
        let issue = payload.issue.ok_or_else(|| {
            ProviderError::NotFound(format!("linear issue '{identifier}' not found"))
        })?;
        Ok(self.issue_from_response(issue))
    }
}

/// The `data` object of the `issue` query.
#[derive(Debug, Default, Deserialize, serde::Serialize)]
struct LinearIssueData {
    #[serde(default)]
    issue: Option<LinearIssue>,
}

/// Whether `s` looks like a Linear human-readable identifier (`LIN-123`).
///
/// The team key prefix is uppercase by convention (`LIN`, `ENG`,
/// `TEAM_KEY`); lowercase prefixes are rejected so shorthand routing stays
/// consistent with the parser's uppercase ID rule.
fn is_linear_identifier(s: &str) -> bool {
    let Some((prefix, number)) = s.split_once('-') else {
        return false;
    };
    !prefix.is_empty()
        && prefix
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit())
}

/// Whether `s` looks like a Linear UUID (8-4-4-4-12 hex digits).
fn is_linear_uuid(s: &str) -> bool {
    let groups: Vec<&str> = s.split('-').collect();
    if groups.len() != 5 {
        return false;
    }
    let lengths = [8usize, 4, 4, 4, 12];
    groups
        .iter()
        .zip(lengths.iter())
        .all(|(group, len)| group.len() == *len && group.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Parses Linear's `X-RateLimit-Requests-Reset` (UTC epoch ms) into seconds
/// from now, when feasible. Returns `None` on parse failure or when the
/// reset is already in the past.
fn parse_reset_to_seconds(raw: &str) -> Option<u64> {
    let ms: u64 = raw.trim().parse().ok()?;
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    if ms <= now_ms {
        return Some(0);
    }
    let seconds = (ms - now_ms).div_ceil(1000);
    Some(seconds)
}

#[async_trait]
impl IssueProvider for LinearProvider {
    async fn fetch(&self, id: &str) -> Result<Issue, ProviderError> {
        let identifier = self.resolve_identifier(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a linear issue identifier"))
        })?;
        self.fetch_issue(&identifier).await
    }

    async fn create(&self, new: NewIssue) -> Result<Issue, ProviderError> {
        let team = new
            .properties
            .get("teamId")
            .cloned()
            .or_else(|| self.team.clone())
            .ok_or_else(|| {
                ProviderError::Unsupported(
                    "linear create requires a teamId (set `team` in config or `teamId` in properties)"
                        .into(),
                )
            })?;

        let directory = self.team_directory(&team).await?;

        let mut input = serde_json::Map::new();
        input.insert("title".to_string(), serde_json::Value::String(new.title));
        input.insert(
            "teamId".to_string(),
            serde_json::Value::String(directory.id.clone()),
        );
        if let Some(description) = new.description {
            input.insert(
                "description".to_string(),
                serde_json::Value::String(description),
            );
        }
        if !new.labels.is_empty() {
            let label_ids = new
                .labels
                .iter()
                .map(|label| directory.label_id(label))
                .collect::<Result<Vec<_>, _>>()?;
            input.insert("labelIds".to_string(), serde_json::json!(label_ids));
        }
        if let Some(assignee) = new.assignee {
            input.insert(
                "assigneeId".to_string(),
                serde_json::Value::String(directory.member_id(&assignee)?),
            );
        }
        if let Some(due) = new.due {
            input.insert(
                "dueDate".to_string(),
                serde_json::Value::String(due.format("%Y-%m-%d").to_string()),
            );
        }
        // A `stateId` property is a state UUID; a `status` attribute names one.
        let state_id = match (new.properties.get("stateId"), new.properties.get("status")) {
            (Some(state_id), _) => Some(state_id.clone()),
            (None, Some(status)) => Some(directory.state_id(status)?),
            (None, None) => None,
        };
        if let Some(state_id) = state_id {
            input.insert("stateId".to_string(), serde_json::Value::String(state_id));
        }

        let variables = serde_json::json!({ "input": serde_json::Value::Object(input) });
        let data: IssueCreateData = self.graphql(ISSUE_CREATE_MUTATION, variables).await?;
        let payload = data.issue_create;
        if !payload.success {
            return Err(ProviderError::ApiError {
                status: 200,
                message: "linear issueCreate returned success=false".to_string(),
            });
        }
        let issue = payload.issue.ok_or_else(|| ProviderError::ApiError {
            status: 200,
            message: "linear issueCreate returned no issue".to_string(),
        })?;
        Ok(self.issue_from_response(issue))
    }

    async fn update(&self, id: &str, patch: IssuePatch) -> Result<Issue, ProviderError> {
        let identifier = self.resolve_identifier(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a linear issue identifier"))
        })?;

        let state_property = patch.properties.get("stateId").cloned();
        let names_something = patch.labels.is_some()
            || patch.assignee.as_deref().is_some_and(|who| !who.is_empty())
            || (state_property.is_none() && patch.status.is_some());
        let directory = if names_something {
            Some(self.issue_team_directory(&identifier).await?)
        } else {
            None
        };
        let directory = || {
            directory
                .as_deref()
                .expect("fetched when the patch names something")
        };

        let mut input = serde_json::Map::new();
        if let Some(title) = patch.title {
            input.insert("title".to_string(), serde_json::Value::String(title));
        }
        if let Some(labels) = patch.labels {
            let label_ids = labels
                .iter()
                .map(|label| directory().label_id(label))
                .collect::<Result<Vec<_>, _>>()?;
            input.insert("labelIds".to_string(), serde_json::json!(label_ids));
        }
        if let Some(description) = patch.properties.get("description") {
            input.insert(
                "description".to_string(),
                serde_json::Value::String(description.clone()),
            );
        }
        if let Some(due) = patch.due {
            input.insert(
                "dueDate".to_string(),
                serde_json::Value::String(due.format("%Y-%m-%d").to_string()),
            );
        }
        let state_id = match (state_property, patch.status) {
            (Some(state_id), _) => Some(state_id),
            (None, Some(status)) => Some(directory().state_id(&status)?),
            (None, None) => None,
        };
        if let Some(state_id) = state_id {
            input.insert("stateId".to_string(), serde_json::Value::String(state_id));
        }
        // Assignee: an explicit empty string means "unassign" and must be
        // serialized as JSON null (Linear rejects an empty-string assigneeId).
        if let Some(assignee) = patch.assignee {
            let value = if assignee.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::Value::String(directory().member_id(&assignee)?)
            };
            input.insert("assigneeId".to_string(), value);
        }

        if input.is_empty() {
            // Nothing to change; return the current issue.
            return self.fetch_issue(&identifier).await;
        }

        let variables =
            serde_json::json!({ "id": identifier, "input": serde_json::Value::Object(input) });
        let data: IssueUpdateData = self.graphql(ISSUE_UPDATE_MUTATION, variables).await?;
        let payload = data.issue_update;
        if !payload.success {
            return Err(ProviderError::ApiError {
                status: 200,
                message: "linear issueUpdate returned success=false".to_string(),
            });
        }
        let issue = payload.issue.ok_or_else(|| ProviderError::ApiError {
            status: 200,
            message: "linear issueUpdate returned no issue".to_string(),
        })?;
        Ok(self.issue_from_response(issue))
    }

    async fn close(&self, id: &str, reason: CloseReason) -> Result<Issue, ProviderError> {
        let identifier = self.resolve_identifier(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a linear issue identifier"))
        })?;

        let target_type = match reason {
            CloseReason::NotPlanned => "canceled",
            CloseReason::Completed | CloseReason::Duplicate => "completed",
        };

        let state_id = self
            .issue_team_directory(&identifier)
            .await?
            .state_of_type(target_type)?;

        let variables = serde_json::json!({
            "id": identifier,
            "input": { "stateId": state_id }
        });
        let data: IssueUpdateData = self.graphql(ISSUE_UPDATE_MUTATION, variables).await?;
        let payload = data.issue_update;
        if !payload.success {
            return Err(ProviderError::ApiError {
                status: 200,
                message: "linear issueUpdate returned success=false".to_string(),
            });
        }
        let issue = payload.issue.ok_or_else(|| ProviderError::ApiError {
            status: 200,
            message: "linear issueUpdate returned no issue".to_string(),
        })?;
        Ok(self.issue_from_response(issue))
    }

    async fn comment(&self, id: &str, body: &str) -> Result<(), ProviderError> {
        let identifier = self.resolve_identifier(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a linear issue identifier"))
        })?;
        // Linear accepts an issue identifier (`ENG-123`) wherever it takes an
        // issue id, as `issueUpdate` above relies on too.
        let variables = serde_json::json!({
            "input": { "issueId": identifier, "body": body }
        });
        let data: CommentCreateData = self.graphql(COMMENT_CREATE_MUTATION, variables).await?;
        if !data.comment_create.success {
            return Err(ProviderError::ApiError {
                status: 200,
                message: "linear commentCreate returned success=false".to_string(),
            });
        }
        Ok(())
    }

    fn parse_ref(&self, s: &str) -> Option<String> {
        self.resolve_identifier(s)
    }

    fn to_ref(&self, issue: &Issue) -> String {
        format!("lin:{}", issue.identifier)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LinearConfig;
    use chrono::NaiveDate;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::{body_partial_json, header, method, path};

    fn config_at(server: &MockServer) -> LinearConfig {
        LinearConfig {
            team: Some("ENG".to_string()),
            token: Some("lin-secret".to_string()),
            base_url: Some(format!("{}/graphql", server.uri())),
        }
    }

    fn provider_at(server: &MockServer) -> LinearProvider {
        let mut provider = LinearProvider::new(&config_at(server)).expect("provider builds");
        provider.retry = RetryPolicy::NEVER;
        provider
    }

    fn offline_provider() -> LinearProvider {
        let config = LinearConfig {
            team: Some("ENG".to_string()),
            token: Some("lin-secret".to_string()),
            base_url: Some("http://127.0.0.1:1/graphql".to_string()),
        };
        LinearProvider::new(&config).expect("provider builds")
    }

    /// Answers the team directory lookup for `team` (a key or UUID) with team
    /// ENG: labels Bug and urgent, member alice, and the usual states.
    async fn mount_team_directory(server: &MockServer, team: &str) {
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "query": TEAM_DIRECTORY_QUERY,
                "variables": { "id": team }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "team": {
                    "id": "team-uuid",
                    "key": "ENG",
                    "states": { "nodes": [
                        { "id": "state-todo", "name": "Todo", "type": "unstarted" },
                        { "id": "state-progress", "name": "In Progress", "type": "started" },
                        { "id": "state-done", "name": "Done", "type": "completed" }
                    ] },
                    "labels": { "nodes": [
                        { "id": "label-bug", "name": "Bug" },
                        { "id": "label-urgent", "name": "urgent" }
                    ] },
                    "members": { "nodes": [
                        { "id": "user-alice", "name": "Alice Liddell", "displayName": "alice", "email": "alice@example.com" }
                    ] }
                } }
            })))
            .mount(server)
            .await;
    }

    /// A directory with no network behind it, for testing name resolution.
    fn directory() -> TeamDirectory {
        serde_json::from_value(serde_json::json!({
            "id": "team-uuid",
            "key": "ENG",
            "states": { "nodes": [
                { "id": "state-progress", "name": "In Progress", "type": "started" },
                { "id": "state-done", "name": "Done", "type": "completed" }
            ] },
            "labels": { "nodes": [
                { "id": "label-bug", "name": "Bug" },
                { "id": "label-feature", "name": "Feature" }
            ] },
            "members": { "nodes": [
                { "id": "user-alice", "name": "Alice Liddell", "displayName": "alice", "email": "alice@example.com" }
            ] }
        }))
        .expect("directory parses")
    }

    /// A representative Linear `issue` query response body.
    fn issue_body(identifier: &str, state_type: &str) -> serde_json::Value {
        serde_json::json!({
            "data": {
                "issue": {
                    "id": "uuid-1234",
                    "identifier": identifier,
                    "title": "Issue title",
                    "description": "Issue description",
                    "url": format!("https://linear.app/issue/{identifier}"),
                    "dueDate": "2025-12-31",
                    "state": { "id": "state-1", "name": "In Progress", "type": state_type },
                    "assignee": { "id": "user-uuid", "name": "Alice", "email": "alice@example.com" },
                    "labels": { "nodes": [ { "id": "label-1", "name": "bug" }, { "id": "label-2", "name": "backend" } ] },
                    "team": { "id": "team-uuid", "key": "ENG" }
                }
            }
        })
    }

    /// Answers the `issue` query for `identifier`; the issue is in team ENG.
    async fn mount_issue(server: &MockServer, identifier: &str) {
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "query": GET_ISSUE_QUERY,
                "variables": { "id": identifier }
            })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(issue_body(identifier, "started")),
            )
            .mount(server)
            .await;
    }

    /// The `issueUpdate` response for LIN-123.
    fn updated_issue_body() -> serde_json::Value {
        serde_json::json!({
            "data": { "issueUpdate": { "success": true, "issue": {
                "id": "uuid-1234", "identifier": "LIN-123", "title": "t",
                "state": { "id": "state-progress", "name": "In Progress", "type": "started" }
            } } }
        })
    }

    #[test]
    fn directory_matches_a_label_name_in_any_case() {
        assert_eq!(directory().label_id("bug").unwrap(), "label-bug");
    }

    #[test]
    fn directory_passes_a_uuid_through() {
        let id = "47f260ee-d98c-4d22-86de-fd6bf834b1cb";

        assert_eq!(directory().label_id(id).unwrap(), id);
    }

    #[test]
    fn directory_lists_known_labels_for_an_unknown_one() {
        let error = directory().label_id("Bugz").unwrap_err();

        assert_eq!(
            error.to_string(),
            "no linear label 'Bugz' in team ENG; known: Bug, Feature"
        );
    }

    #[test]
    fn directory_matches_a_member_by_display_name() {
        assert_eq!(directory().member_id("alice").unwrap(), "user-alice");
    }

    #[test]
    fn directory_matches_a_member_by_full_name() {
        assert_eq!(
            directory().member_id("alice liddell").unwrap(),
            "user-alice"
        );
    }

    #[test]
    fn directory_matches_a_member_by_email() {
        assert_eq!(
            directory().member_id("Alice@Example.com").unwrap(),
            "user-alice"
        );
    }

    #[test]
    fn directory_matches_a_state_name() {
        assert_eq!(
            directory().state_id("in progress").unwrap(),
            "state-progress"
        );
    }

    #[test]
    fn directory_finds_a_state_by_type() {
        assert_eq!(
            directory().state_of_type("completed").unwrap(),
            "state-done"
        );
    }

    #[tokio::test]
    async fn update_sends_the_state_a_status_names() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "query": ISSUE_UPDATE_MUTATION,
                "variables": { "id": "LIN-123", "input": { "stateId": "state-progress" } }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(updated_issue_body()))
            .expect(1)
            .mount(&server)
            .await;
        mount_issue(&server, "LIN-123").await;
        mount_team_directory(&server, "team-uuid").await;
        let provider = provider_at(&server);
        let patch = IssuePatch {
            status: Some("In Progress".to_string()),
            ..IssuePatch::default()
        };

        provider.update("LIN-123", patch).await.unwrap();

        server.verify().await;
    }

    #[tokio::test]
    async fn update_sends_the_member_an_assignee_names() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "query": ISSUE_UPDATE_MUTATION,
                "variables": { "id": "LIN-123", "input": { "assigneeId": "user-alice" } }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(updated_issue_body()))
            .expect(1)
            .mount(&server)
            .await;
        mount_issue(&server, "LIN-123").await;
        mount_team_directory(&server, "team-uuid").await;
        let provider = provider_at(&server);
        let patch = IssuePatch {
            assignee: Some("alice@example.com".to_string()),
            ..IssuePatch::default()
        };

        provider.update("LIN-123", patch).await.unwrap();

        server.verify().await;
    }

    #[tokio::test]
    async fn create_rejects_an_unknown_label_without_creating() {
        let server = MockServer::start().await;
        mount_team_directory(&server, "ENG").await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(
                serde_json::json!({ "query": ISSUE_CREATE_MUTATION }),
            ))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let new = NewIssue {
            labels: vec!["Bugz".to_string()],
            ..NewIssue::from_title("Title")
        };

        let error = provider.create(new).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "no linear label 'Bugz' in team ENG; known: Bug, urgent"
        );
    }

    #[tokio::test]
    async fn requests_use_api_key_auth_and_graphql_endpoint() {
        // VAL-PROV-033
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(header("Authorization", "lin-secret"))
            .and(header("Content-Type", "application/json"))
            .and(body_partial_json(serde_json::json!({
                "query": GET_ISSUE_QUERY,
                "variables": { "id": "LIN-123" }
            })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(issue_body("LIN-123", "started")),
            )
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let issue = provider.fetch("lin:LIN-123").await.unwrap();
        assert_eq!(issue.id, "uuid-1234");
        assert_eq!(issue.identifier, "LIN-123");
        assert_eq!(issue.title, "Issue title");
        assert_eq!(issue.state, IssueState::InProgress);
        assert_eq!(issue.labels, vec!["bug", "backend"]);
        assert_eq!(issue.assignees, vec!["Alice"]);
        assert_eq!(
            issue.url.as_deref(),
            Some("https://linear.app/issue/LIN-123")
        );
        assert_eq!(
            issue.due,
            Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap())
        );
    }

    #[tokio::test]
    async fn missing_api_key_is_unauthorized_before_network_access() {
        // VAL-PROV-033
        let server = MockServer::start().await;
        let config = LinearConfig {
            team: Some("ENG".to_string()),
            token: None,
            base_url: Some(format!("{}/graphql", server.uri())),
        };
        let saved_key = std::env::var("LINEAR_API_KEY").ok();
        let saved_override = std::env::var(crate::config::TOKEN_OVERRIDE_ENV).ok();
        unsafe {
            std::env::remove_var("LINEAR_API_KEY");
            std::env::remove_var(crate::config::TOKEN_OVERRIDE_ENV);
        }
        let result = LinearProvider::new(&config);
        unsafe {
            if let Some(key) = saved_key {
                std::env::set_var("LINEAR_API_KEY", key);
            }
            if let Some(override_) = saved_override {
                std::env::set_var(crate::config::TOKEN_OVERRIDE_ENV, override_);
            }
        }
        match result {
            Err(ProviderError::MissingCredential { .. }) => {}
            Ok(_) => panic!("expected Unauthorized when no API key is available"),
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn parse_ref_accepts_identifier_and_uuid_and_qualified_form() {
        // VAL-PROV-034
        let provider = offline_provider();
        assert_eq!(provider.parse_ref("LIN-123"), Some("LIN-123".to_string()));
        assert_eq!(
            provider.parse_ref("lin:LIN-123"),
            Some("LIN-123".to_string())
        );
        assert_eq!(
            provider.parse_ref("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"),
            Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string())
        );
    }

    #[test]
    fn parse_ref_rejects_malformed_identifiers() {
        // VAL-PROV-034
        let provider = offline_provider();
        assert_eq!(provider.parse_ref(""), None);
        assert_eq!(provider.parse_ref("lin:"), None);
        assert_eq!(provider.parse_ref("LIN"), None);
        assert_eq!(provider.parse_ref("LIN-"), None);
        assert_eq!(provider.parse_ref("LIN-abc"), None);
        assert_eq!(provider.parse_ref("not-a-ref"), None);
    }

    #[test]
    fn to_ref_returns_the_human_readable_identifier() {
        // VAL-PROV-034
        let provider = offline_provider();
        let issue = Issue::new("uuid-1234", "LIN-123");
        assert_eq!(provider.to_ref(&issue), "lin:LIN-123");
    }

    #[tokio::test]
    async fn fetch_maps_state_types_and_fields() {
        // VAL-PROV-035
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "variables": { "id": "LIN-100" }
            })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(issue_body("LIN-100", "completed")),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "variables": { "id": "LIN-200" }
            })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(issue_body("LIN-200", "canceled")),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "variables": { "id": "LIN-300" }
            })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(issue_body("LIN-300", "backlog")),
            )
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        assert_eq!(
            provider.fetch("LIN-100").await.unwrap().state,
            IssueState::Done
        );
        assert_eq!(
            provider.fetch("LIN-200").await.unwrap().state,
            IssueState::Canceled
        );
        assert_eq!(
            provider.fetch("LIN-300").await.unwrap().state,
            IssueState::Open
        );
    }

    #[tokio::test]
    async fn fetch_falls_back_to_assignee_email_then_id() {
        // VAL-PROV-035
        let server = MockServer::start().await;
        let body = serde_json::json!({
            "data": {
                "issue": {
                    "id": "uuid-1",
                    "identifier": "LIN-7",
                    "title": "No name",
                    "state": { "id": "s1", "name": "Todo", "type": "unstarted" },
                    "assignee": { "id": "user-uuid", "email": "alice@example.com" },
                    "labels": { "nodes": [] },
                    "team": { "id": "team-uuid", "key": "ENG" }
                }
            }
        });
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let issue = provider.fetch("LIN-7").await.unwrap();
        assert_eq!(issue.assignees, vec!["alice@example.com"]);
    }

    #[tokio::test]
    async fn fetch_with_graphql_errors_fails_even_when_data_present() {
        // VAL-PROV-035
        let server = MockServer::start().await;
        let body = serde_json::json!({
            "data": { "issue": { "id": "uuid-1", "identifier": "LIN-7", "title": "x" } },
            "errors": [ { "message": "Something went wrong", "extensions": { "code": "INTERNAL" } } ]
        });
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let error = provider.fetch("LIN-7").await.unwrap_err();
        assert!(matches!(error, ProviderError::ApiError { status: 200, .. }));
    }

    #[tokio::test]
    async fn create_posts_issue_create_mutation_with_required_fields() {
        // VAL-PROV-036
        let server = MockServer::start().await;
        let expected = serde_json::json!({
            "query": ISSUE_CREATE_MUTATION,
            "variables": {
                "input": {
                    "title": "Issue title",
                    "teamId": "team-uuid",
                    "description": "Issue description",
                    "labelIds": ["label-bug", "label-urgent"],
                    "assigneeId": "user-alice",
                    "stateId": "state-progress",
                    "dueDate": "2025-12-31"
                }
            }
        });
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(expected))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {
                    "issueCreate": {
                        "success": true,
                        "issue": {
                            "id": "new-uuid",
                            "identifier": "LIN-124",
                            "title": "Issue title",
                            "state": { "id": "state-1", "name": "Backlog", "type": "backlog" },
                            "labels": { "nodes": [ { "id": "bug", "name": "bug" } ] },
                            "team": { "id": "team-uuid", "key": "ENG" }
                        }
                    }
                }
            })))
            .mount(&server)
            .await;
        mount_team_directory(&server, "ENG").await;

        let provider = provider_at(&server);
        let new = NewIssue {
            title: "Issue title".to_string(),
            description: Some("Issue description".to_string()),
            labels: vec!["bug".to_string(), "urgent".to_string()],
            assignee: Some("alice".to_string()),
            due: Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap()),
            properties: [("status".to_string(), "In Progress".to_string())].into(),
            source: None,
        };
        let created = provider.create(new).await.unwrap();
        assert_eq!(created.id, "new-uuid");
        assert_eq!(created.identifier, "LIN-124");
        assert_eq!(created.state, IssueState::Open);
    }

    #[tokio::test]
    async fn create_rejects_unsuccessful_mutation() {
        // VAL-PROV-036
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(
                serde_json::json!({ "query": ISSUE_CREATE_MUTATION }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "issueCreate": { "success": false, "issue": null } }
            })))
            .mount(&server)
            .await;
        mount_team_directory(&server, "ENG").await;
        let provider = provider_at(&server);
        let error = provider
            .create(NewIssue::from_title("Title"))
            .await
            .unwrap_err();
        assert!(matches!(error, ProviderError::ApiError { status: 200, .. }));
    }

    #[tokio::test]
    async fn create_looks_up_the_team_once_for_many_issues() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(
                serde_json::json!({ "query": TEAM_DIRECTORY_QUERY }),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "team": { "id": "team-uuid", "key": "ENG" } }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "query": ISSUE_CREATE_MUTATION,
                "variables": { "input": { "teamId": "team-uuid" } }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "issueCreate": { "success": true, "issue": {
                    "id": "new-uuid", "identifier": "ENG-1", "title": "Title"
                } } }
            })))
            .expect(2)
            .mount(&server)
            .await;
        let provider = provider_at(&server);

        provider
            .create(NewIssue::from_title("First"))
            .await
            .unwrap();
        provider
            .create(NewIssue::from_title("Second"))
            .await
            .unwrap();

        server.verify().await;
    }

    #[tokio::test]
    async fn create_reports_an_unknown_team() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": null,
                "errors": [ {
                    "message": "Entity not found: Team",
                    "extensions": { "code": "INPUT_ERROR" }
                } ]
            })))
            .mount(&server)
            .await;
        let provider = provider_at(&server);

        let error = provider
            .create(NewIssue::from_title("Title"))
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "no linear team 'ENG'; check `team` in the config (Entity not found: Team)"
        );
    }

    #[tokio::test]
    async fn create_requires_team_id() {
        // VAL-PROV-036
        let server = MockServer::start().await;
        let config = LinearConfig {
            team: None,
            token: Some("lin-secret".to_string()),
            base_url: Some(format!("{}/graphql", server.uri())),
        };
        let provider = LinearProvider::new(&config).expect("provider builds");
        let error = provider
            .create(NewIssue::from_title("Title"))
            .await
            .unwrap_err();
        assert!(matches!(error, ProviderError::Unsupported(_)));
    }

    #[tokio::test]
    async fn update_posts_only_requested_fields() {
        // VAL-PROV-037
        let server = MockServer::start().await;
        let expected = serde_json::json!({
            "query": ISSUE_UPDATE_MUTATION,
            "variables": {
                "id": "LIN-123",
                "input": {
                    "title": "Updated title",
                    "labelIds": ["label-bug", "label-urgent"]
                }
            }
        });
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(expected))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {
                    "issueUpdate": {
                        "success": true,
                        "issue": {
                            "id": "uuid-1234",
                            "identifier": "LIN-123",
                            "title": "Updated title",
                            "state": { "id": "state-1", "name": "In Progress", "type": "started" },
                            "labels": { "nodes": [ { "id": "bug", "name": "bug" } ] },
                            "team": { "id": "team-uuid", "key": "ENG" }
                        }
                    }
                }
            })))
            .mount(&server)
            .await;
        mount_issue(&server, "LIN-123").await;
        mount_team_directory(&server, "team-uuid").await;

        let provider = provider_at(&server);
        let patch = IssuePatch {
            title: Some("Updated title".to_string()),
            labels: Some(vec!["Bug".to_string(), "urgent".to_string()]),
            ..IssuePatch::default()
        };
        let updated = provider.update("lin:LIN-123", patch).await.unwrap();
        assert_eq!(updated.title, "Updated title");
        assert_eq!(updated.state, IssueState::InProgress);
    }

    #[tokio::test]
    async fn update_unassign_serializes_explicit_null() {
        // VAL-PROV-037
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "query": ISSUE_UPDATE_MUTATION,
                "variables": { "id": "LIN-123" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {
                    "issueUpdate": {
                        "success": true,
                        "issue": {
                            "id": "uuid-1234",
                            "identifier": "LIN-123",
                            "title": "Title",
                            "state": { "id": "s1", "name": "Todo", "type": "unstarted" },
                            "labels": { "nodes": [] },
                            "team": { "id": "team-uuid", "key": "ENG" }
                        }
                    }
                }
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let patch = IssuePatch {
            assignee: Some(String::new()),
            ..IssuePatch::default()
        };
        let updated = provider.update("LIN-123", patch).await.unwrap();
        assert!(updated.assignees.is_empty());

        // Verify the request body serialized assigneeId as JSON null (not
        // omitted, not an empty string).
        let requests = server.received_requests().await.expect("recorded requests");
        let body = &requests[0].body;
        let parsed: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(
            parsed["variables"]["input"]["assigneeId"],
            serde_json::Value::Null
        );
    }

    #[tokio::test]
    async fn update_with_empty_patch_refetches_without_mutating() {
        // VAL-PROV-037
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "variables": { "id": "LIN-123" }
            })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(issue_body("LIN-123", "started")),
            )
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let issue = provider
            .update("LIN-123", IssuePatch::default())
            .await
            .unwrap();
        assert_eq!(issue.identifier, "LIN-123");
    }

    #[tokio::test]
    async fn close_sets_state_id_to_completed_workflow_state() {
        // VAL-PROV-038
        let server = MockServer::start().await;
        // Step 1: fetch the issue to discover the team id.
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "query": GET_ISSUE_QUERY,
                "variables": { "id": "LIN-123" }
            })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(issue_body("LIN-123", "started")),
            )
            .mount(&server)
            .await;
        // Step 2: query the team's workflow states.
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "query": TEAM_DIRECTORY_QUERY,
                "variables": { "id": "team-uuid" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {
                    "team": {
                        "id": "team-uuid",
                        "states": {
                            "nodes": [
                                { "id": "state-backlog", "name": "Backlog", "type": "backlog" },
                                { "id": "state-todo", "name": "Todo", "type": "unstarted" },
                                { "id": "state-done", "name": "Done", "type": "completed" },
                                { "id": "state-cancel", "name": "Canceled", "type": "canceled" }
                            ]
                        }
                    }
                }
            })))
            .mount(&server)
            .await;
        // Step 3: issueUpdate with the completed state id.
        let close_body = serde_json::json!({
            "query": ISSUE_UPDATE_MUTATION,
            "variables": { "id": "LIN-123", "input": { "stateId": "state-done" } }
        });
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(close_body))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {
                    "issueUpdate": {
                        "success": true,
                        "issue": {
                            "id": "uuid-1234",
                            "identifier": "LIN-123",
                            "title": "Issue title",
                            "state": { "id": "state-done", "name": "Done", "type": "completed" },
                            "labels": { "nodes": [] },
                            "team": { "id": "team-uuid", "key": "ENG" }
                        }
                    }
                }
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let closed = provider
            .close("lin:LIN-123", CloseReason::Completed)
            .await
            .unwrap();
        assert_eq!(closed.state, IssueState::Done);
    }

    #[tokio::test]
    async fn close_not_planned_uses_canceled_state() {
        // VAL-PROV-038
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "query": GET_ISSUE_QUERY,
                "variables": { "id": "LIN-456" }
            })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(issue_body("LIN-456", "started")),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "query": TEAM_DIRECTORY_QUERY,
                "variables": { "id": "team-uuid" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {
                    "team": {
                        "id": "team-uuid",
                        "states": {
                            "nodes": [
                                { "id": "state-todo", "name": "Todo", "type": "unstarted" },
                                { "id": "state-done", "name": "Done", "type": "completed" },
                                { "id": "state-cancel", "name": "Canceled", "type": "canceled" }
                            ]
                        }
                    }
                }
            })))
            .mount(&server)
            .await;
        let close_body = serde_json::json!({
            "query": ISSUE_UPDATE_MUTATION,
            "variables": { "id": "LIN-456", "input": { "stateId": "state-cancel" } }
        });
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(close_body))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {
                    "issueUpdate": {
                        "success": true,
                        "issue": {
                            "id": "uuid-1234",
                            "identifier": "LIN-456",
                            "title": "Issue title",
                            "state": { "id": "state-cancel", "name": "Canceled", "type": "canceled" },
                            "labels": { "nodes": [] },
                            "team": { "id": "team-uuid", "key": "ENG" }
                        }
                    }
                }
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let closed = provider
            .close("lin:LIN-456", CloseReason::NotPlanned)
            .await
            .unwrap();
        assert_eq!(closed.state, IssueState::Canceled);
    }

    #[tokio::test]
    async fn close_returns_unsupported_when_no_matching_state() {
        // VAL-PROV-038
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "query": GET_ISSUE_QUERY,
                "variables": { "id": "LIN-789" }
            })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(issue_body("LIN-789", "started")),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "query": TEAM_DIRECTORY_QUERY,
                "variables": { "id": "team-uuid" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {
                    "team": {
                        "id": "team-uuid",
                        "states": {
                            "nodes": [
                                { "id": "state-todo", "name": "Todo", "type": "unstarted" }
                            ]
                        }
                    }
                }
            })))
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let error = provider
            .close("lin:LIN-789", CloseReason::Completed)
            .await
            .unwrap_err();
        assert!(matches!(error, ProviderError::Unsupported(_)));
    }

    #[tokio::test]
    async fn null_issue_with_no_errors_maps_to_not_found() {
        // VAL-PROV-039
        let server = MockServer::start().await;
        let body = serde_json::json!({
            "data": { "issue": null },
            "errors": []
        });
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let error = provider.fetch("LIN-404").await.unwrap_err();
        assert!(matches!(error, ProviderError::NotFound(_)));
    }

    #[tokio::test]
    async fn http_401_maps_to_unauthorized() {
        // VAL-PROV-039
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let error = provider.fetch("LIN-123").await.unwrap_err();
        assert!(matches!(error, ProviderError::Unauthorized));
    }

    #[tokio::test]
    async fn http_403_maps_to_forbidden() {
        // VAL-PROV-039
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let error = provider.fetch("LIN-123").await.unwrap_err();
        assert!(matches!(error, ProviderError::Forbidden));
    }

    #[tokio::test]
    async fn graphql_authentication_error_maps_to_unauthorized() {
        // VAL-PROV-039
        let server = MockServer::start().await;
        let body = serde_json::json!({
            "data": null,
            "errors": [ { "message": "Authentication error", "extensions": { "code": "AUTHENTICATION_ERROR" } } ]
        });
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let error = provider.fetch("LIN-123").await.unwrap_err();
        assert!(matches!(error, ProviderError::Unauthorized));
    }

    #[tokio::test]
    async fn graphql_permission_error_maps_to_forbidden() {
        // VAL-PROV-039
        let server = MockServer::start().await;
        let body = serde_json::json!({
            "data": null,
            "errors": [ { "message": "Forbidden", "extensions": { "code": "FORBIDDEN" } } ]
        });
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let error = provider.fetch("LIN-123").await.unwrap_err();
        assert!(matches!(error, ProviderError::Forbidden));
    }

    #[tokio::test]
    async fn graphql_ratelimited_extension_maps_to_rate_limited() {
        // VAL-PROV-040
        let server = MockServer::start().await;
        let body = serde_json::json!({
            "data": null,
            "errors": [ { "message": "Rate limited", "extensions": { "code": "RATELIMITED" } } ]
        });
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(
                ResponseTemplate::new(400)
                    .insert_header("X-RateLimit-Requests-Reset", "1893456000000")
                    .set_body_json(body),
            )
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let error = provider.fetch("LIN-123").await.unwrap_err();
        match error {
            ProviderError::RateLimited { retry_after } => {
                // The reset header is far in the future; just assert it parsed.
                assert!(retry_after.is_some());
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn http_429_maps_to_rate_limited_with_retry_after() {
        // VAL-PROV-040
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "30")
                    .set_body_json(serde_json::json!({ "errors": [] })),
            )
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let error = provider.fetch("LIN-123").await.unwrap_err();
        match error {
            ProviderError::RateLimited { retry_after } => assert_eq!(retry_after, Some(30)),
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn server_error_maps_to_network() {
        // VAL-PROV-040
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let provider = provider_at(&server);
        let error = provider.fetch("LIN-123").await.unwrap_err();
        assert!(matches!(error, ProviderError::Network(_)));
    }

    #[tokio::test]
    async fn transport_failure_maps_to_network() {
        // VAL-PROV-040
        let provider = offline_provider();
        let error = provider.fetch("LIN-123").await.unwrap_err();
        assert!(matches!(error, ProviderError::Network(_)));
    }

    #[test]
    fn is_linear_identifier_classifies_known_forms() {
        assert!(is_linear_identifier("LIN-123"));
        assert!(is_linear_identifier("ENG-1"));
        assert!(is_linear_identifier("TEAM_KEY-9999"));
        assert!(!is_linear_identifier("LIN"));
        assert!(!is_linear_identifier("LIN-"));
        assert!(!is_linear_identifier("LIN-abc"));
        assert!(!is_linear_identifier("lin-123"));
        assert!(!is_linear_identifier(""));
    }

    #[test]
    fn is_linear_uuid_classifies_uuids() {
        assert!(is_linear_uuid("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
        assert!(is_linear_uuid("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"));
        assert!(!is_linear_uuid("aaaaaaaa-bbbb-cccc-dddd"));
        assert!(!is_linear_uuid("not-a-uuid"));
        assert!(!is_linear_uuid(""));
    }

    #[test]
    fn parse_reset_to_seconds_handles_past_and_future() {
        // Far past returns 0 rather than a negative duration.
        assert_eq!(parse_reset_to_seconds("0"), Some(0));
        // Non-numeric returns None.
        assert_eq!(parse_reset_to_seconds("not-a-number"), None);
    }

    #[tokio::test]
    async fn comment_runs_comment_create_for_the_issue() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(serde_json::json!({
                "query": COMMENT_CREATE_MUTATION,
                "variables": { "input": { "issueId": "LIN-123", "body": "Closed by tudu." } }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "commentCreate": { "success": true } }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let result = provider_at(&server)
            .comment("LIN-123", "Closed by tudu.")
            .await;

        assert!(result.is_ok(), "{result:?}");
    }
}
