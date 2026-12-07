//! Command-line interface: argument parsing and command execution.

use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{Parser, Subcommand};

use crate::config::{Config, DEFAULT_CONFIG_FILE, OutputFormat, ProviderConfig, ProviderKind};
use crate::error::TuduError;
use crate::output::{self, ValidationEntry, ValidationKind};
use crate::parser::TodoItem;
use crate::providers::{
    FetchOutcome, GithubProvider, GitlabProvider, JiraProvider, LinearProvider, NotionProvider,
    ProviderEntry, ProviderRegistry, Route,
};
use crate::scanner;
use crate::state::StateFile;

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
    /// Reconcile TODO comments with issue tracker state.
    Sync(SyncArgs),
    /// File untracked TODOs as issues in the configured tracker.
    File(FileArgs),
    /// Add or update a tracked TODO at a specific file/line location.
    Link(LinkArgs),
    /// Report drift between TODOs and issue tracker state (read-only).
    Status(StatusArgs),
    /// Store or forget provider tokens in the token cache.
    #[command(subcommand)]
    Auth(AuthCommand),
}

/// `tudu auth` subcommands.
#[derive(Subcommand, Debug, Clone)]
pub enum AuthCommand {
    /// Save a provider's token, read from stdin, to the token cache.
    Set(AuthArgs),
    /// Remove a provider's token from the token cache.
    Remove(AuthArgs),
}

/// Arguments for `tudu auth set` and `tudu auth remove`.
#[derive(Parser, Debug, Clone)]
pub struct AuthArgs {
    /// The provider's name in `.tudu.yaml` (e.g. `notion` or `my-github`).
    #[arg(value_name = "PROVIDER")]
    pub provider: String,

    /// Configuration file to use (defaults to `<basepath>`/.tudu.yaml).
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Directory to look for `.tudu.yaml` in (defaults to the current directory).
    #[arg(long, value_name = "DIR")]
    pub basepath: Option<PathBuf>,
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

    /// Configuration file to use (defaults to `<basepath>`/.tudu.yaml).
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Directory that relative configuration paths resolve against.
    #[arg(long, value_name = "DIR")]
    pub basepath: Option<PathBuf>,
}

/// Arguments for the `tudu sync` subcommand.
#[derive(Parser, Debug, Clone)]
pub struct SyncArgs {
    /// File or directory to sync (defaults to the current directory).
    #[arg(value_name = "PATH")]
    pub path: Option<PathBuf>,

    /// Show the planned changes without writing files or posting tracker updates.
    /// (This is the default; `--apply` overrides it.)
    #[arg(long)]
    pub dry_run: bool,

    /// Apply planned changes: edit files in place and post tracker updates.
    #[arg(long)]
    pub apply: bool,

    /// Where TODO text updates come from: none, issue, or comment (overrides
    /// config `sync.update_from`).
    #[arg(long, value_name = "SOURCE")]
    pub update_from: Option<String>,

    /// What happens to an issue whose TODO was deleted: ask, never, or always
    /// (overrides config `sync.close_on_todo_delete`). With `ask`, `--apply`
    /// prompts per issue when stdin is a terminal and defers otherwise.
    #[arg(long, value_name = "POLICY")]
    pub close_on_todo_delete: Option<String>,

    /// Approve every `ask` close without prompting.
    #[arg(short, long)]
    pub yes: bool,

    /// File issues for plain untracked TODOs too (overrides config
    /// `sync.create_on_missing`).
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true"
    )]
    pub create_on_missing: Option<bool>,

    /// Make two-way sync the default direction for TODOs without a `bidir` or
    /// `one_way` attribute (overrides config `sync.default_direction`).
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true"
    )]
    pub bidir_default: Option<bool>,

    /// Show verbose output (per-file/provider planning details).
    #[arg(short, long)]
    pub verbose: bool,

    /// Output format: standard or json (overrides config).
    #[arg(long, value_name = "FORMAT")]
    pub format: Option<String>,

    /// Configuration file to use (defaults to `<basepath>`/.tudu.yaml).
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Directory that relative configuration paths resolve against.
    #[arg(long, value_name = "DIR")]
    pub basepath: Option<PathBuf>,
}

/// Arguments for the `tudu file` subcommand.
#[derive(Parser, Debug, Clone)]
pub struct FileArgs {
    /// File or directory to file TODOs from (defaults to the current directory).
    #[arg(value_name = "PATH")]
    pub path: Option<PathBuf>,

    /// Database to file issues into (overrides the TODO's `db` attribute and
    /// the configured `default_database`).
    #[arg(long, value_name = "NAME")]
    pub db: Option<String>,

