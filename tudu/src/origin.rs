//! Repository origin and commit detection.
//!
//! An origin is written `host/path`, e.g. `github.com/org/repo` or
//! `gitlab.com/group/sub/project`. When `.tudu.yaml` omits `origin`, tudu
//! derives it from the `origin` git remote of the scanned repository.

use std::path::Path;
use std::process::Command;

/// Reads the `origin` remote of the git repository containing `basepath` and
/// normalizes it to `host/path`.
///
/// Returns `None` when `basepath` is not in a git repository, the repository
/// has no `origin` remote, git is not installed, or the URL is not one of the
/// recognized forms.
pub fn detect(basepath: &Path) -> Option<String> {
    let dir = if basepath.is_dir() {
        basepath
    } else {
        basepath.parent().filter(|p| !p.as_os_str().is_empty())?
    };
    let output = git_in(dir)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_remote_url(String::from_utf8_lossy(&output.stdout).trim())
}

/// The short hash of `HEAD` in the git repository containing `basepath`, or
/// `None` outside a repository or before the first commit.
pub fn head_commit(basepath: &Path) -> Option<String> {
    let dir = if basepath.is_dir() {
        basepath
    } else {
        basepath.parent().filter(|p| !p.as_os_str().is_empty())?
    };
    let output = git_in(dir)
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let commit = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!commit.is_empty()).then_some(commit)
}

/// A `git -C dir` command that ignores repository overrides inherited from
/// the environment. Git hooks export `GIT_DIR` (and friends), which would
/// otherwise beat `-C` and point at the hook's repository, not `dir`'s.
fn git_in(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE");
    command
}

/// Normalizes a git remote URL to `host/path`.
///
/// Accepts the URL forms git itself accepts for remotes:
/// `https://host/path(.git)`, `ssh://[user@]host[:port]/path(.git)`,
/// `git://host/path`, and scp-like `[user@]host:path(.git)`. Credentials and
/// ports are dropped.
pub fn parse_remote_url(url: &str) -> Option<String> {
    let url = url.trim();
    let (host, path) = if let Some((_, rest)) = url.split_once("://") {
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?;
        let host = host.split(':').next()?;
        (host, path)
    } else {
        // scp-like: [user@]host:path. A colon before any slash marks it.
        let (authority, path) = url.split_once(':')?;
        if authority.contains('/') {
            return None;
        }
        let host = authority.rsplit('@').next()?;
        (host, path)
    };

    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if host.is_empty() || !path.contains('/') {
        return None;
    }
    Some(format!("{}/{}", host.to_ascii_lowercase(), path))
}

/// Splits an origin into its host and repository path.
pub fn split(origin: &str) -> Option<(&str, &str)> {
    let origin = origin.trim();
    let origin = origin
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(origin);
    let (host, path) = origin.split_once('/')?;
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if host.is_empty() || path.is_empty() {
        return None;
    }
    Some((host, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_https_remote() {
        assert_eq!(
            parse_remote_url("https://github.com/acme/widgets.git"),
            Some("github.com/acme/widgets".to_string())
        );
    }

    #[test]
    fn parses_https_remote_without_git_suffix() {
        assert_eq!(
            parse_remote_url("https://github.com/acme/widgets"),
            Some("github.com/acme/widgets".to_string())
        );
    }

    #[test]
    fn drops_credentials_from_https_remote() {
        assert_eq!(
            parse_remote_url("https://user:secret@gitlab.com/group/sub/proj.git"),
            Some("gitlab.com/group/sub/proj".to_string())
        );
    }

    #[test]
    fn parses_scp_like_remote() {
        assert_eq!(
            parse_remote_url("git@github.com:acme/widgets.git"),
            Some("github.com/acme/widgets".to_string())
        );
    }

    #[test]
    fn parses_ssh_remote_with_port() {
        assert_eq!(
            parse_remote_url("ssh://git@gitlab.example.com:2222/group/proj.git"),
            Some("gitlab.example.com/group/proj".to_string())
        );
    }

    #[test]
    fn rejects_local_path_remote() {
        assert_eq!(parse_remote_url("/srv/git/widgets.git"), None);
    }

    #[test]
    fn rejects_remote_without_repo_path() {
        assert_eq!(parse_remote_url("https://github.com/"), None);
    }

    #[test]
    fn splits_origin_into_host_and_path() {
        assert_eq!(
            split("gitlab.com/group/sub/proj"),
            Some(("gitlab.com", "group/sub/proj"))
        );
    }

    #[test]
    fn split_tolerates_scheme_and_git_suffix() {
        assert_eq!(
            split("https://github.com/acme/widgets.git"),
            Some(("github.com", "acme/widgets"))
        );
    }

    #[test]
    fn detects_origin_of_a_git_repository() {
        let dir = std::env::temp_dir().join(format!("tudu-origin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| git_in(&dir).args(args).output().unwrap();
        git(&["init", "-q"]);
        git(&["remote", "add", "origin", "git@github.com:acme/widgets.git"]);

        let detected = detect(&dir);
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(detected, Some("github.com/acme/widgets".to_string()));
    }

    #[test]
    fn head_commit_is_none_before_the_first_commit() {
        let dir = std::env::temp_dir().join(format!("tudu-head-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git_in(&dir).args(["init", "-q"]).output().unwrap();

        let commit = head_commit(&dir);
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(commit, None);
    }

    #[test]
    fn head_commit_is_the_short_hash_of_head() {
        let dir = std::env::temp_dir().join(format!("tudu-head-c-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| git_in(&dir).args(args).output().unwrap();
        git(&["init", "-q"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.test",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x",
        ]);
        let expected = String::from_utf8(git(&["rev-parse", "--short", "HEAD"]).stdout).unwrap();

        let commit = head_commit(&dir);
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(commit.as_deref(), Some(expected.trim()));
    }
}
