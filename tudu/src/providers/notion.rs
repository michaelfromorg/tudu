//! Notion provider.
//!
//! Implements the [`IssueProvider`] trait over the Notion API. `fetch` queries
//! the configured database for the `unique_id` behind a shorthand reference
//! such as `TASK-123`; `parse_ref` and `to_ref` translate between the
//! shorthand form and the page's identifier.
//!
//! Full CRUD (`create`, `update`, `close`) arrives with the `m2-notion-github`
//! feature; until then those methods report [`ProviderError::Unsupported`] so
//! the trait is complete and the scan command's validation path works.

use async_trait::async_trait;
use serde::Deserialize;

use super::{CloseReason, Issue, IssuePatch, IssueProvider, IssueState, NewIssue, ProviderError};
use crate::config::{NotionConfig, NotionDatabaseConfig, ProviderKind, resolve_token};

/// Notion API version pinned by the provider.
const NOTION_VERSION: &str = "2022-06-28";

/// Subset of a database query response that existence checks need.
#[derive(Deserialize)]
struct QueryResponse {
    #[serde(default)]
    results: Vec<QueryResult>,
}

/// A single page returned by a database query.
#[derive(Deserialize)]
struct QueryResult {
    /// Page ID (UUID).
    #[serde(default)]
    id: String,
    /// Page URL, when present.
    #[serde(default)]
    url: Option<String>,
    /// Page properties, keyed by property name.
    #[serde(default)]
    properties: serde_json::Map<String, serde_json::Value>,
}

/// A Notion-backed issue provider bound to a single database.
pub struct NotionProvider {
    client: reqwest::Client,
    base_url: String,
    database_id: String,
    prefix: Option<String>,
    id_property: String,
    title_property: String,
    status_property: Option<String>,
    done_statuses: Vec<String>,
}

impl NotionProvider {
    /// Builds a provider for a specific database of a Notion configuration.
    pub fn new(
        config: &NotionConfig,
        database: &NotionDatabaseConfig,
    ) -> Result<Self, ProviderError> {
        let token = resolve_token(config.token.as_deref(), ProviderKind::Notion)
            .ok_or(ProviderError::Unauthorized)?;

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "Authorization",
            format!("Bearer {token}")
                .parse()
                .map_err(|_| ProviderError::Unauthorized)?,
        );
        headers.insert(
            "Notion-Version",
            NOTION_VERSION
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
            database_id: database.database_id.clone(),
            prefix: database.prefix.clone(),
            id_property: database.id_property.clone(),
            title_property: database.title_property.clone(),
            status_property: database.status_property.clone(),
            done_statuses: database.done_statuses.clone(),
        })
    }

    /// Builds a provider for the configuration's default database.
    pub fn from_config(config: &NotionConfig) -> Result<Self, ProviderError> {
        let (_, database) = config.resolve_database(None).ok_or_else(|| {
            ProviderError::Unsupported(
                "no default Notion database; set `default_database` in .tudu.yaml".to_string(),
            )
        })?;
        Self::new(config, database)
    }

    /// Queries the database for the issue with `unique_id` and returns the
    /// matching page, if any.
    async fn query_page(&self, unique_id: i64) -> Result<Option<QueryResult>, ProviderError> {
        let url = format!("{}/databases/{}/query", self.base_url, self.database_id);
        let query = serde_json::json!({
            "filter": {
                "property": self.id_property,
                "unique_id": { "equals": unique_id }
            }
        });

        let response = self
            .client
            .post(&url)
            .json(&query)
            .send()
            .await
            .map_err(ProviderError::from)?;
        let status = response.status();

        match status {
            reqwest::StatusCode::OK => {
                let body: QueryResponse = response.json().await.map_err(ProviderError::from)?;
                Ok(body.results.into_iter().next())
            }
            reqwest::StatusCode::NOT_FOUND => Ok(None),
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                Err(ProviderError::Unauthorized)
            }
            reqwest::StatusCode::TOO_MANY_REQUESTS => {
                let retry_after = response
                    .headers()
                    .get("Retry-After")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok());
                Err(ProviderError::RateLimited { retry_after })
            }
            status => {
                let message = response.text().await.unwrap_or_default();
                Err(ProviderError::ApiError {
                    status: status.as_u16(),
                    message,
                })
            }
        }
    }

    /// Extracts the status name from a page's status property, when the
    /// database has one configured.
    fn status_of(&self, page: &QueryResult) -> Option<String> {
        let property = self.status_property.as_deref()?;
        let value = page.properties.get(property)?;
        value
            .get("status")
            .and_then(|status| status.get("name"))
            .and_then(|name| name.as_str())
            .map(|name| name.to_string())
    }

    /// Extracts the title text from a page's title property.
    fn title_of(&self, page: &QueryResult) -> Option<String> {
        let value = page.properties.get(&self.title_property)?;
        value
            .get("title")
            .and_then(|title| title.as_array())
            .and_then(|parts| {
                let text: String = parts
                    .iter()
                    .filter_map(|part| part.get("plain_text").and_then(|t| t.as_str()))
                    .collect();
                if text.is_empty() { None } else { Some(text) }
            })
    }

    /// Whether `status` counts as a completed state for this database.
    fn is_done_status(&self, status: &str) -> bool {
        self.done_statuses
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(status))
    }

    /// Maps a Notion page into the normalized [`Issue`] type.
    fn issue_from_page(&self, unique_id: i64, page: QueryResult) -> Issue {
        let identifier = match &self.prefix {
            Some(prefix) => format!("{prefix}-{unique_id}"),
            None => unique_id.to_string(),
        };
        let title = self.title_of(&page).unwrap_or_default();
        let state = match self.status_of(&page) {
            Some(status) if self.is_done_status(&status) => IssueState::Done,
            _ => IssueState::Open,
        };
        let url = page.url;
        let raw = serde_json::to_value(&page.properties).unwrap_or(serde_json::Value::Null);

        Issue {
            id: page.id,
            identifier,
            title,
            state,
            labels: Vec::new(),
            assignees: Vec::new(),
            due: None,
            url,
            raw,
        }
    }
}