    /// Prompt per-TODO before filing (batch mode is the default).
    #[arg(short, long)]
    pub interactive: bool,

    /// Apply: create issues and rewrite TODOs in place. Without this flag,
    /// patches are written but no issues are created.
    #[arg(long)]
    pub apply: bool,

    /// Show verbose output.
    #[arg(short, long)]
    pub verbose: bool,

    /// Output format: standard or json (overrides config).
    #[arg(long, value_name = "FORMAT")]
    pub format: Option<String>,

    /// Configuration file to use (defaults to `<basepath>`/.tudu.yaml).
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Directory that relative configuration paths resolve against.
    #[arg(long, value_name = "DIR")]
    pub basepath: Option<PathBuf>,
}

/// Arguments for the `tudu link` subcommand.
#[derive(Parser, Debug, Clone)]
pub struct LinkArgs {
    /// The issue reference to link, e.g. `TASK-123` or `gh:org/repo#42`.
    #[arg(long, value_name = "REF")]
    pub id: String,

    /// The file to insert or update the TODO in.
    #[arg(long, value_name = "PATH")]
    pub file: PathBuf,

    /// The 1-based line number to link at.
    #[arg(long, value_name = "N")]
    pub line: usize,

    /// The comment text after the colon.
    #[arg(value_name = "TEXT")]
    pub text: String,

    /// Configuration file to use (defaults to `<basepath>`/.tudu.yaml).
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Directory that relative configuration paths resolve against.
    #[arg(long, value_name = "DIR")]
    pub basepath: Option<PathBuf>,
}

/// Arguments for the `tudu status` subcommand.
#[derive(Parser, Debug, Clone)]
pub struct StatusArgs {
    /// File or directory to report drift for (defaults to the current directory).
    #[arg(value_name = "PATH")]
    pub path: Option<PathBuf>,

    /// Only report drift on or after this date (inclusive, YYYY-MM-DD or
    /// ISO-8601).
    #[arg(long, value_name = "DATE")]
    pub since: Option<String>,

    /// Output format: standard or json (overrides config).
    #[arg(long, value_name = "FORMAT")]
    pub format: Option<String>,

    /// Show verbose output.
    #[arg(short, long)]
    pub verbose: bool,

    /// Configuration file to use (defaults to `<basepath>`/.tudu.yaml).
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
            Command::Sync(sync) => sync.verbose,
            Command::File(file) => file.verbose,
            Command::Link(_) | Command::Auth(_) => false,
            Command::Status(status) => status.verbose,
        }
    }
}

/// Runs the CLI: loads configuration, scans, reports, and validates.
pub async fn run(args: &Args) -> anyhow::Result<()> {
    match &args.command {
        Command::Scan(scan_args) => run_scan(scan_args).await,
        Command::Sync(sync_args) => run_sync_command(sync_args).await,
        Command::File(file_args) => run_file_command(file_args).await,
        Command::Link(link_args) => run_link_command(link_args),
        Command::Status(status_args) => run_status_command(status_args).await,
        Command::Auth(auth) => run_auth_command(auth),
    }
}

/// Loads configuration and fills provider tokens from the token cache.
///
/// Relative `sync.patch_dir` and `sync.state_file` are resolved against
/// `basepath` here, so both land in the project however tudu was invoked.
fn load_config(explicit: Option<&Path>, basepath: &Path) -> anyhow::Result<Config> {
    let mut config = Config::load(explicit, basepath).context("failed to load configuration")?;
    config.sync.patch_dir = basepath.join(&config.sync.patch_dir);
    config.sync.state_file = basepath.join(&config.sync.state_file);
    if config.auth.auth_type == crate::config::AuthType::ApiToken && !config.providers.is_empty() {
        let cache = load_token_cache(&config)?;
        config.fill_tokens_from_cache(&cache);
    }
    Ok(config)
}

fn load_token_cache(config: &Config) -> anyhow::Result<crate::providers::TokenCache> {
    let path = crate::providers::tokens::expand_tilde(&config.auth.tokens_cache.to_string_lossy());
    crate::providers::TokenCache::load(&path).context("failed to load the token cache")
}

