//! `.tudu.yaml` configuration parsing.
//!
//! Two equivalent spellings are accepted, matching `docs/PRD.md` and
//! `architecture.md` respectively:
//!
//! ```yaml
//! # shorthand: one top-level key per provider
//! notion:
//!   databases:
//!     tasks: { database_id: "aaa", prefix: TASK }
//!
//! # tagged map: any number of named providers with an explicit `type`
//! providers:
//!   notion:
//!     type: notion
//!     databases:
//!       tasks: { database_id: "aaa", prefix: TASK }
//! ```
//!
//! Shorthand keys are promoted into [`Config::providers`] during parsing, so
//! consumers only ever deal with the tagged form. When both spellings declare
//! the same provider kind, the explicit `providers` entry wins.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, TuduError};

/// Default configuration file name, looked up relative to the base path.
pub const DEFAULT_CONFIG_FILE: &str = ".tudu.yaml";

/// Environment variable used to inject a token in CI for any provider.
pub const TOKEN_OVERRIDE_ENV: &str = "TUDU_AUTH_TOKEN";

/// Implements string conversions (`FromStr`, `Display`, serde) for a
/// closed set of lowercase configuration keywords, accepting any casing.
macro_rules! impl_string_enum {
    ($name:ident, label = $label:literal, expected = $expected:literal, {
        $($variant:ident => $canonical:literal $(| $alias:literal)*),+ $(,)?
    }) => {
        impl $name {
            /// The canonical spelling used in `.tudu.yaml`.
            pub fn as_str(&self) -> &'static str {
                match self { $(Self::$variant => $canonical,)+ }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl std::str::FromStr for $name {
            type Err = TuduError;

            fn from_str(value: &str) -> Result<Self> {
                match value.trim().to_ascii_lowercase().as_str() {
                    $($canonical $(| $alias)* => Ok(Self::$variant),)+
                    _ => Err(TuduError::config_invalid(format!(
                        "unknown {} '{}'; expected one of {}",
                        $label,
                        value.trim(),
                        $expected
                    ))),
                }
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let raw = String::deserialize(deserializer)?;
                raw.parse().map_err(serde::de::Error::custom)
            }
        }

        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }
    };
}

/// What `tudu` does with the TODOs it finds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Report drift only; never write to files or the tracker.
    #[default]
    Validate,
    /// Reconcile TODOs with the tracker.
    Sync,
}

impl_string_enum!(Mode, label = "mode", expected = "'validate' or 'sync'", {
    Validate => "validate",
    Sync => "sync",
});

/// The issue tracker that unqualified (shorthand) references resolve to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueTracker {
    /// Notion databases.
    Notion,
    /// GitHub issues.
    Github,
    /// GitLab issues.
    Gitlab,
    /// Jira issues.
    Jira,
    /// Linear issues.
    Linear,
}

impl_string_enum!(
    IssueTracker,
    label = "issue_tracker",
    expected = "'notion', 'github', 'gitlab', 'jira', or 'linear'",
    {
        Notion => "notion",
        Github => "github",
        Gitlab => "gitlab",
        Jira => "jira",
        Linear => "linear",
    }
);

/// How CLI results are rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputFormat {
    /// Human-readable output.
    #[default]
    Standard,
    /// Machine-readable JSON, suitable for CI consumption.
    Json,
}

impl_string_enum!(
    OutputFormat,
    label = "output format",
    expected = "'standard' or 'json'",
    {
        Standard => "standard",
        Json => "json",
    }
);

/// Which side of a TODO/issue pair may be written to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncDirection {
    /// Code is the source of truth; only the tracker is written to.
    #[default]
    OneWay,
    /// Both the code comment and the tracker may be updated.
    Bidir,
}

impl_string_enum!(
    SyncDirection,
    label = "sync.default_direction",
    expected = "'one_way' or 'bidir'",
    {
        OneWay => "one_way" | "oneway",
        Bidir => "bidir" | "bidirectional",
    }
);

/// What to do with an issue whose TODO comment disappeared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CloseOnTodoDelete {
    /// Prompt before closing.
    #[default]
    Ask,
    /// Never close the issue.
    Never,
    /// Always close the issue.
    Always,
}

impl_string_enum!(
    CloseOnTodoDelete,
    label = "sync.close_on_todo_delete",
    expected = "'ask', 'never', or 'always'",
    {
        Ask => "ask",
        Never => "never",
        Always => "always",
    }
);

/// Where TODO text updates are taken from during a sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateFrom {
    /// Do not propagate text changes.
    #[default]
    None,
    /// Rewrite the code comment from the issue title.
    Issue,
    /// Update the issue title from the code comment.
    Comment,
}

impl_string_enum!(
    UpdateFrom,
    label = "sync.update_from",
    expected = "'none', 'issue', or 'comment'",
    {
        None => "none",
        Issue => "issue",
        Comment => "comment",
    }
);

