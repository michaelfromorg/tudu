//! Cross-provider contract tests (VAL-PROV-041, VAL-PROV-042).
//!
//! These verify that every provider maps onto the same normalized `Issue`
//! contract and classifies the common failure modes consistently. Each
//! provider is pointed at its own wiremock server so no real API is contacted.
//!
//! - VAL-PROV-041: a successful fetch from each of the five providers fills
//!   `Issue.id`, `identifier`, `title`, `state`, `labels`, `assignees`, and
//!   `url` consistently, with no provider-specific field leakage.
//! - VAL-PROV-042: `NotFound`, `Unauthorized`, `RateLimited`, and `Network`
//!   are distinguishable for every provider.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::{method, path};

use tudu::config::{
    GithubConfig, GitlabConfig, JiraConfig, LinearConfig, NotionConfig, NotionDatabaseConfig,
};
use tudu::providers::{
    GithubProvider, GitlabProvider, Issue, IssueProvider, IssueState, JiraProvider, LinearProvider,
    NotionProvider, ProviderError,
};

// ---------------------------------------------------------------------------
// Notion helpers
// ---------------------------------------------------------------------------

fn tasks_database() -> NotionDatabaseConfig {
    NotionDatabaseConfig {
        data_source_id: None,
        location_property: None,
        database_id: "db-tasks".to_string(),
        prefix: Some("TASK".to_string()),
        id_property: "ID".to_string(),
        id_property_type: "unique_id".to_string(),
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

fn notion_config(server: &MockServer) -> NotionConfig {
    let mut databases = BTreeMap::new();
    databases.insert("tasks".to_string(), tasks_database());
    NotionConfig {
        databases,
        default_database: Some("tasks".to_string()),
        database_id: None,
        token: Some("nt-secret".to_string()),
        base_url: Some(format!("{}/v1", server.uri())),
    }
}

fn notion_page() -> serde_json::Value {
    serde_json::json!({
        "id": "page-TASK-17",
        "url": "https://notion.so/page-TASK-17",
        "properties": {
            "ID": { "unique_id": { "number": 17, "prefix": "TASK" } },
            "Name": { "title": [{ "plain_text": "TASK issue 17" }] },
            "Status": { "status": { "name": "In Progress" } },
            "Labels": { "multi_select": [{ "name": "bug" }, { "name": "urgent" }] },
            "Assignee": { "people": [{ "id": "user-1", "name": "Alice" }] },
            "Due": { "date": { "start": "2025-12-31" } }
        }
    })
}

// ---------------------------------------------------------------------------
// GitHub helpers
// ---------------------------------------------------------------------------

fn github_config(server: &MockServer) -> GithubConfig {
    GithubConfig {
        owner: "acme".to_string(),
        repo: "app".to_string(),
        token: Some("gh-secret".to_string()),
        base_url: Some(format!("{}/", server.uri())),
    }
}

fn github_issue() -> serde_json::Value {
    serde_json::json!({
        "id": 123498,
        "number": 42,
        "title": "Found a bug",
        "state": "open",
        "html_url": "https://github.com/acme/app/issues/42",
        "labels": [{ "name": "bug" }, { "name": "urgent" }],
        "assignees": [{ "login": "octocat" }],
    })
}

// ---------------------------------------------------------------------------
// GitLab helpers
// ---------------------------------------------------------------------------

fn gitlab_config(server: &MockServer) -> GitlabConfig {
    GitlabConfig {
        project: "group/project".to_string(),
        token: Some("gl-secret".to_string()),
        base_url: Some(format!("{}/", server.uri())),
    }
}

fn gitlab_issue() -> serde_json::Value {
    serde_json::json!({
        "id": 118,
        "iid": 77,
        "title": "Issue title",
        "state": "opened",
        "labels": ["bug", "backend"],
        "assignees": [{ "id": 9, "username": "lennie" }],
        "web_url": "http://gitlab.example.com/group/project/issues/77",
        "due_date": "2025-12-31",
    })
}

// ---------------------------------------------------------------------------
// Jira helpers
// ---------------------------------------------------------------------------

fn jira_config(server: &MockServer) -> JiraConfig {
    JiraConfig {
        server: "https://jira.example.test".to_string(),
        project: "PROJ".to_string(),
        email: Some("dev@example.com".to_string()),
        token: Some("jira-secret".to_string()),
        base_url: Some(format!("{}/rest/api/3", server.uri())),
    }
}

fn jira_issue() -> serde_json::Value {
    serde_json::json!({
        "id": "10001",
        "key": "PROJ-456",
        "fields": {
            "summary": "Issue title",
            "status": {
                "name": "In Progress",
                "statusCategory": { "key": "indeterminate" }
            },
            "labels": ["bug", "backend"],
            "assignee": {
                "accountId": "5b10a2844c20165700ede21g",
                "displayName": "Mia Krystof"
            },
            "duedate": "2025-12-31"
        }
    })
}

// ---------------------------------------------------------------------------
// Linear helpers
// ---------------------------------------------------------------------------

fn linear_config(server: &MockServer) -> LinearConfig {
    LinearConfig {
        team: Some("ENG".to_string()),
        token: Some("lin-secret".to_string()),
        base_url: Some(format!("{}/graphql", server.uri())),
    }
}

fn linear_issue() -> serde_json::Value {
    serde_json::json!({
        "data": {
            "issue": {
                "id": "uuid-1234",
                "identifier": "LIN-123",
                "title": "Issue title",
                "url": "https://linear.app/issue/LIN-123",
                "dueDate": "2025-12-31",
                "state": { "id": "state-1", "name": "In Progress", "type": "started" },
                "assignee": { "id": "user-uuid", "name": "Alice" },
                "labels": { "nodes": [{ "id": "l1", "name": "bug" }, { "id": "l2", "name": "urgent" }] },
                "team": { "id": "team-uuid", "key": "ENG" }
            }
        }
    })
}

/// Asserts the normalized Issue contract holds for a successful fetch.
fn assert_normalized_issue(issue: &Issue, expected_identifier: &str) {
    assert!(!issue.id.is_empty(), "id is populated");
    assert_eq!(issue.identifier, expected_identifier, "identifier matches");
    assert!(!issue.title.is_empty(), "title is populated");
    assert!(
        matches!(
            issue.state,
            IssueState::Open | IssueState::InProgress | IssueState::Done | IssueState::Canceled
        ),
        "state is a known variant: {:?}",
        issue.state
    );
    assert!(!issue.labels.is_empty(), "labels are populated");
    assert!(!issue.assignees.is_empty(), "assignees are populated");
    let url = issue.url.as_ref().expect("url is populated");
    assert!(!url.is_empty(), "url is non-empty");
}

/// VAL-PROV-041: every provider's fetch fills the normalized Issue contract.
#[tokio::test]
async fn all_providers_preserve_the_normalized_issue_contract() {
    // Notion
    let notion_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "results": [notion_page()] })),
        )
        .mount(&notion_server)
        .await;
    let notion = NotionProvider::new(&notion_config(&notion_server)).expect("notion builds");
    let issue = notion.fetch("TASK-17").await.expect("notion fetch");
    assert_normalized_issue(&issue, "TASK-17");
    assert_eq!(issue.labels, vec!["bug", "urgent"]);
    assert_eq!(issue.assignees, vec!["Alice"]);
    assert_eq!(
        issue.due,
        Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap())
    );

    // GitHub
    let github_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(github_issue()))
        .mount(&github_server)
        .await;
    let github = GithubProvider::new(&github_config(&github_server)).expect("github builds");
    let issue = github.fetch("gh:acme/app#42").await.expect("github fetch");
    assert_normalized_issue(&issue, "gh:acme/app#42");
    assert_eq!(issue.labels, vec!["bug", "urgent"]);
    assert_eq!(issue.assignees, vec!["octocat"]);

    // GitLab
    let gitlab_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/projects/group%2Fproject/issues/77"))
        .respond_with(ResponseTemplate::new(200).set_body_json(gitlab_issue()))
        .mount(&gitlab_server)
        .await;
    let gitlab = GitlabProvider::new(&gitlab_config(&gitlab_server)).expect("gitlab builds");
    let issue = gitlab
        .fetch("gl:group/project#77")
        .await
        .expect("gitlab fetch");
    assert_normalized_issue(&issue, "gl:group/project#77");
    assert_eq!(issue.labels, vec!["bug", "backend"]);
    assert_eq!(issue.assignees, vec!["lennie"]);
    assert_eq!(
        issue.due,
        Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap())
    );

    // Jira
    let jira_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-456"))
        .respond_with(ResponseTemplate::new(200).set_body_json(jira_issue()))
        .mount(&jira_server)
        .await;
    let jira = JiraProvider::new(&jira_config(&jira_server)).expect("jira builds");
    let issue = jira.fetch("jira:PROJ-456").await.expect("jira fetch");
    assert_normalized_issue(&issue, "PROJ-456");
    assert_eq!(issue.labels, vec!["bug", "backend"]);
    assert_eq!(issue.assignees, vec!["5b10a2844c20165700ede21g"]);
    assert_eq!(
        issue.due,
        Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap())
    );

    // Linear
    let linear_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(linear_issue()))
        .mount(&linear_server)
        .await;
    let linear = LinearProvider::new(&linear_config(&linear_server)).expect("linear builds");
    let issue = linear.fetch("lin:LIN-123").await.expect("linear fetch");
    assert_normalized_issue(&issue, "LIN-123");
    assert_eq!(issue.labels, vec!["bug", "urgent"]);
    assert_eq!(issue.assignees, vec!["Alice"]);
    assert_eq!(
        issue.due,
        Some(NaiveDate::from_ymd_opt(2025, 12, 31).unwrap())
    );
}

