//! Which files a scan reads.
//!
//! The walker wraps the `ignore` crate, so a scan honours the same rules a
//! developer already relies on:
//!
//! 1. `.gitignore` files (also outside a git checkout, see [`for_each_file`]),
//! 2. `.tuduignore` files, read exactly like a `.gitignore`,
//! 3. `scan.ignore` globs from `.tudu.yaml`,
//! 4. the optional `scan.include` allowlist from `.tudu.yaml`,
//! 5. the language registry, which decides whether a file can be read at all.
//!
//! Directories are walked on several threads. Because the traversal order of a
//! parallel walk is not stable, callers that report results sort them
//! themselves; [`walk_files`] does that for paths and
//! [`crate::scanner::scan_path`] does it for TODOs.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::{WalkBuilder, WalkState};

use crate::config::ScanConfig;
use crate::error::{Result, TuduError};
use crate::parser::ParseOptions;
use crate::scanner::languages;

/// Ignore file read in addition to `.gitignore`, with the same syntax.
pub const TUDU_IGNORE_FILE: &str = ".tuduignore";

/// The file-discovery settings of one scan.
///
/// Built from the `scan` section of `.tudu.yaml` with
/// [`ScanOptions::from_config`]; [`ScanOptions::default`] matches the
/// documented configuration defaults (no extra globs, no allowlist, and
/// case-sensitive matching).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanOptions {
    /// Extra ignore globs, applied on top of `.gitignore` and `.tuduignore`.
    pub ignore: Vec<String>,
    /// Optional allowlist; when non-empty only matching files are scanned.
    pub include: Vec<String>,
    /// Whether extension, glob, and marker matching ignore case.
    pub case_insensitive: bool,
    /// Worker threads used to walk directories; `None` picks a default.
    pub threads: Option<usize>,
}

impl ScanOptions {
    /// The options described by the `scan` section of a configuration file.
    pub fn from_config(scan: &ScanConfig) -> Self {
        Self {
            ignore: scan.ignore.clone(),
            include: scan.include.clone(),
            case_insensitive: scan.match_case_insensitive,
            threads: None,
        }
    }

    /// Runs the walk with a fixed number of threads.
    pub fn with_threads(mut self, threads: usize) -> Self {
        self.threads = Some(threads.max(1));
        self
    }

    /// Whether markers must be spelled `TODO`/`FIXME` in upper case.
    ///
    /// This is the inverse of `scan.match_case_insensitive`, whose documented
    /// default (`false`) reports only the conventional spelling.
    pub fn case_sensitive_markers(&self) -> bool {
        !self.case_insensitive
    }

    /// The parser options implied by this scan's case policy.
    pub fn parse_options(&self) -> ParseOptions {
        ParseOptions {
            case_insensitive: self.case_insensitive,
        }
    }
}

/// Decides which paths a scan may read.
#[derive(Debug)]
struct PathFilters {
    root: PathBuf,
    ignore: Gitignore,
    include: Gitignore,
    include_active: bool,
    case_insensitive: bool,
}

impl PathFilters {
    fn new(root: &Path, options: &ScanOptions) -> Result<Self> {
        Ok(Self {
            root: root.to_path_buf(),
            ignore: build_matcher(&options.ignore, "scan.ignore", options.case_insensitive)?,
            include: build_matcher(&options.include, "scan.include", options.case_insensitive)?,
            include_active: !options.include.is_empty(),
            case_insensitive: options.case_insensitive,
        })
    }

