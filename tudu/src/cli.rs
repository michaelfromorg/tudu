//! Command-line interface: argument parsing and command execution.

use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{Parser, Subcommand};

use crate::config::{Config, DEFAULT_CONFIG_FILE, OutputFormat, ProviderConfig, ProviderKind};
use crate::error::TuduError;
use crate::output::{self, ValidationEntry, ValidationKind};
use crate::parser::TodoItem;
use crate::providers::{
    GithubProvider, GitlabProvider, JiraProvider, LinearProvider, NotionProvider, ProviderEntry,
    ProviderRegistry, Route,
};
use crate::scanner;

/// Keep TODO comments in sync with your issue tracker.
#[derive(Parser, Debug)]
#[command(name = "tudu", version, about, long_about = None)]
pub struct Args {
    #[command(subcommand)]
    pub command: Command,
}

/// Available subcommands.
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Scan a file or directory for TODO comments and validate tracked references.
    Scan(ScanArgs),
}

/// Arguments for the `tudu scan` subcommand.
#[derive(Parser, Debug, Clone)]
pub struct ScanArgs {
    /// File or directory to scan (defaults to the current directory).
    #[arg(value_name = "PATH")]
    pub path: Option<PathBuf>,

    /// Show verbose output (per-TODO reference, attributes, and full line content).
    #[arg(short, long)]
    pub verbose: bool,

    /// Output format: standard or json (overrides config).
    #[arg(long, value_name = "FORMAT")]
    pub format: Option<String>,

    /// Configuration file to use (defaults to <basepath>/.tudu.yaml).
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Directory that relative configuration paths resolve against.
    #[arg(long, value_name = "DIR")]
    pub basepath: Option<PathBuf>,
}

impl ScanArgs {
    /// The path to scan, defaulting to the current directory.
    pub fn scan_path(&self) -> PathBuf {
        self.path.clone().unwrap_or_else(|| PathBuf::from("."))
    }

    /// The directory used to look up the default configuration file.
    ///
    /// Without `--basepath` the scanned path decides: a directory is its own
    /// base and a file uses the directory holding it, so `tudu scan <dir>`
    /// picks up `<dir>/.tudu.yaml` instead of a configuration file from wherever
    /// the command happened to be started.
    pub fn basepath(&self) -> PathBuf {
        if let Some(basepath) = &self.basepath {
            return basepath.clone();
        }
        let path = self.scan_path();
        if path.is_dir() {
            return path;
        }
        match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => PathBuf::from("."),
        }
    }

    /// Whether verbose output was requested on the command line.
    pub fn verbose(&self) -> bool {
        self.verbose
    }
}

impl Args {
    /// Whether any subcommand requested verbose output.
    pub fn verbose(&self) -> bool {
        match &self.command {
            Command::Scan(scan) => scan.verbose,
        }
    }
}

/// Runs the CLI: loads configuration, scans, reports, and validates.
pub async fn run(args: &Args) -> anyhow::Result<()> {
    match &args.command {
        Command::Scan(scan_args) => run_scan(scan_args).await,
    }
}

/// Runs the `tudu scan` subcommand.
async fn run_scan(args: &ScanArgs) -> anyhow::Result<()> {
    let basepath = args.basepath();
    let config =
        Config::load(args.config.as_deref(), &basepath).context("failed to load configuration")?;

    let format = resolve_format(args, &config)?;
    let verbose = resolve_verbose(args, &config);

    let no_config = args.config.is_none() && !basepath.join(DEFAULT_CONFIG_FILE).is_file();

    let options = scanner::ScanOptions::from_config(&config.scan);
    tracing::debug!(
        ignore = ?options.ignore,
        include = ?options.include,
        case_insensitive = options.case_insensitive,
        "scan options"
    );

    let scan_path = args.scan_path();
    let todos = scanner::scan_path_with(&scan_path, &options)
        .with_context(|| format!("failed to scan '{}'", scan_path.display()))?;

    let validation = validate_against_providers(&config, &todos).await;

    let report = output::render_report_with_basepath(
        &todos,
        &validation,
        format,
        verbose,
        no_config,
        basepath_for_report(args, &basepath),
    )?;
    print!("{report}");

    let has_malformed = todos.iter().any(|todo| todo.is_malformed());
    if has_malformed || !validation.is_empty() {
        let malformed_count = todos.iter().filter(|todo| todo.is_malformed()).count();
        return Err(anyhow::anyhow!(
            "scan found {malformed_count} malformed TODO(s) and {} validation error(s)",
            validation.len()
        ));
    }

    Ok(())
}