/// What to do with a TODO whose issue was closed while the comment is still
/// in the code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClosedIssueAction {
    /// Insert a `closed` annotation into the TODO, leaving the line in place.
    #[default]
    Annotate,
    /// Remove the TODO line from the code.
    Remove,
}

impl_string_enum!(
    ClosedIssueAction,
    label = "sync.closed_issue_action",
    expected = "'annotate' or 'remove'",
    {
        Annotate => "annotate",
        Remove => "remove",
    }
);

/// How provider credentials are obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthType {
    /// No authentication (public trackers or offline use).
    None,
    /// API token from config, environment, or the token cache.
    #[default]
    ApiToken,
}

impl_string_enum!(
    AuthType,
    label = "auth.type",
    expected = "'none' or 'apitoken'",
    {
        None => "none",
        ApiToken => "apitoken" | "api_token" | "token",
    }
);

/// The kind of tracker a [`ProviderConfig`] describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProviderKind {
    /// Notion databases.
    Notion,
    /// GitHub issues.
    Github,
    /// GitLab issues.
    Gitlab,
    /// Jira issues.
    Jira,
    /// Linear issues.
    Linear,
}

impl_string_enum!(
    ProviderKind,
    label = "provider type",
    expected = "'notion', 'github', 'gitlab', 'jira', or 'linear'",
    {
        Notion => "notion",
        Github => "github",
        Gitlab => "gitlab",
        Jira => "jira",
        Linear => "linear",
    }
);

impl ProviderKind {
    /// The prefix used by qualified references, e.g. `gh:org/repo#12`.
    pub fn qualified_prefix(&self) -> &'static str {
        match self {
            Self::Notion => "nt",
            Self::Github => "gh",
            Self::Gitlab => "gl",
            Self::Jira => "jira",
            Self::Linear => "lin",
        }
    }

    /// Environment variables consulted for this provider's token, in order.
    pub fn token_env_vars(&self) -> &'static [&'static str] {
        match self {
            Self::Notion => &["NOTION_TOKEN"],
            Self::Github => &["GITHUB_TOKEN"],
            Self::Gitlab => &["GITLAB_TOKEN"],
            Self::Jira => &["JIRA_TOKEN", "JIRA_API_TOKEN"],
            Self::Linear => &["LINEAR_API_KEY"],
        }
    }

    /// The tracker this provider kind corresponds to.
    pub fn issue_tracker(&self) -> IssueTracker {
        match self {
            Self::Notion => IssueTracker::Notion,
            Self::Github => IssueTracker::Github,
            Self::Gitlab => IssueTracker::Gitlab,
            Self::Jira => IssueTracker::Jira,
            Self::Linear => IssueTracker::Linear,
        }
    }
}

/// File discovery settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScanConfig {
    /// Extra ignore globs, applied on top of `.gitignore` and `.tuduignore`.
    pub ignore: Vec<String>,
    /// Optional allowlist; when non-empty only matching files are scanned.
    pub include: Vec<String>,
    /// Whether marker and reference matching ignores case.
    pub match_case_insensitive: bool,
}

/// Reconciliation policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncConfig {
    /// Whether the tracker may write back into code comments.
    pub default_direction: SyncDirection,
    /// Whether tracked TODOs with no matching issue create one.
    pub create_on_missing: bool,
    /// What happens to an issue whose TODO was deleted.
    pub close_on_todo_delete: CloseOnTodoDelete,
    /// Where TODO text updates come from.
    pub update_from: UpdateFrom,
    /// What to do with a TODO whose issue is closed (annotate or remove).
    pub closed_issue_action: ClosedIssueAction,
    /// Directory that generated `.diff` patches are written to.
    pub patch_dir: PathBuf,
    /// Location of the incremental state file.
    pub state_file: PathBuf,
    /// Number of lines of context hashed on each side of a TODO anchor.
    pub anchor_context_lines: usize,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            default_direction: SyncDirection::default(),
            create_on_missing: false,
            close_on_todo_delete: CloseOnTodoDelete::default(),
            update_from: UpdateFrom::default(),
            closed_issue_action: ClosedIssueAction::default(),
            patch_dir: PathBuf::from(".tudu/patches"),
            state_file: PathBuf::from(".tudu/state.json"),
            anchor_context_lines: 3,
        }
    }
}

/// Credential settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthConfig {
    /// Authentication scheme.
    #[serde(rename = "type")]
    pub auth_type: AuthType,
    /// Path of the on-disk token cache.
    pub tokens_cache: PathBuf,
    /// Free-form provider options, e.g. `username` for Jira.
    pub options: BTreeMap<String, String>,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            auth_type: AuthType::default(),
            tokens_cache: PathBuf::from("~/.tudu/authtokens.yaml"),
            options: BTreeMap::new(),
        }
    }
}

/// Output settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputConfig {
    /// Rendering format.
    pub format: OutputFormat,
    /// Whether per-TODO details are printed.
    pub verbose: bool,
}