/// Runs `tudu auth set|remove`.
fn run_auth_command(command: &AuthCommand) -> anyhow::Result<()> {
    let args = match command {
        AuthCommand::Set(args) | AuthCommand::Remove(args) => args,
    };
    let basepath = args.basepath.clone().unwrap_or_else(|| PathBuf::from("."));
    let config =
        Config::load(args.config.as_deref(), &basepath).context("failed to load configuration")?;
    if config.provider(&args.provider).is_none() {
        let known: Vec<&str> = config.providers.keys().map(String::as_str).collect();
        anyhow::bail!(
            "no provider named '{}' in the configuration (configured: {})",
            args.provider,
            if known.is_empty() {
                "none".to_string()
            } else {
                known.join(", ")
            }
        );
    }
    let mut cache = load_token_cache(&config)?;
    match command {
        AuthCommand::Set(_) => {
            let mut token = String::new();
            std::io::stdin()
                .read_line(&mut token)
                .context("failed to read the token from stdin")?;
            let token = token.trim();
            if token.is_empty() {
                anyhow::bail!(
                    "no token on stdin; pipe it in, e.g. `printenv NOTION_TOKEN | tudu auth set notion`"
                );
            }
            cache.set(&args.provider, token);
            cache.save().context("failed to save the token cache")?;
            eprintln!(
                "Saved token for '{}' to {}",
                args.provider,
                cache.path().display()
            );
        }
        AuthCommand::Remove(_) => {
            if cache.remove(&args.provider).is_none() {
                eprintln!("No cached token for '{}'", args.provider);
                return Ok(());
            }
            cache.save().context("failed to save the token cache")?;
            eprintln!(
                "Removed token for '{}' from {}",
                args.provider,
                cache.path().display()
            );
        }
    }
    Ok(())
}