/// Returns the basepath to strip from reported paths, if any.
fn basepath_for_report<'a>(args: &ScanArgs, basepath: &'a Path) -> Option<&'a Path> {
    if args.basepath.is_some() {
        Some(basepath)
    } else {
        None
    }
}

/// Resolves the output format: the `--format` flag wins over config.
pub fn resolve_format(args: &ScanArgs, config: &Config) -> Result<OutputFormat, TuduError> {
    match args.format.as_deref() {
        Some(value) => value.parse().map_err(|_| TuduError::InvalidOutputFormat {
            value: value.to_string(),
        }),
        None => Ok(config.output.format),
    }
}

/// Resolves verbosity: either the flag or the config setting enables it.
pub fn resolve_verbose(args: &ScanArgs, config: &Config) -> bool {
    args.verbose || config.output.verbose
}

/// Validates tracked TODOs against the configured providers.
///
/// Returns a list of validation entries for TODOs whose references could not be
/// confirmed as open issues. When no providers are configured, tracked TODOs
/// are reported as unvalidated (the list is empty).
async fn validate_against_providers(config: &Config, todos: &[TodoItem]) -> Vec<ValidationEntry> {
    let tracked: Vec<&TodoItem> = todos.iter().filter(|todo| todo.is_tracked()).collect();
    if tracked.is_empty() || config.providers.is_empty() {
        return Vec::new();
    }

    let registry = match build_validation_registry(config) {
        Ok(registry) => registry,
        Err(error) => {
            // A provider failed to construct (missing token, bad config). Report
            // it against every tracked TODO so the user sees the failure.
            return tracked
                .iter()
                .map(|todo| ValidationEntry {
                    kind: ValidationKind::ProviderError(error.to_string()),
                    file: todo.file_path.clone(),
                    line: todo.line_number,
                    reference: todo.issue_ref().unwrap_or("").to_string(),
                    content: todo.line_content.clone(),
                    provider: "configuration".to_string(),
                })
                .collect();
        }
    };

    if registry.is_empty() {
        return Vec::new();
    }

    let mut entries = Vec::new();
    for todo in &tracked {
        let Some(reference) = todo.issue_ref() else {
            continue;
        };

        match registry.route(reference) {
            Route::Hit(entry) => match entry.provider.fetch(reference).await {
                Ok(issue) => {
                    if issue.state.is_closed() {
                        entries.push(ValidationEntry {
                            kind: ValidationKind::Closed,
                            file: todo.file_path.clone(),
                            line: todo.line_number,
                            reference: reference.to_string(),
                            content: todo.line_content.clone(),
                            provider: entry.name.clone(),
                        });
                    }
                    // Open issues are clean: no entry.
                }
                Err(error) if error.is_not_found() => {
                    entries.push(ValidationEntry {
                        kind: ValidationKind::NotFound,
                        file: todo.file_path.clone(),
                        line: todo.line_number,
                        reference: reference.to_string(),
                        content: todo.line_content.clone(),
                        provider: entry.name.clone(),
                    });
                }
                Err(error) => {
                    entries.push(ValidationEntry {
                        kind: ValidationKind::ProviderError(error.to_string()),
                        file: todo.file_path.clone(),
                        line: todo.line_number,
                        reference: reference.to_string(),
                        content: todo.line_content.clone(),
                        provider: entry.name.clone(),
                    });
                }
            },
            Route::MissingProvider(kind) => {
                tracing::debug!(
                    reference,
                    provider_kind = kind.as_str(),
                    "no provider configured for reference; skipping validation"
                );
            }
            Route::UnknownPrefix(_) | Route::Unroutable => {
                // A reference we can't route is left unvalidated rather than
                // reported as an error: the full multi-provider integration
                // (m2-linear-integration) decides how to surface these.
                tracing::debug!(reference, "unroutable reference; skipping validation");
            }
        }
    }

    entries
}

