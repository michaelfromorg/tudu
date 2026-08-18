//! Command-line interface: argument parsing and command execution.

use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::Parser;

use crate::config::{Config, OutputFormat, ProviderConfig};
use crate::error::TuduError;
use crate::output;
use crate::parser::TodoItem;
use crate::providers::{IssueProvider, NotionProvider};
use crate::scanner;

/// Keep TODO comments in sync with your issue tracker.
#[derive(Parser, Debug)]
#[command(name = "tudu", version, about, long_about = None)]
pub struct Args {
    /// File or directory to scan
    #[arg(value_name = "PATH")]
    pub path: PathBuf,

    /// Show verbose output
    #[arg(short, long)]
    pub verbose: bool,

    /// Output format: standard or json (overrides config)
    #[arg(long, value_name = "FORMAT")]
    pub format: Option<String>,

    /// Configuration file to use (defaults to <basepath>/.tudu.yaml)
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Directory that relative configuration paths resolve against
    #[arg(long, value_name = "DIR")]
    pub basepath: Option<PathBuf>,
}

impl Args {
    /// The directory used to look up the default configuration file.
    ///
    /// Without `--basepath` the scanned path decides: a directory is its own
    /// base and a file uses the directory holding it, so `tudu <dir>` picks up
    /// `<dir>/.tudu.yaml` instead of a configuration file from wherever the
    /// command happened to be started.
    pub fn basepath(&self) -> &Path {
        if let Some(basepath) = self.basepath.as_deref() {
            return basepath;
        }
        if self.path.is_dir() {
            return &self.path;
        }
        match self.path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        }
    }
}

/// Runs the CLI: loads configuration, scans, reports, and validates.
pub async fn run(args: &Args) -> anyhow::Result<()> {
    let config = Config::load(args.config.as_deref(), args.basepath())
        .context("failed to load configuration")?;

    let format = resolve_format(args, &config)?;
    let verbose = resolve_verbose(args, &config);

    let options = scanner::ScanOptions::from_config(&config.scan);
    tracing::debug!(
        ignore = ?options.ignore,
        include = ?options.include,
        case_insensitive = options.case_insensitive,
        "scan options"
    );

    let todos = scanner::scan_path_with(&args.path, &options)
        .with_context(|| format!("failed to scan '{}'", args.path.display()))?;

    let report = output::render_report(&todos, format, verbose)?;
    print!("{report}");

    validate_against_providers(&config, &todos).await;
    Ok(())
}

/// Resolves the output format: the `--format` flag wins over config.
pub fn resolve_format(args: &Args, config: &Config) -> Result<OutputFormat, TuduError> {
    match args.format.as_deref() {
        Some(value) => value.parse().map_err(|_| TuduError::InvalidOutputFormat {
            value: value.to_string(),
        }),
        None => Ok(config.output.format),
    }
}

/// Resolves verbosity: either the flag or the config setting enables it.
pub fn resolve_verbose(args: &Args, config: &Config) -> bool {
    args.verbose || config.output.verbose
}

/// Checks tracked TODOs against the configured providers.
///
/// Findings are reported through `tracing` (stderr) so that stdout stays a clean
/// report; turning these into scan failures is part of the provider milestone.
async fn validate_against_providers(config: &Config, todos: &[TodoItem]) {
    let tracked: Vec<&str> = todos.iter().filter_map(TodoItem::issue_ref).collect();
    if tracked.is_empty() || config.providers.is_empty() {
        return;
    }

    for (name, provider_config) in &config.providers {
        let ProviderConfig::Notion(notion) = provider_config else {
            tracing::debug!(provider = name, "validation not implemented for provider");
            continue;
        };

        let provider = match NotionProvider::from_config(notion) {
            Ok(provider) => provider,
            Err(error) => {
                tracing::warn!(provider = name, %error, "skipping provider validation");
                continue;
            }
        };

        for reference in &tracked {
            match provider.issue_exists(reference).await {
                Ok(true) => tracing::debug!(provider = name, reference, "issue exists"),
                Ok(false) => tracing::warn!(provider = name, reference, "issue does not exist"),
                Err(error) => {
                    tracing::warn!(provider = name, reference, %error, "issue lookup failed");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args_for(format: Option<&str>, verbose: bool) -> Args {
        Args {
            path: PathBuf::from("."),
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
            resolve_format(&args_for(Some("json"), false), &config).unwrap(),
            OutputFormat::Json
        );
    }

    #[test]
    fn format_falls_back_to_config() {
        let config = Config::from_yaml_str("output:\n  format: json\n").unwrap();
        assert_eq!(
            resolve_format(&args_for(None, false), &config).unwrap(),
            OutputFormat::Json
        );
    }

    #[test]
    fn unknown_format_is_rejected() {
        let error = resolve_format(&args_for(Some("xml"), false), &Config::default())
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

        assert!(!resolve_verbose(&args_for(None, false), &quiet));
        assert!(resolve_verbose(&args_for(None, true), &quiet));
        assert!(resolve_verbose(&args_for(None, false), &loud));
    }

    #[test]
    fn basepath_defaults_to_the_current_directory() {
        assert_eq!(args_for(None, false).basepath(), Path::new("."));
    }
}