/// A single Notion database and its property mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotionDatabaseConfig {
    /// Notion database ID.
    pub database_id: String,
    /// Data source ID, for databases addressed through the `2025-09-03` API.
    ///
    /// A Notion database can hold several data sources, and the older
    /// `/v1/databases/{id}/query` endpoint cannot address one of them; setting
    /// this routes every request for this database through `/v1/data_sources`
    /// instead. Nothing else needs to change: the API version follows from
    /// this field being set, so the two can never disagree.
    #[serde(default)]
    pub data_source_id: Option<String>,
    /// Reference prefix routed to this database, e.g. `TASK` for `TASK-123`.
    #[serde(default)]
    pub prefix: Option<String>,
    /// Property holding the human-readable issue ID.
    #[serde(default = "default_id_property")]
    pub id_property: String,
    /// Type of the ID property: `"unique_id"` (the default) or `"number"`.
    #[serde(default = "default_id_property_type")]
    pub id_property_type: String,
    /// Property holding the issue title.
    #[serde(default = "default_title_property")]
    pub title_property: String,
    /// Property holding the issue status.
    #[serde(default)]
    pub status_property: Option<String>,
    /// Property holding labels/tags.
    #[serde(default)]
    pub labels_property: Option<String>,
    /// Property holding the assignee.
    #[serde(default)]
    pub assignee_property: Option<String>,
    /// How the assignee property is represented: `"people"` (a Notion People
    /// property, the default) or `"rich_text"` (a Text property holding a
    /// login/name string).
    #[serde(default)]
    pub assignee_property_type: Option<String>,
    /// Property holding the due date.
    #[serde(default)]
    pub due_property: Option<String>,
    /// Property holding the priority.
    #[serde(default)]
    pub priority_property: Option<String>,
    /// Text property recording where the TODO lives, as `path:line`. When the
    /// repository `origin` is configured the text links to the line.
    #[serde(default)]
    pub location_property: Option<String>,
    /// Status values that mean "this issue is finished".
    #[serde(default = "default_done_statuses")]
    pub done_statuses: Vec<String>,
}

fn default_id_property() -> String {
    "ID".to_string()
}

fn default_id_property_type() -> String {
    "unique_id".to_string()
}

fn default_title_property() -> String {
    "Name".to_string()
}

fn default_done_statuses() -> Vec<String> {
    vec!["Done".to_string()]
}

impl NotionDatabaseConfig {
    /// Whether `status` counts as a completed state for this database.
    pub fn is_done_status(&self, status: &str) -> bool {
        self.done_statuses
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(status))
    }

    /// Whether the assignee property is a Notion People property (`true`,
    /// the default) or a Text/rich_text property (`false`).
    ///
    /// `assignee_property_type` values `"rich_text"` or `"text"` select the
    /// text representation; any other value (including `None`) selects People.
    pub fn assignee_is_people(&self) -> bool {
        !matches!(
            self.assignee_property_type
                .as_deref()
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("rich_text") | Some("text")
        )
    }
}

/// Notion provider settings, supporting any number of databases.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotionConfig {
    /// Databases keyed by config name (e.g. `tasks`, `bugs`).
    pub databases: BTreeMap<String, NotionDatabaseConfig>,
    /// Database used by `tudu file` when `--db` is omitted.
    pub default_database: Option<String>,
    /// Legacy single-database form; folded into `databases` on load.
    pub database_id: Option<String>,
    /// Token from config; prefer `NOTION_TOKEN` in the environment.
    pub token: Option<String>,
    /// API base URL override (used by tests against a mock server).
    pub base_url: Option<String>,
}

/// Name used for the synthesized database of the legacy single-database form.
pub const DEFAULT_NOTION_DATABASE: &str = "default";

impl NotionConfig {
    /// The Notion API base URL.
    pub fn base_url(&self) -> &str {
        self.base_url
            .as_deref()
            .unwrap_or("https://api.notion.com/v1")
    }

    /// Folds the legacy `database_id` form into `databases`.
    fn normalize(&mut self) {
        if let Some(database_id) = self.database_id.clone()
            && self.databases.is_empty()
        {
            self.databases.insert(
                DEFAULT_NOTION_DATABASE.to_string(),
                NotionDatabaseConfig {
                    database_id,
                    data_source_id: None,
                    prefix: None,
                    id_property: default_id_property(),
                    id_property_type: default_id_property_type(),
                    title_property: default_title_property(),
                    status_property: None,
                    labels_property: None,
                    assignee_property: None,
                    assignee_property_type: None,
                    due_property: None,
                    priority_property: None,
                    location_property: None,
                    done_statuses: default_done_statuses(),
                },
            );
        }
    }

    /// Looks up the database registered for `prefix`, ignoring case.
    pub fn database_for_prefix(&self, prefix: &str) -> Option<(&str, &NotionDatabaseConfig)> {
        self.databases.iter().find_map(|(name, database)| {
            database
                .prefix
                .as_deref()
                .filter(|configured| configured.eq_ignore_ascii_case(prefix))
                .map(|_| (name.as_str(), database))
        })
    }

