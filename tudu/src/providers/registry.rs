//! Provider selection and reference routing.
//!
//! [`ProviderRegistry`] holds the instantiated providers for a configuration
//! and routes a TODO reference to the provider that owns it:
//!
//! - **Qualified references** (`gh:`, `gl:`, `jira:`, `nt:`, `lin:`) go to the
//!   provider of the matching kind, regardless of how it was named in
//!   `.tudu.yaml`.
//! - **Shorthand references** (`TASK-123`, `BUG-456`) go to the provider whose
//!   configured prefix matches the part before the dash. Notion databases are
//!   the primary source of these prefixes.
//! - **Hash shorthand** (`#1234`) goes to the provider kind set with
//!   [`ProviderRegistry::with_hash_shorthand_kind`] (derived from
//!   `issue_tracker` or the origin host), or else the first GitHub/GitLab
//!   provider.
//!
//! The registry is built from a [`crate::config::Config`], but tests can also
//! assemble one from a list of [`ProviderEntry`] values to inject
//! [`super::mock::MockProvider`]s without touching the network.

use std::sync::Arc;

use crate::config::{Config, IssueTracker, ProviderConfig, ProviderKind};

use super::{IssueProvider, ProviderError, mock::MockProvider};

/// A registered provider and the metadata routing needs.
#[derive(Clone)]
pub struct ProviderEntry {
    /// The name the provider was declared under in `.tudu.yaml`.
    pub name: String,
    /// The tracker kind.
    pub kind: ProviderKind,
    /// The provider itself.
    pub provider: Arc<dyn IssueProvider>,
    /// Shorthand prefixes this provider answers to (e.g. `TASK`, `BUG`).
    pub prefixes: Vec<String>,
}

impl std::fmt::Debug for ProviderEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderEntry")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("prefixes", &self.prefixes)
            .finish_non_exhaustive()
    }
}

impl ProviderEntry {
    /// Builds an entry with no shorthand prefixes.
    pub fn new(
        name: impl Into<String>,
        kind: ProviderKind,
        provider: Arc<dyn IssueProvider>,
    ) -> Self {
        Self {
            name: name.into(),
            kind,
            provider,
            prefixes: Vec::new(),
        }
    }

    /// Adds a shorthand prefix the provider should answer to.
    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefixes.push(prefix.into());
        self
    }

    /// Whether `reference` (a shorthand form like `TASK-123`) belongs to this
    /// provider by prefix match.
    pub fn matches_prefix(&self, reference: &str) -> bool {
        let Some(prefix) = reference.split('-').next() else {
            return false;
        };
        if prefix.is_empty() {
            return false;
        }
        self.prefixes
            .iter()
            .any(|configured| configured.eq_ignore_ascii_case(prefix))
    }
}

/// The outcome of routing a reference to a provider.
#[derive(Clone)]
pub enum Route {
    /// The reference was routed to a specific provider entry.
    Hit(ProviderEntry),
    /// The reference is qualified but no provider of that kind is configured.
    MissingProvider(ProviderKind),
    /// The reference is a shorthand that no configured prefix matches.
    UnknownPrefix(String),
    /// The reference could not be classified (empty, malformed, or untracked).
    Unroutable,
}

impl std::fmt::Debug for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hit(entry) => f
                .debug_tuple("Hit")
                .field(&entry.name)
                .field(&entry.kind)
                .finish(),
            Self::MissingProvider(kind) => f.debug_tuple("MissingProvider").field(kind).finish(),
            Self::UnknownPrefix(prefix) => f.debug_tuple("UnknownPrefix").field(prefix).finish(),
            Self::Unroutable => f.write_str("Unroutable"),
        }
    }
}

impl PartialEq for Route {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Hit(a), Self::Hit(b)) => a.name == b.name && a.kind == b.kind,
            (Self::MissingProvider(a), Self::MissingProvider(b)) => a == b,
            (Self::UnknownPrefix(a), Self::UnknownPrefix(b)) => a == b,
            (Self::Unroutable, Self::Unroutable) => true,
            _ => false,
        }
    }
}

/// The collection of providers for a configuration, with routing logic.
#[derive(Clone, Default)]
pub struct ProviderRegistry {
    entries: Vec<ProviderEntry>,
    hash_shorthand_kind: Option<ProviderKind>,
}