/// Runs the `tudu scan` subcommand.
async fn run_scan(args: &ScanArgs) -> anyhow::Result<()> {
    let basepath = args.basepath();
    let config = load_config(args.config.as_deref(), &basepath)?;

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

    // In sync mode, scan persists the per-TODO state (anchors, file hashes) so
    // subsequent runs can relocate TODOs and skip unchanged files. State is
    // loaded before validation so the fetch can be conditional on the cached
    // provider metadata (ETag/Last-Modified) (VAL-CROSS-043). A corrupt or
    // version-mismatched state is discarded with a warning rather than
    // aborting the scan (VAL-CROSS-040, VAL-CROSS-042, VAL-CROSS-044).
    let state_path = config.sync.state_file.clone();
    let state = match crate::state::StateFile::load(&state_path) {
        Ok(Some(state)) => state,
        Ok(None) => crate::state::StateFile::new(),
        Err(error) => {
            tracing::warn!(
                path = %state_path.display(),
                error = %error,
                "discarding unreadable state; performing a cold scan"
            );
            crate::state::StateFile::new()
        }
    };

    // Validate tracked TODOs, issuing conditional fetches when state has
    // cached ETag/Last-Modified metadata. The returned `cache` carries the
    // fresh metadata to persist for the next run (VAL-CROSS-043).
    let validation_state = if matches!(config.mode, crate::config::Mode::Sync) {
        Some(&state)
    } else {
        None
    };
    let (validation, cache) = validate_against_providers(&config, &todos, validation_state).await;

    let report = output::render_report_with_basepath(
        &todos,
        &validation,
        format,
        verbose,
        no_config,
        basepath_for_report(args, &basepath),
    )?;
    print!("{report}");

    // Persist updated state in sync mode. Scan never edits source files; only
    // `.tudu/state.json` is written, which is tudu's own state, not a source
    // file (VAL-CROSS-070).
    if matches!(config.mode, crate::config::Mode::Sync) {
        let contents = read_file_contents(&todos, &state);
        let mut new_state = state;
        for todo in &todos {
            // Upsert a state entry for each tracked TODO with its current
            // anchor so relocation updates the stored line (VAL-CROSS-042).
            if let Some(reference) = todo.issue_ref() {
                let content = contents
                    .get(&todo.file_path)
                    .map(String::as_str)
                    .unwrap_or("");
                let anchor = crate::anchor::Anchor::compute(
                    content,
                    todo.line_number,
                    config.sync.anchor_context_lines,
                );
                new_state.upsert(crate::state::TodoEntry {
                    file: todo.file_path.to_string_lossy().to_string(),
                    line: todo.line_number,
                    reference: reference.to_string(),
                    anchor: crate::state::AnchorEntry::from_anchor(anchor),
                    etag: cache
                        .iter()
                        .find(|c| c.reference == reference)
                        .and_then(|c| c.etag.clone()),
                    last_modified: cache
                        .iter()
                        .find(|c| c.reference == reference)
                        .and_then(|c| c.last_modified.clone()),
                    last_seen: chrono::Utc::now().to_rfc3339(),
                    last_todo_text: Some(todo.comment_text.clone()),
                    last_issue_title: None,
                    close_on_delete: crate::reconciler::close_on_delete_attribute(todo),
                });
            }
        }
        new_state.prune_moved(&crate::sync::live_refs(&todos));
        // Best-effort: a state write failure must not mask scan findings.
        if let Err(error) = new_state.save(&state_path) {
            tracing::warn!(
                path = %state_path.display(),
                error = %error,
                "failed to persist scan state"
            );
        }
    }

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

// ---------------------------------------------------------------------------
// `tudu sync`
// ---------------------------------------------------------------------------

/// Runs the `tudu sync` subcommand.
async fn run_sync_command(args: &SyncArgs) -> anyhow::Result<()> {
    let basepath = sync_basepath(args);
    let config = load_config(args.config.as_deref(), &basepath)?;

    let format = resolve_sync_format(args, &config)?;
    let verbose = args.verbose || config.output.verbose;

    let options = scanner::ScanOptions::from_config(&config.scan);
    let scan_path = sync_scan_path(args);
    let todos = scanner::scan_path_with(&scan_path, &options)
        .with_context(|| format!("failed to scan '{}'", scan_path.display()))?;

    let registry = build_validation_registry(&config)?;

    let state_path = config.sync.state_file.clone();
    let state = crate::state::StateFile::load(&state_path)
        .context("failed to load state")?
        .unwrap_or_default();

    let contents = read_file_contents(&todos, &state);

    let apply = args.apply && !args.dry_run;
    let approval = if args.yes {
        crate::reconciler::Approval::ApproveAll
    } else {
        crate::reconciler::Approval::NonInteractive
    };

    // CLI flags override the configured reconciliation policy.
    let mut policy = config.sync.clone();
    if let Some(value) = &args.update_from {
        policy.update_from = value
            .parse()
            .map_err(|err: TuduError| anyhow::anyhow!("invalid --update-from value: {err}"))?;
    }
    if let Some(value) = &args.close_on_todo_delete {
        policy.close_on_todo_delete = value.parse().map_err(|err: TuduError| {
            anyhow::anyhow!("invalid --close-on-todo-delete value: {err}")
        })?;
    }
    if let Some(value) = args.create_on_missing {
        policy.create_on_missing = value;
    }
    if let Some(bidir) = args.bidir_default {
        policy.default_direction = if bidir {
            crate::config::SyncDirection::Bidir
        } else {
            crate::config::SyncDirection::OneWay
        };
    }

    let commit = crate::origin::head_commit(&basepath);

    use std::io::IsTerminal;
    let prompt_on_terminal = |prompt: &str| confirm_on_terminal(prompt);
    let confirm: Option<&(dyn Fn(&str) -> bool + Sync)> =
        if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
            Some(&prompt_on_terminal)
        } else {
            None
        };

    let input = crate::sync::SyncInput {
        todos: &todos,
        registry: &registry,
        state: &state,
        policy: &policy,
        contents: &contents,
        approval,
        confirm,
        apply,
        origin: config.origin.as_deref(),
        commit: commit.as_deref(),
    };

    let result = crate::sync::run_sync(&input).await;

    let report = output::render_sync_report(&result, format, verbose, apply)?;
    print!("{report}");

    if apply && result.errors.is_empty() {
        result.new_state.save(&state_path)?;
    }

    if !result.errors.is_empty() {
        let count = result.errors.len();
        return Err(anyhow::anyhow!("sync completed with {count} error(s)"));
    }

    // CI gate semantics: a dry-run exits non-zero when drift is detected (any
    // non-Noop action that a CI workflow would need to resolve), and an apply
    // exits non-zero when a conflict could not be resolved automatically
    // (VAL-CROSS-004, VAL-CROSS-020, VAL-CROSS-024, VAL-CROSS-025,
    // VAL-CROSS-063).
    if sync_has_unresolved_drift(&result.plan, apply) {
        let drift = count_drift_actions(&result.plan);
        return Err(anyhow::anyhow!(
            "sync detected {drift} drift action(s) requiring resolution"
        ));
    }

    Ok(())
}

