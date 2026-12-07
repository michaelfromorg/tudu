//! `origin` detection from the git remote, end to end through the binary.

mod support;

use assert_cmd::Command;
use support::TempTree;
use tudu::Config;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn git_repo_with_origin(label: &str, remote: &str) -> TempTree {
    let tree = TempTree::new(label);
    for args in [vec!["init", "-q"], vec!["remote", "add", "origin", remote]] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(tree.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(&args)
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?} failed");
    }
    tree
}

#[test]
fn load_without_config_file_takes_origin_from_git_remote() {
    let tree = git_repo_with_origin("origin-load", "git@github.com:acme/app.git");

    let config = Config::load(None, tree.path()).expect("loads");

    assert_eq!(config.origin.as_deref(), Some("github.com/acme/app"));
}

#[test]
fn origin_in_config_file_wins_over_git_remote() {
    let tree = git_repo_with_origin("origin-explicit", "git@github.com:acme/app.git");
    tree.write(".tudu.yaml", "origin: gitlab.com/other/proj\n");

    let config = Config::load(None, tree.path()).expect("loads");

    assert_eq!(config.origin.as_deref(), Some("gitlab.com/other/proj"));
}

#[tokio::test]
async fn hash_shorthand_resolves_against_the_repo_from_the_git_remote() {
    let github = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/issues/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": 1042,
            "number": 42,
            "title": "open issue",
            "state": "open",
            "html_url": "https://github.com/acme/app/issues/42",
            "labels": [],
            "assignees": []
        })))
        .mount(&github)
        .await;
    let tree = git_repo_with_origin("origin-scan", "https://github.com/acme/app.git");
    tree.write(
        ".tudu.yaml",
        &format!(
            "github:\n  token: test-token\n  base_url: \"{}\"\n",
            github.uri()
        ),
    );
    tree.write("lib.rs", "// TODO(#42): uses the detected repo\n");

    let output = Command::cargo_bin("tudu")
        .unwrap()
        .arg("scan")
        .arg(tree.path())
        .env_remove("TUDU_AUTH_TOKEN")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
