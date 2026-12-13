//! Entry point: CLI parsing, tracing setup, strict stdout discipline.
//!
//! stdout carries exactly one thing: the final answer, written after a
//! successful run. Everything else (CDP traffic, vision descriptions, model
//! exchanges, errors) goes to stderr or to `--log-file`.

use anyhow::{Context, Result};
use browser_agent::config::{Cli, Config};
use clap::Parser;

use std::io::Write;
use tracing_subscriber::EnvFilter;

fn main() {
    load_env();

    let cli = Cli::parse();
    let log_target = cli.log_file.clone();

    if let Err(err) = init_tracing(log_target.as_deref()) {
        eprintln!("browser-agent: could not initialise logging: {err:#}");
    }

    let code = match run(cli) {
        Ok(answer) => {
            let mut stdout = std::io::stdout().lock();
            // The only write to stdout in the whole program.
            let _ = stdout.write_all(answer.as_bytes());
            let _ = stdout.write_all(b"\n");
            let _ = stdout.flush();
            0
        }
        Err(err) => {
            // stdout stays empty; the caller gets a machine readable exit code.
            tracing::error!("{err:#}");
            if log_target.is_none() {
                eprintln!("browser-agent: {err:#}");
            }
            2
        }
    };

    std::process::exit(code);
}

/// Config discovery: process env first, then `./.env` (searching upwards),
/// then `~/.config/browser-agent/.env`. That keeps the CLI usable from any
/// working directory without exporting keys by hand.
fn load_env() {
    let _ = dotenvy::dotenv();
    if std::env::var_os("DEEPSEEK_API_KEY").is_none() {
        if let Some(home) = std::env::var_os("HOME") {
            let path = std::path::PathBuf::from(home)
                .join(".config/browser-agent/.env");
            let _ = dotenvy::from_path(&path);
        }
    }
}

fn run(cli: Cli) -> Result<String> {    let config = Config::from_cli(cli)?;
    let budget = config.timeout;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building tokio runtime")?;

    runtime.block_on(async move {
        match tokio::time::timeout(budget, browser_agent::run(config)).await {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!(
                "run exceeded the {}s budget",
                budget.as_secs()
            )),
        }
    })
}

fn init_tracing(log_file: Option<&std::path::Path>) -> Result<()> {    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("browser_agent=info,chromiumoxide=error,chromiumoxide_cdp=error,hyper=warn,reqwest=warn")
    });

    match log_file {
        Some(path) => {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                let _ = std::fs::create_dir_all(parent);
            }
            let file = std::fs::File::create(path)
                .with_context(|| format!("creating log file {}", path.display()))?;
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(file))
                .init();
        }
        None => {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(std::io::stderr as fn() -> std::io::Stderr)
                .init();
        }
    }
    Ok(())
}
