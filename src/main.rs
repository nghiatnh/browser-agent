//! CLI entrypoint: one prompt in, only the final answer on stdout.

use browser_agent::config::{Cli, Config};
use clap::Parser;

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let cfg = match Config::from_cli(cli, std::env::vars().collect()) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("{err:#}");
            std::process::exit(2);
        }
    };
    let _ = cfg;
    unimplemented!("agent loop lands in task 6");
}