/// VAL-PROV-042: NotFound, Unauthorized, RateLimited, and Network are
/// distinguishable for every provider's fetch.
#[tokio::test]
async fn all_providers_classify_common_failures_consistently() {
    // Notion: 404 → NotFound, 401 → Unauthorized, 429 → RateLimited, 500 → Network
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let notion = NotionProvider::new(&notion_config(&server)).expect("notion builds");
    assert!(matches!(
        notion.fetch("TASK-17").await.unwrap_err(),
        ProviderError::NotFound(_)
    ));

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let notion = NotionProvider::new(&notion_config(&server)).expect("notion builds");
    assert!(matches!(
        notion.fetch("TASK-17").await.unwrap_err(),
        ProviderError::Unauthorized
    ));

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "3600")
                .set_body_json(serde_json::json!({ "message": "rate limited" })),
        )
        .mount(&server)
        .await;
    let notion = NotionProvider::new(&notion_config(&server)).expect("notion builds");
    assert!(matches!(
        notion.fetch("TASK-17").await.unwrap_err(),
        ProviderError::RateLimited { .. }
    ));

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .respond_with(ResponseTemplate::new(500).insert_header("Retry-After", "0"))
        .mount(&server)
        .await;
    let notion = NotionProvider::new(&notion_config(&server)).expect("notion builds");
    assert!(matches!(
        notion.fetch("TASK-17").await.unwrap_err(),
        ProviderError::Network(_)
    ));

    // GitHub: 404 → NotFound, 401 → Unauthorized, 429 → RateLimited, 500 → Network
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues/42"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let github = GithubProvider::new(&github_config(&server)).expect("github builds");
    assert!(matches!(
        github.fetch("gh:acme/app#42").await.unwrap_err(),
        ProviderError::NotFound(_)
    ));

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues/42"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let github = GithubProvider::new(&github_config(&server)).expect("github builds");
    assert!(matches!(
        github.fetch("gh:acme/app#42").await.unwrap_err(),
        ProviderError::Unauthorized
    ));

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues/42"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "3600")
                .set_body_json(serde_json::json!({ "message": "rate limited" })),
        )
        .mount(&server)
        .await;
    let github = GithubProvider::new(&github_config(&server)).expect("github builds");
    assert!(matches!(
        github.fetch("gh:acme/app#42").await.unwrap_err(),
        ProviderError::RateLimited { .. }
    ));

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues/42"))
        .respond_with(ResponseTemplate::new(500).insert_header("Retry-After", "0"))
        .mount(&server)
        .await;
    let github = GithubProvider::new(&github_config(&server)).expect("github builds");
    assert!(matches!(
        github.fetch("gh:acme/app#42").await.unwrap_err(),
        ProviderError::Network(_)
    ));

    // GitLab: 404 → NotFound, 401 → Unauthorized, 429 → RateLimited, 500 → Network
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/projects/group%2Fproject/issues/77"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let gitlab = GitlabProvider::new(&gitlab_config(&server)).expect("gitlab builds");
    assert!(matches!(
        gitlab.fetch("gl:group/project#77").await.unwrap_err(),
        ProviderError::NotFound(_)
    ));

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/projects/group%2Fproject/issues/77"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let gitlab = GitlabProvider::new(&gitlab_config(&server)).expect("gitlab builds");
    assert!(matches!(
        gitlab.fetch("gl:group/project#77").await.unwrap_err(),
        ProviderError::Unauthorized
    ));

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/projects/group%2Fproject/issues/77"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "3600")
                .set_body_json(serde_json::json!({ "message": "rate limited" })),
        )
        .mount(&server)
        .await;
    let gitlab = GitlabProvider::new(&gitlab_config(&server)).expect("gitlab builds");
    assert!(matches!(
        gitlab.fetch("gl:group/project#77").await.unwrap_err(),
        ProviderError::RateLimited { .. }
    ));

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/projects/group%2Fproject/issues/77"))
        .respond_with(ResponseTemplate::new(500).insert_header("Retry-After", "0"))
        .mount(&server)
        .await;
    let gitlab = GitlabProvider::new(&gitlab_config(&server)).expect("gitlab builds");
    assert!(matches!(
        gitlab.fetch("gl:group/project#77").await.unwrap_err(),
        ProviderError::Network(_)
    ));

    // Jira: 404 → NotFound, 401 → Unauthorized, 429 → RateLimited, 500 → Network
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-456"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let jira = JiraProvider::new(&jira_config(&server)).expect("jira builds");
    assert!(matches!(
        jira.fetch("jira:PROJ-456").await.unwrap_err(),
        ProviderError::NotFound(_)
    ));

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-456"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let jira = JiraProvider::new(&jira_config(&server)).expect("jira builds");
    assert!(matches!(
        jira.fetch("jira:PROJ-456").await.unwrap_err(),
        ProviderError::Unauthorized
    ));

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-456"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "3600")
                .set_body_json(serde_json::json!({ "message": "rate limited" })),
        )
        .mount(&server)
        .await;
    let jira = JiraProvider::new(&jira_config(&server)).expect("jira builds");
    assert!(matches!(
        jira.fetch("jira:PROJ-456").await.unwrap_err(),
        ProviderError::RateLimited { .. }
    ));

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-456"))
        .respond_with(ResponseTemplate::new(500).insert_header("Retry-After", "0"))
        .mount(&server)
        .await;
    let jira = JiraProvider::new(&jira_config(&server)).expect("jira builds");
    assert!(matches!(
        jira.fetch("jira:PROJ-456").await.unwrap_err(),
        ProviderError::Network(_)
    ));

    // Linear: 404 → NotFound, 401 → Unauthorized, 429 → RateLimited, 500 → Network
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let linear = LinearProvider::new(&linear_config(&server)).expect("linear builds");
    assert!(matches!(
        linear.fetch("lin:LIN-123").await.unwrap_err(),
        ProviderError::NotFound(_)
    ));

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let linear = LinearProvider::new(&linear_config(&server)).expect("linear builds");
    assert!(matches!(
        linear.fetch("lin:LIN-123").await.unwrap_err(),
        ProviderError::Unauthorized
    ));

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "3600")
                .set_body_json(serde_json::json!({ "errors": [] })),
        )
        .mount(&server)
        .await;
    let linear = LinearProvider::new(&linear_config(&server)).expect("linear builds");
    assert!(matches!(
        linear.fetch("lin:LIN-123").await.unwrap_err(),
        ProviderError::RateLimited { .. }
    ));

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(500).insert_header("Retry-After", "0"))
        .mount(&server)
        .await;
    let linear = LinearProvider::new(&linear_config(&server)).expect("linear builds");
    assert!(matches!(
        linear.fetch("lin:LIN-123").await.unwrap_err(),
        ProviderError::Network(_)
    ));
}
