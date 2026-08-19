//! Notion provider.
//!
//! Implements the [`IssueProvider`] trait over the Notion API. A single
//! [`NotionProvider`] owns every database declared under a `notion` config
//! entry and routes references to the right one by prefix:
//!
//! - `TASK-17` queries the database whose `prefix` is `TASK`.
//! - `BUG-4` queries the database whose `prefix` is `BUG`.
//! - `nt:<page-id>` is a direct page reference fetched with
//!   `GET /v1/pages/{page-id}`.
//!
//! `fetch` queries a database with a `unique_id.equals` filter on the
//! configured ID property; `create` writes a page with mapped properties
//! (title, labels as multi-select, assignee as People or rich_text, due as a
//! Date, status as a Select, plus `prop.*` overrides); `update` and `close`
//! `PATCH /v1/pages/{page-id}` (close sets the configured status property to a
//! `done_statuses` value).
//!
//! All requests carry `Authorization: Bearer {token}` and
//! `Notion-Version: 2022-06-28`.

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::Deserialize;

use super::{
    CloseReason, FetchOutcome, Issue, IssuePatch, IssueProvider, IssueState, NewIssue,
    ProviderError,
};
use crate::config::{NotionConfig, NotionDatabaseConfig, ProviderKind, resolve_token};

/// Notion API version pinned by the provider.
const NOTION_VERSION: &str = "2022-06-28";

/// A database query response: a list of pages.
#[derive(Debug, Deserialize)]
struct QueryResponse {
    #[serde(default)]
    results: Vec<Page>,
}

/// A Notion page (or the page-shaped part of a query result).
#[derive(Debug, Deserialize, serde::Serialize)]
struct Page {
    /// Page ID (UUID).
    #[serde(default)]
    id: String,
    /// Page URL, when present.
    #[serde(default)]
    url: Option<String>,
    /// Page properties, keyed by property name.
    #[serde(default)]
    properties: serde_json::Map<String, serde_json::Value>,
    /// Parent of the page (database or page).
    #[serde(default)]
    parent: Option<PageParent>,
}

/// The `parent` object on a Notion page.
#[derive(Debug, Deserialize, serde::Serialize)]
struct PageParent {
    #[serde(default)]
    database_id: Option<String>,
}

/// The internal routing target for a reference.
enum NotionRoute {
    /// A shorthand reference resolved to a database and unique ID.
    Database {
        /// The config name of the database.
        name: String,
        /// The numeric unique ID.
        unique_id: i64,
    },
    /// A direct `nt:<page-id>` page reference.
    Page(String),
}

/// The outcome of a conditional database query.
enum QueryResult {
    /// The tracker answered `304 Not Modified`: the issue is unchanged
    /// since the cached metadata.
    NotModified,
    /// A matching page was returned, with any fresh caching headers.
    Found {
        /// The matching page.
        page: Page,
        /// Response `ETag` header, when present.
        etag: Option<String>,
        /// Response `Last-Modified` header, when present.
        last_modified: Option<String>,
    },
    /// No matching page exists (404 or empty results).
    Missing,
}

/// A Notion-backed issue provider owning one or more databases.
pub struct NotionProvider {
    client: reqwest::Client,
    base_url: String,
    /// Databases keyed by config name.
    databases: BTreeMap<String, NotionDatabaseConfig>,
    /// The default database name (used by `create` when no `db` is specified).
    default_database: String,
    /// Prefix (uppercased) → database name, for shorthand routing.
    prefix_index: BTreeMap<String, String>,
}

impl NotionProvider {
    /// Builds a provider from a [`NotionConfig`] owning every declared
    /// database.
    ///
    /// Returns [`ProviderError::Unauthorized`] before any network access when
    /// no token can be resolved, and [`ProviderError::Unsupported`] when the
    /// configuration declares no databases.
    pub fn new(config: &NotionConfig) -> Result<Self, ProviderError> {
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

        if config.databases.is_empty() {
            return Err(ProviderError::Unsupported(
                "notion provider has no databases configured".to_string(),
            ));
        }

        // Pick the default database: the configured `default_database` (when
        // it names a real database), else the first declared database.
        let default_database = config
            .default_database
            .clone()
            .filter(|name| config.databases.contains_key(name))
            .or_else(|| config.databases.keys().next().cloned())
            .ok_or_else(|| {
                ProviderError::Unsupported(
                    "notion provider has no default database; set `default_database`".to_string(),
                )
            })?;

        let mut prefix_index = BTreeMap::new();
        for (name, database) in &config.databases {
            if let Some(prefix) = &database.prefix {
                prefix_index.insert(prefix.to_ascii_uppercase(), name.clone());
            }
        }

        Ok(Self {
            client,
            base_url: config.base_url().trim_end_matches('/').to_string(),
            databases: config.databases.clone(),
            default_database,
            prefix_index,
        })
    }

    /// Builds a provider from the configuration's default database.
    ///
    /// This is the constructor the scan command's validation path uses; it
    /// owns every database so shorthand references route correctly.
    pub fn from_config(config: &NotionConfig) -> Result<Self, ProviderError> {
        Self::new(config)
    }

    /// Looks up the database registered for `prefix`, ignoring case.
    fn database_for_prefix(&self, prefix: &str) -> Option<&NotionDatabaseConfig> {
        let name = self.prefix_index.get(&prefix.to_ascii_uppercase())?;
        self.databases.get(name)
    }