    /// Routes an issue reference such as `BUG-456` to its database.
    pub fn database_for_reference(&self, reference: &str) -> Option<(&str, &NotionDatabaseConfig)> {
        let prefix = reference.split('-').next()?;
        if prefix.is_empty() {
            return None;
        }
        self.database_for_prefix(prefix)
    }

    /// Resolves a database by explicit name, falling back to the default.
    ///
    /// With a single configured database and no `default_database`, that
    /// database is the default.
    pub fn resolve_database(&self, name: Option<&str>) -> Option<(&str, &NotionDatabaseConfig)> {
        let key = name.or(self.default_database.as_deref());
        match key {
            Some(key) => self
                .databases
                .get_key_value(key)
                .map(|(name, database)| (name.as_str(), database)),
            None if self.databases.len() == 1 => self
                .databases
                .iter()
                .next()
                .map(|(name, database)| (name.as_str(), database)),
            None => None,
        }
    }
}

/// GitHub provider settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubConfig {
    /// Repository owner (user or organization). Defaults to the owner in
    /// `origin` when omitted.
    #[serde(default)]
    pub owner: String,
    /// Repository name. Defaults to the repository in `origin` when omitted.
    #[serde(default)]
    pub repo: String,
    /// Token from config; prefer `GITHUB_TOKEN` in the environment.
    #[serde(default)]
    pub token: Option<String>,
    /// API base URL override (GitHub Enterprise or a mock server).
    #[serde(default)]
    pub base_url: Option<String>,
}

impl GithubConfig {
    /// The GitHub REST API base URL.
    pub fn base_url(&self) -> &str {
        self.base_url.as_deref().unwrap_or("https://api.github.com")
    }
}

/// GitLab provider settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitlabConfig {
    /// Numeric project ID or URL-encodable `group/project` path. Defaults to
    /// the project path in `origin` when omitted.
    #[serde(default)]
    pub project: String,
    /// Token from config; prefer `GITLAB_TOKEN` in the environment.
    #[serde(default)]
    pub token: Option<String>,
    /// API base URL override (self-managed GitLab or a mock server).
    #[serde(default)]
    pub base_url: Option<String>,
}

impl GitlabConfig {
    /// The GitLab REST API v4 base URL.
    pub fn base_url(&self) -> &str {
        self.base_url
            .as_deref()
            .unwrap_or("https://gitlab.com/api/v4")
    }
}

/// Jira provider settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraConfig {
    /// Jira site, e.g. `https://example.atlassian.net`.
    pub server: String,
    /// Project key, e.g. `PROJ`.
    pub project: String,
    /// Account email used for basic auth.
    #[serde(default, alias = "username")]
    pub email: Option<String>,
    /// Token from config; prefer `JIRA_API_TOKEN` in the environment.
    #[serde(default)]
    pub token: Option<String>,
    /// API base URL override (defaults to `<server>/rest/api/3`).
    #[serde(default)]
    pub base_url: Option<String>,
}

impl JiraConfig {
    /// The Jira REST API v3 base URL.
    pub fn base_url(&self) -> String {
        match &self.base_url {
            Some(base) => base.clone(),
            None => format!("{}/rest/api/3", self.server.trim_end_matches('/')),
        }
    }
}

/// Linear provider settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LinearConfig {
    /// Team key or ID used when creating issues.
    pub team: Option<String>,
    /// Token from config; prefer `LINEAR_API_KEY` in the environment.
    pub token: Option<String>,
    /// GraphQL endpoint override (used by tests against a mock server).
    pub base_url: Option<String>,
}

impl LinearConfig {
    /// The Linear GraphQL endpoint.
    pub fn base_url(&self) -> &str {
        self.base_url
            .as_deref()
            .unwrap_or("https://api.linear.app/graphql")
    }
}

/// A configured issue provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ProviderConfig {
    /// Notion databases.
    Notion(NotionConfig),
    /// GitHub issues.
    Github(GithubConfig),
    /// GitLab issues.
    Gitlab(GitlabConfig),
    /// Jira issues.
    Jira(JiraConfig),
    /// Linear issues.
    Linear(LinearConfig),
}

impl ProviderConfig {
    /// The kind of tracker this provider talks to.
    pub fn kind(&self) -> ProviderKind {
        match self {
            Self::Notion(_) => ProviderKind::Notion,
            Self::Github(_) => ProviderKind::Github,
            Self::Gitlab(_) => ProviderKind::Gitlab,
            Self::Jira(_) => ProviderKind::Jira,
            Self::Linear(_) => ProviderKind::Linear,
        }
    }

    /// The API token for this provider.
    ///
    /// Resolution order: the `token` field in `.tudu.yaml`, the
    /// provider-specific environment variables, then [`TOKEN_OVERRIDE_ENV`].
    pub fn token(&self) -> Option<String> {
        let configured = match self {
            Self::Notion(config) => config.token.as_deref(),
            Self::Github(config) => config.token.as_deref(),
            Self::Gitlab(config) => config.token.as_deref(),
            Self::Jira(config) => config.token.as_deref(),
            Self::Linear(config) => config.token.as_deref(),
        };
        resolve_token(configured, self.kind())
    }