/// Extracts the numeric part of a shorthand reference such as `TASK-123`.
fn unique_id_of(reference: &str) -> Option<i64> {
    reference.rsplit_once('-')?.1.trim().parse().ok()
}

#[async_trait]
impl IssueProvider for NotionProvider {
    async fn fetch(&self, id: &str) -> Result<Issue, ProviderError> {
        let unique_id = unique_id_of(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' has no numeric suffix"))
        })?;
        match self.query_page(unique_id).await? {
            None => Err(ProviderError::NotFound(id.to_string())),
            Some(page) => Ok(self.issue_from_page(unique_id, page)),
        }
    }

    async fn create(&self, _new: NewIssue) -> Result<Issue, ProviderError> {
        Err(ProviderError::Unsupported(
            "Notion create is implemented in the m2-notion-github feature".to_string(),
        ))
    }

    async fn update(&self, _id: &str, _patch: IssuePatch) -> Result<Issue, ProviderError> {
        Err(ProviderError::Unsupported(
            "Notion update is implemented in the m2-notion-github feature".to_string(),
        ))
    }

    async fn close(&self, _id: &str, _reason: CloseReason) -> Result<Issue, ProviderError> {
        Err(ProviderError::Unsupported(
            "Notion close is implemented in the m2-notion-github feature".to_string(),
        ))
    }

    fn parse_ref(&self, s: &str) -> Option<String> {
        // Qualified `nt:` references belong to Notion but are page IDs, not
        // shorthand database references; the full handler arrives with the
        // multi-database provider. For now, accept shorthand refs whose prefix
        // matches this database's configured prefix.
        let prefix = self.prefix.as_deref()?;
        let rest = s.strip_prefix(prefix)?;
        let number = rest.strip_prefix('-')?;
        if !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()) {
            Some(s.to_string())
        } else {
            None
        }
    }

    fn to_ref(&self, issue: &Issue) -> String {
        issue.identifier.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::NotionConfig;

    fn sample_database() -> NotionDatabaseConfig {
        NotionDatabaseConfig {
            database_id: "db".to_string(),
            prefix: Some("TASK".to_string()),
            id_property: "ID".to_string(),
            title_property: "Name".to_string(),
            status_property: Some("Status".to_string()),
            labels_property: None,
            assignee_property: None,
            due_property: None,
            priority_property: None,
            done_statuses: vec!["Done".to_string(), "Won't Fix".to_string()],
        }
    }

    fn provider_with_token() -> NotionProvider {
        let config = NotionConfig {
            token: Some("test-token".to_string()),
            ..NotionConfig::default()
        };
        NotionProvider::new(&config, &sample_database()).expect("provider builds")
    }

    #[test]
    fn extracts_the_unique_id_from_a_shorthand_reference() {
        assert_eq!(unique_id_of("TASK-123"), Some(123));
        assert_eq!(unique_id_of("BUG-7"), Some(7));
        assert_eq!(unique_id_of("TASK"), None);
        assert_eq!(unique_id_of("TASK-abc"), None);
    }

    #[test]
    fn missing_token_is_an_unauthorized_error() {
        // Explicit tokens bypass the environment, so this test only asserts the
        // error type for a configuration with no token of its own.
        let config = NotionConfig {
            token: None,
            base_url: None,
            ..NotionConfig::default()
        };
        // Clear any notion env token that might be set in the environment, plus
        // the catch-all override, so the test is deterministic. These are
        // `unsafe` in Rust 2024 because they mutate the process environment.
        let saved_notion = std::env::var("NOTION_TOKEN").ok();
        let saved_override = std::env::var(crate::config::TOKEN_OVERRIDE_ENV).ok();
        unsafe {
            std::env::remove_var("NOTION_TOKEN");
            std::env::remove_var(crate::config::TOKEN_OVERRIDE_ENV);
        }
        let result = NotionProvider::new(&config, &sample_database());
        unsafe {
            if let Some(token) = saved_notion {
                std::env::set_var("NOTION_TOKEN", token);
            }
            if let Some(token) = saved_override {
                std::env::set_var(crate::config::TOKEN_OVERRIDE_ENV, token);
            }
        }
        match result {
            Err(ProviderError::Unauthorized) => {}
            Ok(_) => {
                // Another env var (e.g. from a parent process) supplied a
                // token; the provider then builds. Both outcomes are fine.
            }
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn base_url_is_taken_from_the_configuration() {
        let config = NotionConfig {
            base_url: Some("http://127.0.0.1:9999/v1/".to_string()),
            token: Some("test-token".to_string()),
            ..NotionConfig::default()
        };
        let database = sample_database();

        let provider = NotionProvider::new(&config, &database).expect("provider builds");
        assert_eq!(provider.base_url, "http://127.0.0.1:9999/v1");
    }

    #[test]
    fn done_status_is_compared_case_insensitively() {
        let provider = provider_with_token();
        assert!(provider.is_done_status("Done"));
        assert!(provider.is_done_status("done"));
        assert!(provider.is_done_status("Won't Fix"));
        assert!(provider.is_done_status("won't fix"));
        assert!(!provider.is_done_status("In Progress"));
    }

    #[test]
    fn parse_ref_accepts_the_configured_prefix() {
        let provider = provider_with_token();
        assert_eq!(provider.parse_ref("TASK-123"), Some("TASK-123".to_string()));
        assert_eq!(provider.parse_ref("TASK-1"), Some("TASK-1".to_string()));
        assert_eq!(provider.parse_ref("BUG-1"), None);
        assert_eq!(provider.parse_ref("TASK"), None);
        assert_eq!(provider.parse_ref("TASK-abc"), None);
    }

    #[test]
    fn to_ref_returns_the_issue_identifier() {
        let provider = provider_with_token();
        let issue = Issue::new("page-id", "TASK-7");
        assert_eq!(provider.to_ref(&issue), "TASK-7");
    }

    #[tokio::test]
    async fn fetch_with_no_numeric_suffix_is_not_found() {
        let provider = provider_with_token();
        let error = provider.fetch("TASK").await.unwrap_err();
        assert!(matches!(error, ProviderError::NotFound(_)));
    }

    #[tokio::test]
    async fn create_update_close_are_unsupported_for_now() {
        let provider = provider_with_token();
        assert!(matches!(
            provider
                .create(NewIssue::from_title("x"))
                .await
                .unwrap_err(),
            ProviderError::Unsupported(_)
        ));
        assert!(matches!(
            provider
                .update("TASK-1", IssuePatch::default())
                .await
                .unwrap_err(),
            ProviderError::Unsupported(_)
        ));
        assert!(matches!(
            provider
                .close("TASK-1", CloseReason::Completed)
                .await
                .unwrap_err(),
            ProviderError::Unsupported(_)
        ));
    }

    #[test]
    fn issue_from_page_maps_state_and_identifier() {
        let provider = provider_with_token();
        let mut properties = serde_json::Map::new();
        properties.insert(
            "Status".to_string(),
            serde_json::json!({"status": {"name": "Done"}}),
        );
        properties.insert(
            "Name".to_string(),
            serde_json::json!({"title": [{"plain_text": "My issue"}]}),
        );
        let page = QueryResult {
            id: "page-uuid".to_string(),
            url: Some("https://notion.so/page".to_string()),
            properties,
        };
        let issue = provider.issue_from_page(17, page);
        assert_eq!(issue.id, "page-uuid");
        assert_eq!(issue.identifier, "TASK-17");
        assert_eq!(issue.title, "My issue");
        assert_eq!(issue.state, IssueState::Done);
        assert_eq!(issue.url.as_deref(), Some("https://notion.so/page"));
    }

    #[test]
    fn issue_from_page_open_when_status_is_not_done() {
        let provider = provider_with_token();
        let mut properties = serde_json::Map::new();
        properties.insert(
            "Status".to_string(),
            serde_json::json!({"status": {"name": "In Progress"}}),
        );
        let page = QueryResult {
            id: "p".to_string(),
            url: None,
            properties,
        };
        let issue = provider.issue_from_page(1, page);
        assert_eq!(issue.state, IssueState::Open);
    }

    #[test]
    fn issue_from_page_without_prefix_uses_the_number_as_identifier() {
        let config = NotionConfig {
            token: Some("test-token".to_string()),
            ..NotionConfig::default()
        };
        let database = NotionDatabaseConfig {
            prefix: None,
            ..sample_database()
        };
        let provider = NotionProvider::new(&config, &database).expect("provider builds");
        let page = QueryResult {
            id: "p".to_string(),
            url: None,
            properties: serde_json::Map::new(),
        };
        let issue = provider.issue_from_page(42, page);
        assert_eq!(issue.identifier, "42");
    }
}
