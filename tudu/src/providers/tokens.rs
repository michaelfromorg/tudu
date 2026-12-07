//! Token management for issue tracker providers.
//!
//! Tokens are resolved in a fixed priority order so a user can override them
//! at whichever level is most convenient:
//!
//! 1. The `token` field of the provider's `.tudu.yaml` entry (highest priority).
//! 2. The provider-specific environment variables (`NOTION_TOKEN`,
//!    `GITHUB_TOKEN`, `GITLAB_TOKEN`, `JIRA_TOKEN`/`JIRA_API_TOKEN`,
//!    `LINEAR_API_KEY`).
//! 3. The catch-all [`crate::config::TOKEN_OVERRIDE_ENV`] override variable.
//! 4. The on-disk token cache at `~/.tudu/authtokens.yaml` (lowest priority).
//!
//! The cache lets `tudu` remember tokens it discovered or refreshed at runtime
//! (for example, an OAuth flow in a future milestone) without rewriting the
//! user's config or environment.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::{ProviderKind, TOKEN_OVERRIDE_ENV};

/// The on-disk token cache, keyed by provider name (the `.tudu.yaml` key).
///
/// The file is a simple YAML mapping of provider name to token string:
///
/// ```yaml
/// notion: secret_xxx
/// github: ghp_yyy
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenCache {
    path: PathBuf,
    tokens: BTreeMap<String, String>,
}

impl TokenCache {
    /// Loads the token cache from `path`, returning an empty cache when the
    /// file does not exist yet.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, TokenCacheError> {
        let path = path.into();
        if !path.is_file() {
            return Ok(Self {
                path,
                tokens: BTreeMap::new(),
            });
        }
        let contents = fs::read_to_string(&path).map_err(|source| TokenCacheError::Read {
            path: path.clone(),
            source,
        })?;
        let tokens = if contents.trim().is_empty() {
            BTreeMap::new()
        } else {
            serde_yaml::from_str(&contents).map_err(|source| TokenCacheError::Parse {
                path: path.clone(),
                source,
            })?
        };
        Ok(Self { path, tokens })
    }

    /// Loads the cache, expanding a leading `~` to the user's home directory.
    pub fn load_tilde(path: &str) -> Result<Self, TokenCacheError> {
        let expanded = expand_tilde(path);
        Self::load(expanded)
    }

    /// Looks up the token for `provider`, when one is cached.
    pub fn get(&self, provider: &str) -> Option<&str> {
        self.tokens.get(provider).map(String::as_str)
    }

    /// Records or replaces the token for `provider`.
    pub fn set(&mut self, provider: &str, token: &str) {
        self.tokens.insert(provider.to_string(), token.to_string());
    }

    /// Removes the token for `provider`, returning it if it was present.
    pub fn remove(&mut self, provider: &str) -> Option<String> {
        self.tokens.remove(provider)
    }

    /// Whether the cache holds a token for `provider`.
    pub fn contains(&self, provider: &str) -> bool {
        self.tokens.contains_key(provider)
    }

    /// The number of cached tokens.
    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// Persists the cache to disk, creating the parent directory if needed.
    ///
    /// The file holds secrets, so on Unix it is written owner-only (`0600`)
    /// and a newly created parent directory is `0700`. An existing file with
    /// looser permissions is tightened. An empty cache writes an empty file
    /// rather than deleting it, so the cache path stays stable across runs.
    pub fn save(&self) -> Result<(), TokenCacheError> {
        let write_error = |source| TokenCacheError::Write {
            path: self.path.clone(),
            source,
        };
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            create_private_dir(parent).map_err(write_error)?;
        }
        let yaml = serde_yaml::to_string(&self.tokens)
            .map_err(|source| TokenCacheError::Serialize { source })?;
        write_private_file(&self.path, yaml.as_bytes()).map_err(write_error)?;
        Ok(())
    }

    /// The path the cache was loaded from (or will be saved to).
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Failures that can occur while loading or saving the token cache.
#[derive(Debug, thiserror::Error)]
pub enum TokenCacheError {
    /// The cache file could not be read.
    #[error("cannot read token cache '{path}'")]
    Read {
        /// The cache file path.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The cache file could not be written.
    #[error("cannot write token cache '{path}'")]
    Write {
        /// The cache file path.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The cache file is not valid YAML.
    #[error("cannot parse token cache '{path}'")]
    Parse {
        /// The cache file path.
        path: PathBuf,
        /// The underlying YAML error.
        #[source]
        source: serde_yaml::Error,
    },
    /// The cache contents could not be serialized.
    #[error("cannot serialize token cache")]
    Serialize {
        /// The underlying YAML error.
        #[source]
        source: serde_yaml::Error,
    },
}

/// Resolves a provider's API token using the full priority chain.
///
/// Order: `configured` (the `.tudu.yaml` `token` field) → provider env vars →
/// [`TOKEN_OVERRIDE_ENV`] → `cache` (keyed by `provider_name`).
///
/// `provider_name` is the key the provider is registered under in
/// `.tudu.yaml` (for example `notion` or `my-github`); it identifies the
/// cache slot. Empty tokens at any level are skipped.
pub fn resolve_token(
    configured: Option<&str>,
    kind: ProviderKind,
    cache: Option<&TokenCache>,
    provider_name: &str,
) -> Option<String> {
    if let Some(token) = configured.filter(|token| !token.is_empty()) {
        return Some(token.to_string());
    }
    for env_var in kind.token_env_vars() {
        if let Ok(token) = std::env::var(env_var)
            && !token.is_empty()
        {
            return Some(token);
        }
    }
    if let Ok(token) = std::env::var(TOKEN_OVERRIDE_ENV)
        && !token.is_empty()
    {
        return Some(token);
    }
    cache
        .and_then(|cache| cache.get(provider_name))
        .filter(|token| !token.is_empty())
        .map(str::to_string)
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)
}

#[cfg(unix)]
fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // `mode` only applies when the file is created; tighten an existing one.
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)
}

