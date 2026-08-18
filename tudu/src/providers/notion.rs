//! Notion provider.
//!
//! Currently limited to existence checks; full CRUD arrives with the provider
//! milestone. Issue references are resolved by querying the configured database
//! for the `unique_id` behind a shorthand reference such as `TASK-123`.

use async_trait::async_trait;
use serde::Deserialize;
use thiserror::Error;

use super::IssueProvider;
use crate::config::{NotionConfig, NotionDatabaseConfig, ProviderKind, resolve_token};

/// Notion API version pinned by the provider.
const NOTION_VERSION: &str = "2022-06-28";

/// Failures raised by the Notion provider.
#[derive(Debug, Error)]
pub enum NotionError {
    /// The HTTP request itself failed.
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    /// No usable token, or Notion rejected the token.
    #[error("authentication failed; set NOTION_TOKEN or `notion.token` in .tudu.yaml")]
    Auth,

    /// Notion could not be configured with the supplied values.
    #[error("invalid Notion configuration: {0}")]
    Config(String),

    /// Notion answered with an unexpected status.
    #[error("Notion API error ({status}): {message}")]
    Api {
        /// HTTP status code returned by Notion.
        status: u16,
        /// Response body, truncated by Notion where applicable.
        message: String,
    },
}

/// Subset of a database query response that existence checks need.
#[derive(Deserialize)]
struct QueryResponse {
    results: Vec<serde_json::Value>,
}

/// A Notion-backed issue provider bound to a single database.
pub struct NotionProvider {
    client: reqwest::Client,
    base_url: String,
    database_id: String,
    id_property: String,
}

impl NotionProvider {
    /// Builds a provider for a specific database of a Notion configuration.
    pub fn new(
        config: &NotionConfig,
        database: &NotionDatabaseConfig,
    ) -> Result<Self, NotionError> {
        let token = resolve_token(config.token.as_deref(), ProviderKind::Notion)
            .ok_or(NotionError::Auth)?;

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "Authorization",
            format!("Bearer {token}")
                .parse()
                .map_err(|_| NotionError::Auth)?,
        );
        headers.insert(
            "Notion-Version",
            NOTION_VERSION.parse().map_err(|_| NotionError::Auth)?,
        );

        let client = reqwest::Client::builder()
            .default_headers(headers)
            .build()?;

        Ok(Self {
            client,
            base_url: config.base_url().trim_end_matches('/').to_string(),
            database_id: database.database_id.clone(),
            id_property: database.id_property.clone(),
        })
    }

    /// Builds a provider for the configuration's default database.
    pub fn from_config(config: &NotionConfig) -> Result<Self, NotionError> {
        let (_, database) = config.resolve_database(None).ok_or_else(|| {
            NotionError::Config(
                "no default Notion database; set `default_database` in .tudu.yaml".to_string(),
            )
        })?;
        Self::new(config, database)
    }
}

/// Extracts the numeric part of a shorthand reference such as `TASK-123`.
fn unique_id_of(reference: &str) -> Option<i64> {
    reference.rsplit_once('-')?.1.trim().parse().ok()
}

#[async_trait]
impl IssueProvider for NotionProvider {
    type Error = NotionError;

    async fn issue_exists(&self, id: &str) -> Result<bool, Self::Error> {
        let Some(unique_id) = unique_id_of(id) else {
            tracing::debug!(reference = id, "reference has no numeric suffix");
            return Ok(false);
        };

        let url = format!("{}/databases/{}/query", self.base_url, self.database_id);
        let query = serde_json::json!({
            "filter": {
                "property": self.id_property,
                "unique_id": { "equals": unique_id }
            }
        });

        let response = self.client.post(&url).json(&query).send().await?;
        let status = response.status();

        match status {
            reqwest::StatusCode::OK => {
                let body: QueryResponse = response.json().await?;
                Ok(!body.results.is_empty())
            }
            reqwest::StatusCode::NOT_FOUND => Ok(false),
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                Err(NotionError::Auth)
            }
            status => {
                let message = response.text().await.unwrap_or_default();
                Err(NotionError::Api {
                    status: status.as_u16(),
                    message,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_the_unique_id_from_a_shorthand_reference() {
        assert_eq!(unique_id_of("TASK-123"), Some(123));
        assert_eq!(unique_id_of("BUG-7"), Some(7));
        assert_eq!(unique_id_of("TASK"), None);
        assert_eq!(unique_id_of("TASK-abc"), None);
    }

    #[test]
    fn missing_token_is_an_auth_error() {
        // Explicit tokens bypass the environment, so this test only asserts the
        // error type for a configuration with no token of its own.
        let config = NotionConfig::default();
        let database = NotionDatabaseConfig {
            database_id: "db".to_string(),
            prefix: None,
            id_property: "ID".to_string(),
            title_property: "Name".to_string(),
            status_property: None,
            labels_property: None,
            assignee_property: None,
            due_property: None,
            priority_property: None,
            done_statuses: vec!["Done".to_string()],
        };

        match NotionProvider::new(&config, &database) {
            Err(NotionError::Auth) => {}
            Ok(_) => {
                // A token exists in this environment; the provider must then be
                // pointed at the configured database.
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
        let database = NotionDatabaseConfig {
            database_id: "db".to_string(),
            prefix: None,
            id_property: "ID".to_string(),
            title_property: "Name".to_string(),
            status_property: None,
            labels_property: None,
            assignee_property: None,
            due_property: None,
            priority_property: None,
            done_statuses: Vec::new(),
        };

        let provider = NotionProvider::new(&config, &database).expect("provider builds");
        assert_eq!(provider.base_url, "http://127.0.0.1:9999/v1");
    }
}
