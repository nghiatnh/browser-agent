//! Lazy browser session that owns the browser driver for MCP tool calls.

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tracing::info;

use crate::agent::Driver;
use crate::browser::{tabs_from, BrowserDriver};
use crate::config::McpConfig;
use crate::daemon::{DaemonReply, SessionLock};
use crate::llm::Action;
use crate::mcp::tools::{
    decode_tool_call, state_file_path, state_summary, AuthOp, CookieOp, DecodedCall, StateOp,
    StorageOp, ToolExecutor, ToolOutcome,
};
use crate::observation::{compact_tree, format_tabs, line_diff, TreeDelta};

pub struct McpSession {
    pub(crate) cfg: McpConfig,
    pub(crate) socket_dir: PathBuf,
    pub(crate) lock: Option<SessionLock>,
    pub(crate) driver: Option<BrowserDriver>,
    pub(crate) snapshot_count: usize,
    pub(crate) screenshot_count: usize,
    pub(crate) view: Vec<String>,
}

impl McpSession {
    pub fn new(cfg: McpConfig, socket_dir: PathBuf) -> Self {
        Self {
            cfg,
            socket_dir,
            lock: None,
            driver: None,
            snapshot_count: 0,
            screenshot_count: 0,
            view: Vec::new(),
        }
    }

    /// Connect on first use; the daemon and Chrome stay alive after the MCP
    /// server exits so the session profile keeps its cookies and logins.
    pub(crate) async fn ensure_driver(&mut self) -> Result<&mut BrowserDriver> {
        if self.driver.is_none() {
            let storage_state = self.cfg.storage_state.clone();
            if let Some(path) = &storage_state {
                precheck_state_file(path)?;
            }
            if self.lock.is_none() {
                self.lock = Some(SessionLock::acquire(
                    &self.socket_dir,
                    &self.cfg.browser.session,
                )?);
            }
            let mut driver = match BrowserDriver::connect_with(
                &self.socket_dir,
                &self.cfg.browser,
                None,
            )
            .await
            {
                Ok(driver) => driver,
                Err(err) => {
                    self.lock = None;
                    return Err(err);
                }
            };
            driver.set_include_static_text(true);
            if let Some(path) = &storage_state {
                let reply = match driver
                    .raw_call("state_load", json!({ "path": path.to_string_lossy() }))
                    .await
                {
                    Ok(reply) => reply,
                    Err(err) => {
                        self.lock = None;
                        return Err(err.context("loading --storage-state"));
                    }
                };
                if !reply.success {
                    self.lock = None;
                    bail!(
                        "loading storage state {} (--storage-state) failed: {}",
                        path.display(),
                        reply.error_text()
                    );
                }
            }
            self.driver = Some(driver);
        }
        Ok(self
            .driver
            .as_mut()
            .expect("driver was connected just above"))
    }

    async fn raw_reply(&mut self, action: &str, params: Value) -> Result<DaemonReply> {
        let driver = self.ensure_driver().await?;
        driver.raw_call(action, params).await
    }

    fn reset_after_error(&mut self) {
        self.driver = None;
        self.lock = None;
        self.snapshot_count = 0;
        self.view.clear();
    }

    async fn observe_text(
        &mut self,
        force_daemon_full: bool,
        force_view_full: bool,
    ) -> Result<String> {
        let observation = {
            let driver = self.ensure_driver().await?;
            driver.observe(force_daemon_full).await?
        };
        let previous = (self.snapshot_count > 0).then_some(self.snapshot_count);
        let view = compact_tree(&observation.tree);
        let delta = if force_view_full || self.view.is_empty() {
            TreeDelta::Full(view.clone())
        } else if view == self.view {
            TreeDelta::Unchanged
        } else {
            let (removed, added) = line_diff(&self.view, &view);
            if removed.is_empty() && added.is_empty() {
                TreeDelta::Unchanged
            } else if removed.len() + added.len() < view.len() {
                TreeDelta::Diff { removed, added }
            } else {
                TreeDelta::Full(view.clone())
            }
        };
        let text = observation.render_mcp_view(&view, &delta, previous);
        self.view = view;
        self.snapshot_count += 1;
        Ok(text)
    }