/// Builds a validation registry from the configuration.
///
/// Providers that can be instantiated today (Notion and GitHub) are included;
/// other kinds are added by their own features. Returns an error when a
/// provider's configuration is present but cannot be built (missing token,
/// bad database).
fn build_validation_registry(
    config: &Config,
) -> Result<ProviderRegistry, crate::providers::ProviderError> {
    let mut registry = ProviderRegistry::new();
    for (name, provider_config) in &config.providers {
        match provider_config {
            ProviderConfig::Notion(notion) => {
                let provider = NotionProvider::from_config(notion)?;
                let prefixes: Vec<String> = notion
                    .databases
                    .values()
                    .filter_map(|database| database.prefix.clone())
                    .collect();
                let mut entry = ProviderEntry::new(
                    name.clone(),
                    ProviderKind::Notion,
                    std::sync::Arc::new(provider),
                );
                for prefix in prefixes {
                    entry = entry.with_prefix(prefix);
                }
                registry.push(entry);
            }
            ProviderConfig::Github(github) => {
                let provider = GithubProvider::new(github)?;
                let entry = ProviderEntry::new(
                    name.clone(),
                    ProviderKind::Github,
                    std::sync::Arc::new(provider),
                );
                registry.push(entry);
            }
            ProviderConfig::Gitlab(gitlab) => {
                let provider = GitlabProvider::new(gitlab)?;
                let entry = ProviderEntry::new(
                    name.clone(),
                    ProviderKind::Gitlab,
                    std::sync::Arc::new(provider),
                );
                registry.push(entry);
            }
            ProviderConfig::Jira(jira) => {
                let provider = JiraProvider::new(jira)?;
                let entry = ProviderEntry::new(
                    name.clone(),
                    ProviderKind::Jira,
                    std::sync::Arc::new(provider),
                );
                registry.push(entry);
            }
            ProviderConfig::Linear(linear) => {
                let provider = LinearProvider::new(linear)?;
                let entry = ProviderEntry::new(
                    name.clone(),
                    ProviderKind::Linear,
                    std::sync::Arc::new(provider),
                );
                registry.push(entry);
            }
        }
    }
    Ok(registry)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan_args(format: Option<&str>, verbose: bool) -> ScanArgs {
        ScanArgs {
            path: Some(PathBuf::from(".")),
            verbose,
            format: format.map(str::to_string),
            config: None,
            basepath: None,
        }
    }

    #[test]
    fn format_flag_overrides_config() {
        let config = Config::from_yaml_str("output:\n  format: standard\n").unwrap();
        assert_eq!(
            resolve_format(&scan_args(Some("json"), false), &config).unwrap(),
            OutputFormat::Json
        );
    }

    #[test]
    fn format_falls_back_to_config() {
        let config = Config::from_yaml_str("output:\n  format: json\n").unwrap();
        assert_eq!(
            resolve_format(&scan_args(None, false), &config).unwrap(),
            OutputFormat::Json
        );
    }

    #[test]
    fn unknown_format_is_rejected() {
        let error = resolve_format(&scan_args(Some("xml"), false), &Config::default())
            .expect_err("must fail");
        assert!(
            matches!(error, TuduError::InvalidOutputFormat { .. }),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "unknown output format 'xml'; expected 'standard' or 'json'"
        );
    }

    #[test]
    fn verbose_comes_from_either_flag_or_config() {
        let quiet = Config::default();
        let loud = Config::from_yaml_str("output:\n  verbose: true\n").unwrap();

        assert!(!resolve_verbose(&scan_args(None, false), &quiet));
        assert!(resolve_verbose(&scan_args(None, true), &quiet));
        assert!(resolve_verbose(&scan_args(None, false), &loud));
    }

    #[test]
    fn basepath_defaults_to_the_current_directory() {
        assert_eq!(scan_args(None, false).basepath(), PathBuf::from("."));
    }

    #[test]
    fn scan_path_defaults_to_cwd() {
        assert_eq!(scan_args(None, false).scan_path(), PathBuf::from("."));
    }

    #[test]
    fn basepath_uses_explicit_basepath_when_provided() {
        let args = ScanArgs {
            path: Some(PathBuf::from("src")),
            verbose: false,
            format: None,
            config: None,
            basepath: Some(PathBuf::from("/custom")),
        };
        assert_eq!(args.basepath(), PathBuf::from("/custom"));
    }

    #[test]
    fn basepath_uses_file_parent_for_single_file() {
        let args = ScanArgs {
            path: Some(PathBuf::from("src/lib.rs")),
            verbose: false,
            format: None,
            config: None,
            basepath: None,
        };
        assert_eq!(args.basepath(), PathBuf::from("src"));
    }
}