/// Asks `prompt` on stderr and reads a yes/no answer from stdin (default no).
fn confirm_on_terminal(prompt: &str) -> bool {
    use std::io::Write;
    eprint!("{prompt} [y/N] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Whether the sync plan has drift that should gate the exit code.
///
/// In dry-run mode every non-Noop drift action (Create, Update, Annotate,
/// Remove, Close, RewriteComment, Conflict, Error) gates the exit, because a
/// CI workflow treats any pending change as a failure. `Decision` and
/// `Warning` are informational and do not gate. In apply mode only `Conflict`
/// gates (errors are already handled separately), because the other actions
/// were applied successfully.
fn sync_has_unresolved_drift(plan: &crate::reconciler::Plan, apply: bool) -> bool {
    plan.actions.iter().any(|action| match action {
        crate::reconciler::Action::Conflict { .. } => true,
        crate::reconciler::Action::Error { .. } => true,
        crate::reconciler::Action::Noop { .. }
        | crate::reconciler::Action::Decision { .. }
        | crate::reconciler::Action::Warning { .. } => false,
        _ => !apply,
    })
}

/// Counts the non-Noop drift actions in a plan (for diagnostics).
fn count_drift_actions(plan: &crate::reconciler::Plan) -> usize {
    plan.actions
        .iter()
        .filter(|action| {
            !matches!(
                action,
                crate::reconciler::Action::Noop { .. }
                    | crate::reconciler::Action::Decision { .. }
                    | crate::reconciler::Action::Warning { .. }
            )
        })
        .count()
}

// ---------------------------------------------------------------------------
// `tudu file`
// ---------------------------------------------------------------------------

/// Runs the `tudu file` subcommand.
async fn run_file_command(args: &FileArgs) -> anyhow::Result<()> {
    let basepath = file_basepath(args);
    let config = load_config(args.config.as_deref(), &basepath)?;

    let format = resolve_file_format(args, &config)?;
    let verbose = args.verbose || config.output.verbose;

    // VAL-CMD-027: validate --db against the configured Notion databases.
    if let Some(db) = &args.db {
        validate_db_name(&config, db)?;
    }

    let options = scanner::ScanOptions::from_config(&config.scan);
    let scan_path = file_scan_path(args);
    let todos = scanner::scan_path_with(&scan_path, &options)
        .with_context(|| format!("failed to scan '{}'", scan_path.display()))?;

    let registry = build_validation_registry(&config)?;

    if registry.is_empty() {
        return Err(anyhow::anyhow!(
            "no providers configured; cannot file issues"
        ));
    }

    let state_path = config.sync.state_file.clone();
    let state = crate::state::StateFile::load(&state_path)
        .context("failed to load state")?
        .unwrap_or_default();

    let contents = read_file_contents(&todos, &state);

    let stdin = tokio::io::stdin();
    let mut stdin_buf = tokio::io::BufReader::new(stdin);
    let mut input = crate::sync::FileInput {
        todos: &todos,
        registry: &registry,
        state: &state,
        policy: &config.sync,
        contents: &contents,
        db: args.db.as_deref(),
        interactive: args.interactive,
        apply: args.apply,
        reader: &mut stdin_buf,
        origin: config.origin.as_deref(),
    };

    let result = crate::sync::run_file(&mut input).await;

    let report = output::render_file_report(&result, format, verbose, args.apply)?;
    print!("{report}");

    // Save whenever anything was applied, errors or not: every issue that was
    // created is real, and dropping the state would orphan it and re-file it on
    // the next run.
    if args.apply {
        result.new_state.save(&state_path)?;
    }

    if !result.errors.is_empty() {
        let count = result.errors.len();
        return Err(anyhow::anyhow!("file completed with {count} error(s)"));
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// `tudu link`
// ---------------------------------------------------------------------------

/// Runs the `tudu link` subcommand.
fn run_link_command(args: &LinkArgs) -> anyhow::Result<()> {
    let basepath = args.basepath.clone().unwrap_or_else(|| PathBuf::from("."));
    let config =
        Config::load(args.config.as_deref(), &basepath).context("failed to load configuration")?;
    ensure_reference_routes(&config, &args.id)?;

    let result = crate::link::link(&crate::link::LinkInput {
        reference: &args.id,
        file: &args.file,
        line: args.line,
        text: &args.text,
    })
    .context("failed to link TODO")?;

    let report = output::render_link_report(&result);
    print!("{report}");
    Ok(())
}

/// Fails when providers are configured but none would own `reference`, so a
/// typo like `TAKS-1` is caught before the file is edited. Without providers
/// any well-formed reference is accepted.
fn ensure_reference_routes(config: &Config, reference: &str) -> anyhow::Result<()> {
    if config.providers.is_empty() {
        return Ok(());
    }
    let registry = crate::providers::registry::mock_registry_from_config(config);
    match registry.route(reference) {
        Route::Hit(_) => Ok(()),
        Route::MissingProvider(kind) => {
            anyhow::bail!("no {kind} provider configured for '{reference}'")
        }
        Route::UnknownPrefix(prefix) => {
            anyhow::bail!("no configured provider uses the '{prefix}' prefix for '{reference}'")
        }
        Route::Unroutable => anyhow::bail!("cannot route reference '{reference}'"),
    }
}

// ---------------------------------------------------------------------------
// `tudu status`
// ---------------------------------------------------------------------------

/// Runs the `tudu status` subcommand.
async fn run_status_command(args: &StatusArgs) -> anyhow::Result<()> {
    let basepath = status_basepath(args);
    let config = load_config(args.config.as_deref(), &basepath)?;

    let format = resolve_status_format(args, &config)?;
    let verbose = args.verbose || config.output.verbose;

    let since = match args.since.as_deref() {
        Some(value) => Some(crate::status::parse_since_date(value).map_err(anyhow::Error::msg)?),
        None => None,
    };

    let options = scanner::ScanOptions::from_config(&config.scan);
    let scan_path = status_scan_path(args);
    let todos = scanner::scan_path_with(&scan_path, &options)
        .with_context(|| format!("failed to scan '{}'", scan_path.display()))?;

    let registry = build_validation_registry(&config)?;

    let state_path = config.sync.state_file.clone();
    let state = crate::state::StateFile::load(&state_path)
        .context("failed to load state")?
        .unwrap_or_default();

    let contents = read_file_contents(&todos, &state);
    let input = crate::status::StatusInput {
        todos: &todos,
        registry: &registry,
        state: &state,
        contents: &contents,
        policy: &config.sync,
        since,
    };
    let result = crate::status::run_status(&input).await;

    let report = output::render_status_report(&result, format, verbose)?;
    print!("{report}");

    Ok(())
}

/// The path to scan for `tudu status`, defaulting to the current directory.
fn status_scan_path(args: &StatusArgs) -> PathBuf {
    args.path.clone().unwrap_or_else(|| PathBuf::from("."))
}

/// The basepath for `tudu status`.
fn status_basepath(args: &StatusArgs) -> PathBuf {
    if let Some(basepath) = &args.basepath {
        return basepath.clone();
    }
    let path = status_scan_path(args);
    if path.is_dir() {
        return path;
    }
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Resolves the output format for `tudu status`.
fn resolve_status_format(args: &StatusArgs, config: &Config) -> Result<OutputFormat, TuduError> {
    match args.format.as_deref() {
        Some(value) => value.parse().map_err(|_| TuduError::InvalidOutputFormat {
            value: value.to_string(),
        }),
        None => Ok(config.output.format),
    }
}

// ---------------------------------------------------------------------------
// Shared helpers for sync/file commands.
// ---------------------------------------------------------------------------

/// Validates that `db` is a configured Notion database name.
fn validate_db_name(config: &Config, db: &str) -> anyhow::Result<()> {
    if let Some(crate::config::ProviderConfig::Notion(notion)) =
        config.provider_of_kind(ProviderKind::Notion)
    {
        if notion.databases.contains_key(db) {
            return Ok(());
        }
        return Err(anyhow::anyhow!(
            "unknown database '{db}'; configured databases: {}",
            notion
                .databases
                .keys()
                .map(|k| format!("'{k}'"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    // No Notion provider: --db is not applicable but not an error per se;
    // the provider will surface it if needed.
    Ok(())
}

/// Reads the current content of every file that holds a TODO, plus every
/// still-existing file a state entry points at (so removed TODOs can be
/// relocated by anchor).
fn read_file_contents(
    todos: &[TodoItem],
    state: &crate::state::StateFile,
) -> std::collections::BTreeMap<PathBuf, String> {
    let paths = todos
        .iter()
        .map(|todo| todo.file_path.clone())
        .chain(state.todos.iter().map(|entry| PathBuf::from(&entry.file)));
    let mut map = std::collections::BTreeMap::new();
    for path in paths {
        if map.contains_key(&path) {
            continue;
        }
        if let Ok(content) = std::fs::read_to_string(&path) {
            map.insert(path, content);
        }
    }
    map
}

/// The path to scan for `tudu sync`, defaulting to the current directory.
fn sync_scan_path(args: &SyncArgs) -> PathBuf {
    args.path.clone().unwrap_or_else(|| PathBuf::from("."))
}

/// The basepath for `tudu sync`.
fn sync_basepath(args: &SyncArgs) -> PathBuf {
    if let Some(basepath) = &args.basepath {
        return basepath.clone();
    }
    let path = sync_scan_path(args);
    if path.is_dir() {
        return path;
    }
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// The path to scan for `tudu file`, defaulting to the current directory.
fn file_scan_path(args: &FileArgs) -> PathBuf {
    args.path.clone().unwrap_or_else(|| PathBuf::from("."))
}

/// The basepath for `tudu file`.
fn file_basepath(args: &FileArgs) -> PathBuf {
    if let Some(basepath) = &args.basepath {
        return basepath.clone();
    }
    let path = file_scan_path(args);
    if path.is_dir() {
        return path;
    }
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Resolves the output format for `tudu sync`.
fn resolve_sync_format(args: &SyncArgs, config: &Config) -> Result<OutputFormat, TuduError> {
    match args.format.as_deref() {
        Some(value) => value.parse().map_err(|_| TuduError::InvalidOutputFormat {
            value: value.to_string(),
        }),
        None => Ok(config.output.format),
    }
}

/// Resolves the output format for `tudu file`.
fn resolve_file_format(args: &FileArgs, config: &Config) -> Result<OutputFormat, TuduError> {
    match args.format.as_deref() {
        Some(value) => value.parse().map_err(|_| TuduError::InvalidOutputFormat {
            value: value.to_string(),
        }),
        None => Ok(config.output.format),
    }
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
/// confirmed as open issues. When no providers are configured but tracked
/// TODOs exist, each tracked TODO is reported as unvalidated so a CI gate
/// Provider caching metadata returned by validation, to be persisted in
/// `state.json` for the next run's conditional requests
/// (VAL-CROSS-043). `etag` and `last_modified` are the response headers the
/// tracker returned (if any); when the tracker answered `304 Not Modified`
/// the entry repeats the previously stored values so the caller can keep
/// them.
#[derive(Debug, Clone, Default)]
struct CacheMeta {
    /// The issue reference the metadata applies to.
    reference: String,
    /// Response `ETag` header, when the tracker returned one.
    etag: Option<String>,
    /// Response `Last-Modified` header, when present.
    last_modified: Option<String>,
}

/// Validates tracked TODO references against the configured providers.
///
/// When `state` is supplied, each fetch is issued conditionally using the
/// `etag`/`last_modified` cached for that reference, so the tracker can
/// answer `304 Not Modified` and skip the body transfer (VAL-CROSS-043).
/// The returned [`CacheMeta`] entries carry the fresh caching headers to
/// persist for the next run.
///
/// In sync mode with no providers configured, validation
/// fails loudly instead of silently passing (VAL-CROSS-002).
async fn validate_against_providers(
    config: &Config,
    todos: &[TodoItem],
    state: Option<&StateFile>,
) -> (Vec<ValidationEntry>, Vec<CacheMeta>) {
    let tracked: Vec<&TodoItem> = todos.iter().filter(|todo| todo.is_tracked()).collect();
    if tracked.is_empty() {
        return (Vec::new(), Vec::new());
    }
    if config.providers.is_empty() {
        // Tracked TODOs cannot be validated without a provider. In sync mode
        // this is a gate failure (VAL-CROSS-002); in validate mode the TODOs
        // are simply listed without provider errors (VAL-SCANCMD-026).
        if !matches!(config.mode, crate::config::Mode::Sync) {
            return (Vec::new(), Vec::new());
        }
        return (
            tracked
                .iter()
                .map(|todo| ValidationEntry {
                    kind: ValidationKind::ProviderError(
                        "unvalidated — no provider configured".to_string(),
                    ),
                    file: todo.file_path.clone(),
                    line: todo.line_number,
                    reference: todo.issue_ref().unwrap_or("").to_string(),
                    content: todo.line_content.clone(),
                    provider: "configuration".to_string(),
                })
                .collect(),
            Vec::new(),
        );
    }

    let registry = match build_validation_registry(config) {
        Ok(registry) => registry,
        Err(error) => {
            // A provider failed to construct (missing token, bad config). Report
            // it against every tracked TODO so the user sees the failure.
            return (
                tracked
                    .iter()
                    .map(|todo| ValidationEntry {
                        kind: ValidationKind::ProviderError(error.to_string()),
                        file: todo.file_path.clone(),
                        line: todo.line_number,
                        reference: todo.issue_ref().unwrap_or("").to_string(),
                        content: todo.line_content.clone(),
                        provider: "configuration".to_string(),
                    })
                    .collect(),
                Vec::new(),
            );
        }
    };

    if registry.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut entries = Vec::new();
    let mut cache = Vec::new();
    for todo in &tracked {
        let Some(reference) = todo.issue_ref() else {
            continue;
        };

        match registry.route(reference) {
            Route::Hit(entry) => {
                // Look up cached provider metadata for this reference so the
                // fetch can be conditional (VAL-CROSS-043).
                let (cached_etag, cached_last_modified) = state
                    .and_then(|s| s.find_by_ref(reference))
                    .map(|e| (e.etag.clone(), e.last_modified.clone()))
                    .unwrap_or((None, None));

                match entry
                    .provider
                    .fetch_conditional(
                        reference,
                        cached_etag.as_deref(),
                        cached_last_modified.as_deref(),
                    )
                    .await
                {
                    Ok(FetchOutcome::NotModified) => {
                        // The tracker says the issue is unchanged since the
                        // last run, so it is still open and no body was
                        // transferred. Keep the existing cache metadata.
                        cache.push(CacheMeta {
                            reference: reference.to_string(),
                            etag: cached_etag.clone(),
                            last_modified: cached_last_modified.clone(),
                        });
                        // Open issues are clean: no entry.
                    }
                    Ok(FetchOutcome::Updated {
                        issue,
                        etag,
                        last_modified,
                    }) => {
                        // Record the fresh cache metadata for the next run,
                        // but only for open issues: a `304` is read as "still
                        // open", so caching a closed issue's ETag would hide
                        // it as clean on the next run.
                        if !issue.state.is_closed() {
                            cache.push(CacheMeta {
                                reference: reference.to_string(),
                                etag,
                                last_modified,
                            });
                        }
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
                }
            }
            Route::MissingProvider(kind) => {
                // A qualified reference (e.g. `lin:LIN-1`) whose provider kind
                // is not configured is a validation error: the TODO claims a
                // tracker tudu cannot reach (VAL-CROSS-033).
                entries.push(ValidationEntry {
                    kind: ValidationKind::ProviderError(format!(
                        "no {kind} provider configured for '{reference}'"
                    )),
                    file: todo.file_path.clone(),
                    line: todo.line_number,
                    reference: reference.to_string(),
                    content: todo.line_content.clone(),
                    provider: kind.as_str().to_string(),
                });
            }
            Route::UnknownPrefix(prefix) => {
                // A shorthand reference whose prefix no configured provider
                // claims cannot be routed; surface it so the user fixes the
                // ref or configures a provider (VAL-CROSS-033).
                entries.push(ValidationEntry {
                    kind: ValidationKind::ProviderError(format!(
                        "no provider matches the '{prefix}' prefix for '{reference}'"
                    )),
                    file: todo.file_path.clone(),
                    line: todo.line_number,
                    reference: reference.to_string(),
                    content: todo.line_content.clone(),
                    provider: "routing".to_string(),
                });
            }
            Route::Unroutable => {
                // A tracked reference that cannot be classified at all is a
                // validation error rather than a silent skip (VAL-CROSS-033).
                entries.push(ValidationEntry {
                    kind: ValidationKind::ProviderError(format!(
                        "cannot route reference '{reference}'"
                    )),
                    file: todo.file_path.clone(),
                    line: todo.line_number,
                    reference: reference.to_string(),
                    content: todo.line_content.clone(),
                    provider: "routing".to_string(),
                });
            }
        }
    }

    (entries, cache)
}

/// Builds a validation registry from the configuration.
///
/// Returns an error when a provider's configuration is present but cannot be
/// built (missing token, bad database). With `auth.type: none`, GitHub and
/// GitLab are built without credentials and the token-only trackers are
/// rejected.
fn build_validation_registry(
    config: &Config,
) -> Result<ProviderRegistry, crate::providers::ProviderError> {
    let anonymous = config.auth.auth_type == crate::config::AuthType::None;
    let mut registry = ProviderRegistry::new();
    for (name, provider_config) in &config.providers {
        if anonymous
            && !matches!(
                provider_config,
                ProviderConfig::Github(_) | ProviderConfig::Gitlab(_)
            )
        {
            return Err(crate::providers::ProviderError::MissingCredential {
                provider: provider_config.kind().as_str(),
                what: "API token",
                hint: "it has no anonymous access, so `auth.type: none` works only with github and gitlab".to_string(),
            });
        }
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
                let provider = if anonymous {
                    GithubProvider::anonymous(github)?
                } else {
                    GithubProvider::new(github)?
                };
                let entry = ProviderEntry::new(
                    name.clone(),
                    ProviderKind::Github,
                    std::sync::Arc::new(provider),
                );
                registry.push(entry);
            }
            ProviderConfig::Gitlab(gitlab) => {
                let provider = if anonymous {
                    GitlabProvider::anonymous(gitlab)?
                } else {
                    GitlabProvider::new(gitlab)?
                };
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
    Ok(registry.with_hash_shorthand_kind(config.hash_shorthand_kind()))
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
