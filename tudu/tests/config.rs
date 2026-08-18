//! Integration tests for `.tudu.yaml` parsing.
//!
//! These exercise the configuration formats documented in `docs/PRD.md`: the
//! shorthand form with top-level provider keys, the tagged `providers` map form,
//! the legacy single-database Notion form, and the error paths.

use std::path::{Path, PathBuf};

use tudu::config::{
    AuthType, CloseOnTodoDelete, Config, IssueTracker, Mode, OutputFormat, ProviderKind,
    SyncDirection, UpdateFrom,
};
use tudu::error::TuduError;

fn fixture(name: &str) -> PathBuf {
    Path::new("tests/fixtures/config").join(name)
}

#[test]
fn parses_full_prd_configuration() {
    let config = Config::from_file(&fixture("full.tudu.yaml")).expect("config parses");

    assert_eq!(config.origin.as_deref(), Some("github.com/org/repo"));
    assert_eq!(config.issue_tracker, Some(IssueTracker::Notion));
    assert_eq!(config.mode, Mode::Validate);

    assert_eq!(
        config.scan.ignore,
        vec!["target/", "node_modules/", "vendor/**"]
    );
    assert_eq!(config.scan.include, vec!["**/*"]);
    assert!(!config.scan.match_case_insensitive);

    assert_eq!(config.sync.default_direction, SyncDirection::OneWay);
    assert!(!config.sync.create_on_missing);
    assert_eq!(config.sync.close_on_todo_delete, CloseOnTodoDelete::Ask);
    assert_eq!(config.sync.update_from, UpdateFrom::None);
    assert_eq!(config.sync.patch_dir, PathBuf::from(".tudu/patches"));

    assert_eq!(config.auth.auth_type, AuthType::ApiToken);
    assert_eq!(
        config.auth.tokens_cache,
        PathBuf::from("~/.tudu/authtokens.yaml")
    );
    assert_eq!(
        config.auth.options.get("username").map(String::as_str),
        Some("alice@example.com")
    );

    assert_eq!(config.output.format, OutputFormat::Standard);
    assert!(!config.output.verbose);
}

#[test]
fn top_level_provider_keys_are_promoted_into_providers() {
    let config = Config::from_file(&fixture("full.tudu.yaml")).expect("config parses");

    let mut kinds: Vec<ProviderKind> = config.providers.values().map(|p| p.kind()).collect();
    kinds.sort_by_key(|kind| kind.as_str());
    assert_eq!(kinds, vec![ProviderKind::Github, ProviderKind::Notion]);

    let github = config.github().expect("github provider present");
    assert_eq!(github.owner, "org");
    assert_eq!(github.repo, "repo");
}

