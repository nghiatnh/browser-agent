//! CLI entrypoint: one prompt in, only the final answer on stdout.

use anyhow::{bail, Context, Result};
use browser_agent::agent::run_agent;
use browser_agent::browser::BrowserDriver;
use browser_agent::config::{effective_env, resolve_mcp_config, Cli, Config, McpCli};
use browser_agent::daemon::{socket_dir, SessionLock};
use browser_agent::llm::LlmClient;
use clap::Parser;
use std::io::Write;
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
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("mcp") {
        let cli = McpCli::parse_from(
            std::iter::once("browser-agent mcp".to_string()).chain(args.into_iter().skip(2)),
        );
        let env = effective_env();
        let log_file = cli.log_file.clone();
        init_tracing(log_file.as_deref())?;
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let cfg = resolve_mcp_config(cli, &env, &cwd)?;
        let socket_dir = socket_dir(&env);
        return browser_agent::mcp::serve_stdin(cfg, socket_dir).await;
    }

    let cli = Cli::parse();
    let env = effective_env();
    let log_file = cli.log_file.clone();
    init_tracing(log_file.as_deref())?;

    let cfg = Config::from_cli(cli, env.clone())?;
    let socket_dir = socket_dir(&env);
    // One run per session: two runs would click into the same Chrome.
    let _lock = SessionLock::acquire(&socket_dir, &cfg.session)?;

    let brain = LlmClient::new(cfg.brain.clone())?;
    let deadline = tokio::time::Instant::now() + cfg.timeout;
    let mut driver = BrowserDriver::connect_in(&socket_dir, &cfg).await?;
    let timeout = cfg.timeout;

    // The deadline covers the whole run, not just the brain loop.
    match tokio::time::timeout_at(deadline, run_agent(cfg, &mut driver, brain)).await {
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

/// Opens the log file per write and falls back to stderr if that ever fails:
/// logging must never panic a run that is otherwise fine.
struct LogFile {
    path: PathBuf,
}

impl Write for LogFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            Ok(mut file) => file.write(buf),
            Err(_) => std::io::stderr().write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::writer::MakeWriter<'a> for LogFile {
    type Writer = LogFile;

    fn make_writer(&'a self) -> Self::Writer {
        LogFile {
            path: self.path.clone(),
        }
    }
}

fn init_tracing(log_file: Option<&Path>) -> Result<()> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("browser_agent=info,agent_browser=warn"));
    match log_file {
        Some(path) => {
            // Fail before touching the browser if the log file is unusable.
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .with_context(|| format!("opening the log file {}", path.display()))?;
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(LogFile {
                    path: path.to_path_buf(),
                })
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