    /// The path of `path` relative to the scanned root, which is what the
    /// configured globs are written against.
    ///
    /// `None` for the root itself and for anything that cannot be expressed
    /// relative to it; the matchers only accept relative paths.
    fn relative<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        let relative = path.strip_prefix(&self.root).unwrap_or(path);
        if relative.as_os_str().is_empty() || relative.has_root() {
            return None;
        }
        Some(relative)
    }

    /// Whether `scan.ignore` excludes this entry (or one of its parents).
    fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        self.relative(path).is_some_and(|relative| {
            self.ignore
                .matched_path_or_any_parents(relative, is_dir)
                .is_ignore()
        })
    }

    /// Whether `scan.include` allows this file.
    ///
    /// An allowlist only narrows a scan: a file excluded by `.gitignore`,
    /// `.tuduignore`, or `scan.ignore` stays excluded even when an include
    /// pattern matches it, because those rules are applied by the walk before
    /// this check ever runs.
    fn is_included(&self, path: &Path) -> bool {
        if !self.include_active {
            return true;
        }
        self.relative(path).is_some_and(|relative| {
            self.include
                .matched_path_or_any_parents(relative, false)
                .is_ignore()
        })
    }

    /// Whether the language registry claims this file.
    fn is_scannable(&self, path: &Path) -> bool {
        languages::is_supported_path_with_case(path, self.case_insensitive)
    }
}

/// Compiles configured globs into a `.gitignore`-style matcher.
///
/// Patterns are matched against paths relative to the scanned root, so the
/// matcher itself is rooted at the empty path.
fn build_matcher(patterns: &[String], setting: &str, case_insensitive: bool) -> Result<Gitignore> {
    let mut builder = GitignoreBuilder::new("");
    builder
        .case_insensitive(case_insensitive)
        .map_err(|err| invalid_pattern(setting, "<case policy>", err))?;

    for pattern in patterns {
        builder
            .add_line(None, pattern)
            .map_err(|err| invalid_pattern(setting, pattern, err))?;
    }

    builder
        .build()
        .map_err(|err| invalid_pattern(setting, "<all patterns>", err))
}

fn invalid_pattern(setting: &str, pattern: &str, err: ignore::Error) -> TuduError {
    TuduError::config_invalid(format!("invalid `{setting}` pattern '{pattern}': {err}"))
}

/// Visits every scannable file below `root` and collects what `visit` returns.
///
/// `.gitignore` files are honoured even outside a git checkout, so a scan of an
/// exported tree or a test fixture behaves like a scan of a real repository.
/// Unreadable directory entries are reported through `tracing` and skipped, so
/// one bad entry never aborts a whole-tree walk.
///
/// The walk runs on several threads and the returned order is therefore
/// unspecified; callers that report results must sort them.
pub fn for_each_file<F, T>(root: &Path, options: &ScanOptions, visit: F) -> Result<Vec<T>>
where
    F: Fn(&Path) -> Option<T> + Sync,
    T: Send,
{
    let filters = PathFilters::new(root, options)?;
    let mut builder = WalkBuilder::new(root);
    builder
        .add_custom_ignore_filename(TUDU_IGNORE_FILE)
        .require_git(false)
        .follow_links(false);
    if let Some(threads) = options.threads {
        builder.threads(threads.max(1));
    }

    let collected: Mutex<Vec<T>> = Mutex::new(Vec::new());
    let filters = &filters;
    let visit = &visit;
    let collected_ref = &collected;

    builder.build_parallel().run(|| {
        Box::new(move |entry| {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(%error, "skipping unreadable directory entry");
                    return WalkState::Continue;
                }
            };

            let path = entry.path();
            let Some(file_type) = entry.file_type() else {
                return WalkState::Continue;
            };

            if file_type.is_dir() {
                if filters.is_ignored(path, true) {
                    tracing::debug!(path = %path.display(), "skipping ignored directory");
                    return WalkState::Skip;
                }
                return WalkState::Continue;
            }
            if !file_type.is_file() {
                tracing::trace!(path = %path.display(), "skipping non-regular file");
                return WalkState::Continue;
            }
            if filters.is_ignored(path, false) {
                tracing::debug!(path = %path.display(), "skipping ignored file");
                return WalkState::Continue;
            }
            if !filters.is_included(path) {
                tracing::debug!(path = %path.display(), "skipping file outside scan.include");
                return WalkState::Continue;
            }
            if !filters.is_scannable(path) {
                tracing::trace!(path = %path.display(), "skipping unsupported file type");
                return WalkState::Continue;
            }

            warn_on_lossy_path(path);
            if let Some(value) = visit(path) {
                collected_ref
                    .lock()
                    .expect("scan result mutex is not poisoned")
                    .push(value);
            }
            WalkState::Continue
        })
    });

    Ok(collected
        .into_inner()
        .expect("scan result mutex is not poisoned"))
}

