//! Lazy browser session that owns the browser driver for MCP tool calls.

use anyhow::{bail, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::path::PathBuf;
use tracing::info;

use crate::agent::Driver;
use crate::browser::{tabs_from, BrowserDriver};
use crate::config::McpConfig;
use crate::daemon::SessionLock;
use crate::llm::Action;
use crate::mcp::tools::{decode_tool_call, DecodedCall, ToolExecutor, ToolOutcome};
use crate::observation::format_tabs;

pub struct McpSession {
    pub(crate) cfg: McpConfig,
    pub(crate) socket_dir: PathBuf,
    pub(crate) lock: Option<SessionLock>,
    pub(crate) driver: Option<BrowserDriver>,
    pub(crate) snapshot_count: usize,
    pub(crate) screenshot_count: usize,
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
        }
    }

    /// Connect on first use; the daemon and Chrome stay alive after the MCP
    /// server exits so the session profile keeps its cookies and logins.
    pub(crate) async fn ensure_driver(&mut self) -> Result<&mut BrowserDriver> {
        if self.driver.is_none() {
            if self.lock.is_none() {
                self.lock = Some(SessionLock::acquire(
                    &self.socket_dir,
                    &self.cfg.browser.session,
                )?);
            }
            match BrowserDriver::connect_with(&self.socket_dir, &self.cfg.browser, None).await {
                Ok(driver) => {
                    self.driver = Some(driver);
                }
                Err(err) => {
                    self.lock = None;
                    return Err(err);
                }
            }
        }
        Ok(self
            .driver
            .as_mut()
            .expect("driver was connected just above"))
    }

    fn reset_after_error(&mut self) {
        self.driver = None;
        self.lock = None;
        self.snapshot_count = 0;
    }

    fn previous_snapshot(&self, force_full: bool) -> Option<usize> {
        (!force_full && self.snapshot_count > 0).then_some(self.snapshot_count)
    }

    async fn observe_text(&mut self, force_full: bool) -> Result<String> {
        let observation = {
            let driver = self.ensure_driver().await?;
            driver.observe(force_full).await?
        };
        let previous = self.previous_snapshot(force_full);
        let text = observation.render_for_mcp(previous);
        self.snapshot_count += 1;
        Ok(text)
    }

    async fn execute(&mut self, call: DecodedCall) -> Result<ToolOutcome> {
        match call {
            DecodedCall::Snapshot { full } => Ok(ToolOutcome::text(self.observe_text(full).await?)),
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
                let path = self.cfg.browser.screenshot_dir.join(format!(
                    "shot-{}-{index}.jpg",
                    std::process::id()
                ));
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
                    return Ok(ToolOutcome::error(outcome.detail));
                }
                match action {
                    Action::Read { .. } | Action::Eval { .. } => {
                        Ok(ToolOutcome::text(outcome.detail))
                    }
                    _ => {
                        let force_full = outcome.url_changed || outcome.tab_changed;
                        let observation = self.observe_text(force_full).await?;
                        Ok(ToolOutcome::text(format!(
                            "{}\n\n{}",
                            outcome.detail, observation
                        )))
                    }
                }
            }
        }
    }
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
}
