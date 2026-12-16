//! CLI flags + env + .env layers, resolved into one `Config`.

use anyhow::Result;
use clap::Parser;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const SESSION_DEFAULT: &str = "browser-agent";
pub const MCP_SESSION_DEFAULT: &str = "browser-agent-mcp";
pub const CHROME_DEFAULT: &str = "/usr/bin/google-chrome";

pub type EnvMap = HashMap<String, String>;

#[derive(Debug, Clone, Parser, Default)]
#[command(
    name = "browser-agent",
    version,
    about = "DeepSeek agent CLI driving agent-browser"
)]
pub struct Cli {
    /// Task in natural language.
    #[arg(short, long)]
    pub prompt: Option<String>,
    /// Maximum think/act steps.
    #[arg(long, default_value_t = 20)]
    pub max_steps: usize,
    /// Hard timeout for the whole run.
    #[arg(long, default_value_t = 180)]
    pub timeout_secs: u64,
    /// Show the browser window.
    #[arg(long)]
    pub headed: bool,
    /// Enable the `look` action (screenshot analysis).
    #[arg(long, value_name = "BOOL")]
    pub look: Option<bool>,
    /// Write logs here instead of stderr.
    #[arg(long)]
    pub log_file: Option<PathBuf>,
    /// Path to the agent-browser binary.
    #[arg(long = "agent-browser", value_name = "PATH")]
    pub agent_browser: Option<PathBuf>,
    /// agent-browser session name (one daemon + one Chrome profile per session).
    #[arg(long)]
    pub session: Option<String>,
    /// Chrome executable.
    #[arg(long)]
    pub chrome: Option<PathBuf>,
}

