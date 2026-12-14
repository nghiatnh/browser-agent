//! CLI entrypoint: one prompt in, only the final answer on stdout.

use anyhow::{bail, Context, Result};
use browser_agent::agent::run_agent;
use browser_agent::browser::BrowserDriver;
use browser_agent::config::{env_files, Cli, Config, EnvMap};
use browser_agent::daemon::{socket_dir, SessionLock};
use browser_agent::llm::LlmClient;
use clap::Parser;
use std::path::{Path, PathBuf};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("{err:#}");
        std::process::exit(2);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let env = effective_env();
    let log_file = cli.log_file.clone();
    init_tracing(log_file.as_deref())?;

    let cfg = Config::from_cli(cli, env.clone())?;
    let socket_dir = socket_dir(&env);
    // One run per session: two runs would click into the same Chrome.
    let _lock = SessionLock::acquire(&socket_dir, &cfg.session)?;

    let brain = LlmClient::new(cfg.brain.clone())?;
    let mut driver = BrowserDriver::connect(&cfg).await?;
    let timeout = cfg.timeout;

    match tokio::time::timeout(timeout, run_agent(cfg, &mut driver, brain)).await {
        Ok(Ok(answer)) => {
            // The only thing this program ever writes to stdout.
            println!("{answer}");
            Ok(())
        }
        Ok(Err(err)) => {
            dump_debug_artifacts(&mut driver).await;
            Err(err)
        }
        Err(_) => {
            dump_debug_artifacts(&mut driver).await;
            bail!("the run timed out after {timeout:?} (--timeout-secs)")
        }
    }
}

/// Flags beat the process environment, which beats `.env` files, nearest file
/// first; the per-user file comes last.
fn effective_env() -> EnvMap {
    let mut env: EnvMap = std::env::vars().collect();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let home = env
        .get("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    for file in env_files(&cwd, &home) {
        if !file.is_file() {
            continue;
        }
        match dotenvy::from_path_iter(&file) {
            Ok(pairs) => {
                for (key, value) in pairs.flatten() {
                    env.entry(key).or_insert(value);
                }
            }
            Err(err) => eprintln!("warning: cannot read {}: {err}", file.display()),
        }
    }
    env
}

fn init_tracing(log_file: Option<&Path>) -> Result<()> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("browser_agent=info,agent_browser=warn"));
    match log_file {
        Some(path) => {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .with_context(|| format!("opening the log file {}", path.display()))?;
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(move || file.try_clone().expect("cloning the log file"))
                .init();
        }
        None => {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(std::io::stderr)
                .init();
        }
    }
    Ok(())
}

/// A failed run still leaves the last screenshot and tree behind for a human to
/// look at; never let this turn an exit code 2 into something else.
async fn dump_debug_artifacts(driver: &mut BrowserDriver) {
    match driver.save_debug_artifacts().await {
        Ok(paths) => tracing::info!(?paths, "debug artifacts saved"),
        Err(err) => tracing::warn!(error = %format!("{err:#}"), "could not save debug artifacts"),
    }
}