    fn token_slot(&mut self) -> &mut Option<String> {
        match self {
            Self::Notion(config) => &mut config.token,
            Self::Github(config) => &mut config.token,
            Self::Gitlab(config) => &mut config.token,
            Self::Jira(config) => &mut config.token,
            Self::Linear(config) => &mut config.token,
        }
    }

    /// Validates provider-specific invariants.
    fn validate(&self, name: &str) -> Result<()> {
        match self {
            Self::Notion(config) => {
                if config.databases.is_empty() {
                    return Err(TuduError::config_invalid(format!(
                        "notion provider '{name}' needs a `database_id` or at least one entry under `databases`"
                    )));
                }
                if let Some(default) = &config.default_database
                    && !config.databases.contains_key(default)
                {
                    return Err(TuduError::config_invalid(format!(
                        "notion provider '{name}' sets default_database '{default}', which is not one of: {}",
                        join_keys(config.databases.keys())
                    )));
                }
                let mut seen: BTreeMap<String, &str> = BTreeMap::new();
                for (database_name, database) in &config.databases {
                    if database.database_id.trim().is_empty() {
                        return Err(TuduError::config_invalid(format!(
                            "notion database '{database_name}' is missing `database_id`"
                        )));
                    }
                    if let Some(prefix) = &database.prefix {
                        let key = prefix.to_ascii_uppercase();
                        if let Some(existing) = seen.insert(key.clone(), database_name) {
                            return Err(TuduError::config_invalid(format!(
                                "notion databases '{existing}' and '{database_name}' both use prefix '{key}'"
                            )));
                        }
                    }
                }
                validate_optional_url(name, "base_url", config.base_url.as_deref())
            }
            Self::Github(config) => {
                require_non_empty(name, "owner", &config.owner)?;
                require_non_empty(name, "repo", &config.repo)?;
                validate_optional_url(name, "base_url", config.base_url.as_deref())
            }
            Self::Gitlab(config) => {
                require_non_empty(name, "project", &config.project)?;
                validate_optional_url(name, "base_url", config.base_url.as_deref())
            }
            Self::Jira(config) => {
                require_non_empty(name, "server", &config.server)?;
                require_non_empty(name, "project", &config.project)?;
                if config.server.contains("://") {
                    validate_optional_url(name, "server", Some(&config.server))?;
                }
                validate_optional_url(name, "base_url", config.base_url.as_deref())
            }
            Self::Linear(config) => {
                validate_optional_url(name, "base_url", config.base_url.as_deref())
            }
        }
    }
}

/// Resolves a provider token from config, provider env vars, then the override.
///
/// The token cache is not consulted here; [`Config::fill_tokens_from_cache`]
/// copies cached tokens into the provider entries before providers are built.
pub fn resolve_token(configured: Option<&str>, kind: ProviderKind) -> Option<String> {
    crate::providers::tokens::resolve_token(configured, kind, None, "")
}

fn join_keys<'a>(keys: impl Iterator<Item = &'a String>) -> String {
    keys.map(|key| format!("'{key}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn require_non_empty(provider: &str, field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(TuduError::config_invalid(format!(
            "provider '{provider}' is missing a value for `{field}`"
        )));
    }
    Ok(())
}

fn validate_optional_url(provider: &str, field: &str, value: Option<&str>) -> Result<()> {
    let Some(value) = value else {
        return Ok(());
    };
    url::Url::parse(value).map_err(|err| {
        TuduError::config_invalid(format!(
            "provider '{provider}' has an invalid `{field}` '{value}': {err}"
        ))
    })?;
    Ok(())
}

/// A parsed `.tudu.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Config {
    /// Repository origin, e.g. `github.com/org/repo`. When `.tudu.yaml`
    /// omits it, [`Config::load`] derives it from the `origin` git remote.
    pub origin: Option<String>,
    /// Tracker used for shorthand references such as `TASK-123`.
    pub issue_tracker: Option<IssueTracker>,
    /// Whether `tudu` validates only or reconciles.
    pub mode: Mode,
    /// File discovery settings.
    pub scan: ScanConfig,
    /// Configured providers, keyed by config name.
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Reconciliation policy.
    pub sync: SyncConfig,
    /// Credential settings.
    pub auth: AuthConfig,
    /// Output settings.
    pub output: OutputConfig,
}

/// Wire format of `.tudu.yaml`, before shorthand keys are promoted.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawConfig {
    origin: Option<String>,
    issue_tracker: Option<IssueTracker>,
    mode: Mode,
    scan: ScanConfig,
    providers: BTreeMap<String, ProviderConfig>,
    notion: Option<NotionConfig>,
    github: Option<GithubConfig>,
    gitlab: Option<GitlabConfig>,
    jira: Option<JiraConfig>,
    linear: Option<LinearConfig>,
    sync: SyncConfig,
    auth: AuthConfig,
    output: OutputConfig,
}