impl Cli {
    #[cfg(test)]
    pub fn default_stub() -> Self {
        Self {
            prompt: Some("test".into()),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Parser, Default)]
#[command(
    name = "browser-agent mcp",
    version,
    about = "MCP stdio server driving agent-browser"
)]
pub struct McpCli {
    /// agent-browser session name (one daemon + one Chrome profile per session).
    #[arg(long)]
    pub session: Option<String>,
    /// Show the browser window.
    #[arg(long)]
    pub headed: bool,
    /// Path to the agent-browser binary.
    #[arg(long = "agent-browser", value_name = "PATH")]
    pub agent_browser: Option<PathBuf>,
    /// Chrome executable.
    #[arg(long)]
    pub chrome: Option<PathBuf>,
    /// Write logs here instead of stderr.
    #[arg(long)]
    pub log_file: Option<PathBuf>,
    /// Load Playwright-style storage state from this file on first connect.
    #[arg(long = "storage-state", value_name = "PATH")]
    pub storage_state: Option<PathBuf>,
    /// Directory for saved storage-state files used by browser_storage_state.
    #[arg(long = "state-dir", value_name = "DIR")]
    pub state_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct LlmEndpoint {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

#[derive(Debug, Clone)]
pub struct BrowserConfig {
    pub session: String,
    pub browser_bin: PathBuf,
    pub chrome: PathBuf,
    pub headed: bool,
    pub screenshot_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct McpConfig {
    pub browser: BrowserConfig,
    pub storage_state: Option<PathBuf>,
    pub state_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub prompt: String,
    pub max_steps: usize,
    pub timeout: Duration,
    pub headed: bool,
    pub look_enabled: bool,
    pub log_file: Option<PathBuf>,
    pub session: String,
    pub browser_bin: PathBuf,
    pub chrome: PathBuf,
    pub brain: LlmEndpoint,
    pub eyes: LlmEndpoint,
    pub screenshot_dir: PathBuf,
}

impl Config {
    pub fn from_cli(cli: Cli, env: EnvMap) -> Result<Self> {
        let env_str = |key: &str| {
            env.get(key)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };

        let prompt = cli
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| anyhow::anyhow!("missing --prompt/-p: pass the task to run"))?
            .to_string();

        let base_url = env_str("DEEPSEEK_BASE_URL")
            .unwrap_or_else(|| "https://api.deepseek.com/v1".to_string());
        let model = env_str("DEEPSEEK_MODEL").unwrap_or_else(|| "deepseek-chat".to_string());
        let api_key = env_str("DEEPSEEK_API_KEY").ok_or_else(|| {
            anyhow::anyhow!("DEEPSEEK_API_KEY is not set (flag, env or .env file)")
        })?;

        let brain = LlmEndpoint {
            base_url: base_url.clone(),
            api_key: api_key.clone(),
            model: model.clone(),
        };
        let eyes = LlmEndpoint {
            base_url: env_str("VISION_BASE_URL").unwrap_or(base_url),
            api_key: env_str("VISION_API_KEY").unwrap_or(api_key),
            model: env_str("VISION_MODEL").unwrap_or(model),
        };

        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let browser_bin = resolve_browser_binary(cli.agent_browser.as_deref(), &env, &cwd)?;

        Ok(Self {
            prompt,
            max_steps: cli.max_steps,
            timeout: Duration::from_secs(cli.timeout_secs),
            headed: cli.headed,
            look_enabled: cli.look.unwrap_or(true),
            log_file: cli.log_file,
            session: resolve_session(cli.session, &env, SESSION_DEFAULT),
            browser_bin,
            chrome: resolve_chrome(cli.chrome, &env),
            brain,
            eyes,
            screenshot_dir: env_str("BG_SCREENSHOT_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("target/browser-agent")),
        })
    }

    pub fn browser_config(&self) -> BrowserConfig {
        BrowserConfig {
            session: self.session.clone(),
            browser_bin: self.browser_bin.clone(),
            chrome: self.chrome.clone(),
            headed: self.headed,
            screenshot_dir: self.screenshot_dir.clone(),
        }
    }
}

/// Resolve MCP-only settings and browser settings without requiring an LLM key.
pub fn resolve_mcp_config(cli: McpCli, env: &EnvMap, cwd: &Path) -> Result<McpConfig> {
    let env_str = |key: &str| {
        env.get(key)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let browser = BrowserConfig {
        session: resolve_session(cli.session, env, MCP_SESSION_DEFAULT),
        browser_bin: resolve_browser_binary(cli.agent_browser.as_deref(), env, cwd)?,
        chrome: resolve_chrome(cli.chrome, env),
        headed: cli.headed,
        screenshot_dir: std::env::temp_dir().join("browser-agent-mcp"),
    };
    let state_dir = cli.state_dir.unwrap_or_else(|| {
        if let Some(xdg) = env_str("XDG_STATE_HOME") {
            PathBuf::from(xdg).join("browser-agent/states")
        } else if let Some(home) = env_str("HOME") {
            PathBuf::from(home).join(".local/share/browser-agent/states")
        } else {
            std::env::temp_dir().join("browser-agent-states")
        }
    });
    Ok(McpConfig {
        browser,
        storage_state: cli.storage_state,
        state_dir,
    })
}

fn resolve_session(explicit: Option<String>, env: &EnvMap, default: &str) -> String {
    explicit
        .or_else(|| {
            env.get("BG_SESSION")
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| default.to_string())
}

fn resolve_chrome(explicit: Option<PathBuf>, env: &EnvMap) -> PathBuf {
    explicit
        .or_else(|| {
            env.get("BG_CHROME")
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from(CHROME_DEFAULT))
}

fn resolve_browser_binary(explicit: Option<&Path>, env: &EnvMap, cwd: &Path) -> Result<PathBuf> {
    let local_bin = cwd.join("bin/agent-browser");
    resolve_binary(explicit, env, &local_bin)
        .or_else(|| find_in_path("agent-browser", env.get("PATH").map(String::as_str)))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "agent-browser binary not found: set --agent-browser, BG_BINARY, \n\
                 put it at ./bin/agent-browser, or run ./install.sh"
            )
        })
}

/// First existing binary among `--agent-browser`, `BG_BINARY`, `./bin/agent-browser`.
pub fn resolve_binary(explicit: Option<&Path>, env: &EnvMap, local_bin: &Path) -> Option<PathBuf> {
    if let Some(path) = explicit.filter(|path| path.is_file()) {
        return Some(path.to_path_buf());
    }
    if let Some(path) = env.get("BG_BINARY").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    local_bin.is_file().then(|| local_bin.to_path_buf())
}

/// `which`-style lookup that takes PATH explicitly so it can be tested.
pub fn find_in_path(name: &str, path_var: Option<&str>) -> Option<PathBuf> {
    let path_var = path_var?;
    path_var
        .split(':')
        .filter(|entry| !entry.is_empty())
        .map(|entry| Path::new(entry).join(name))
        .find(|candidate| candidate.is_file())
}

/// Process environment layered under the `.env` files: flags are applied later,
/// and a real env var always wins over a file.
pub fn effective_env() -> EnvMap {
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

/// `.env` files to load, nearest first: `start` and its parents, then the
/// per-user file. Missing files are returned too; the caller skips them.
pub fn env_files(start: &Path, home: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut cursor = Some(start);
    while let Some(dir) = cursor {
        files.push(dir.join(".env"));
        cursor = dir.parent();
    }
    files.push(home.join(".config/browser-agent/.env"));
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> EnvMap {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn deepseek() -> EnvMap {
        env(&[
            ("DEEPSEEK_BASE_URL", "https://llm.test/v1"),
            ("DEEPSEEK_API_KEY", "sk-test"),
            ("DEEPSEEK_MODEL", "brain-1"),
        ])
    }

    #[test]
    fn look_defaults_to_on_and_can_be_disabled() {
        let cfg = Config::from_cli(Cli::default_stub(), deepseek()).unwrap();
        assert!(cfg.look_enabled);
        let cfg = Config::from_cli(
            Cli {
                look: Some(false),
                ..Cli::default_stub()
            },
            deepseek(),
        )
        .unwrap();
        assert!(!cfg.look_enabled);
    }

    #[test]
    fn eyes_fall_back_to_brain_settings() {
        let cfg = Config::from_cli(Cli::default_stub(), deepseek()).unwrap();
        assert_eq!(cfg.eyes.model, "brain-1");
        assert_eq!(cfg.eyes.api_key, "sk-test");
    }

    #[test]
    fn eyes_can_be_overridden() {
        let mut e = deepseek();
        e.insert("VISION_MODEL".into(), "eyes-1".into());
        e.insert("VISION_API_KEY".into(), "sk-eyes".into());
        let cfg = Config::from_cli(Cli::default_stub(), e).unwrap();
        assert_eq!(cfg.eyes.model, "eyes-1");
        assert_eq!(cfg.eyes.api_key, "sk-eyes");
        assert_eq!(cfg.brain.model, "brain-1");
    }

    #[test]
    fn missing_api_key_is_an_error() {
        let err = Config::from_cli(Cli::default_stub(), env(&[])).unwrap_err();
        assert!(format!("{err:#}").contains("DEEPSEEK_API_KEY"));
    }

    #[test]
    fn missing_prompt_is_an_error() {
        let err = Config::from_cli(
            Cli {
                prompt: None,
                ..Cli::default_stub()
            },
            deepseek(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("prompt"));
    }

    #[test]
    fn binary_precedence_is_explicit_env_local_path() {
        let dir = tempfile::tempdir().unwrap();
        let explicit = dir.path().join("explicit-ab");
        let from_env = dir.path().join("env-ab");
        let local = dir.path().join("agent-browser");
        for path in [&explicit, &from_env, &local] {
            std::fs::write(path, "#!/bin/sh\n").unwrap();
        }
        let mut e = env(&[("BG_BINARY", from_env.to_str().unwrap())]);

        assert_eq!(
            resolve_binary(Some(&explicit), &e, &local),
            Some(explicit.clone())
        );
        assert_eq!(resolve_binary(None, &e, &local), Some(from_env.clone()));
        e.remove("BG_BINARY");
        assert_eq!(resolve_binary(None, &e, &local), Some(local.clone()));
        assert_eq!(resolve_binary(None, &e, &dir.path().join("missing")), None);
        assert_eq!(
            resolve_binary(Some(&dir.path().join("missing")), &e, &local),
            Some(local.clone()),
            "a missing explicit path falls through to the next source"
        );
    }

    #[test]
    fn find_in_path_scans_each_entry() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("agent-browser");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        let path_var = format!("/nonexistent:{}", dir.path().display());
        assert_eq!(find_in_path("agent-browser", Some(&path_var)), Some(bin));
        assert_eq!(find_in_path("agent-browser", Some("/nonexistent")), None);
    }

    #[test]
    fn env_files_are_nearest_first_then_user_config() {
        let files = env_files(Path::new("/repo/sub"), Path::new("/home/u"));
        assert_eq!(files.first().unwrap(), &PathBuf::from("/repo/sub/.env"));
        assert!(files.contains(&PathBuf::from("/repo/.env")));
        assert_eq!(
            files.last().unwrap(),
            &PathBuf::from("/home/u/.config/browser-agent/.env")
        );
    }

    #[test]
    fn mcp_config_resolves_without_llm_key_or_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("agent-browser");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        let e = env(&[
            ("BG_BINARY", bin.to_str().unwrap()),
            ("XDG_STATE_HOME", "/tmp/xdg-test"),
        ]);
        let cfg = resolve_mcp_config(McpCli::default(), &e, dir.path()).unwrap();
        assert_eq!(cfg.browser.session, "browser-agent-mcp");
        assert_eq!(cfg.browser.browser_bin, bin);
        assert!(cfg.storage_state.is_none());
        assert_eq!(
            cfg.state_dir,
            PathBuf::from("/tmp/xdg-test/browser-agent/states")
        );
    }

    #[test]
    fn mcp_config_honors_session_env_state_dir_and_storage_state() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("agent-browser");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        let e = env(&[
            ("BG_BINARY", bin.to_str().unwrap()),
            ("BG_SESSION", "shared"),
            ("XDG_STATE_HOME", "/tmp/xdg-test"),
            ("HOME", "/tmp/home-test"),
        ]);
        let cli = McpCli {
            storage_state: Some(PathBuf::from("/tmp/auth.json")),
            state_dir: Some(PathBuf::from("/tmp/states")),
            ..McpCli::default()
        };
        let cfg = resolve_mcp_config(cli, &e, dir.path()).unwrap();
        assert_eq!(cfg.browser.session, "shared");
        assert_eq!(cfg.state_dir, PathBuf::from("/tmp/states"));
        assert_eq!(cfg.storage_state, Some(PathBuf::from("/tmp/auth.json")));

        let cli = McpCli {
            session: Some("explicit".into()),
            ..McpCli::default()
        };
        let cfg = resolve_mcp_config(cli, &e, dir.path()).unwrap();
        assert_eq!(cfg.browser.session, "explicit");
    }

    #[test]
    fn mcp_config_missing_browser_binary_names_install_hint() {
        let dir = tempfile::tempdir().unwrap();
        let e = env(&[("PATH", "/nonexistent"), ("BG_BINARY", "/nonexistent/ab")]);
        let err = resolve_mcp_config(McpCli::default(), &e, dir.path()).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("agent-browser"), "{text}");
        assert!(text.contains("install.sh"), "{text}");
    }
}