impl ProviderRegistry {
    /// Builds an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a registry from an explicit list of entries (for tests).
    pub fn from_entries(entries: Vec<ProviderEntry>) -> Self {
        Self {
            entries,
            hash_shorthand_kind: None,
        }
    }

    /// Sets which provider kind owns `#1234` shorthand references. `None`
    /// keeps the default: the first GitHub or GitLab provider.
    pub fn with_hash_shorthand_kind(mut self, kind: Option<ProviderKind>) -> Self {
        self.hash_shorthand_kind = kind;
        self
    }

    /// Adds an entry to the registry.
    pub fn push(&mut self, entry: ProviderEntry) {
        self.entries.push(entry);
    }

    /// All registered entries.
    pub fn entries(&self) -> &[ProviderEntry] {
        &self.entries
    }

    /// The number of registered providers.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the registry has no providers.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The first entry of the given kind, if any.
    pub fn of_kind(&self, kind: ProviderKind) -> Option<&ProviderEntry> {
        self.entries.iter().find(|entry| entry.kind == kind)
    }

    /// The entry registered under `name`, if any.
    pub fn named(&self, name: &str) -> Option<&ProviderEntry> {
        self.entries.iter().find(|entry| entry.name == name)
    }

    /// Routes `reference` to the provider that should own it.
    ///
    /// See the module docs for the routing rules. Returns [`Route::Unroutable`]
    /// for empty or unclassifiable references.
    pub fn route(&self, reference: &str) -> Route {
        let reference = reference.trim();
        if reference.is_empty() {
            return Route::Unroutable;
        }

        if let Some((prefix, rest)) = split_qualified(reference) {
            let kind = match prefix {
                "gh" => ProviderKind::Github,
                "gl" => ProviderKind::Gitlab,
                "jira" => ProviderKind::Jira,
                "nt" => ProviderKind::Notion,
                "lin" => ProviderKind::Linear,
                _ => return Route::Unroutable,
            };
            return self.route_qualified(kind, rest);
        }

        // Hash shorthand `#1234` — route to the configured issue tracker, or
        // the first GitHub/GitLab provider.
        if reference.starts_with('#') {
            return self.route_hash_shorthand();
        }

        // Shorthand `TASK-123` — match against configured prefixes.
        if is_shorthand(reference) {
            return self.route_shorthand(reference);
        }

        Route::Unroutable
    }

    fn route_qualified(&self, kind: ProviderKind, _rest: &str) -> Route {
        match self.of_kind(kind) {
            Some(entry) => Route::Hit(entry.clone()),
            None => Route::MissingProvider(kind),
        }
    }

    fn route_shorthand(&self, reference: &str) -> Route {
        for entry in &self.entries {
            if entry.matches_prefix(reference) {
                return Route::Hit(entry.clone());
            }
        }
        let prefix = reference.split('-').next().unwrap_or("").to_string();
        Route::UnknownPrefix(prefix)
    }

    fn route_hash_shorthand(&self) -> Route {
        if let Some(kind) = self.hash_shorthand_kind {
            return match self.of_kind(kind) {
                Some(entry) => Route::Hit(entry.clone()),
                None => Route::MissingProvider(kind),
            };
        }
        if let Some(entry) = self
            .entries
            .iter()
            .find(|entry| matches!(entry.kind, ProviderKind::Github | ProviderKind::Gitlab))
        {
            return Route::Hit(entry.clone());
        }
        Route::Unroutable
    }

    /// Fetches the issue behind `reference`, routing it first.
    ///
    /// Convenience method for the scan command's validation path: it routes
    /// the reference, calls `fetch` on the chosen provider, and returns the
    /// issue. Returns the routing failure as an error when no provider owns
    /// the reference.
    pub async fn fetch(
        &self,
        reference: &str,
    ) -> Result<(ProviderEntry, super::Issue), ProviderError> {
        match self.route(reference) {
            Route::Hit(entry) => {
                let issue = entry.provider.fetch(reference).await?;
                Ok((entry, issue))
            }
            Route::MissingProvider(kind) => Err(ProviderError::NotFound(format!(
                "no {kind} provider configured for '{reference}'"
            ))),
            Route::UnknownPrefix(prefix) => Err(ProviderError::NotFound(format!(
                "no provider matches the '{prefix}' prefix"
            ))),
            Route::Unroutable => Err(ProviderError::Parse(format!(
                "cannot route reference '{reference}'"
            ))),
        }
    }
}