impl Config {
    /// Loads configuration, preferring an explicitly requested file.
    ///
    /// An explicit path must exist. Without one, `<basepath>/.tudu.yaml` is used
    /// when present and defaults are returned otherwise. Either way, a missing
    /// `origin` is derived from the `origin` git remote of `basepath`.
    pub fn load(explicit: Option<&Path>, basepath: &Path) -> Result<Self> {
        let detect_origin = || crate::origin::detect(basepath);
        match explicit {
            Some(path) => {
                if !path.is_file() {
                    return Err(TuduError::ConfigNotFound {
                        path: path.to_path_buf(),
                    });
                }
                Self::read(path, detect_origin)
            }
            None => {
                let candidate = basepath.join(DEFAULT_CONFIG_FILE);
                if candidate.is_file() {
                    Self::read(&candidate, detect_origin)
                } else {
                    tracing::debug!(
                        path = %candidate.display(),
                        "no configuration file found; using defaults"
                    );
                    Ok(Self {
                        origin: detect_origin(),
                        ..Self::default()
                    })
                }
            }
        }
    }

    /// Reads and parses a configuration file.
    pub fn from_file(path: &Path) -> Result<Self> {
        Self::read(path, || None)
    }

    /// Parses configuration from YAML, attributing errors to `path`.
    pub fn from_yaml(yaml: &str, path: &Path) -> Result<Self> {
        Self::parse(yaml, path, || None)
    }

    fn read(path: &Path, fallback_origin: impl FnOnce() -> Option<String>) -> Result<Self> {
        let contents = fs::read_to_string(path).map_err(|err| TuduError::read_file(path, err))?;
        Self::parse(&contents, path, fallback_origin)
    }

    /// Parses YAML, fills a missing `origin` from `fallback_origin`, derives
    /// provider defaults from the origin, and validates the result.
    fn parse(
        yaml: &str,
        path: &Path,
        fallback_origin: impl FnOnce() -> Option<String>,
    ) -> Result<Self> {
        let raw: RawConfig = if yaml_is_blank(yaml) {
            RawConfig::default()
        } else {
            serde_yaml::from_str(yaml).map_err(|source| TuduError::ConfigParse {
                path: path.to_path_buf(),
                source,
            })?
        };

        let mut config = Self::from_raw(raw);
        if config.origin.is_none() {
            config.origin = fallback_origin();
        }
        config.apply_origin_defaults();
        config.validate()?;
        Ok(config)
    }

    /// Fills GitHub `owner`/`repo` and GitLab `project` from `origin` when the
    /// provider entry leaves them empty.
    fn apply_origin_defaults(&mut self) {
        let Some((_, path)) = self.origin.as_deref().and_then(crate::origin::split) else {
            return;
        };
        let path = path.to_string();
        for provider in self.providers.values_mut() {
            match provider {
                ProviderConfig::Github(github)
                    if github.owner.is_empty() && github.repo.is_empty() =>
                {
                    if let Some((owner, repo)) = path.split_once('/')
                        && !repo.contains('/')
                    {
                        github.owner = owner.to_string();
                        github.repo = repo.to_string();
                    }
                }
                ProviderConfig::Gitlab(gitlab) if gitlab.project.is_empty() => {
                    gitlab.project = path.clone();
                }
                _ => {}
            }
        }
    }

    /// Copies tokens from the on-disk cache into provider entries that would
    /// otherwise have none.
    ///
    /// The cache is the last resort: a `token` in `.tudu.yaml`, a provider
    /// environment variable, or [`TOKEN_OVERRIDE_ENV`] all win over it. Cache
    /// slots are keyed by the provider's name in `.tudu.yaml`.
    pub fn fill_tokens_from_cache(&mut self, cache: &crate::providers::TokenCache) {
        for (name, provider) in &mut self.providers {
            if provider.token().is_some() {
                continue;
            }
            if let Some(token) = cache.get(name).filter(|token| !token.is_empty()) {
                *provider.token_slot() = Some(token.to_string());
            }
        }
    }

    /// The tracker kind that owns `#1234` shorthand references.
    ///
    /// `issue_tracker` wins when it names GitHub or GitLab; otherwise the
    /// origin host decides (`github.*` or `gitlab.*`).
    pub fn hash_shorthand_kind(&self) -> Option<ProviderKind> {
        match self.issue_tracker {
            Some(IssueTracker::Github) => return Some(ProviderKind::Github),
            Some(IssueTracker::Gitlab) => return Some(ProviderKind::Gitlab),
            _ => {}
        }
        let (host, _) = self.origin.as_deref().and_then(crate::origin::split)?;
        let host = host.to_ascii_lowercase();
        if host.contains("github") {
            Some(ProviderKind::Github)
        } else if host.contains("gitlab") {
            Some(ProviderKind::Gitlab)
        } else {
            None
        }
    }

