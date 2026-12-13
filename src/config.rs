use anyhow::{bail, Context, Result};
use clap::Parser;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// High-speed realtime browser agent: drives Chrome and prints only the final
/// answer to stdout.
#[derive(Parser, Debug, Clone)]
#[command(
    name = "browser-agent",
    version,
    about = "Prompt -> Chrome automation -> final answer on stdout"
)]
pub struct Cli {
    /// Task for the agent.
    #[arg(long, short = 'p')]
    pub prompt: String,

    /// Run Chrome headless.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub headless: bool,

    /// Hard cap on agent iterations.
    #[arg(long, default_value_t = 20)]
    pub max_steps: usize,

    /// Directory for JPEG frames captured when an error happens.
    #[arg(long, default_value = "./error_shots")]
    pub screenshot_dir: PathBuf,

    /// Write logs to this file instead of stderr.
    #[arg(long)]
    pub log_file: Option<PathBuf>,

    /// Enable the background screencast + vision pipeline.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub enable_vision: bool,

    /// Global wall-clock budget for one run (seconds).
    #[arg(long, default_value_t = 180)]
    pub timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct LlmEndpoint {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

impl LlmEndpoint {
    pub fn chat_completions_url(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub prompt: String,
    pub headless: bool,
    pub max_steps: usize,
    pub screenshot_dir: PathBuf,
    pub log_file: Option<PathBuf>,
    pub enable_vision: bool,
    pub timeout: Duration,
    pub brain: LlmEndpoint,
    pub eyes: LlmEndpoint,
    pub cdp_url: Option<String>,
    pub chrome_path: Option<PathBuf>,
    pub profile_dir: PathBuf,
    pub viewport: (u32, u32),
}

fn env_opt(key: &str) -> Option<String> {
    std::env::var(key).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn required(key: &str) -> Result<String> {
    env_opt(key).with_context(|| format!("missing environment variable {key}"))
}

fn endpoint(prefix: &str, fallback: Option<LlmEndpoint>) -> Result<LlmEndpoint> {
    let key_var = format!("{prefix}_API_KEY");
    let url_var = format!("{prefix}_BASE_URL");
    let model_var = format!("{prefix}_MODEL");

    let (api_key, base_url, model) = match fallback {
        Some(f) => (
            env_opt(&key_var).unwrap_or(f.api_key),
            env_opt(&url_var).unwrap_or(f.base_url),
            env_opt(&model_var).unwrap_or(f.model),
        ),
        None => (required(&key_var)?, env_opt(&url_var).unwrap_or_else(|| "https://api.deepseek.com/v1".into()), env_opt(&model_var).unwrap_or_else(|| "deepseek-chat".into())),
    };

    if api_key.is_empty() {
        bail!("{key_var} is empty");
    }
    Ok(LlmEndpoint { base_url, api_key, model })
}

/// Default persistent Chrome profile so cookies/logins survive between runs.
pub fn default_profile_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    Path::new(&home).join(".cache/browser-agent/profile")
}

impl Config {
    pub fn from_cli(cli: Cli) -> Result<Self> {
        if cli.prompt.trim().is_empty() {
            bail!("--prompt must not be empty");
        }
        if cli.max_steps == 0 {
            bail!("--max-steps must be >= 1");
        }

        let brain = endpoint("DEEPSEEK", None)?;
        let eyes = endpoint("VISION", Some(brain.clone()))?;

        Ok(Self {
            prompt: cli.prompt.trim().to_string(),
            headless: cli.headless,
            max_steps: cli.max_steps,
            screenshot_dir: cli.screenshot_dir,
            log_file: cli.log_file,
            enable_vision: cli.enable_vision,
            timeout: Duration::from_secs(cli.timeout_secs.max(5)),
            brain,
            eyes,
            cdp_url: env_opt("CDP_URL"),
            chrome_path: env_opt("CHROME_PATH").map(PathBuf::from),
            profile_dir: env_opt("BROWSER_AGENT_PROFILE").map(PathBuf::from).unwrap_or_else(default_profile_dir),
            viewport: (1280, 800),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_url_has_no_double_slash() {
        let e = LlmEndpoint {
            base_url: "https://x.test/v1/".into(),
            api_key: "k".into(),
            model: "m".into(),
        };
        assert_eq!(e.chat_completions_url(), "https://x.test/v1/chat/completions");
    }
}
