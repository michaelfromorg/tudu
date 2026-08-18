//! Entry point for the `tudu` command-line tool.

use std::io::IsTerminal;
use std::process::ExitCode;

use clap::Parser;
use tracing::Level;
use tudu::TuduError;
use tudu::cli::{self, Args};

#[tokio::main]
async fn main() -> ExitCode {
    dotenvy::dotenv().ok();

    let args = Args::parse();
    init_tracing(args.verbose);

    match cli::run(&args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            report(&error);
            ExitCode::FAILURE
        }
    }
}

/// Sends diagnostics to stderr so that stdout stays a clean, parseable report.
fn init_tracing(verbose: bool) {
    let level = if verbose { Level::DEBUG } else { Level::WARN };
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_target(false)
        .without_time()
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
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