    /// Parses configuration from a YAML string with no backing file.
    pub fn from_yaml_str(yaml: &str) -> Result<Self> {
        Self::from_yaml(yaml, Path::new("<inline>"))
    }

    fn from_raw(raw: RawConfig) -> Self {
        let RawConfig {
            origin,
            issue_tracker,
            mode,
            scan,
            mut providers,
            notion,
            github,
            gitlab,
            jira,
            linear,
            sync,
            auth,
            output,
        } = raw;

        let shorthands = [
            notion.map(ProviderConfig::Notion),
            github.map(ProviderConfig::Github),
            gitlab.map(ProviderConfig::Gitlab),
            jira.map(ProviderConfig::Jira),
            linear.map(ProviderConfig::Linear),
        ];
        for provider in shorthands.into_iter().flatten() {
            let kind = provider.kind();
            let already_declared = providers.values().any(|existing| existing.kind() == kind);
            if already_declared {
                tracing::debug!(
                    provider = kind.as_str(),
                    "ignoring top-level shorthand; `providers` entry takes precedence"
                );
                continue;
            }
            providers.insert(kind.as_str().to_string(), provider);
        }

        for provider in providers.values_mut() {
            if let ProviderConfig::Notion(notion) = provider {
                notion.normalize();
            }
        }

        Self {
            origin,
            issue_tracker,
            mode,
            scan,
            providers,
            sync,
            auth,
            output,
        }
    }

    /// Checks values that serde cannot validate on its own.
    pub fn validate(&self) -> Result<()> {
        for pattern in self.scan.ignore.iter().chain(self.scan.include.iter()) {
            validate_glob(pattern)?;
        }
        for (name, provider) in &self.providers {
            provider.validate(name)?;
        }
        Ok(())
    }

    /// The provider registered under `name`.
    pub fn provider(&self, name: &str) -> Option<&ProviderConfig> {
        self.providers.get(name)
    }

    /// The first provider of the given kind.
    pub fn provider_of_kind(&self, kind: ProviderKind) -> Option<&ProviderConfig> {
        self.providers
            .values()
            .find(|provider| provider.kind() == kind)
    }

    /// The Notion provider settings, if a Notion provider is configured.
    pub fn notion(&self) -> Option<&NotionConfig> {
        match self.provider_of_kind(ProviderKind::Notion) {
            Some(ProviderConfig::Notion(config)) => Some(config),
            _ => None,
        }
    }

    /// The GitHub provider settings, if a GitHub provider is configured.
    pub fn github(&self) -> Option<&GithubConfig> {
        match self.provider_of_kind(ProviderKind::Github) {
            Some(ProviderConfig::Github(config)) => Some(config),
            _ => None,
        }
    }

    /// The GitLab provider settings, if a GitLab provider is configured.
    pub fn gitlab(&self) -> Option<&GitlabConfig> {
        match self.provider_of_kind(ProviderKind::Gitlab) {
            Some(ProviderConfig::Gitlab(config)) => Some(config),
            _ => None,
        }
    }

    /// The Jira provider settings, if a Jira provider is configured.
    pub fn jira(&self) -> Option<&JiraConfig> {
        match self.provider_of_kind(ProviderKind::Jira) {
            Some(ProviderConfig::Jira(config)) => Some(config),
            _ => None,
        }
    }

    /// The Linear provider settings, if a Linear provider is configured.
    pub fn linear(&self) -> Option<&LinearConfig> {
        match self.provider_of_kind(ProviderKind::Linear) {
            Some(ProviderConfig::Linear(config)) => Some(config),
            _ => None,
        }
    }
}

/// Treats an empty or comment-only document as an empty mapping.
fn yaml_is_blank(yaml: &str) -> bool {
    yaml.lines()
        .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
}