    async fn execute(&mut self, call: DecodedCall) -> Result<ToolOutcome> {
        match call {
            DecodedCall::Snapshot { full } => {
                Ok(ToolOutcome::text(self.observe_text(full, full).await?))
            }
            DecodedCall::TabsList => {
                let driver = self.ensure_driver().await?;
                let reply = driver.raw_call("tab_list", json!({})).await?;
                if !reply.success {
                    bail!("tab_list failed: {}", reply.error_text());
                }
                Ok(ToolOutcome::text(format_tabs(&tabs_from(reply.data()))))
            }
            DecodedCall::Screenshot { full_page } => {
                let index = self.screenshot_count;
                self.screenshot_count += 1;
                let path = self
                    .cfg
                    .browser
                    .screenshot_dir
                    .join(format!("shot-{}-{index}.jpg", std::process::id()));
                let bytes = {
                    let driver = self.ensure_driver().await?;
                    driver.capture_screenshot(&path, full_page).await?
                };
                let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
                Ok(ToolOutcome::image_base64(
                    format!("screenshot captured ({} bytes, jpeg)", bytes.len()),
                    encoded,
                    "image/jpeg",
                ))
            }
            DecodedCall::Action(action) => {
                let outcome = {
                    let driver = self.ensure_driver().await?;
                    driver.act(&action).await?
                };
                if outcome.failed {
                    let silent_failure =
                        matches!(action, Action::Read { .. } | Action::Eval { .. });
                    if !silent_failure {
                        let force_full = outcome.url_changed || outcome.tab_changed;
                        if let Ok(observation) = self.observe_text(force_full, false).await {
                            return Ok(ToolOutcome::error(format!(
                                "{}\n\n{}",
                                outcome.detail, observation
                            )));
                        }
                    }
                    return Ok(ToolOutcome::error(outcome.detail));
                }
                match action {
                    Action::Read { .. } | Action::Eval { .. } => {
                        Ok(ToolOutcome::text(outcome.detail))
                    }
                    _ => {
                        let force_full = outcome.url_changed || outcome.tab_changed;
                        let observation = self.observe_text(force_full, false).await?;
                        Ok(ToolOutcome::text(format!(
                            "{}\n\n{}",
                            outcome.detail, observation
                        )))
                    }
                }
            }
            DecodedCall::Cookies(op) => match op {
                CookieOp::Get => {
                    let reply = self.raw_reply("cookies_get", json!({})).await?;
                    if !reply.success {
                        return Ok(ToolOutcome::error(format!(
                            "cookies get failed: {}",
                            reply.error_text()
                        )));
                    }
                    let cookies = reply
                        .data()
                        .get("cookies")
                        .cloned()
                        .unwrap_or_else(|| json!([]));
                    let text =
                        serde_json::to_string_pretty(&cookies).context("formatting cookies")?;
                    Ok(ToolOutcome::text(text))
                }
                CookieOp::Set { cookie } => {
                    let reply = self
                        .raw_reply("cookies_set", json!({ "cookies": [cookie] }))
                        .await?;
                    if !reply.success {
                        return Ok(ToolOutcome::error(format!(
                            "cookies set failed: {}",
                            reply.error_text()
                        )));
                    }
                    Ok(ToolOutcome::text("cookies set ok"))
                }
                CookieOp::Clear => {
                    let reply = self.raw_reply("cookies_clear", json!({})).await?;
                    if !reply.success {
                        return Ok(ToolOutcome::error(format!(
                            "cookies clear failed: {}",
                            reply.error_text()
                        )));
                    }
                    Ok(ToolOutcome::text("cookies cleared"))
                }
            },
            DecodedCall::Storage(op) => match op {
                StorageOp::Get { kind, key } => {
                    let mut params = json!({ "type": kind });
                    if let Some(key) = key.as_deref() {
                        params["key"] = json!(key);
                    }
                    let reply = self.raw_reply("storage_get", params).await?;
                    if !reply.success {
                        return Ok(ToolOutcome::error(format!(
                            "storage get failed: {}",
                            reply.error_text()
                        )));
                    }
                    if key.is_some() {
                        let value = reply.data().get("value").cloned().unwrap_or(Value::Null);
                        let text = match value {
                            Value::String(text) => text,
                            Value::Null => String::new(),
                            other => other.to_string(),
                        };
                        Ok(ToolOutcome::text(text))
                    } else {
                        let data = reply
                            .data()
                            .get("data")
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        let text =
                            serde_json::to_string_pretty(&data).context("formatting storage")?;
                        Ok(ToolOutcome::text(text))
                    }
                }
                StorageOp::Set { kind, key, value } => {
                    let reply = self
                        .raw_reply(
                            "storage_set",
                            json!({ "type": kind, "key": key, "value": value }),
                        )
                        .await?;
                    if !reply.success {
                        return Ok(ToolOutcome::error(format!(
                            "storage set failed: {}",
                            reply.error_text()
                        )));
                    }
                    Ok(ToolOutcome::text("storage set ok"))
                }
                StorageOp::Clear { kind } => {
                    let reply = self
                        .raw_reply("storage_clear", json!({ "type": kind }))
                        .await?;
                    if !reply.success {
                        return Ok(ToolOutcome::error(format!(
                            "storage clear failed: {}",
                            reply.error_text()
                        )));
                    }
                    Ok(ToolOutcome::text("storage cleared"))
                }
            },
            DecodedCall::StorageState(op) => self.execute_state(op).await,
            DecodedCall::Auth(op) => match op {
                AuthOp::List => {
                    let reply = self.raw_reply("auth_list", json!({})).await?;
                    if !reply.success {
                        return Ok(ToolOutcome::error(format!(
                            "auth list failed: {}",
                            reply.error_text()
                        )));
                    }
                    let profiles = reply
                        .data()
                        .get("profiles")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if profiles.is_empty() {
                        return Ok(ToolOutcome::text("no auth profiles"));
                    }
                    let lines: Vec<String> = profiles
                        .iter()
                        .map(|profile| {
                            let name = profile.get("name").and_then(Value::as_str).unwrap_or("?");
                            let username = profile
                                .get("username")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let url = profile.get("url").and_then(Value::as_str).unwrap_or("");
                            format!("- {name} (username={username}, url={url})")
                        })
                        .collect();
                    Ok(ToolOutcome::text(lines.join("\n")))
                }
                AuthOp::Show { name } => {
                    let reply = self.raw_reply("auth_show", json!({ "name": name })).await?;
                    if !reply.success {
                        return Ok(ToolOutcome::error(format!(
                            "auth show failed: {}",
                            reply.error_text()
                        )));
                    }
                    let profile = reply.data().get("profile").cloned().unwrap_or(Value::Null);
                    let text = serde_json::to_string_pretty(&profile)
                        .context("formatting auth profile")?;
                    Ok(ToolOutcome::text(text))
                }
                AuthOp::Login {
                    name,
                    url,
                    no_navigate,
                } => {
                    let mut params = json!({
                        "name": name.clone(),
                        "noNavigate": no_navigate
                    });
                    if let Some(url) = &url {
                        params["url"] = json!(url);
                    }
                    let reply = self.raw_reply("auth_login", params).await?;
                    if !reply.success {
                        return Ok(ToolOutcome::error(format!(
                            "auth login failed: {}",
                            reply.error_text()
                        )));
                    }
                    Ok(ToolOutcome::text(format!("auth login {name} ok")))
                }
                AuthOp::Delete { name } => {
                    let reply = self
                        .raw_reply("auth_delete", json!({ "name": name.clone() }))
                        .await?;
                    if !reply.success {
                        return Ok(ToolOutcome::error(format!(
                            "auth delete failed: {}",
                            reply.error_text()
                        )));
                    }
                    Ok(ToolOutcome::text(format!("auth deleted: {name}")))
                }
            },
        }
    }