    /// Resolves a reference to a routing target.
    fn resolve(&self, reference: &str) -> Option<NotionRoute> {
        let reference = reference.trim();
        if let Some(page_id) = reference.strip_prefix("nt:") {
            if !page_id.is_empty() {
                return Some(NotionRoute::Page(page_id.to_string()));
            }
            return None;
        }
        let (prefix, number) = reference.split_once('-')?;
        if prefix.is_empty() || number.is_empty() {
            return None;
        }
        if !number.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let unique_id = number.parse::<i64>().ok()?;
        if self.database_for_prefix(prefix).is_some() {
            let name = self.prefix_index.get(&prefix.to_ascii_uppercase())?.clone();
            Some(NotionRoute::Database { name, unique_id })
        } else {
            None
        }
    }

    /// The database to use for a newly created issue.
    fn database_for_create(&self, new: &NewIssue) -> Result<&NotionDatabaseConfig, ProviderError> {
        if let Some(name) = new.properties.get("db") {
            if let Some(database) = self.databases.get(name) {
                return Ok(database);
            }
            return Err(ProviderError::Unsupported(format!(
                "no notion database named '{name}' is configured"
            )));
        }
        self.databases
            .get(&self.default_database)
            .ok_or_else(|| ProviderError::Unsupported("no default notion database".to_string()))
    }

    /// Extracts the numeric unique ID from a page's ID property.
    fn unique_id_of(database: &NotionDatabaseConfig, page: &Page) -> Option<i64> {
        let value = page.properties.get(&database.id_property)?;
        value
            .get("unique_id")
            .and_then(|uid| uid.get("number"))
            .and_then(|number| number.as_i64())
    }