fn validate_glob(pattern: &str) -> Result<()> {
    ignore::overrides::OverrideBuilder::new(".")
        .add(pattern)
        .map_err(|err| {
            TuduError::config_invalid(format!("invalid scan pattern '{pattern}': {err}"))
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_are_matched_case_insensitively() {
        assert_eq!("SYNC".parse::<Mode>().unwrap(), Mode::Sync);
        assert_eq!(
            "Notion".parse::<IssueTracker>().unwrap(),
            IssueTracker::Notion
        );
        assert_eq!("JSON".parse::<OutputFormat>().unwrap(), OutputFormat::Json);
        assert_eq!(
            "One_Way".parse::<SyncDirection>().unwrap(),
            SyncDirection::OneWay
        );
        assert_eq!(
            "ALWAYS".parse::<CloseOnTodoDelete>().unwrap(),
            CloseOnTodoDelete::Always
        );
        assert_eq!("Issue".parse::<UpdateFrom>().unwrap(), UpdateFrom::Issue);
        assert_eq!("APIToken".parse::<AuthType>().unwrap(), AuthType::ApiToken);
    }

    #[test]
    fn unknown_keyword_names_the_supported_values() {
        let err = "weekly".parse::<Mode>().unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid configuration: unknown mode 'weekly'; expected one of 'validate' or 'sync'"
        );
    }

    #[test]
    fn provider_kinds_expose_reference_prefixes() {
        assert_eq!(ProviderKind::Github.qualified_prefix(), "gh");
        assert_eq!(ProviderKind::Gitlab.qualified_prefix(), "gl");
        assert_eq!(ProviderKind::Notion.qualified_prefix(), "nt");
        assert_eq!(ProviderKind::Jira.qualified_prefix(), "jira");
        assert_eq!(ProviderKind::Linear.qualified_prefix(), "lin");
        assert_eq!(ProviderKind::Linear.issue_tracker(), IssueTracker::Linear);
    }

    #[test]
    fn done_statuses_are_compared_case_insensitively() {
        let config = Config::from_yaml_str(
            "notion:\n  databases:\n    tasks:\n      database_id: aaa\n      done_statuses: [\"Won't Fix\"]\n",
        )
        .unwrap();
        let (_, database) = config.notion().unwrap().resolve_database(None).unwrap();
        assert!(database.is_done_status("won't fix"));
        assert!(!database.is_done_status("Done"));
    }

    #[test]
    fn jira_base_url_defaults_to_the_v3_rest_path() {
        let config = Config::from_yaml_str(
            "jira:\n  server: https://example.atlassian.net/\n  project: P\n",
        )
        .unwrap();
        assert_eq!(
            config.jira().unwrap().base_url(),
            "https://example.atlassian.net/rest/api/3"
        );
    }

    #[test]
    fn github_owner_and_repo_default_from_origin() {
        let config =
            Config::from_yaml_str("origin: github.com/acme/widgets\ngithub: {}\n").unwrap();
        let github = config.github().unwrap();
        assert_eq!(
            (github.owner.as_str(), github.repo.as_str()),
            ("acme", "widgets")
        );
    }

    #[test]
    fn explicit_github_owner_and_repo_win_over_origin() {
        let config = Config::from_yaml_str(
            "origin: github.com/acme/widgets\ngithub:\n  owner: other\n  repo: thing\n",
        )
        .unwrap();
        let github = config.github().unwrap();
        assert_eq!(
            (github.owner.as_str(), github.repo.as_str()),
            ("other", "thing")
        );
    }

    #[test]
    fn gitlab_project_defaults_from_nested_origin_path() {
        let config =
            Config::from_yaml_str("origin: gitlab.com/group/sub/proj\ngitlab: {}\n").unwrap();
        assert_eq!(config.gitlab().unwrap().project, "group/sub/proj");
    }

    #[test]
    fn github_without_owner_or_origin_is_rejected() {
        let err = Config::from_yaml_str("github: {}\n").unwrap_err();
        assert!(err.to_string().contains("owner"), "{err}");
    }

    #[test]
    fn issue_tracker_decides_hash_shorthand_kind() {
        let config =
            Config::from_yaml_str("origin: github.com/acme/widgets\nissue_tracker: gitlab\n")
                .unwrap();
        assert_eq!(config.hash_shorthand_kind(), Some(ProviderKind::Gitlab));
    }

    #[test]
    fn origin_host_decides_hash_shorthand_kind_without_issue_tracker() {
        let config = Config::from_yaml_str("origin: gitlab.example.com/group/proj\n").unwrap();
        assert_eq!(config.hash_shorthand_kind(), Some(ProviderKind::Gitlab));
    }

    #[test]
    fn unknown_origin_host_leaves_hash_shorthand_kind_unset() {
        let config = Config::from_yaml_str("origin: git.example.com/acme/widgets\n").unwrap();
        assert_eq!(config.hash_shorthand_kind(), None);
    }

    #[test]
    fn cached_token_fills_a_provider_without_one() {
        let mut config = Config::from_yaml_str("linear:\n  team: ENG\n").unwrap();
        let mut cache = crate::providers::TokenCache::default();
        cache.set("linear", "cached-key");

        config.fill_tokens_from_cache(&cache);

        assert_eq!(
            config.linear().unwrap().token.as_deref(),
            Some("cached-key")
        );
    }

    #[test]
    fn configured_token_wins_over_the_cache() {
        let mut config =
            Config::from_yaml_str("linear:\n  team: ENG\n  token: from-config\n").unwrap();
        let mut cache = crate::providers::TokenCache::default();
        cache.set("linear", "cached-key");

        config.fill_tokens_from_cache(&cache);

        assert_eq!(
            config.linear().unwrap().token.as_deref(),
            Some("from-config")
        );
    }

    #[test]
    fn serialized_config_round_trips_through_json() {
        let config = Config::from_yaml_str("mode: sync\noutput:\n  format: json\n").unwrap();
        let json = serde_json::to_value(&config).unwrap();
        assert_eq!(json["mode"], "sync");
        assert_eq!(json["output"]["format"], "json");
    }
}