#[cfg(not(unix))]
fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    fs::write(path, bytes)
}

/// Expands a leading `~` to the user's home directory.
pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if path == "~"
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home);
    }
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// A throwaway directory that deletes itself on drop, mirroring the
    /// integration-test helper without pulling in `tempfile` as a dependency.
    struct TempDir {
        root: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "tudu-tokens-{label}-{}-{unique}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("temp dir can be created");
            Self { root }
        }

        fn join(&self, relative: &str) -> PathBuf {
            self.root.join(relative)
        }

        fn write(&self, relative: &str, contents: &str) -> PathBuf {
            let path = self.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("parent dir can be created");
            }
            std::fs::write(&path, contents).expect("file can be written");
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn loading_a_missing_cache_file_yields_an_empty_cache() {
        let dir = TempDir::new("missing");
        let path = dir.join("does-not-exist.yaml");
        let cache = TokenCache::load(&path).unwrap();
        assert!(cache.is_empty());
        assert_eq!(cache.path(), path);
    }

    #[test]
    fn loading_a_cache_file_reads_provider_tokens() {
        let dir = TempDir::new("read");
        let path = dir.write(
            "authtokens.yaml",
            "notion: secret_notion\ngithub: ghp_secret\n",
        );
        let cache = TokenCache::load(&path).unwrap();
        assert_eq!(cache.get("notion"), Some("secret_notion"));
        assert_eq!(cache.get("github"), Some("ghp_secret"));
        assert_eq!(cache.get("linear"), None);
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn an_empty_cache_file_loads_as_empty() {
        let dir = TempDir::new("empty");
        let path = dir.write("authtokens.yaml", "");
        let cache = TokenCache::load(&path).unwrap();
        assert!(cache.is_empty());
    }

    #[test]
    fn set_and_remove_mutate_the_cache() {
        let dir = TempDir::new("mutate");
        let path = dir.join("cache.yaml");
        let mut cache = TokenCache::load(&path).unwrap();
        cache.set("notion", "token1");
        assert!(cache.contains("notion"));
        assert_eq!(cache.get("notion"), Some("token1"));
        assert_eq!(cache.remove("notion"), Some("token1".to_string()));
        assert!(!cache.contains("notion"));
    }

    #[test]
    fn save_writes_a_yaml_mapping_that_round_trips() {
        let dir = TempDir::new("roundtrip");
        let path = dir.join("nested").join("authtokens.yaml");
        let mut cache = TokenCache {
            path: path.clone(),
            tokens: BTreeMap::new(),
        };
        cache.set("notion", "secret_notion");
        cache.set("github", "ghp_secret");
        cache.save().unwrap();
        assert!(path.is_file());

        let reloaded = TokenCache::load(&path).unwrap();
        assert_eq!(reloaded.get("notion"), Some("secret_notion"));
        assert_eq!(reloaded.get("github"), Some("ghp_secret"));
    }

    #[cfg(unix)]
    #[test]
    fn save_creates_the_file_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("perms-new");
        let path = dir.join("authtokens.yaml");
        let mut cache = TokenCache::load(&path).unwrap();
        cache.set("notion", "secret");

        cache.save().unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn save_tightens_an_existing_world_readable_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("perms-existing");
        let path = dir.write("authtokens.yaml", "");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut cache = TokenCache::load(&path).unwrap();
        cache.set("notion", "secret");

        cache.save().unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn save_creates_a_missing_parent_directory_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("perms-dir");
        let path = dir.join("dot-tudu").join("authtokens.yaml");
        let cache = TokenCache::load(&path).unwrap();

        cache.save().unwrap();

        let mode = std::fs::metadata(dir.join("dot-tudu"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn saving_an_empty_cache_writes_an_empty_file() {
        let dir = TempDir::new("save-empty");
        let path = dir.join("empty.yaml");
        let cache = TokenCache {
            path: path.clone(),
            tokens: BTreeMap::new(),
        };
        cache.save().unwrap();
        assert!(path.is_file());
        let reloaded = TokenCache::load(&path).unwrap();
        assert!(reloaded.is_empty());
    }

    #[test]
    fn resolve_token_prefers_the_configured_token() {
        let cache = TokenCache::default();
        let token = resolve_token(
            Some("from-config"),
            ProviderKind::Notion,
            Some(&cache),
            "notion",
        );
        assert_eq!(token.as_deref(), Some("from-config"));
    }

    #[test]
    fn resolve_token_skips_empty_configured_tokens() {
        let token = resolve_token(Some(""), ProviderKind::Notion, None, "notion");
        assert!(token.is_none(), "empty configured token should be skipped");
    }

    #[test]
    fn resolve_token_falls_back_to_the_cache() {
        let mut cache = TokenCache::default();
        cache.set("my-notion", "cached-token");
        // Use a provider kind whose env vars are very unlikely to be set in the
        // test environment, and no override either.
        let token = resolve_token(None, ProviderKind::Linear, Some(&cache), "my-notion");
        assert_eq!(token.as_deref(), Some("cached-token"));
    }

    #[test]
    fn resolve_token_returns_none_when_nothing_is_available() {
        let token = resolve_token(None, ProviderKind::Linear, None, "linear");
        assert!(token.is_none());
    }

    #[test]
    fn expand_tilde_replaces_a_leading_tilde_with_home() {
        let saved = std::env::var("HOME").ok();
        unsafe {
            std::env::set_var("HOME", "/tmp/test-home");
        }
        assert_eq!(expand_tilde("~/tudu"), PathBuf::from("/tmp/test-home/tudu"));
        assert_eq!(expand_tilde("~"), PathBuf::from("/tmp/test-home"));
        assert_eq!(
            expand_tilde("/absolute/path"),
            PathBuf::from("/absolute/path")
        );
        assert_eq!(
            expand_tilde("relative/path"),
            PathBuf::from("relative/path")
        );
        unsafe {
            if let Some(home) = saved {
                std::env::set_var("HOME", home);
            }
        }
    }

    #[test]
    fn invalid_yaml_reports_a_parse_error() {
        let dir = TempDir::new("bad-yaml");
        let path = dir.write("authtokens.yaml", ": not valid: yaml: [[[");
        let error = TokenCache::load(&path).unwrap_err();
        assert!(matches!(error, TokenCacheError::Parse { .. }));
    }
}