#[test]
fn parses_multi_database_notion_with_prefix_routing() {
    let config = Config::from_file(&fixture("full.tudu.yaml")).expect("config parses");
    let notion = config.notion().expect("notion provider present");

    assert_eq!(notion.databases.len(), 2);
    assert_eq!(notion.default_database.as_deref(), Some("tasks"));

    let (tasks_name, tasks) = notion.database_for_prefix("TASK").expect("TASK database");
    assert_eq!(tasks_name, "tasks");
    assert_eq!(tasks.database_id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    assert_eq!(tasks.status_property.as_deref(), Some("Status"));
    assert_eq!(tasks.labels_property.as_deref(), Some("Labels"));
    assert_eq!(tasks.assignee_property.as_deref(), Some("Assignee"));
    assert_eq!(tasks.due_property.as_deref(), Some("Due"));
    assert_eq!(tasks.done_statuses, vec!["Done", "Resolved"]);

    let (bugs_name, bugs) = notion.database_for_prefix("BUG").expect("BUG database");
    assert_eq!(bugs_name, "bugs");
    assert_eq!(bugs.database_id, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    assert_eq!(bugs.status_property.as_deref(), Some("State"));
    assert_eq!(bugs.priority_property.as_deref(), Some("Priority"));
    assert_eq!(bugs.done_statuses, vec!["Fixed", "Won't Fix", "Closed"]);

    // Routing by issue reference, not just by bare prefix.
    let (routed, _) = notion
        .database_for_reference("BUG-456")
        .expect("BUG-456 routes");
    assert_eq!(routed, "bugs");
    assert!(notion.database_for_reference("NOPE-1").is_none());

    let (default_name, default_db) = notion.resolve_database(None).expect("default database");
    assert_eq!(default_name, "tasks");
    assert_eq!(default_db.database_id, tasks.database_id);
}

#[test]
fn parses_all_five_providers_in_tagged_map_form() {
    let config = Config::from_file(&fixture("providers.tudu.yaml")).expect("config parses");

    assert_eq!(config.issue_tracker, Some(IssueTracker::Github));
    assert_eq!(config.mode, Mode::Sync);
    assert_eq!(config.providers.len(), 5);

    let notion = config.notion().expect("notion");
    assert_eq!(notion.databases["tasks"].prefix.as_deref(), Some("TASK"));
    assert_eq!(notion.databases["tasks"].id_property, "ID");

    let github = config.github().expect("github");
    assert_eq!(github.owner, "michaelfromyeg");
    assert_eq!(github.repo, "tudu");
    assert_eq!(github.base_url(), "https://api.github.com");

    let gitlab = config.gitlab().expect("gitlab");
    assert_eq!(gitlab.project, "group/proj");
    assert_eq!(gitlab.base_url(), "https://gitlab.example.com/api/v4");

    let jira = config.jira().expect("jira");
    assert_eq!(jira.server, "https://example.atlassian.net");
    assert_eq!(jira.project, "PROJ");
    assert_eq!(jira.email.as_deref(), Some("alice@example.com"));

    let linear = config.linear().expect("linear");
    assert_eq!(linear.team.as_deref(), Some("LIN"));
    assert_eq!(linear.base_url(), "https://api.linear.app/graphql");
}

#[test]
fn parses_sync_and_output_overrides() {
    let config = Config::from_file(&fixture("providers.tudu.yaml")).expect("config parses");

    assert_eq!(config.sync.default_direction, SyncDirection::Bidir);
    assert!(config.sync.create_on_missing);
    assert_eq!(config.sync.close_on_todo_delete, CloseOnTodoDelete::Always);
    assert_eq!(config.sync.update_from, UpdateFrom::Issue);
    assert_eq!(config.sync.patch_dir, PathBuf::from("build/patches"));
    assert_eq!(config.sync.state_file, PathBuf::from("build/state.json"));
    assert_eq!(config.sync.anchor_context_lines, 5);

    assert_eq!(config.output.format, OutputFormat::Json);
    assert!(config.output.verbose);
}

#[test]
fn legacy_single_database_notion_is_normalized() {
    let config = Config::from_file(&fixture("legacy-notion.tudu.yaml")).expect("config parses");
    let notion = config.notion().expect("notion provider present");

    assert_eq!(notion.databases.len(), 1);
    let (name, database) = notion.resolve_database(None).expect("default database");
    assert_eq!(name, "default");
    assert_eq!(database.database_id, "25dc4188fa0e806c9dd1f4e7327751c5");
    assert_eq!(database.id_property, "ID");
}

#[test]
fn defaults_apply_when_config_is_absent() {
    let dir = tempdir("tudu-config-defaults");
    let config = Config::load(None, &dir).expect("defaults load");

    assert_eq!(config, Config::default());
    assert_eq!(config.mode, Mode::Validate);
    assert_eq!(config.output.format, OutputFormat::Standard);
    assert!(config.providers.is_empty());
    assert_eq!(config.sync.anchor_context_lines, 3);
    assert_eq!(config.sync.patch_dir, PathBuf::from(".tudu/patches"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn load_prefers_explicit_config_path() {
    let config = Config::load(Some(&fixture("providers.tudu.yaml")), Path::new(".")).expect("load");
    assert_eq!(config.output.format, OutputFormat::Json);
}

#[test]
fn missing_explicit_config_is_an_error() {
    let err = Config::load(Some(Path::new("does-not-exist.yaml")), Path::new("."))
        .expect_err("missing config must fail");

    assert!(matches!(err, TuduError::ConfigNotFound { .. }), "{err:?}");
    assert!(err.to_string().contains("does-not-exist.yaml"), "{err}");
}

#[test]
fn malformed_config_reports_path_and_reason() {
    let err = Config::from_file(&fixture("malformed.tudu.yaml")).expect_err("must fail");

    assert!(matches!(err, TuduError::ConfigParse { .. }), "{err:?}");
    let message = err.to_string();
    assert!(message.contains("malformed.tudu.yaml"), "{message}");
}

#[test]
fn unknown_issue_tracker_is_rejected() {
    let err = Config::from_yaml_str("issue_tracker: TRELLO\n").expect_err("must fail");

    // The offending value and the list of supported values come from the YAML
    // layer, chained behind the "cannot parse configuration file" summary.
    let message = error_chain(&err);
    assert!(message.contains("TRELLO"), "{message}");
    assert!(message.to_lowercase().contains("notion"), "{message}");
}

/// Renders an error together with every source in its chain.
fn error_chain(error: &TuduError) -> String {
    let mut rendered = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        rendered.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    rendered
}

#[test]
fn unknown_default_database_is_rejected() {
    let yaml = r#"
notion:
  databases:
    tasks:
      database_id: aaa
      prefix: TASK
  default_database: nope
"#;
    let err = Config::from_yaml_str(yaml).expect_err("must fail");
    assert!(matches!(err, TuduError::ConfigInvalid { .. }), "{err:?}");
    assert!(err.to_string().contains("nope"), "{err}");
}

#[test]
fn duplicate_notion_prefixes_are_rejected() {
    let yaml = r#"
notion:
  databases:
    tasks:
      database_id: aaa
      prefix: TASK
    other:
      database_id: bbb
      prefix: task
"#;
    let err = Config::from_yaml_str(yaml).expect_err("must fail");
    assert!(matches!(err, TuduError::ConfigInvalid { .. }), "{err:?}");
    assert!(err.to_string().contains("TASK"), "{err}");
}

#[test]
fn notion_without_any_database_is_rejected() {
    let err = Config::from_yaml_str("notion: {}\n").expect_err("must fail");
    assert!(matches!(err, TuduError::ConfigInvalid { .. }), "{err:?}");
    assert!(err.to_string().contains("database_id"), "{err}");
}

#[test]
fn invalid_scan_glob_is_rejected() {
    let err = Config::from_yaml_str("scan:\n  ignore:\n    - \"src/**/[\"\n").expect_err("fails");
    assert!(matches!(err, TuduError::ConfigInvalid { .. }), "{err:?}");
    assert!(err.to_string().contains("src/**/["), "{err}");
}

#[test]
fn invalid_provider_base_url_is_rejected() {
    let yaml = "github:\n  owner: org\n  repo: repo\n  base_url: \"not a url\"\n";
    let err = Config::from_yaml_str(yaml).expect_err("must fail");
    assert!(matches!(err, TuduError::ConfigInvalid { .. }), "{err:?}");
    assert!(err.to_string().contains("not a url"), "{err}");
}

#[test]
fn empty_config_file_yields_defaults() {
    assert_eq!(Config::from_yaml_str("").expect("empty"), Config::default());
    assert_eq!(
        Config::from_yaml_str("# only comments\n").expect("comments"),
        Config::default()
    );
}

#[test]
fn tagged_provider_entry_wins_over_shorthand_key() {
    let yaml = r#"
github:
  owner: shorthand
  repo: shorthand
providers:
  github:
    type: github
    owner: explicit
    repo: explicit
"#;
    let config = Config::from_yaml_str(yaml).expect("config parses");
    let github = config.github().expect("github");
    assert_eq!(github.owner, "explicit");
}

#[test]
fn provider_tokens_come_from_config_then_environment() {
    let yaml = "github:\n  owner: org\n  repo: repo\n  token: from-config\n";
    let config = Config::from_yaml_str(yaml).expect("config parses");
    let provider = config.provider("github").expect("github provider");

    assert_eq!(provider.token().as_deref(), Some("from-config"));
    assert_eq!(provider.kind().token_env_vars(), &["GITHUB_TOKEN"]);
    assert_eq!(
        ProviderKind::Jira.token_env_vars(),
        &["JIRA_TOKEN", "JIRA_API_TOKEN"]
    );
    assert_eq!(ProviderKind::Linear.token_env_vars(), &["LINEAR_API_KEY"]);
}

/// Creates (and returns) a unique empty directory under the system temp dir.
fn tempdir(prefix: &str) -> PathBuf {
    let unique = format!(
        "{}-{}-{}",
        prefix,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}
