//! `tudu auth` and the token cache, end to end through the binary.

mod support;

use assert_cmd::Command;
use support::TempTree;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn notion_config(tree: &TempTree, base: &str) {
    tree.write(
        ".tudu.yaml",
        &format!(
            "auth:\n  tokens_cache: {cache}\nnotion:\n  base_url: {base}/v1\n  databases:\n    tasks:\n      database_id: db-tasks\n      prefix: TASK\n      id_property: ID\n      title_property: Name\n      status_property: Status\n      done_statuses: [Done]\n",
            cache = tree.join("home/.tudu/authtokens.yaml").display()
        ),
    );
}

fn tudu(tree: &TempTree) -> Command {
    let mut command = Command::cargo_bin("tudu").unwrap();
    command
        .current_dir(tree.path())
        .env_remove("NOTION_TOKEN")
        .env_remove("TUDU_AUTH_TOKEN");
    command
}

#[test]
fn auth_set_writes_the_token_to_an_owner_only_cache() {
    let tree = TempTree::new("auth-set");
    notion_config(&tree, "http://127.0.0.1:9");

    tudu(&tree)
        .args(["auth", "set", "notion"])
        .write_stdin("secret_from_stdin\n")
        .assert()
        .success();

    let cache = tree.join("home/.tudu/authtokens.yaml");
    assert_eq!(
        std::fs::read_to_string(&cache).unwrap(),
        "notion: secret_from_stdin\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&cache).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn auth_set_rejects_an_unknown_provider_name() {
    let tree = TempTree::new("auth-unknown");
    notion_config(&tree, "http://127.0.0.1:9");

    let output = tudu(&tree)
        .args(["auth", "set", "notoin"])
        .write_stdin("secret\n")
        .output()
        .unwrap();

    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("no provider named 'notoin' in the configuration (configured: notion)"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn auth_remove_deletes_the_cached_token() {
    let tree = TempTree::new("auth-remove");
    notion_config(&tree, "http://127.0.0.1:9");
    tree.write("home/.tudu/authtokens.yaml", "notion: old\n");

    tudu(&tree)
        .args(["auth", "remove", "notion"])
        .assert()
        .success();

    assert_eq!(
        std::fs::read_to_string(tree.join("home/.tudu/authtokens.yaml")).unwrap(),
        "{}\n"
    );
}

#[tokio::test]
async fn scan_authenticates_with_the_cached_token() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/databases/db-tasks/query"))
        .and(header("Authorization", "Bearer cached_secret"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "id": "page-1",
                "url": "https://notion.so/page-1",
                "properties": {
                    "ID": { "unique_id": { "number": 1, "prefix": "TASK" } },
                    "Name": { "title": [{ "plain_text": "work" }] },
                    "Status": { "status": { "name": "In Progress" } }
                }
            }]
        })))
        .mount(&server)
        .await;
    let tree = TempTree::new("auth-scan");
    notion_config(&tree, &server.uri());
    tree.write("home/.tudu/authtokens.yaml", "notion: cached_secret\n");
    tree.write("lib.rs", "// TODO(TASK-1): work\n");

    let output = tudu(&tree).arg("scan").output().unwrap();

    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