    /// Extracts the title text from a page's title property.
    fn title_of(database: &NotionDatabaseConfig, page: &Page) -> Option<String> {
        let value = page.properties.get(&database.title_property)?;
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

    /// Extracts the status name from a page's status property.
    fn status_of(database: &NotionDatabaseConfig, page: &Page) -> Option<String> {
        let property = database.status_property.as_deref()?;
        let value = page.properties.get(property)?;
        value
            .get("status")
            .and_then(|status| status.get("name"))
            .and_then(|name| name.as_str())
            .map(|name| name.to_string())
    }

    /// Extracts labels from a page's multi_select property.
    fn labels_of(database: &NotionDatabaseConfig, page: &Page) -> Vec<String> {
        let Some(property) = &database.labels_property else {
            return Vec::new();
        };
        let Some(value) = page.properties.get(property) else {
            return Vec::new();
        };
        value
            .get("multi_select")
            .and_then(|multi| multi.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("name").and_then(|n| n.as_str()))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Extracts assignees from a page's People or rich_text property.
    fn assignees_of(database: &NotionDatabaseConfig, page: &Page) -> Vec<String> {
        let Some(property) = &database.assignee_property else {
            return Vec::new();
        };
        let Some(value) = page.properties.get(property) else {
            return Vec::new();
        };
        if database.assignee_is_people() {
            value
                .get("people")
                .and_then(|people| people.as_array())
                .map(|people| {
                    people
                        .iter()
                        .filter_map(|person| {
                            person
                                .get("name")
                                .and_then(|n| n.as_str())
                                .or_else(|| person.get("id").and_then(|i| i.as_str()))
                        })
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        } else {
            value
                .get("rich_text")
                .and_then(|rt| rt.as_array())
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|part| part.get("plain_text").and_then(|t| t.as_str()))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        }
    }

    /// Extracts the due date from a page's Date property.
    fn due_of(database: &NotionDatabaseConfig, page: &Page) -> Option<chrono::NaiveDate> {
        let property = database.due_property.as_deref()?;
        let value = page.properties.get(property)?;
        let start = value.get("date")?.get("start")?.as_str()?;
        chrono::NaiveDate::parse_from_str(start, "%Y-%m-%d").ok()
    }

    /// Maps a Notion page into the normalized [`Issue`] type using `database`'s
    /// property mappings. `unique_id` is the numeric ID when known (shorthand
    /// route); `page_id_override` is the identifier to use for `nt:` refs.
    fn issue_from_page(
        &self,
        database: Option<&NotionDatabaseConfig>,
        unique_id: Option<i64>,
        page_id_override: Option<String>,
        page: Page,
    ) -> Issue {
        let (identifier, state, labels, assignees, due) = match database {
            Some(database) => {
                let identifier = match (&database.prefix, unique_id) {
                    (Some(prefix), Some(id)) => format!("{prefix}-{id}"),
                    (None, Some(id)) => id.to_string(),
                    _ => page_id_override.clone().unwrap_or_else(|| page.id.clone()),
                };
                let state = match Self::status_of(database, &page) {
                    Some(status) if database.is_done_status(&status) => IssueState::Done,
                    _ => IssueState::Open,
                };
                (
                    identifier,
                    state,
                    Self::labels_of(database, &page),
                    Self::assignees_of(database, &page),
                    Self::due_of(database, &page),
                )
            }
            None => {
                // A direct `nt:` page ref with no database mapping: derive a
                // title from any title property on the page and default to
                // Open.
                let identifier = page_id_override
                    .clone()
                    .unwrap_or_else(|| format!("nt:{}", page.id));
                let title = page
                    .properties
                    .iter()
                    .find_map(|(name, value)| {
                        value
                            .get("title")
                            .and_then(|t| t.as_array())
                            .map(|_| name.clone())
                    })
                    .and_then(|name| {
                        page.properties
                            .get(&name)
                            .and_then(|v| v.get("title"))
                            .and_then(|t| t.as_array())
                            .and_then(|parts| {
                                let text: String = parts
                                    .iter()
                                    .filter_map(|p| p.get("plain_text").and_then(|t| t.as_str()))
                                    .collect();
                                if text.is_empty() { None } else { Some(text) }
                            })
                    });
                let _ = title; // title is set below from the page's title property
                (identifier, IssueState::Open, Vec::new(), Vec::new(), None)
            }
        };

        let title = match database {
            Some(database) => Self::title_of(database, &page).unwrap_or_default(),
            None => {
                // Find the page's single title property, if any.
                page.properties
                    .iter()
                    .find_map(|(_, value)| {
                        value
                            .get("title")
                            .and_then(|t| t.as_array())
                            .and_then(|parts| {
                                let text: String = parts
                                    .iter()
                                    .filter_map(|p| p.get("plain_text").and_then(|t| t.as_str()))
                                    .collect();
                                if text.is_empty() { None } else { Some(text) }
                            })
                    })
                    .unwrap_or_default()
            }
        };

        let raw = serde_json::to_value(&page).unwrap_or(serde_json::Value::Null);
        Issue {
            id: page.id,
            identifier,
            title,
            state,
            labels,
            assignees,
            due,
            url: page.url,
            raw,
        }
    }

    /// Builds the `properties` JSON object for a create request.
    fn properties_for_create(database: &NotionDatabaseConfig, new: &NewIssue) -> serde_json::Value {
        let mut properties = serde_json::Map::new();

        // Title.
        properties.insert(
            database.title_property.clone(),
            serde_json::json!({
                "title": [{ "text": { "content": new.title } }]
            }),
        );

        // Labels as multi-select.
        if let Some(labels_property) = &database.labels_property
            && !new.labels.is_empty()
        {
            let items: Vec<_> = new
                .labels
                .iter()
                .map(|label| serde_json::json!({ "name": label }))
                .collect();
            properties.insert(
                labels_property.clone(),
                serde_json::json!({ "multi_select": items }),
            );
        }

        // Assignee as People or rich_text.
        if let Some(assignee_property) = &database.assignee_property
            && let Some(assignee) = &new.assignee
        {
            if database.assignee_is_people() {
                properties.insert(
                    assignee_property.clone(),
                    serde_json::json!({ "people": [{ "id": assignee }] }),
                );
            } else {
                properties.insert(
                    assignee_property.clone(),
                    serde_json::json!({
                        "rich_text": [{ "text": { "content": assignee } }]
                    }),
                );
            }
        }

        // Due as a Date.
        if let Some(due_property) = &database.due_property
            && let Some(due) = new.due
        {
            properties.insert(
                due_property.clone(),
                serde_json::json!({ "date": { "start": due.format("%Y-%m-%d").to_string() } }),
            );
        }

        // Initial status as a Select/Status property.
        if let Some(status_property) = &database.status_property
            && let Some(status) = new.properties.get("status")
        {
            properties.insert(
                status_property.clone(),
                serde_json::json!({ "status": { "name": status } }),
            );
        }

        // prop.* overrides.
        for (key, value) in &new.properties {
            if let Some(property) = key.strip_prefix("prop.") {
                properties.insert(
                    property.to_string(),
                    serde_json::json!({ "rich_text": [{ "text": { "content": value } }] }),
                );
            }
        }

        serde_json::Value::Object(properties)
    }

    /// Builds the `properties` JSON object for an update PATCH.
    fn properties_for_update(
        database: &NotionDatabaseConfig,
        patch: &IssuePatch,
    ) -> serde_json::Value {
        let mut properties = serde_json::Map::new();

        if let Some(title) = &patch.title {
            properties.insert(
                database.title_property.clone(),
                serde_json::json!({
                    "title": [{ "text": { "content": title } }]
                }),
            );
        }

        if let Some(labels_property) = &database.labels_property
            && let Some(labels) = &patch.labels
        {
            let items: Vec<_> = labels
                .iter()
                .map(|label| serde_json::json!({ "name": label }))
                .collect();
            properties.insert(
                labels_property.clone(),
                serde_json::json!({ "multi_select": items }),
            );
        }

        if let Some(assignee_property) = &database.assignee_property
            && let Some(assignee) = &patch.assignee
        {
            if assignee.is_empty() {
                // An empty assignee string requests clearing the property.
                if database.assignee_is_people() {
                    properties.insert(
                        assignee_property.clone(),
                        serde_json::json!({ "people": [] }),
                    );
                } else {
                    properties.insert(
                        assignee_property.clone(),
                        serde_json::json!({ "rich_text": [] }),
                    );
                }
            } else if database.assignee_is_people() {
                properties.insert(
                    assignee_property.clone(),
                    serde_json::json!({ "people": [{ "id": assignee }] }),
                );
            } else {
                properties.insert(
                    assignee_property.clone(),
                    serde_json::json!({
                        "rich_text": [{ "text": { "content": assignee } }]
                    }),
                );
            }
        }

        if let Some(due_property) = &database.due_property
            && let Some(due) = patch.due
        {
            properties.insert(
                due_property.clone(),
                serde_json::json!({ "date": { "start": due.format("%Y-%m-%d").to_string() } }),
            );
        }

        if let Some(status_property) = &database.status_property
            && let Some(status) = &patch.status
        {
            properties.insert(
                status_property.clone(),
                serde_json::json!({ "status": { "name": status } }),
            );
        }

        for (key, value) in &patch.properties {
            if let Some(property) = key.strip_prefix("prop.") {
                properties.insert(
                    property.to_string(),
                    serde_json::json!({ "rich_text": [{ "text": { "content": value } }] }),
                );
            }
        }

        serde_json::Value::Object(properties)
    }

    /// Queries `database` for the page with `unique_id`.
    async fn query_page(
        &self,
        database: &NotionDatabaseConfig,
        unique_id: i64,
    ) -> Result<Option<Page>, ProviderError> {
        let url = format!("{}/databases/{}/query", self.base_url, database.database_id);
        let query = serde_json::json!({
            "filter": {
                "property": database.id_property,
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
            status if status.is_server_error() => Err(ProviderError::Network(format!(
                "notion server error ({status})"
            ))),
            status => {
                let message = response.text().await.unwrap_or_default();
                Err(ProviderError::ApiError {
                    status: status.as_u16(),
                    message,
                })
            }
        }
    }

    /// Queries `database` for the page with `unique_id`, sending conditional
    /// request headers (`If-None-Match` / `If-Modified-Since`) when `etag` or
    /// `last_modified` are supplied so the tracker can answer `304 Not
    /// Modified` (VAL-CROSS-043).
    async fn query_page_conditional(
        &self,
        database: &NotionDatabaseConfig,
        unique_id: i64,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<QueryResult, ProviderError> {
        let url = format!("{}/databases/{}/query", self.base_url, database.database_id);
        let query = serde_json::json!({
            "filter": {
                "property": database.id_property,
                "unique_id": { "equals": unique_id }
            }
        });
        let mut request = self.client.post(&url).json(&query);
        if let Some(etag) = etag
            && let Ok(value) = reqwest::header::HeaderValue::from_str(etag)
        {
            request = request.header("If-None-Match", value);
        }
        if let Some(last_modified) = last_modified
            && let Ok(value) = reqwest::header::HeaderValue::from_str(last_modified)
        {
            request = request.header("If-Modified-Since", value);
        }
        let response = request.send().await.map_err(ProviderError::from)?;
        let status = response.status();
        match status {
            reqwest::StatusCode::NOT_MODIFIED => Ok(QueryResult::NotModified),
            reqwest::StatusCode::OK => {
                let etag = response
                    .headers()
                    .get("ETag")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let last_modified = response
                    .headers()
                    .get("Last-Modified")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let body: QueryResponse = response.json().await.map_err(ProviderError::from)?;
                Ok(match body.results.into_iter().next() {
                    Some(page) => QueryResult::Found {
                        page,
                        etag,
                        last_modified,
                    },
                    None => QueryResult::Missing,
                })
            }
            reqwest::StatusCode::NOT_FOUND => Ok(QueryResult::Missing),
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
            status if status.is_server_error() => Err(ProviderError::Network(format!(
                "notion server error ({status})"
            ))),
            status => {
                let message = response.text().await.unwrap_or_default();
                Err(ProviderError::ApiError {
                    status: status.as_u16(),
                    message,
                })
            }
        }
    }

    /// Fetches a page directly by ID (`GET /v1/pages/{page-id}`).
    async fn get_page(&self, page_id: &str) -> Result<Page, ProviderError> {
        let url = format!("{}/pages/{page_id}", self.base_url);
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(ProviderError::from)?;
        let status = response.status();
        match status {
            reqwest::StatusCode::OK => response.json().await.map_err(ProviderError::from),
            reqwest::StatusCode::NOT_FOUND => Err(ProviderError::NotFound(format!(
                "notion page '{page_id}' not found"
            ))),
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
            status if status.is_server_error() => Err(ProviderError::Network(format!(
                "notion server error ({status})"
            ))),
            status => {
                let message = response.text().await.unwrap_or_default();
                Err(ProviderError::ApiError {
                    status: status.as_u16(),
                    message,
                })
            }
        }
    }

    /// PATCHes a page's properties and returns the updated page.
    async fn patch_page(
        &self,
        page_id: &str,
        properties: serde_json::Value,
    ) -> Result<Page, ProviderError> {
        let url = format!("{}/pages/{page_id}", self.base_url);
        let body = serde_json::json!({ "properties": properties });
        let response = self
            .client
            .patch(&url)
            .json(&body)
            .send()
            .await
            .map_err(ProviderError::from)?;
        let status = response.status();
        match status {
            reqwest::StatusCode::OK => response.json().await.map_err(ProviderError::from),
            reqwest::StatusCode::NOT_FOUND => Err(ProviderError::NotFound(format!(
                "notion page '{page_id}' not found"
            ))),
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
            status if status.is_server_error() => Err(ProviderError::Network(format!(
                "notion server error ({status})"
            ))),
            status => {
                let message = response.text().await.unwrap_or_default();
                Err(ProviderError::ApiError {
                    status: status.as_u16(),
                    message,
                })
            }
        }
    }

    /// Creates a page in `database` and returns the created page.
    async fn create_page(
        &self,
        database: &NotionDatabaseConfig,
        new: &NewIssue,
    ) -> Result<Page, ProviderError> {
        let url = format!("{}/pages", self.base_url);
        let properties = Self::properties_for_create(database, new);
        let mut body = serde_json::json!({
            "parent": { "database_id": database.database_id },
            "properties": properties,
        });
        if let Some(description) = &new.description {
            body["children"] = serde_json::json!([{
                "type": "paragraph",
                "paragraph": {
                    "rich_text": [{ "text": { "content": description } }]
                }
            }]);
        }

        let response = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(ProviderError::from)?;
        let status = response.status();
        match status {
            reqwest::StatusCode::OK | reqwest::StatusCode::CREATED => {
                response.json().await.map_err(ProviderError::from)
            }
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
            status if status.is_server_error() => Err(ProviderError::Network(format!(
                "notion server error ({status})"
            ))),
            status => {
                let message = response.text().await.unwrap_or_default();
                Err(ProviderError::ApiError {
                    status: status.as_u16(),
                    message,
                })
            }
        }
    }

    /// Resolves a shorthand/database route to a page ID by querying the
    /// database.
    async fn page_id_for_route(
        &self,
        route: &NotionRoute,
    ) -> Result<(Option<&NotionDatabaseConfig>, i64, String), ProviderError> {
        match route {
            NotionRoute::Database { name, unique_id } => {
                let database = self.databases.get(name).ok_or_else(|| {
                    ProviderError::NotFound(format!("no notion database named '{name}'"))
                })?;
                match self.query_page(database, *unique_id).await? {
                    Some(page) => Ok((Some(database), *unique_id, page.id)),
                    None => Err(ProviderError::NotFound(format!(
                        "{}-{}",
                        database.prefix.as_deref().unwrap_or(""),
                        unique_id
                    ))),
                }
            }
            NotionRoute::Page(page_id) => Ok((None, 0, page_id.clone())),
        }
    }
}

#[async_trait]
impl IssueProvider for NotionProvider {
    async fn fetch(&self, id: &str) -> Result<Issue, ProviderError> {
        let route = self.resolve(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a notion reference"))
        })?;
        match route {
            NotionRoute::Database { name, unique_id } => {
                let database = self.databases.get(&name).ok_or_else(|| {
                    ProviderError::NotFound(format!("no notion database named '{name}'"))
                })?;
                match self.query_page(database, unique_id).await? {
                    Some(page) => {
                        Ok(self.issue_from_page(Some(database), Some(unique_id), None, page))
                    }
                    None => Err(ProviderError::NotFound(format!(
                        "{}-{unique_id}",
                        database.prefix.as_deref().unwrap_or("")
                    ))),
                }
            }
            NotionRoute::Page(page_id) => {
                let page = self.get_page(&page_id).await?;
                Ok(self.issue_from_page(None, None, Some(format!("nt:{page_id}")), page))
            }
        }
    }

    /// Conditional fetch: sends `If-None-Match` / `If-Modified-Since` headers
    /// derived from the cached `etag`/`last_modified` so the tracker can
    /// answer `304 Not Modified` when the issue is unchanged
    /// (VAL-CROSS-043). A `304` yields [`FetchOutcome::NotModified`]; a `200`
    /// yields the fresh issue plus any new caching headers.
    async fn fetch_conditional(
        &self,
        id: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<FetchOutcome, ProviderError> {
        let route = self.resolve(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a notion reference"))
        })?;
        match route {
            NotionRoute::Database { name, unique_id } => {
                let database = self.databases.get(&name).ok_or_else(|| {
                    ProviderError::NotFound(format!("no notion database named '{name}'"))
                })?;
                match self
                    .query_page_conditional(database, unique_id, etag, last_modified)
                    .await?
                {
                    QueryResult::NotModified => Ok(FetchOutcome::NotModified),
                    QueryResult::Found {
                        page,
                        etag,
                        last_modified,
                    } => Ok(FetchOutcome::Updated {
                        issue: Box::new(self.issue_from_page(
                            Some(database),
                            Some(unique_id),
                            None,
                            page,
                        )),
                        etag,
                        last_modified,
                    }),
                    QueryResult::Missing => Err(ProviderError::NotFound(format!(
                        "{}-{unique_id}",
                        database.prefix.as_deref().unwrap_or("")
                    ))),
                }
            }
            // Direct page refs fall back to an unconditional GET (Notion's
            // page endpoint does not support conditional headers here).
            NotionRoute::Page(page_id) => {
                let page = self.get_page(&page_id).await?;
                Ok(FetchOutcome::Updated {
                    issue: Box::new(self.issue_from_page(
                        None,
                        None,
                        Some(format!("nt:{page_id}")),
                        page,
                    )),
                    etag: None,
                    last_modified: None,
                })
            }
        }
    }

    async fn create(&self, new: NewIssue) -> Result<Issue, ProviderError> {
        let database = self.database_for_create(&new)?;
        let page = self.create_page(database, &new).await?;
        // The created page's unique_id is assigned by Notion; read it back so
        // to_ref can format the shorthand identifier.
        let unique_id = Self::unique_id_of(database, &page);
        Ok(self.issue_from_page(Some(database), unique_id, None, page))
    }

    async fn update(&self, id: &str, patch: IssuePatch) -> Result<Issue, ProviderError> {
        let route = self.resolve(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a notion reference"))
        })?;
        let (database, _unique_id, page_id) = self.page_id_for_route(&route).await?;
        let properties = match database {
            Some(database) => Self::properties_for_update(database, &patch),
            None => {
                // For direct page refs with no database mapping, send prop.*
                // overrides only.
                let mut properties = serde_json::Map::new();
                for (key, value) in &patch.properties {
                    if let Some(property) = key.strip_prefix("prop.") {
                        properties.insert(
                            property.to_string(),
                            serde_json::json!({ "rich_text": [{ "text": { "content": value } }] }),
                        );
                    }
                }
                serde_json::Value::Object(properties)
            }
        };
        let page = self.patch_page(&page_id, properties).await?;
        Ok(self.issue_from_page(database, None, Some(id.to_string()), page))
    }

    async fn close(&self, id: &str, _reason: CloseReason) -> Result<Issue, ProviderError> {
        let route = self.resolve(id).ok_or_else(|| {
            ProviderError::NotFound(format!("reference '{id}' is not a notion reference"))
        })?;
        let (database, _unique_id, page_id) = self.page_id_for_route(&route).await?;
        let properties = match database {
            Some(database) => {
                let status_property = database.status_property.as_deref().ok_or_else(|| {
                    ProviderError::Unsupported(
                        "notion database has no status_property; cannot close".to_string(),
                    )
                })?;
                let done = database.done_statuses.first().cloned().ok_or_else(|| {
                    ProviderError::Unsupported(
                        "notion database has no done_statuses; cannot close".to_string(),
                    )
                })?;
                serde_json::json!({
                    status_property: { "status": { "name": done } }
                })
            }
            None => serde_json::Value::Object(serde_json::Map::new()),
        };
        let page = self.patch_page(&page_id, properties).await?;
        Ok(self.issue_from_page(database, None, Some(id.to_string()), page))
    }

    fn parse_ref(&self, s: &str) -> Option<String> {
        let s = s.trim();
        if let Some(page_id) = s.strip_prefix("nt:") {
            if !page_id.is_empty() {
                return Some(s.to_string());
            }
            return None;
        }
        let (prefix, number) = s.split_once('-')?;
        if prefix.is_empty() || number.is_empty() {
            return None;
        }
        if !number.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        if self.database_for_prefix(prefix).is_some() {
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
    use chrono::NaiveDate;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::{body_partial_json, header, method, path};

    fn tasks_database() -> NotionDatabaseConfig {
        NotionDatabaseConfig {
            database_id: "db-tasks".to_string(),
            prefix: Some("TASK".to_string()),
            id_property: "ID".to_string(),
            title_property: "Name".to_string(),
            status_property: Some("Status".to_string()),
            labels_property: Some("Labels".to_string()),
            assignee_property: Some("Assignee".to_string()),
            assignee_property_type: None,
            due_property: Some("Due".to_string()),
            priority_property: None,
            done_statuses: vec!["Done".to_string(), "Resolved".to_string()],
        }
    }

    fn bugs_database() -> NotionDatabaseConfig {
        NotionDatabaseConfig {
            database_id: "db-bugs".to_string(),
            prefix: Some("BUG".to_string()),
            id_property: "ID".to_string(),
            title_property: "Title".to_string(),
            status_property: Some("State".to_string()),
            labels_property: Some("Tags".to_string()),
            assignee_property: Some("Owner".to_string()),
            assignee_property_type: Some("rich_text".to_string()),
            due_property: None,
            priority_property: Some("Priority".to_string()),
            done_statuses: vec!["Fixed".to_string(), "Won't Fix".to_string()],
        }
    }

    fn multi_config_at(server: &MockServer) -> NotionConfig {
        let mut databases = BTreeMap::new();
        databases.insert("tasks".to_string(), tasks_database());
        databases.insert("bugs".to_string(), bugs_database());
        NotionConfig {
            databases,
            default_database: Some("tasks".to_string()),
            database_id: None,
            token: Some("nt-secret".to_string()),
            base_url: Some(format!("{}/v1", server.uri())),
        }
    }

    fn provider_at(server: &MockServer) -> NotionProvider {
        NotionProvider::new(&multi_config_at(server)).expect("provider builds")
    }

    fn page_json(unique_id: i64, prefix: &str, status: &str) -> serde_json::Value {
        serde_json::json!({
            "id": format!("page-{prefix}-{unique_id}"),
            "url": format!("https://notion.so/page-{prefix}-{unique_id}"),
            "properties": {
                "ID": { "unique_id": { "number": unique_id, "prefix": prefix } },
                "Name": { "title": [{ "plain_text": format!("{prefix} issue {unique_id}") }] },
                "Status": { "status": { "name": status } },
                "Labels": { "multi_select": [{ "name": "bug" }, { "name": "urgent" }] },
                "Assignee": { "people": [{ "id": "user-1", "name": "Alice" }] },
                "Due": { "date": { "start": "2025-12-31" } }
            }
        })
    }

    #[tokio::test]
    async fn requests_carry_bearer_token_and_notion_version() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/databases/db-tasks/query"))
            .and(header("Authorization", "Bearer nt-secret"))
            .and(header("Notion-Version", "2022-06-28"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "results": [page_json(17, "TASK", "In Progress")] }),
            ))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let issue = provider.fetch("TASK-17").await.unwrap();
        assert_eq!(issue.id, "page-TASK-17");
        assert_eq!(issue.identifier, "TASK-17");
        assert_eq!(issue.title, "TASK issue 17");
        assert_eq!(issue.state, IssueState::Open);
        assert_eq!(issue.labels, vec!["bug", "urgent"]);
        assert_eq!(issue.assignees, vec!["Alice"]);
        assert_eq!(
            issue.due,
            Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap())
        );
        assert_eq!(issue.url.as_deref(), Some("https://notion.so/page-TASK-17"));
    }

    #[tokio::test]
    async fn missing_token_is_unauthorized_before_network_access() {
        let server = MockServer::start().await;
        let mut databases = BTreeMap::new();
        databases.insert("tasks".to_string(), tasks_database());
        let config = NotionConfig {
            databases,
            default_database: Some("tasks".to_string()),
            database_id: None,
            token: None,
            base_url: Some(format!("{}/v1", server.uri())),
        };
        let saved_notion = std::env::var("NOTION_TOKEN").ok();
        let saved_override = std::env::var(crate::config::TOKEN_OVERRIDE_ENV).ok();
        unsafe {
            std::env::remove_var("NOTION_TOKEN");
            std::env::remove_var(crate::config::TOKEN_OVERRIDE_ENV);
        }
        let result = NotionProvider::new(&config);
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
            Ok(_) => panic!("expected Unauthorized when no token is available"),
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    fn offline_provider() -> NotionProvider {
        let mut databases = BTreeMap::new();
        databases.insert("tasks".to_string(), tasks_database());
        databases.insert("bugs".to_string(), bugs_database());
        let config = NotionConfig {
            databases,
            default_database: Some("tasks".to_string()),
            database_id: None,
            token: Some("nt-secret".to_string()),
            base_url: Some("http://127.0.0.1:1/v1".to_string()),
        };
        NotionProvider::new(&config).expect("provider builds")
    }

    #[test]
    fn parse_ref_accepts_configured_prefixes() {
        let provider = offline_provider();
        assert_eq!(provider.parse_ref("TASK-17"), Some("TASK-17".to_string()));
        assert_eq!(provider.parse_ref("BUG-4"), Some("BUG-4".to_string()));
        assert_eq!(provider.parse_ref("task-9"), Some("task-9".to_string()));
    }

    #[test]
    fn parse_ref_rejects_unknown_prefixes() {
        let provider = offline_provider();
        assert_eq!(provider.parse_ref("UNKNOWN-1"), None);
        assert_eq!(provider.parse_ref("TASK"), None);
        assert_eq!(provider.parse_ref("TASK-abc"), None);
    }

    #[test]
    fn parse_ref_accepts_nt_page_refs() {
        let provider = offline_provider();
        assert_eq!(
            provider.parse_ref("nt:abc-123"),
            Some("nt:abc-123".to_string())
        );
        assert_eq!(provider.parse_ref("nt:"), None);
    }

    #[test]
    fn to_ref_returns_the_issue_identifier() {
        let provider = offline_provider();
        let issue = Issue::new("page-id", "TASK-7");
        assert_eq!(provider.to_ref(&issue), "TASK-7");
    }

    #[tokio::test]
    async fn fetch_routes_to_the_correct_database() {
        let server = MockServer::start().await;
        // TASK queries db-tasks.
        Mock::given(method("POST"))
            .and(path("/v1/databases/db-tasks/query"))
            .and(body_partial_json(serde_json::json!({
                "filter": { "property": "ID", "unique_id": { "equals": 17 } }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [page_json(17, "TASK", "In Progress")]
            })))
            .mount(&server)
            .await;
        // BUG queries db-bugs.
        Mock::given(method("POST"))
            .and(path("/v1/databases/db-bugs/query"))
            .and(body_partial_json(serde_json::json!({
                "filter": { "property": "ID", "unique_id": { "equals": 4 } }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{
                    "id": "page-BUG-4",
                    "url": "https://notion.so/page-BUG-4",
                    "properties": {
                        "ID": { "unique_id": { "number": 4, "prefix": "BUG" } },
                        "Title": { "title": [{ "plain_text": "BUG issue 4" }] },
                        "State": { "status": { "name": "Fixed" } },
                        "Tags": { "multi_select": [{ "name": "crash" }] },
                        "Owner": { "rich_text": [{ "plain_text": "bob" }] }
                    }
                }]
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let task = provider.fetch("TASK-17").await.unwrap();
        assert_eq!(task.identifier, "TASK-17");
        let bug = provider.fetch("BUG-4").await.unwrap();
        assert_eq!(bug.identifier, "BUG-4");
        assert_eq!(bug.title, "BUG issue 4");
        assert_eq!(bug.state, IssueState::Done);
        assert_eq!(bug.assignees, vec!["bob"]);
    }

    #[tokio::test]
    async fn fetch_via_nt_page_ref_uses_get_page() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/pages/some-page-id"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "some-page-id",
                "url": "https://notion.so/some-page-id",
                "properties": {
                    "Name": { "title": [{ "plain_text": "Direct page" }] }
                }
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let issue = provider.fetch("nt:some-page-id").await.unwrap();
        assert_eq!(issue.id, "some-page-id");
        assert_eq!(issue.identifier, "nt:some-page-id");
        assert_eq!(issue.title, "Direct page");
        assert_eq!(issue.state, IssueState::Open);
    }

    #[tokio::test]
    async fn empty_results_map_to_not_found() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/databases/db-tasks/query"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "results": [] })),
            )
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("TASK-999").await.unwrap_err();
        assert!(matches!(error, ProviderError::NotFound(_)));
    }

    #[tokio::test]
    async fn page_get_404_maps_to_not_found() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/pages/missing"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("nt:missing").await.unwrap_err();
        assert!(matches!(error, ProviderError::NotFound(_)));
    }

    #[tokio::test]
    async fn create_maps_properties_and_parent() {
        let server = MockServer::start().await;
        let expected = serde_json::json!({
            "parent": { "database_id": "db-tasks" },
            "properties": {
                "Name": { "title": [{ "text": { "content": "New issue" } }] },
                "Labels": { "multi_select": [{ "name": "bug" }, { "name": "urgent" }] },
                "Assignee": { "people": [{ "id": "user-1" }] },
                "Due": { "date": { "start": "2025-12-31" } },
                "Status": { "status": { "name": "Todo" } },
                "Priority": { "rich_text": [{ "text": { "content": "high" } }] }
            }
        });
        Mock::given(method("POST"))
            .and(path("/v1/pages"))
            .and(body_partial_json(expected))
            .respond_with(ResponseTemplate::new(200).set_body_json(page_json(18, "TASK", "Todo")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let mut properties = BTreeMap::new();
        properties.insert("status".to_string(), "Todo".to_string());
        properties.insert("prop.Priority".to_string(), "high".to_string());
        let new = NewIssue {
            title: "New issue".to_string(),
            description: None,
            labels: vec!["bug".to_string(), "urgent".to_string()],
            assignee: Some("user-1".to_string()),
            due: Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap()),
            properties,
        };
        let created = provider.create(new).await.unwrap();
        assert_eq!(created.identifier, "TASK-18");
        assert_eq!(created.title, "TASK issue 18");
    }

    #[tokio::test]
    async fn create_with_rich_text_assignee_for_text_property() {
        let server = MockServer::start().await;
        let expected = serde_json::json!({
            "parent": { "database_id": "db-bugs" },
            "properties": {
                "Title": { "title": [{ "text": { "content": "Bug" } }] },
                "Owner": { "rich_text": [{ "text": { "content": "bob" } }] }
            }
        });
        Mock::given(method("POST"))
            .and(path("/v1/pages"))
            .and(body_partial_json(expected))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "page-BUG-1",
                "url": "https://notion.so/page-BUG-1",
                "properties": {
                    "ID": { "unique_id": { "number": 1, "prefix": "BUG" } },
                    "Title": { "title": [{ "plain_text": "Bug" }] },
                    "State": { "status": { "name": "Open" } },
                    "Owner": { "rich_text": [{ "plain_text": "bob" }] }
                }
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let mut properties = BTreeMap::new();
        properties.insert("db".to_string(), "bugs".to_string());
        let new = NewIssue {
            title: "Bug".to_string(),
            assignee: Some("bob".to_string()),
            properties,
            ..NewIssue::default()
        };
        let created = provider.create(new).await.unwrap();
        assert_eq!(created.identifier, "BUG-1");
    }

    #[tokio::test]
    async fn update_patches_only_requested_fields() {
        let server = MockServer::start().await;
        // First the query to resolve the page ID.
        Mock::given(method("POST"))
            .and(path("/v1/databases/db-tasks/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [page_json(17, "TASK", "In Progress")]
            })))
            .mount(&server)
            .await;
        // Then the PATCH.
        let expected = serde_json::json!({
            "properties": {
                "Name": { "title": [{ "text": { "content": "Updated" } }] },
                "Labels": { "multi_select": [{ "name": "new" }] },
                "Status": { "status": { "name": "Done" } }
            }
        });
        Mock::given(method("PATCH"))
            .and(path("/v1/pages/page-TASK-17"))
            .and(body_partial_json(expected))
            .respond_with(ResponseTemplate::new(200).set_body_json(page_json(17, "TASK", "Done")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let patch = IssuePatch {
            title: Some("Updated".to_string()),
            labels: Some(vec!["new".to_string()]),
            status: Some("Done".to_string()),
            ..IssuePatch::default()
        };
        let updated = provider.update("TASK-17", patch).await.unwrap();
        assert_eq!(updated.title, "TASK issue 17");
        assert_eq!(updated.state, IssueState::Done);
    }

    #[tokio::test]
    async fn update_clears_assignee_when_empty_string_is_requested() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/databases/db-tasks/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [page_json(17, "TASK", "In Progress")]
            })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/v1/pages/page-TASK-17"))
            .and(body_partial_json(serde_json::json!({
                "properties": { "Assignee": { "people": [] } }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(page_json(17, "TASK", "Done")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let patch = IssuePatch {
            assignee: Some(String::new()),
            ..IssuePatch::default()
        };
        let updated = provider.update("TASK-17", patch).await.unwrap();
        assert_eq!(updated.state, IssueState::Done);
    }

    #[tokio::test]
    async fn close_sets_status_to_done_status() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/databases/db-tasks/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [page_json(17, "TASK", "In Progress")]
            })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/v1/pages/page-TASK-17"))
            .and(body_partial_json(serde_json::json!({
                "properties": { "Status": { "status": { "name": "Done" } } }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(page_json(17, "TASK", "Done")))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let closed = provider
            .close("TASK-17", CloseReason::Completed)
            .await
            .unwrap();
        assert_eq!(closed.state, IssueState::Done);
    }

    #[tokio::test]
    async fn close_uses_each_database_done_status_and_property() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/databases/db-bugs/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{
                    "id": "page-BUG-4",
                    "url": "https://notion.so/page-BUG-4",
                    "properties": {
                        "ID": { "unique_id": { "number": 4, "prefix": "BUG" } },
                        "Title": { "title": [{ "plain_text": "BUG 4" }] },
                        "State": { "status": { "name": "Open" } }
                    }
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/v1/pages/page-BUG-4"))
            .and(body_partial_json(serde_json::json!({
                "properties": { "State": { "status": { "name": "Fixed" } } }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "page-BUG-4",
                "url": "https://notion.so/page-BUG-4",
                "properties": {
                    "ID": { "unique_id": { "number": 4, "prefix": "BUG" } },
                    "Title": { "title": [{ "plain_text": "BUG 4" }] },
                    "State": { "status": { "name": "Fixed" } }
                }
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let closed = provider
            .close("BUG-4", CloseReason::Completed)
            .await
            .unwrap();
        assert_eq!(closed.state, IssueState::Done);
    }

    #[tokio::test]
    async fn unauthorized_maps_to_unauthorized() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/databases/db-tasks/query"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "object": "error",
                "status": 401,
                "message": "Unauthorized API token"
            })))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("TASK-17").await.unwrap_err();
        assert!(matches!(error, ProviderError::Unauthorized));
    }

    #[tokio::test]
    async fn forbidden_maps_to_unauthorized() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/databases/db-tasks/query"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("TASK-17").await.unwrap_err();
        assert!(matches!(error, ProviderError::Unauthorized));
    }

    #[tokio::test]
    async fn rate_limited_maps_to_rate_limited_with_retry_after() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/databases/db-tasks/query"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "30")
                    .set_body_json(serde_json::json!({ "message": "rate limited" })),
            )
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("TASK-17").await.unwrap_err();
        match error {
            ProviderError::RateLimited { retry_after } => assert_eq!(retry_after, Some(30)),
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn server_error_maps_to_network() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/databases/db-tasks/query"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let provider = provider_at(&server);
        let error = provider.fetch("TASK-17").await.unwrap_err();
        assert!(matches!(error, ProviderError::Network(_)));
    }

    #[tokio::test]
    async fn transport_failure_maps_to_network() {
        let mut databases = BTreeMap::new();
        databases.insert("tasks".to_string(), tasks_database());
        let config = NotionConfig {
            databases,
            default_database: Some("tasks".to_string()),
            database_id: None,
            token: Some("nt-secret".to_string()),
            base_url: Some("http://127.0.0.1:1/v1".to_string()),
        };
        let provider = NotionProvider::new(&config).expect("provider builds");
        let error = provider.fetch("TASK-17").await.unwrap_err();
        assert!(matches!(error, ProviderError::Network(_)));
    }
}
