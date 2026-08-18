//! Entry point for the `tudu` command-line tool.

use std::io::IsTerminal;
use std::process::ExitCode;

use clap::Parser;
use tracing::Level;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tudu::TuduError;
use tudu::cli::{self, Args};

#[tokio::main]
async fn main() -> ExitCode {
    dotenvy::dotenv().ok();

    let args = Args::parse();
    init_tracing(args.verbose());

    match cli::run(&args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            report(&error);
            ExitCode::FAILURE
        }
    }
}

/// Sends diagnostics to stderr so that stdout stays a clean, parseable report.
///
/// Verbose output is scoped to `tudu` itself: at debug level the `ignore` and
/// `globset` crates print every compiled glob, which would bury the scan
/// diagnostics a user asked for.
fn init_tracing(verbose: bool) {
    let level = if verbose { Level::DEBUG } else { Level::WARN };
    let filter = Targets::new()
        .with_target("tudu", level)
        .with_default(Level::WARN);

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(false)
                .without_time()
                .with_ansi(std::io::stderr().is_terminal())
                .with_writer(std::io::stderr),
        )
        .with(filter)
        .init();
}

fn report(error: &anyhow::Error) {
    eprintln!("Error: {error:#}");
    for cause in error.chain().skip(1) {
        if let Some(hint) = cause.downcast_ref::<TuduError>().and_then(TuduError::hint) {
            eprintln!("hint: {hint}");
            return;
        }
    }
    if let Some(hint) = error.downcast_ref::<TuduError>().and_then(TuduError::hint) {
        eprintln!("hint: {hint}");
    }
}