/// Splits a qualified reference `prefix:rest` into its parts, when it is one.
///
/// Returns `None` for shorthand references (no colon) and for references whose
/// prefix is not one of the recognized provider prefixes.
fn split_qualified(reference: &str) -> Option<(&str, &str)> {
    let (prefix, rest) = reference.split_once(':')?;
    let prefix = prefix.trim();
    match prefix.to_ascii_lowercase().as_str() {
        "gh" | "gl" | "jira" | "nt" | "lin" => Some((prefix, rest)),
        _ => None,
    }
}

/// Whether `reference` looks like a shorthand `PREFIX-123`.
fn is_shorthand(reference: &str) -> bool {
    if reference.contains(':') {
        return false;
    }
    let Some((prefix, number)) = reference.split_once('-') else {
        return false;
    };
    !prefix.is_empty()
        && prefix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit())
}

/// Builds the list of shorthand prefixes a provider entry should answer to.
///
/// Notion providers contribute every database prefix; other providers have no
/// shorthand prefixes (their references are qualified or hash-based).
pub fn prefixes_for(config: &ProviderConfig) -> Vec<String> {
    match config {
        ProviderConfig::Notion(notion) => notion
            .databases
            .values()
            .filter_map(|database| database.prefix.clone())
            .collect(),
        _ => Vec::new(),
    }
}

/// Builds a registry of mock providers from a configuration, for tests that
/// need routing but no network.
///
/// Each configured provider becomes a [`MockProvider`] with no issues and the
/// configured prefixes. This is the shape the scan command's validation path
/// uses when only routing matters.
pub fn mock_registry_from_config(config: &Config) -> ProviderRegistry {
    let mut entries = Vec::new();
    for (name, provider_config) in &config.providers {
        let kind = provider_config.kind();
        let mock = Arc::new(MockProvider::new(name.clone())) as Arc<dyn IssueProvider>;
        let mut entry = ProviderEntry::new(name.clone(), kind, mock);
        for prefix in prefixes_for(provider_config) {
            entry = entry.with_prefix(prefix);
        }
        entries.push(entry);
    }
    ProviderRegistry::from_entries(entries).with_hash_shorthand_kind(config.hash_shorthand_kind())
}