    async fn execute_state(&mut self, op: StateOp) -> Result<ToolOutcome> {
        match op {
            StateOp::Save { name } => {
                let path = match state_file_path(&self.cfg.state_dir, &name) {
                    Ok(path) => path,
                    Err(message) => return Ok(ToolOutcome::error(message)),
                };
                if let Err(err) = std::fs::create_dir_all(&self.cfg.state_dir) {
                    return Ok(ToolOutcome::error(format!(
                        "creating state dir {} failed: {err}",
                        self.cfg.state_dir.display()
                    )));
                }
                let reply = self
                    .raw_reply("state_save", json!({ "path": path.to_string_lossy() }))
                    .await?;
                if !reply.success {
                    return Ok(ToolOutcome::error(format!(
                        "state save failed: {}",
                        reply.error_text()
                    )));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Err(err) =
                        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                    {
                        return Ok(ToolOutcome::error(format!(
                            "setting permissions on {} failed: {err}",
                            path.display()
                        )));
                    }
                }
                Ok(ToolOutcome::text(format!("state saved: {name}")))
            }
            StateOp::Load { name } => {
                let path = match state_file_path(&self.cfg.state_dir, &name) {
                    Ok(path) => path,
                    Err(message) => return Ok(ToolOutcome::error(message)),
                };
                if !path.is_file() {
                    return Ok(ToolOutcome::error(format!(
                        "state file `{name}` does not exist in {}",
                        self.cfg.state_dir.display()
                    )));
                }
                let reply = self
                    .raw_reply("state_load", json!({ "path": path.to_string_lossy() }))
                    .await?;
                if !reply.success {
                    return Ok(ToolOutcome::error(format!(
                        "state load failed: {}",
                        reply.error_text()
                    )));
                }
                let skipped = reply
                    .data()
                    .get("skippedOrigins")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                let suffix = if skipped > 0 {
                    format!(" (skipped {skipped} origin(s))")
                } else {
                    String::new()
                };
                Ok(ToolOutcome::text(format!("state loaded: {name}{suffix}")))
            }
            StateOp::List => {
                let mut names = Vec::new();
                match std::fs::read_dir(&self.cfg.state_dir) {
                    Ok(entries) => {
                        for entry in entries.flatten() {
                            let path = entry.path();
                            if path.extension().and_then(|ext| ext.to_str()) == Some("json")
                                && path.is_file()
                            {
                                if let Some(name) = path.file_name().and_then(|name| name.to_str())
                                {
                                    names.push(name.to_string());
                                }
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Ok(ToolOutcome::error(format!(
                            "listing state dir {} failed: {err}",
                            self.cfg.state_dir.display()
                        )));
                    }
                }
                names.sort();
                if names.is_empty() {
                    Ok(ToolOutcome::text("no saved states"))
                } else {
                    Ok(ToolOutcome::text(names.join("\n")))
                }
            }
            StateOp::Show { name } => {
                let path = match state_file_path(&self.cfg.state_dir, &name) {
                    Ok(path) => path,
                    Err(message) => return Ok(ToolOutcome::error(message)),
                };
                let text = match std::fs::read_to_string(&path) {
                    Ok(text) => text,
                    Err(err) => {
                        return Ok(ToolOutcome::error(format!(
                            "reading state file `{name}` failed: {err}"
                        )));
                    }
                };
                let value: Value = match serde_json::from_str(&text) {
                    Ok(value) => value,
                    Err(err) => {
                        return Ok(ToolOutcome::error(format!(
                            "state file `{name}` is not valid JSON: {err}"
                        )));
                    }
                };
                match state_summary(&value) {
                    Ok(summary) => Ok(ToolOutcome::text(summary)),
                    Err(message) => Ok(ToolOutcome::error(message)),
                }
            }
        }
    }
}

fn precheck_state_file(path: &Path) -> Result<()> {
    if !path.is_file() {
        bail!(
            "storage state file {} does not exist or is not a file (--storage-state)",
            path.display()
        );
    }
    let text = std::fs::read_to_string(path).with_context(|| {
        format!(
            "reading storage state file {} (--storage-state)",
            path.display()
        )
    })?;
    let value: Value = serde_json::from_str(&text).map_err(|err| {
        anyhow!(
            "storage state file {} is not valid JSON: {err}",
            path.display()
        )
    })?;
    if !value.is_object() {
        bail!(
            "storage state file {} must contain a JSON object with cookies/origins",
            path.display()
        );
    }
    Ok(())
}

#[async_trait::async_trait]
impl ToolExecutor for McpSession {
    async fn call_tool(&mut self, name: &str, args: Value) -> ToolOutcome {
        info!(tool = name, "mcp tool call");
        let decoded = match decode_tool_call(name, &args) {
            Ok(decoded) => decoded,
            Err(message) => return ToolOutcome::error(message),
        };
        match self.execute(decoded).await {
            Ok(outcome) => outcome,
            Err(err) => {
                self.reset_after_error();
                ToolOutcome::error(format!(
                    "browser error: {err:#}\nThe browser session was reset; the next tool call will reconnect."
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BrowserConfig;
    use serde_json::json;

    fn session_with_missing_browser() -> McpSession {
        let dir = tempfile::tempdir().unwrap();
        let cfg = McpConfig {
            browser: BrowserConfig {
                session: "mcp-test".to_string(),
                browser_bin: dir.path().join("missing-agent-browser"),
                chrome: dir.path().join("missing-chrome"),
                headed: false,
                screenshot_dir: dir.path().join("shots"),
            },
            storage_state: None,
            state_dir: dir.path().join("states"),
        };
        McpSession::new(cfg, dir.path().join("sock"))
    }

    #[tokio::test]
    async fn invalid_tool_args_do_not_start_browser_or_panic() {
        let mut session = session_with_missing_browser();
        let outcome = session.call_tool("browser_click", json!({})).await;
        assert!(outcome.is_error);
        let text = outcome.content[0]["text"].as_str().unwrap();
        assert!(text.contains("ref"), "{text}");
        assert!(!text.contains("agent-browser"), "{text}");
    }

    #[tokio::test]
    async fn browser_connect_failure_returns_tool_error() {
        let mut session = session_with_missing_browser();
        let outcome = session.call_tool("browser_snapshot", json!({})).await;
        assert!(outcome.is_error);
        let text = outcome.content[0]["text"].as_str().unwrap();
        assert!(text.contains("agent-browser"), "{text}");
        assert!(text.contains("install"), "{text}");
    }

    #[tokio::test]
    async fn browser_cookies_does_not_echo_invalid_secret_values_in_errors() {
        let mut session = session_with_missing_browser();
        let outcome = session
            .call_tool(
                "browser_cookies",
                json!({"action": "set", "value": "topsecret", "url": "http://x/"}),
            )
            .await;
        assert!(outcome.is_error);
        let text = outcome.content[0]["text"].as_str().unwrap();
        assert!(!text.contains("topsecret"), "{text}");
        assert!(!text.contains("agent-browser"), "{text}");
    }

    #[tokio::test]
    async fn invalid_storage_state_name_returns_error_before_starting_browser() {
        let mut session = session_with_missing_browser();
        let outcome = session
            .call_tool(
                "browser_storage_state",
                json!({"action": "save", "name": "../x"}),
            )
            .await;
        assert!(outcome.is_error);
        let text = outcome.content[0]["text"].as_str().unwrap();
        let lower = text.to_lowercase();
        assert!(lower.contains("invalid"), "{text}");
        assert!(lower.contains("name"), "{text}");
        assert!(!text.contains("missing-agent-browser"), "{text}");
    }

    #[tokio::test]
    async fn missing_or_corrupt_storage_state_fails_clearly_without_starting_browser() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-state.json");
        let mut cfg = session_with_missing_browser().cfg;
        cfg.storage_state = Some(missing);
        let mut session = McpSession::new(cfg, dir.path().join("sock"));
        let outcome = session.call_tool("browser_snapshot", json!({})).await;
        assert!(outcome.is_error);
        let text = outcome.content[0]["text"].as_str().unwrap();
        assert!(text.to_lowercase().contains("storage state"), "{text}");
        assert!(!text.contains("agent-browser"), "{text}");

        let corrupt = dir.path().join("corrupt.json");
        std::fs::write(&corrupt, "{not json").unwrap();
        let mut cfg = session_with_missing_browser().cfg;
        cfg.storage_state = Some(corrupt);
        let mut session = McpSession::new(cfg, dir.path().join("sock"));
        let outcome = session.call_tool("browser_snapshot", json!({})).await;
        assert!(outcome.is_error);
        let text = outcome.content[0]["text"].as_str().unwrap();
        assert!(text.to_lowercase().contains("storage state"), "{text}");
        assert!(text.to_lowercase().contains("json"), "{text}");
        assert!(!text.contains("agent-browser"), "{text}");
    }
}