/// The scannable files below `root`, sorted by path.
pub fn walk_files(root: &Path, options: &ScanOptions) -> Result<Vec<PathBuf>> {
    let mut files = for_each_file(root, options, |path| Some(path.to_path_buf()))?;
    files.sort();
    Ok(files)
}

/// Warns that a path cannot be rendered losslessly.
///
/// Paths are not required to be UTF-8. Such a file is still scanned, but every
/// textual representation of its path (standard output, JSON, patches) replaces
/// the invalid bytes, so the diagnostic tells the user which file is affected.
fn warn_on_lossy_path(path: &Path) {
    if path.to_str().is_none() {
        tracing::warn!(
            path = %path.display(),
            "path is not valid UTF-8; it is reported with replacement characters"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(ignore: &[&str], include: &[&str]) -> ScanOptions {
        ScanOptions {
            ignore: ignore.iter().map(|value| value.to_string()).collect(),
            include: include.iter().map(|value| value.to_string()).collect(),
            ..ScanOptions::default()
        }
    }

    fn filters(ignore: &[&str], include: &[&str]) -> PathFilters {
        PathFilters::new(Path::new("repo"), &options(ignore, include)).expect("valid patterns")
    }

    #[test]
    fn defaults_match_the_documented_configuration() {
        let defaults = ScanOptions::from_config(&ScanConfig::default());
        assert_eq!(defaults, ScanOptions::default());
        assert!(defaults.ignore.is_empty());
        assert!(defaults.include.is_empty());
        assert!(!defaults.case_insensitive);
        assert!(defaults.case_sensitive_markers());
    }

    #[test]
    fn options_come_from_the_scan_section() {
        let config = ScanConfig {
            ignore: vec!["vendor/**".to_string()],
            include: vec!["src/**".to_string()],
            match_case_insensitive: true,
        };
        let options = ScanOptions::from_config(&config);
        assert_eq!(options.ignore, ["vendor/**"]);
        assert_eq!(options.include, ["src/**"]);
        assert!(options.case_insensitive);
        assert!(!options.case_sensitive_markers());
        assert_eq!(options.with_threads(0).threads, Some(1));
    }

    /// VAL-SCAN-004
    #[test]
    fn ignore_globs_match_relative_paths_and_directories() {
        let filters = filters(
            &["vendor/**", "**/*.generated.rs", "fixtures/ignored.*"],
            &[],
        );

        assert!(filters.is_ignored(Path::new("repo/vendor/lib/mod.rs"), false));
        assert!(filters.is_ignored(Path::new("repo/src/api.generated.rs"), false));
        assert!(filters.is_ignored(Path::new("repo/fixtures/ignored.py"), false));
        assert!(!filters.is_ignored(Path::new("repo/src/lib.rs"), false));
        assert!(!filters.is_ignored(Path::new("repo/fixtures/kept.py"), false));
    }

    /// VAL-SCAN-004
    #[test]
    fn ignoring_a_directory_prunes_its_children() {
        let filters = filters(&["target/"], &[]);
        assert!(filters.is_ignored(Path::new("repo/target"), true));
        assert!(filters.is_ignored(Path::new("repo/target/debug/build.rs"), false));
        assert!(!filters.is_ignored(Path::new("repo/src/target.rs"), false));
    }

    /// VAL-SCAN-004
    #[test]
    fn negated_ignore_globs_restore_a_file() {
        let filters = filters(&["generated/**", "!generated/keep.rs"], &[]);
        assert!(filters.is_ignored(Path::new("repo/generated/drop.rs"), false));
        assert!(!filters.is_ignored(Path::new("repo/generated/keep.rs"), false));
    }

    /// VAL-SCAN-005
    #[test]
    fn an_empty_include_list_allows_every_file() {
        let filters = filters(&[], &[]);
        assert!(filters.is_included(Path::new("repo/src/lib.rs")));
        assert!(filters.is_included(Path::new("repo/anything.py")));
    }

    /// VAL-SCAN-005
    #[test]
    fn an_include_list_allows_only_matching_files() {
        let filters = filters(&[], &["src/**", "*.md"]);
        assert!(filters.is_included(Path::new("repo/src/lib.rs")));
        assert!(filters.is_included(Path::new("repo/src/deep/mod.rs")));
        assert!(filters.is_included(Path::new("repo/README.md")));
        assert!(!filters.is_included(Path::new("repo/tests/cli.rs")));
    }

    #[test]
    fn the_scanned_root_itself_is_never_filtered() {
        let filters = filters(&["repo"], &["nothing/**"]);
        assert!(!filters.is_ignored(Path::new("repo"), true));
        assert!(filters.relative(Path::new("repo")).is_none());
    }

    #[test]
    fn case_policy_applies_to_globs_and_extensions() {
        let sensitive = PathFilters::new(Path::new("repo"), &options(&["vendor/**"], &[]))
            .expect("valid patterns");
        assert!(!sensitive.is_ignored(Path::new("repo/VENDOR/lib.rs"), false));
        assert!(!sensitive.is_scannable(Path::new("repo/lib.RS")));

        let insensitive = PathFilters::new(
            Path::new("repo"),
            &ScanOptions {
                case_insensitive: true,
                ..options(&["vendor/**"], &[])
            },
        )
        .expect("valid patterns");
        assert!(insensitive.is_ignored(Path::new("repo/VENDOR/lib.rs"), false));
        assert!(insensitive.is_scannable(Path::new("repo/lib.RS")));
    }

    #[test]
    fn invalid_globs_are_reported_as_configuration_errors() {
        let error = PathFilters::new(Path::new("repo"), &options(&["src/{a,b"], &[]))
            .expect_err("an unclosed alternate group is rejected");
        assert!(
            matches!(error, TuduError::ConfigInvalid { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("scan.ignore"), "{error}");
    }

    #[test]
    fn paths_outside_the_scanned_root_are_not_matched() {
        let filters = filters(&["**/*.rs"], &["**/*.rs"]);
        assert!(!filters.is_ignored(Path::new("/elsewhere/lib.rs"), false));
        assert!(!filters.is_included(Path::new("/elsewhere/lib.rs")));
    }

    #[test]
    fn walking_a_directory_lists_supported_files_in_order() {
        let files = walk_files(Path::new("tests/fixtures/repo"), &ScanOptions::default())
            .expect("walk succeeds");
        let names: Vec<String> = files
            .iter()
            .map(|path| path.display().to_string())
            .collect();

        assert_eq!(
            names,
            [
                "tests/fixtures/repo/app.py",
                "tests/fixtures/repo/index.html",
                "tests/fixtures/repo/main.js",
                "tests/fixtures/repo/test.rs",
            ]
        );
    }

    #[test]
    fn walking_is_deterministic_across_thread_counts() {
        let single = walk_files(
            Path::new("tests/fixtures/languages"),
            &ScanOptions::default().with_threads(1),
        )
        .expect("walk succeeds");
        let many = walk_files(
            Path::new("tests/fixtures/languages"),
            &ScanOptions::default().with_threads(8),
        )
        .expect("walk succeeds");

        assert_eq!(single, many);
        assert!(!single.is_empty());
    }
}