/// Maps a configured [`IssueTracker`] to its [`ProviderKind`].
pub fn kind_for_tracker(tracker: IssueTracker) -> ProviderKind {
    match tracker {
        IssueTracker::Notion => ProviderKind::Notion,
        IssueTracker::Github => ProviderKind::Github,
        IssueTracker::Gitlab => ProviderKind::Gitlab,
        IssueTracker::Jira => ProviderKind::Jira,
        IssueTracker::Linear => ProviderKind::Linear,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::mock::MockProvider;

    fn mock_entry(name: &str, kind: ProviderKind, prefixes: &[&str]) -> ProviderEntry {
        let provider = Arc::new(MockProvider::new(name)) as Arc<dyn IssueProvider>;
        let mut entry = ProviderEntry::new(name, kind, provider);
        for prefix in prefixes {
            entry = entry.with_prefix(*prefix);
        }
        entry
    }

    fn registry(entries: &[ProviderEntry]) -> ProviderRegistry {
        ProviderRegistry::from_entries(entries.to_vec())
    }

    #[test]
    fn qualified_refs_route_to_the_matching_kind() {
        let entries = vec![
            mock_entry("my-gh", ProviderKind::Github, &[]),
            mock_entry("my-gl", ProviderKind::Gitlab, &[]),
            mock_entry("my-jira", ProviderKind::Jira, &[]),
            mock_entry("my-nt", ProviderKind::Notion, &["TASK"]),
            mock_entry("my-lin", ProviderKind::Linear, &[]),
        ];
        let registry = registry(&entries);

        assert!(matches!(
            registry.route("gh:acme/app#42"),
            Route::Hit(entry) if entry.name == "my-gh"
        ));
        assert!(matches!(
            registry.route("gl:group/proj#77"),
            Route::Hit(entry) if entry.name == "my-gl"
        ));
        assert!(matches!(
            registry.route("jira:PROJ-456"),
            Route::Hit(entry) if entry.name == "my-jira"
        ));
        assert!(matches!(
            registry.route("nt:PAGE_ID"),
            Route::Hit(entry) if entry.name == "my-nt"
        ));
        assert!(matches!(
            registry.route("lin:LIN-123"),
            Route::Hit(entry) if entry.name == "my-lin"
        ));
    }

    #[test]
    fn qualified_ref_with_no_matching_provider_is_missing() {
        let registry = registry(&[mock_entry("my-gh", ProviderKind::Github, &[])]);
        assert!(matches!(
            registry.route("lin:LIN-1"),
            Route::MissingProvider(ProviderKind::Linear)
        ));
    }

    #[test]
    fn shorthand_refs_route_by_prefix_case_insensitively() {
        let entries = vec![
            mock_entry("notion-tasks", ProviderKind::Notion, &["TASK"]),
            mock_entry("notion-bugs", ProviderKind::Notion, &["BUG"]),
        ];
        let registry = registry(&entries);

        assert!(matches!(
            registry.route("TASK-123"),
            Route::Hit(entry) if entry.name == "notion-tasks"
        ));
        assert!(matches!(
            registry.route("BUG-456"),
            Route::Hit(entry) if entry.name == "notion-bugs"
        ));
        assert!(matches!(
            registry.route("task-9"),
            Route::Hit(entry) if entry.name == "notion-tasks"
        ));
    }

    #[test]
    fn shorthand_with_unknown_prefix_reports_the_prefix() {
        let registry = registry(&[mock_entry("notion", ProviderKind::Notion, &["TASK"])]);
        assert!(matches!(
            registry.route("UNKNOWN-1"),
            Route::UnknownPrefix(prefix) if prefix == "UNKNOWN"
        ));
    }

    #[test]
    fn hash_shorthand_routes_to_github_or_gitlab() {
        let entries = vec![
            mock_entry("notion", ProviderKind::Notion, &["TASK"]),
            mock_entry("gh", ProviderKind::Github, &[]),
        ];
        let registry = registry(&entries);
        assert!(matches!(
            registry.route("#1234"),
            Route::Hit(entry) if entry.name == "gh"
        ));
    }

    #[test]
    fn hash_shorthand_with_no_github_or_gitlab_is_unroutable() {
        let registry = registry(&[mock_entry("notion", ProviderKind::Notion, &["TASK"])]);
        assert!(matches!(registry.route("#1234"), Route::Unroutable));
    }

    #[test]
    fn hash_shorthand_prefers_the_configured_kind() {
        let entries = vec![
            mock_entry("gh", ProviderKind::Github, &[]),
            mock_entry("gl", ProviderKind::Gitlab, &[]),
        ];
        let registry = registry(&entries).with_hash_shorthand_kind(Some(ProviderKind::Gitlab));
        assert!(matches!(
            registry.route("#77"),
            Route::Hit(entry) if entry.name == "gl"
        ));
    }

    #[test]
    fn hash_shorthand_for_an_unconfigured_preferred_kind_is_missing() {
        let registry = registry(&[mock_entry("notion", ProviderKind::Notion, &["TASK"])])
            .with_hash_shorthand_kind(Some(ProviderKind::Github));
        assert!(matches!(
            registry.route("#1234"),
            Route::MissingProvider(ProviderKind::Github)
        ));
    }

    #[test]
    fn empty_and_unclassifiable_refs_are_unroutable() {
        let registry = registry(&[mock_entry("gh", ProviderKind::Github, &[])]);
        assert!(matches!(registry.route(""), Route::Unroutable));
        assert!(matches!(registry.route("   "), Route::Unroutable));
        assert!(matches!(registry.route("not-a-ref"), Route::Unroutable));
    }

    #[test]
    fn unknown_qualified_prefix_is_unroutable() {
        let registry = registry(&[mock_entry("gh", ProviderKind::Github, &[])]);
        assert!(matches!(registry.route("svn:TASK-1"), Route::Unroutable));
    }

    #[test]
    fn of_kind_and_named_look_up_entries() {
        let entries = vec![
            mock_entry("gh", ProviderKind::Github, &[]),
            mock_entry("nt", ProviderKind::Notion, &["TASK"]),
        ];
        let registry = registry(&entries);
        assert_eq!(registry.of_kind(ProviderKind::Github).unwrap().name, "gh");
        assert_eq!(registry.named("nt").unwrap().kind, ProviderKind::Notion);
        assert!(registry.of_kind(ProviderKind::Linear).is_none());
        assert!(registry.named("missing").is_none());
        assert_eq!(registry.len(), 2);
        assert!(!registry.is_empty());
    }

    #[tokio::test]
    async fn fetch_routes_and_calls_the_provider() {
        use crate::providers::{Issue, IssueState};
        let mock = Arc::new(MockProvider::with_issues(
            "mock",
            vec![Issue::new("MOCK-1", "MOCK-1")],
        ));
        let entry =
            ProviderEntry::new("mock", ProviderKind::Notion, mock.clone()).with_prefix("MOCK");
        let registry = registry(&[entry]);

        let (entry, issue) = registry.fetch("MOCK-1").await.unwrap();
        assert_eq!(entry.name, "mock");
        assert_eq!(issue.identifier, "MOCK-1");
        assert_eq!(issue.state, IssueState::Open);
    }

    #[tokio::test]
    async fn fetch_on_unroutable_reference_returns_a_parse_error() {
        let registry = registry(&[mock_entry("gh", ProviderKind::Github, &[])]);
        let error = registry.fetch("not-a-ref").await.unwrap_err();
        assert!(matches!(error, ProviderError::Parse(_)));
    }

    #[test]
    fn prefixes_for_extracts_notion_database_prefixes() {
        let config = Config::from_yaml_str(
            "notion:\n  databases:\n    tasks:\n      database_id: aaa\n      prefix: TASK\n    bugs:\n      database_id: bbb\n      prefix: BUG\n",
        )
        .unwrap();
        let provider_config = config.providers.values().next().unwrap();
        let mut prefixes = prefixes_for(provider_config);
        prefixes.sort();
        assert_eq!(prefixes, vec!["BUG", "TASK"]);
    }

    #[test]
    fn prefixes_for_non_notion_providers_is_empty() {
        let config = Config::from_yaml_str("github:\n  owner: acme\n  repo: app\n").unwrap();
        let provider_config = config.providers.values().next().unwrap();
        assert!(prefixes_for(provider_config).is_empty());
    }

    #[test]
    fn mock_registry_from_config_builds_entries_with_prefixes() {
        let config = Config::from_yaml_str(
            "notion:\n  databases:\n    tasks:\n      database_id: aaa\n      prefix: TASK\n",
        )
        .unwrap();
        let registry = mock_registry_from_config(&config);
        assert_eq!(registry.len(), 1);
        let entry = registry.entries().first().unwrap();
        assert_eq!(entry.kind, ProviderKind::Notion);
        assert_eq!(entry.prefixes, vec!["TASK"]);
        assert!(matches!(registry.route("TASK-1"), Route::Hit(_)));
    }

    #[test]
    fn kind_for_tracker_maps_each_tracker() {
        assert_eq!(kind_for_tracker(IssueTracker::Notion), ProviderKind::Notion);
        assert_eq!(kind_for_tracker(IssueTracker::Github), ProviderKind::Github);
        assert_eq!(kind_for_tracker(IssueTracker::Gitlab), ProviderKind::Gitlab);
        assert_eq!(kind_for_tracker(IssueTracker::Jira), ProviderKind::Jira);
        assert_eq!(kind_for_tracker(IssueTracker::Linear), ProviderKind::Linear);
    }

    #[test]
    fn split_qualified_recognizes_each_prefix() {
        assert_eq!(split_qualified("gh:acme/app#1"), Some(("gh", "acme/app#1")));
        assert_eq!(
            split_qualified("GL:group/proj#1"),
            Some(("GL", "group/proj#1"))
        );
        assert_eq!(split_qualified("jira:PROJ-1"), Some(("jira", "PROJ-1")));
        assert_eq!(split_qualified("nt:PAGE"), Some(("nt", "PAGE")));
        assert_eq!(split_qualified("lin:LIN-1"), Some(("lin", "LIN-1")));
        assert_eq!(split_qualified("TASK-1"), None);
        assert_eq!(split_qualified("svn:X-1"), None);
    }

    #[test]
    fn is_shorthand_classifies_prefix_number_forms() {
        assert!(is_shorthand("TASK-1"));
        assert!(is_shorthand("BUG-456"));
        assert!(is_shorthand("VERYLONG-9999"));
        assert!(!is_shorthand("#1234"));
        assert!(!is_shorthand("gh:acme/app#1"));
        assert!(!is_shorthand("TASK"));
        assert!(!is_shorthand("TASK-"));
        assert!(!is_shorthand("TASK-abc"));
    }
}
