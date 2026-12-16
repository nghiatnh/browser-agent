//! `Driver` on top of the daemon: one snapshot plus one tab list per step.

use anyhow::{bail, Context, Result};
use serde_json::json;
use serde_json::Value;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use crate::agent::{Driver, Outcome};
use crate::config::{BrowserConfig, Config};
use crate::daemon::{DaemonClient, DaemonReply};
use crate::eyes::Eyes;
use crate::llm::Action;
use crate::observation::{Observation, TabInfo};

/// What `read` puts into one prompt before the rest is cut off.
const READ_CHARS: usize = 8000;
/// Enough of an `eval` result to be useful, little enough to never blow up a
/// prompt.
const EVAL_CHARS: usize = 2000;
/// A screenshot bigger than this is a page problem, not something to ship to
/// the eyes model.
const MAX_SCREENSHOT_BYTES: usize = 3 * 1024 * 1024;
/// Requests that can be repeated after a reconnect because they cannot change
/// the page. Mutations are never retried: their result is unknown.
const READ_ONLY: &[&str] = &["snapshot", "tab_list", "url", "title", "read"];

pub struct BrowserDriver {
    daemon: DaemonClient,
    eyes: Option<Eyes>,
    tree: Vec<String>,
    tabs: Vec<TabInfo>,
    step: usize,
    /// Step that already used its one `look`; `None` when none was used.
    look_step: Option<usize>,
    /// URL of the last observation, to notice a click that navigated.
    last_url: Option<String>,
    screenshot_dir: std::path::PathBuf,
    /// MCP snapshots include visible text; the CLI keeps the interactive tree.
    include_static_text: bool,
}

impl BrowserDriver {
    /// Connect (starting the daemon when needed) using an explicit socket
    /// directory, then reset the session to one blank tab.
    pub async fn connect_in(dir: &std::path::Path, cfg: &Config) -> Result<Self> {
        Self::connect_with(dir, &cfg.browser_config(), Eyes::new(cfg)).await
    }

    /// Connect without requiring LLM config; `eyes = None` disables `look`.
    pub async fn connect_with(
        dir: &std::path::Path,
        cfg: &BrowserConfig,
        eyes: Option<Eyes>,
    ) -> Result<Self> {
        let daemon = DaemonClient::connect_browser(dir, cfg).await?;
        let mut driver = Self {
            daemon,
            eyes,
            tree: Vec::new(),
            tabs: Vec::new(),
            step: 0,
            look_step: None,
            last_url: None,
            screenshot_dir: cfg.screenshot_dir.clone(),
            include_static_text: false,
        };
        driver.reset_session().await?;
        Ok(driver)
    }

    pub fn set_include_static_text(&mut self, enabled: bool) {
        self.include_static_text = enabled;
    }

    /// Raw daemon request with the same reconnect rules as browser actions.
    pub async fn raw_call(&mut self, action: &str, params: Value) -> Result<DaemonReply> {
        self.call(action, params).await
    }

    /// Capture a JPEG screenshot to `path`, return its bytes, and remove it.
    pub async fn capture_screenshot(
        &mut self,
        path: &std::path::Path,
        full_page: bool,
    ) -> Result<Vec<u8>> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let reply = self
            .call(
                "screenshot",
                json!({
                    "path": path.to_string_lossy(),
                    "annotate": false,
                    "fullPage": full_page,
                    "selector": null,
                }),
            )
            .await
            .context("screenshot request")?;
        if !reply.success {
            bail!("screenshot failed: {}", reply.error_text());
        }
        let bytes = tokio::fs::read(path)
            .await
            .with_context(|| format!("reading {}", path.display()))?;
        let _ = tokio::fs::remove_file(path).await;
        Ok(bytes)
    }

    /// One daemon request with the documented recovery: a broken stream costs
    /// one reconnect, and only a read-only request is repeated.
    async fn call(&mut self, action: &str, params: Value) -> Result<crate::daemon::DaemonReply> {
        self.call_with_timeout(action, params, None).await
    }

    async fn call_with_timeout(
        &mut self,
        action: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<crate::daemon::DaemonReply> {
        let result = match timeout {
            Some(limit) => {
                self.daemon
                    .call_with_timeout(action, params.clone(), limit)
                    .await
            }
            None => self.daemon.call(action, params.clone()).await,
        };
        match result {
            Ok(reply) => Ok(reply),
            Err(err) => {
                warn!(action, error = %format!("{err:#}"), "daemon request failed, reconnecting");
                self.daemon
                    .reconnect()
                    .await
                    .with_context(|| format!("reconnecting before `{action}`"))?;
                if READ_ONLY.contains(&action) {
                    match timeout {
                        Some(limit) => self.daemon.call_with_timeout(action, params, limit).await,
                        None => self.daemon.call(action, params).await,
                    }
                } else {
                    Err(err.context(format!(
                        "`{action}` was sent but its result is unknown after a reconnect"
                    )))
                }
            }
        }
    }

    pub async fn reset_session(&mut self) -> Result<()> {
        let reply = self
            .call("tab_list", json!({}))
            .await
            .context("listing tabs before the run")?;
        if reply.success {
            self.tabs = tabs_from(reply.data());
        }
        let keep = self
            .tabs
            .iter()
            .find(|tab| tab.active)
            .or_else(|| self.tabs.first())
            .map(|tab| tab.id.clone());
        if let Some(keep) = keep.clone() {
            let stale: Vec<String> = self
                .tabs
                .iter()
                .filter(|tab| tab.id != keep)
                .map(|tab| tab.id.clone())
                .collect();
            for id in stale {
                if let Err(err) = self.call("tab_close", json!({ "tabId": id })).await {
                    warn!(tab = %id, error = %format!("{err:#}"), "closing a leftover tab failed");
                }
            }
            if let Err(err) = self.call("tab_switch", json!({ "tabId": keep })).await {
                warn!(tab = %keep, error = %format!("{err:#}"), "switching to the kept tab failed");
            }
            self.tabs.retain(|tab| tab.id == keep);
        }
        let blank = self
            .call("navigate", json!({ "url": "about:blank" }))
            .await
            .context("opening about:blank")?;
        if !blank.success {
            warn!(error = %blank.error_text(), "could not reset the tab to about:blank");
        }
        self.tree.clear();
        info!(tabs = self.tabs.len(), "session reset to one blank tab");
        Ok(())
    }

    /// One observation: `snapshot` (delta unless a full tree is required) plus
    /// `tab_list`, merged into the shape `Observation::parse` reads.
    async fn snapshot(&mut self, force_full: bool) -> Result<Observation> {
        let reply = self
            .call(
                "snapshot",
                snapshot_params(self.include_static_text, force_full),
            )
            .await
            .context("snapshot request")?;
        if !reply.success {
            bail!("snapshot failed: {}", reply.error_text());
        }
        let data = reply.data();
        let mut merged = json!({});
        if let Some(snapshot) = data.get("snapshot") {
            merged["snapshot"] = snapshot.clone();
        }
        if let Some(url) = data.get("url").or_else(|| data.get("origin")) {
            merged["url"] = url.clone();
        }
        if let Some(title) = data.get("title") {
            merged["title"] = title.clone();
        }

        match self.call("tab_list", json!({})).await {
            Ok(reply) if reply.success => {
                if let Some(tabs) = reply.data().get("tabs") {
                    merged["tabs"] = tabs.clone();
                }
                self.tabs = tabs_from(reply.data());
            }
            Ok(reply) => {
                // Stale ids would be approved by validation; empty ids fail safe.
                self.tabs.clear();
                warn!(error = %reply.error_text(), "tab_list failed next to the snapshot");
            }
            Err(err) => {
                self.tabs.clear();
                warn!(error = %format!("{err:#}"), "tab_list failed next to the snapshot");
            }
        }

        Observation::parse(&merged, &self.tree, force_full)
    }

    /// Leave the last tree and a fresh screenshot next to the run, so a failed
    /// or timed-out run can be inspected without repeating it.
    pub async fn save_debug_artifacts(&mut self) -> Result<Vec<std::path::PathBuf>> {
        std::fs::create_dir_all(&self.screenshot_dir)
            .with_context(|| format!("creating {}", self.screenshot_dir.display()))?;
        let stamp = std::process::id();
        let tree_path = self.screenshot_dir.join(format!("last-{stamp}.txt"));
        std::fs::write(&tree_path, self.tree.join("\n"))
            .with_context(|| format!("writing {}", tree_path.display()))?;
        let shot_path = self.screenshot_dir.join(format!("last-{stamp}.jpg"));
        let reply = self
            .call(
                "screenshot",
                json!({
                    "path": shot_path,
                    "annotate": false,
                    "fullPage": false,
                    "selector": null,
                }),
            )
            .await
            .context("debug screenshot request")?;
        let mut saved = vec![tree_path];
        if reply.success {
            saved.push(shot_path);
        } else {
            warn!(error = %reply.error_text(), "debug screenshot failed");
        }
        Ok(saved)
    }

    pub fn eyes(&self) -> Option<&Eyes> {
        self.eyes.as_ref()
    }

    pub fn screenshot_dir(&self) -> &std::path::Path {
        &self.screenshot_dir
    }

    /// A condition wait that the browser resolves by itself, so the model does
    /// not have to poll with `wait ms`.
    #[allow(clippy::too_many_arguments)]
    async fn wait_for(
        &mut self,
        selector: Option<&str>,
        state: Option<&str>,
        text: Option<&str>,
        text_gone: Option<&str>,
        url: Option<&str>,
        script: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<Outcome> {
        let timeout = timeout_ms.unwrap_or(15_000).clamp(1, 60_000);
        let condition = if let Some(selector) = selector {
            (selector.trim().to_string(), "selector")
        } else if let Some(text) = text {
            (format!("text={}", short_label(text)), "text")
        } else if let Some(text) = text_gone {
            (format!("text_gone={}", short_label(text)), "text_gone")
        } else if let Some(url) = url {
            (format!("url={}", short_label(url)), "url")
        } else if let Some(script) = script {
            (format!("script={}", short_label(script)), "script")
        } else {
            bail!("wait_for needs a condition");
        };
        let (label, kind) = condition;
        let client_timeout = Duration::from_millis(timeout + 5_000);
        let reply = match kind {
            "selector" => {
                let mut params =
                    json!({ "selector": selector.unwrap().trim(), "timeout": timeout });
                if let Some(state) = state {
                    params["state"] = json!(state);
                } else {
                    params["state"] = json!("visible");
                }
                self.call_with_timeout("wait", params, Some(client_timeout))
                    .await
                    .context("wait_for selector")?
            }
            "text" => {
                let params = json!({ "text": text.unwrap().trim(), "timeout": timeout });
                self.call_with_timeout("wait", params, Some(client_timeout))
                    .await
                    .context("wait_for text")?
            }
            "url" => {
                let params = json!({ "url": url.unwrap().trim(), "timeout": timeout });
                self.call_with_timeout("wait", params, Some(client_timeout))
                    .await
                    .context("wait_for url")?
            }
            "text_gone" | "script" => {
                let script = if kind == "text_gone" {
                    text_gone_wait_script(text_gone.unwrap().trim(), timeout)
                } else {
                    expression_wait_script(script.unwrap().trim(), timeout)
                };
                let params = json!({ "script": script });
                self.call_with_timeout("evaluate", params, Some(client_timeout))
                    .await
                    .context("wait_for script")?
            }
            _ => unreachable!(),
        };

        if kind == "text_gone" || kind == "script" {
            if !reply.success {
                let error = reply.error_text();
                return Ok(Outcome {
                    detail: format!("wait_for({label}) failed: {error}"),
                    failed: true,
                    ..Outcome::default()
                });
            }
            let result = reply.data().get("result").cloned().unwrap_or(Value::Null);
            let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let waited = result.get("ms").and_then(Value::as_u64).unwrap_or_default();
            if ok {
                return Ok(Outcome {
                    detail: format!("wait_for({label}) ok after {waited}ms"),
                    ..Outcome::default()
                });
            }
            if let Some(error) = result.get("error").and_then(Value::as_str) {
                return Ok(Outcome {
                    detail: format!("wait_for({label}) failed: {error}"),
                    failed: true,
                    ..Outcome::default()
                });
            }
            return Ok(Outcome {
                detail: format!(
                    "wait_for({label}) timed out after {timeout}ms; the condition did not become true"
                ),
                failed: true,
                ..Outcome::default()
            });
        }

        if reply.success {
            let waited = reply.data().get("waited").and_then(Value::as_u64);
            let detail = match waited {
                Some(ms) => format!("wait_for({label}) ok after {ms}ms"),
                None => format!("wait_for({label}) ok"),
            };
            Ok(Outcome {
                detail,
                ..Outcome::default()
            })
        } else {
            let error = reply.error_text();
            let detail = if error.to_lowercase().contains("timed out") {
                format!(
                    "wait_for({label}) timed out after {timeout}ms; the condition did not become true"
                )
            } else {
                format!("wait_for({label}) failed: {error}")
            };
            Ok(Outcome {
                detail,
                failed: true,
                ..Outcome::default()
            })
        }
    }

    /// After a mutation, wait for the page's accessibility tree to stop
    /// changing for a short quiet period before returning the observation.
    /// This avoids handing the model a half-rendered SPA or a dialog that has
    /// not appeared yet, without waiting for fixed sleeps.
    async fn settle_after_action(&mut self, action: &Action) {
        let (quiet, max_wait, skip_if_unchanged) = match action {
            Action::Navigate { .. } | Action::Back => (
                Duration::from_millis(300),
                Duration::from_millis(2000),
                false,
            ),
            Action::Click { .. } | Action::Select { .. } | Action::Press { .. } => (
                Duration::from_millis(200),
                Duration::from_millis(1500),
                false,
            ),
            Action::Fill { .. } | Action::TypeText { .. } | Action::Scroll { .. } => {
                (Duration::from_millis(100), Duration::from_millis(500), true)
            }
            _ => return,
        };
        let started = Instant::now();
        let previous_tree = skip_if_unchanged.then(|| self.tree.join("\n"));
        let mut last_sig: Option<String> = None;
        let mut last_change = started;
        loop {
            let reply = self
                .call("snapshot", snapshot_params(self.include_static_text, true))
                .await;
            let Some(sig) = reply
                .ok()
                .filter(|reply| reply.success)
                .and_then(|reply| full_snapshot_tree(reply.data()))
            else {
                return;
            };
            let sig = sig.trim_end().to_string();
            if previous_tree.as_deref() == Some(sig.as_str()) {
                return;
            }
            if last_sig.as_deref() != Some(sig.as_str()) {
                last_sig = Some(sig);
                last_change = Instant::now();
            }
            if last_change.elapsed() >= quiet || started.elapsed() >= max_wait {
                return;
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    }

    /// The daemon sometimes cannot recover a replaced element by its stored
    /// role and name (for example a popup or a combobox re-rendered between
    /// snapshot and click). Take one fresh non-delta snapshot, find the unique
    /// element with that role and name, and retry the same request once.
    async fn retry_stale_locator(
        &mut self,
        name: &str,
        params: &Value,
        reply: &DaemonReply,
    ) -> Option<DaemonReply> {
        if !matches!(name, "click" | "fill" | "type" | "select") {
            return None;
        }
        let old_selector = params.get("selector").and_then(Value::as_str)?;
        if !old_selector.starts_with('@') {
            return None;
        }
        let fresh = self
            .call("snapshot", snapshot_params(self.include_static_text, true))
            .await
            .ok()?;
        if !fresh.success {
            return None;
        }
        let tree = full_snapshot_tree(fresh.data())?;
        let new_ref = find_replacement_ref(&tree, &self.tree, old_selector, &reply.error_text())?;
        let (role, target_name) = parse_stale_locator(&reply.error_text())?;
        let mut retry = params.clone();
        retry["selector"] = json!(format!("@{new_ref}"));
        info!(
            action = name,
            old = old_selector,
            new_ref = %new_ref,
            role = %role,
            name = %target_name,
            "retrying with refreshed ref"
        );
        let retried = self.call(name, retry).await.ok()?;
        retried.success.then_some(retried)
    }
}

fn short_label(text: &str) -> String {
    let snapshot: String = text.chars().take(60).collect();
    if text.chars().count() > 60 {
        format!("{snapshot}…")
    } else {
        snapshot
    }
}

fn js_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
}

/// Evaluate each model script in a fresh function scope so top-level `const`
/// and `let` declarations do not collide across calls.
fn fresh_eval_script(script: &str) -> String {
    format!("(function(){{ return eval({}); }})()", js_string(script))
}

/// JS that resolves after the given text disappears (or at timeout).
fn text_gone_wait_script(needle: &str, timeout_ms: u64) -> String {
    format!(
        r#"(async () => {{
  const needle = {needle};
  const started = Date.now();
  const timeout = {timeout_ms};
  while (Date.now() - started < timeout) {{
    const body = document.body;
    if (!body || !(body.innerText || '').includes(needle)) {{
      return {{ ok: true, ms: Date.now() - started }};
    }}
    await new Promise((resolve) => setTimeout(resolve, 100));
  }}
  return {{ ok: false, ms: Date.now() - started }};
}})()"#,
        needle = js_string(needle),
    )
}

/// JS that polls a JS expression until it is truthy or the timeout expires.
fn expression_wait_script(expression: &str, timeout_ms: u64) -> String {
    format!(
        r#"(async () => {{
  const started = Date.now();
  const timeout = {timeout_ms};
  while (Date.now() - started < timeout) {{
    let value;
    try {{ value = await ({expression}); }} catch (error) {{
      return {{ ok: false, error: String(error), ms: Date.now() - started }};
    }}
    if (value) return {{ ok: true, ms: Date.now() - started }};
    await new Promise((resolve) => setTimeout(resolve, 100));
  }}
  return {{ ok: false, ms: Date.now() - started }};
}})()"#,
        expression = expression,
        timeout_ms = timeout_ms,
    )
}

#[async_trait::async_trait]
impl Driver for BrowserDriver {
    async fn observe(&mut self, force_full: bool) -> Result<Observation> {
        self.step += 1;
        self.look_step = None;
        match self.snapshot(force_full).await {
            Ok(mut observation) => {
                if !force_full {
                    observation.refine_full_with_previous(&self.tree);
                }
                self.tree = observation.tree.clone();
                self.last_url = Some(observation.url.clone());
                Ok(observation)
            }
            Err(err) if !force_full => {
                warn!(
                    step = self.step,
                    error = %format!("{err:#}"),
                    "delta could not be applied, refetching the full tree"
                );
                let observation = self
                    .snapshot(true)
                    .await
                    .context("full snapshot after an unusable delta")?;
                self.tree = observation.tree.clone();
                Ok(observation)
            }
            Err(err) => Err(err),
        }
    }

    async fn act(&mut self, action: &Action) -> Result<Outcome> {
        if let Action::WaitFor {
            selector,
            state,
            text,
            text_gone,
            url,
            script,
            timeout_ms,
        } = action
        {
            return self
                .wait_for(
                    selector.as_deref(),
                    state.as_deref(),
                    text.as_deref(),
                    text_gone.as_deref(),
                    url.as_deref(),
                    script.as_deref(),
                    *timeout_ms,
                )
                .await;
        }
        let Some((name, params)) = request_for(action, &self.tabs)? else {
            return Ok(Outcome {
                detail: format!(
                    "{name_hint} is handled by the loop, not the browser",
                    name_hint = action_hint(action)
                ),
                failed: true,
                ..Outcome::default()
            });
        };
        let reply = self
            .call(name, params.clone())
            .await
            .with_context(|| format!("daemon request `{name}`"))?;
        let reply = if reply.success {
            reply
        } else {
            match self.retry_stale_locator(name, &params, &reply).await {
                Some(retried) => retried,
                None => reply,
            }
        };
        let mut outcome = if reply.success {
            success_outcome(action.name(), action, reply.data())
        } else {
            Outcome::from_reply(action.name(), reply)
        };
        if outcome.failed
            && matches!(action, Action::Read { selector: Some(_) })
            && outcome.detail.contains("no element matches selector")
        {
            outcome.detail = "read failed: no element matches selector; omit selector to read the whole page text"
                .to_string();
        }

        // The daemon's `type` has no enter flag, so submitting is a second
        // request; the model asked for one action, and gets one result.
        if let Action::TypeText { enter: true, .. } = action {
            if !outcome.failed {
                let pressed = self
                    .daemon
                    .call("press", json!({ "key": "Enter" }))
                    .await
                    .context("pressing Enter after type")?;
                if pressed.success {
                    outcome.detail = format!("{} and pressed Enter", outcome.detail);
                } else {
                    outcome = Outcome::from_reply("press", pressed);
                }
            }
        }

        if !outcome.failed {
            self.settle_after_action(action).await;
        }

        if matches!(
            action,
            Action::TabNew { .. } | Action::TabSwitch { .. } | Action::TabClose { .. }
        ) {
            if let Ok(reply) = self.call("tab_list", json!({})).await {
                if reply.success {
                    self.tabs = tabs_from(reply.data());
                }
            }
        }

        // A click, Enter or a script can navigate without telling us; the URL is
        // the only cheap proof, and it decides whether the batch may continue.
        if !outcome.failed && may_navigate(action) {
            if let Ok(reply) = self.call("url", json!({})).await {
                if let Some(url) = reply.data().get("url").and_then(Value::as_str) {
                    if self.last_url.as_deref() != Some(url) {
                        outcome.url_changed = true;
                        outcome.detail.push_str(&format!(" (now on {url})"));
                        self.last_url = Some(url.to_string());
                    }
                }
            }
        }

        debug!(action = name, detail = %outcome.detail, "browser action");
        Ok(outcome)
    }

    fn look_ready(&self) -> bool {
        self.eyes.as_ref().is_some_and(|eyes| eyes.available())
    }

    async fn look(&mut self, question: &str) -> Result<String> {
        let step = self.step;
        if self.look_step == Some(step) {
            bail!("only one look per step; ask again after the next observation");
        }
        let Some(eyes) = self.eyes.as_ref() else {
            bail!("look is off for this run (--look false or no eyes model)");
        };
        let dir = eyes.dir().to_path_buf();
        let path = eyes.path_for(step);
        self.look_step = Some(step);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let reply = self
            .call(
                "screenshot",
                json!({
                    "path": path,
                    "annotate": false,
                    "fullPage": false,
                    "selector": null,
                }),
            )
            .await
            .context("screenshot request")?;
        if !reply.success {
            bail!("screenshot failed: {}", reply.error_text());
        }
        let bytes = tokio::fs::read(&path)
            .await
            .with_context(|| format!("reading {}", path.display()))?;
        if bytes.len() > MAX_SCREENSHOT_BYTES {
            let _ = tokio::fs::remove_file(&path).await;
            bail!(
                "the screenshot is {} bytes, over the {} byte cap; shrink the window first",
                bytes.len(),
                MAX_SCREENSHOT_BYTES
            );
        }
        // The image is only needed until the eyes model has seen it.
        let _ = tokio::fs::remove_file(&path).await;
        let Some(eyes) = self.eyes.as_mut() else {
            bail!("look was switched off mid-call");
        };
        eyes.look(&bytes, question).await
    }
}

fn snapshot_params(include_static_text: bool, force_full: bool) -> Value {
    if include_static_text {
        json!({ "interactive": false, "compact": true, "delta": !force_full })
    } else {
        json!({ "interactive": true, "delta": !force_full })
    }
}

/// Whether a successful action could have changed the URL without a tab change.
fn may_navigate(action: &Action) -> bool {
    match action {
        Action::Navigate { .. } | Action::Back | Action::Click { .. } | Action::Eval { .. } => true,
        Action::TypeText { enter: true, .. } => true,
        Action::Press { key } => {
            key.eq_ignore_ascii_case("enter") || key.eq_ignore_ascii_case("return")
        }
        _ => false,
    }
}

fn action_hint(action: &Action) -> &'static str {
    match action {
        Action::Snapshot { .. } => "snapshot",
        Action::Look { .. } => "look",
        Action::Finish { .. } => "finish",
        _ => "this action",
    }
}

/// Parse the daemon error raised when its stale-ref fallback cannot find a
/// replacement: `Could not locate element with role=button name=Close`.
fn parse_stale_locator(error: &str) -> Option<(String, String)> {
    let rest = if let Some((_, rest)) = error.split_once("Could not locate element with role=") {
        rest
    } else if let Some((_, rest)) = error.split_once("Stale ref for role=") {
        rest.split_once(" cannot be recovered")
            .map(|(before, _)| before)
            .unwrap_or(rest)
    } else {
        return None;
    };
    let (role, rest) = rest.split_once(" name=")?;
    let role = role.trim();
    if role.is_empty() {
        return None;
    }
    // A generic element can have no accessible name; recovery resolves it
    // from the ref in the previous snapshot instead.
    Some((role.to_string(), normalize_target_name(rest)))
}

fn find_replacement_ref(
    fresh_tree: &str,
    previous_tree: &[String],
    old_ref: &str,
    error: &str,
) -> Option<String> {
    let (role, name) = parse_stale_locator(error)?;
    let fresh_lines: Vec<String> = fresh_tree.lines().map(str::to_string).collect();
    let fresh_entries = crate::observation::tree_entries(&fresh_lines);
    let (target_role, target_name) = if name.is_empty() {
        let old_bare = old_ref.trim_start_matches('@');
        let previous_entries = crate::observation::tree_entries(previous_tree);
        let entry = previous_entries
            .iter()
            .find(|entry| entry.reference.as_deref() == Some(old_bare))?;
        let label = entry.label.trim();
        if label.is_empty() {
            return None;
        }
        (entry.role.clone(), normalize_target_name(label))
    } else {
        (role, name)
    };
    let matching: std::collections::HashSet<String> = fresh_entries
        .iter()
        .filter(|entry| {
            entry.role.eq_ignore_ascii_case(&target_role)
                && normalize_target_name(&entry.label) == target_name
        })
        .filter_map(|entry| entry.reference.clone())
        .collect();
    if matching.len() == 1 {
        matching.into_iter().next()
    } else {
        None
    }
}

/// Role and accessible name from one daemon tree line, before compaction.
#[cfg(test)]
fn line_role_and_name(line: &str) -> Option<(&str, String)> {
    let body = line.trim_start().strip_prefix("- ")?;
    let role_end = body
        .find(|ch: char| ch.is_whitespace() || ch == '"')
        .unwrap_or(body.len());
    let role = &body[..role_end];
    let rest = body[role_end..].trim_start();
    let name = if let Some(quoted) = rest.strip_prefix('"') {
        let mut out = String::new();
        let mut escaped = false;
        for ch in quoted.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                break;
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        String::new()
    };
    Some((role, name))
}

fn normalize_target_name(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn full_snapshot_tree(data: &Value) -> Option<String> {
    let snapshot = data.get("snapshot")?;
    match snapshot {
        Value::String(text) => Some(text.clone()),
        Value::Object(map) => map.get("tree").and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

pub(crate) fn tabs_from(data: &Value) -> Vec<TabInfo> {
    data.get("tabs")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|tab| {
                    Some(TabInfo {
                        id: tab.get("tabId").and_then(Value::as_str)?.to_string(),
                        title: tab
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        url: tab
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        active: tab.get("active").and_then(Value::as_bool).unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `@e3` is what the snapshot shows and what the daemon expects.
fn selector(element: &str) -> String {
    let bare = element.trim().trim_start_matches('@');
    format!("@{bare}")
}

/// `1` and `t1` name the same tab; the daemon only accepts `t1`.
fn normalize_tab(raw: &str) -> String {
    let raw = raw.trim();
    if !raw.is_empty() && raw.chars().all(|c| c.is_ascii_digit()) {
        format!("t{raw}")
    } else {
        raw.to_string()
    }
}

fn scroll(delta_y: f64) -> (&'static str, u64) {
    let direction = if delta_y < 0.0 { "up" } else { "down" };
    let amount = delta_y.abs().round() as u64;
    (direction, amount.max(1))
}

/// Visible text only: daemon `read` returns textContent, which includes
/// display:none / opacity:0 / zero-size tooltip and dropdown copies of the
/// page. Walk the rendered box tree and skip elements the user cannot see.
fn visible_text_script(selector: Option<&str>) -> String {
    let root = match selector {
        Some(selector) => format!(
            "document.querySelector({})",
            serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".to_string())
        ),
        None => "document.body".to_string(),
    };
    format!(
        r#"(() => {{
  const root = {root};
  if (!root) throw new Error('no element matches selector');
  const out = [];
  const walk = (el) => {{
    const tag = el.tagName;
    if (tag === 'SCRIPT' || tag === 'STYLE' || tag === 'NOSCRIPT' || tag === 'TEMPLATE') return;
    const style = window.getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden' || style.visibility === 'collapse') return;
    if (parseFloat(style.opacity || '1') === 0) return;
    if (style.display !== 'contents') {{
      const rect = el.getBoundingClientRect();
      if (rect.width <= 0 || rect.height <= 0) return;
    }}
    for (const node of el.childNodes) {{
      if (node.nodeType === Node.TEXT_NODE) {{
        const text = node.textContent.replace(/\s+/g, ' ').trim();
        if (text) out.push(text);
      }} else if (node.nodeType === Node.ELEMENT_NODE) {{
        walk(node);
      }}
    }}
  }};
  walk(root);
  return out.join('\n');
}})()"#
    )
}

fn truncate(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((idx, _)) => format!("{}…", &text[..idx]),
        None => text.to_string(),
    }
}

/// The daemon request for one model action, when the browser must run it.
pub(crate) fn request_for(
    action: &Action,
    tabs: &[TabInfo],
) -> Result<Option<(&'static str, Value)>> {
    let request = match action {
        Action::Navigate { url } => ("navigate", json!({ "url": url })),
        Action::Click { element } => ("click", json!({ "selector": selector(element) })),
        Action::Fill { element, text } => (
            "fill",
            json!({ "selector": selector(element), "value": text }),
        ),
        Action::TypeText { element, text, .. } => (
            "type",
            json!({ "selector": selector(element), "text": text }),
        ),
        Action::Press { key } => ("press", json!({ "key": key })),
        Action::Select { element, value } => (
            "select",
            json!({ "selector": selector(element), "values": value }),
        ),
        Action::Scroll { delta_y } => {
            let (direction, amount) = scroll(*delta_y);
            (
                "scroll",
                json!({ "direction": direction, "amount": amount }),
            )
        }
        Action::Back => ("back", json!({})),
        Action::Wait { ms } => ("wait", json!({ "timeout": ms })),
        Action::Read { selector } => (
            "evaluate",
            json!({ "script": visible_text_script(selector.as_deref()) }),
        ),
        Action::Eval { script } => ("evaluate", json!({ "script": fresh_eval_script(script) })),
        Action::TabNew { url: Some(url) } => ("tab_new", json!({ "url": url })),
        Action::TabNew { url: None } => ("tab_new", json!({})),
        Action::TabList => ("tab_list", json!({})),
        Action::TabSwitch { tab_id: id } => ("tab_switch", json!({ "tabId": normalize_tab(id) })),
        Action::TabClose { tab_id } => {
            let id = match tab_id {
                Some(raw) => normalize_tab(raw),
                None => tabs
                    .iter()
                    .find(|tab| tab.active)
                    .or_else(|| tabs.first())
                    .map(|tab| tab.id.clone())
                    .ok_or_else(|| {
                        anyhow::anyhow!("cannot close a tab: no active tab is known yet")
                    })?,
            };
            ("tab_close", json!({ "tabId": id }))
        }
        Action::Snapshot { .. }
        | Action::WaitFor { .. }
        | Action::Look { .. }
        | Action::Finish { .. } => return Ok(None),
    };
    Ok(Some(request))
}

fn success_outcome(action_name: &str, action: &Action, data: &Value) -> Outcome {
    let (url_changed, tab_changed) = Outcome::flags(action_name);
    let payload = match action {
        Action::Read { .. } => data
            .get("content")
            .or_else(|| data.get("result"))
            .map(as_text)
            .unwrap_or_default(),
        Action::Eval { .. } => data.get("result").map(as_text).unwrap_or_default(),
        _ => String::new(),
    };
    let detail = match action {
        Action::Read { .. } if !payload.trim().is_empty() => format!(
            "{action_name} ok, {} chars of text:\n{}",
            payload.chars().count(),
            truncate(&payload, READ_CHARS)
        ),
        Action::Read { .. } => format!("{action_name} ok, 0 chars of text"),
        Action::Eval { .. } => format!("{action_name} -> {}", truncate(&payload, EVAL_CHARS)),
        _ => format!("{action_name} ok"),
    };
    Outcome {
        detail,
        url_changed,
        tab_changed,
        failed: false,
    }
}

fn as_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::parse_action_list;
    use crate::observation::first_ref;
    use serde_json::json;

    fn action(one: &str) -> Action {
        parse_action_list(&format!("{{\"actions\":[{one}]}}"))
            .unwrap()
            .remove(0)
    }

    fn tabs() -> Vec<TabInfo> {
        vec![
            TabInfo {
                id: "t1".to_string(),
                title: "A".to_string(),
                url: "https://a/".to_string(),
                active: false,
            },
            TabInfo {
                id: "t2".to_string(),
                title: "B".to_string(),
                url: "https://b/".to_string(),
                active: true,
            },
        ]
    }

    fn request(one: &str) -> (&'static str, Value) {
        let action = action(one);
        request_for(&action, &tabs()).unwrap().unwrap()
    }

    #[test]
    fn refs_are_sent_to_the_daemon_with_the_at_sign() {
        assert_eq!(
            request("{\"action\":\"click\",\"ref\":\"@e3\"}"),
            ("click", json!({"selector": "@e3"}))
        );
        assert_eq!(
            request("{\"action\":\"fill\",\"ref\":\"e3\",\"text\":\"hi\"}"),
            ("fill", json!({"selector": "@e3", "value": "hi"}))
        );
        assert_eq!(
            request("{\"action\":\"select\",\"ref\":\"@e3\",\"value\":\"Japan\"}"),
            ("select", json!({"selector": "@e3", "values": "Japan"}))
        );
    }

    #[test]
    fn type_never_sends_an_unknown_enter_field() {
        let (name, params) =
            request("{\"action\":\"type\",\"ref\":\"@e3\",\"text\":\"abc\",\"enter\":true}");
        assert_eq!(name, "type");
        assert_eq!(params, json!({"selector": "@e3", "text": "abc"}));
        assert!(
            params.get("enter").is_none(),
            "the daemon has no enter flag: {params}"
        );
    }

    #[test]
    fn scroll_maps_the_sign_to_a_direction() {
        assert_eq!(
            request("{\"action\":\"scroll\",\"delta_y\":600}"),
            ("scroll", json!({"direction": "down", "amount": 600}))
        );
        assert_eq!(
            request("{\"action\":\"scroll\",\"delta_y\":-240.4}"),
            ("scroll", json!({"direction": "up", "amount": 240}))
        );
    }

    #[test]
    fn simple_actions_map_to_their_daemon_names() {
        assert_eq!(
            request("{\"action\":\"navigate\",\"url\":\"https://x/\"}"),
            ("navigate", json!({"url": "https://x/"}))
        );
        assert_eq!(request("{\"action\":\"back\"}"), ("back", json!({})));
        assert_eq!(
            request("{\"action\":\"press\",\"key\":\"Enter\"}"),
            ("press", json!({"key": "Enter"}))
        );
        assert_eq!(
            request("{\"action\":\"wait\",\"ms\":500}"),
            ("wait", json!({"timeout": 500}))
        );
        let (name, params) = request("{\"action\":\"read\"}");
        assert_eq!(name, "evaluate");
        let script = params["script"].as_str().unwrap();
        assert!(script.contains("document.body"), "{script}");
        assert!(script.contains("getComputedStyle"), "{script}");
        assert!(script.contains("getBoundingClientRect"), "{script}");
        let (name, params) = request("{\"action\":\"eval\",\"script\":\"1+1\"}");
        assert_eq!(name, "evaluate");
        assert_eq!(params["script"], "(function(){ return eval(\"1+1\"); })()");
        assert_eq!(
            request("{\"action\":\"tab_list\"}"),
            ("tab_list", json!({}))
        );
        assert_eq!(request("{\"action\":\"tab_new\"}"), ("tab_new", json!({})));
        assert_eq!(
            request("{\"action\":\"tab_new\",\"url\":\"https://x/\"}"),
            ("tab_new", json!({"url": "https://x/"}))
        );
    }

    #[test]
    fn reading_one_element_goes_through_evaluate() {
        let (name, params) = request("{\"action\":\"read\",\"selector\":\"main > p\"}");
        assert_eq!(name, "evaluate");
        let script = params["script"].as_str().unwrap();
        assert!(script.contains("querySelector"), "{script}");
        assert!(
            script.contains("\"main > p\""),
            "the selector must be quoted as JSON: {script}"
        );
        assert!(script.contains("no element matches selector"), "{script}");
        assert!(script.contains("getComputedStyle"), "{script}");
    }

    #[test]
    fn tab_ids_are_normalized_to_the_daemon_form() {
        assert_eq!(
            request("{\"action\":\"tab_switch\",\"tab_id\":\"2\"}"),
            ("tab_switch", json!({"tabId": "t2"}))
        );
        assert_eq!(
            request("{\"action\":\"tab_close\",\"tab_id\":\"t1\"}"),
            ("tab_close", json!({"tabId": "t1"}))
        );
    }

    #[test]
    fn tab_close_without_an_id_targets_the_active_tab() {
        assert_eq!(
            request("{\"action\":\"tab_close\"}"),
            ("tab_close", json!({"tabId": "t2"}))
        );
        let none = request_for(&action("{\"action\":\"tab_close\"}"), &[]).unwrap_err();
        assert!(format!("{none:#}").contains("active tab"), "{none:#}");
    }

    #[test]
    fn loop_owned_actions_are_not_browser_requests() {
        for one in [
            "{\"action\":\"snapshot\",\"full\":true}",
            "{\"action\":\"look\",\"question\":\"q\"}",
            "{\"action\":\"finish\",\"final_answer\":\"a\"}",
        ] {
            assert!(
                request_for(&action(one), &tabs()).unwrap().is_none(),
                "{one}"
            );
        }
    }

    #[test]
    fn a_read_result_carries_the_page_text_to_the_model() {
        let outcome = success_outcome(
            "read",
            &action("{\"action\":\"read\"}"),
            &json!({"content": "Hello\nWorld"}),
        );
        assert!(!outcome.failed);
        assert!(
            outcome.detail.contains("Hello\nWorld"),
            "{}",
            outcome.detail
        );
    }

    #[test]
    fn an_eval_result_carries_the_value_to_the_model() {
        let outcome = success_outcome(
            "evaluate",
            &action("{\"action\":\"eval\",\"script\":\"document.title\"}"),
            &json!({"result": "Example Domain"}),
        );
        assert!(
            outcome.detail.contains("Example Domain"),
            "{}",
            outcome.detail
        );
    }

    #[test]
    fn text_observation_requests_compact_noninteractive_snapshots() {
        assert_eq!(
            snapshot_params(false, true),
            json!({"interactive": true, "delta": false})
        );
        assert_eq!(
            snapshot_params(true, false),
            json!({"interactive": false, "compact": true, "delta": true})
        );
        assert_eq!(
            snapshot_params(true, true),
            json!({"interactive": false, "compact": true, "delta": false})
        );
    }

    #[test]
    fn stale_locator_errors_yield_the_role_and_trimmed_name() {
        let (role, name) =
            parse_stale_locator("Could not locate element with role=checkbox name=CD3-EPSILON   ")
                .unwrap();
        assert_eq!(role, "checkbox");
        assert_eq!(name, "cd3-epsilon");
        let (role, name) = parse_stale_locator(
            "Stale ref for role=generic name= cannot be recovered: the snapshot had several matching elements",
        )
        .unwrap();
        assert_eq!(role, "generic");
        assert_eq!(name, "");
        assert!(parse_stale_locator("Unknown ref: e5").is_none());
    }

    #[test]
    fn a_stale_generic_ref_is_recovered_from_its_previous_child_text() {
        let previous = vec![
            "- generic".to_string(),
            "  - generic [ref=e15] clickable [cursor:pointer, onclick]".to_string(),
            "    - StaticText \"Analysis\"".to_string(),
        ];
        let fresh = "- generic [ref=e20] clickable [onclick]\n  - StaticText \"Analysis\"\n- button \"Close\" [ref=e47]";
        assert_eq!(
            find_replacement_ref(
                fresh,
                &previous,
                "@e15",
                "Stale ref for role=generic name= cannot be recovered: the snapshot had several matching elements"
            )
            .as_deref(),
            Some("e20")
        );
    }

    #[test]
    fn a_named_stale_ref_is_recovered_from_a_fresh_snapshot() {
        let fresh = "- checkbox \"CD3E  \" [checked=false, ref=e187]";
        assert_eq!(
            find_replacement_ref(
                fresh,
                &[],
                "@e10",
                "Could not locate element with role=checkbox name=CD3E"
            )
            .as_deref(),
            Some("e187")
        );
    }

    #[test]
    fn a_fresh_snapshot_line_matches_its_role_and_name() {
        let lines = [
            "- button \"Close\" [ref=e47]",
            "- checkbox \"CD3E  \" [checked=false, ref=e187]",
            "- generic \"Studies\" [ref=e13] clickable [onclick]",
        ];
        let parsed: Vec<_> = lines
            .iter()
            .filter_map(|line| {
                let (role, name) = line_role_and_name(line)?;
                Some((
                    role.to_string(),
                    normalize_target_name(&name),
                    first_ref(line),
                ))
            })
            .collect();
        assert_eq!(
            parsed[0],
            (
                "button".to_string(),
                "close".to_string(),
                Some("e47".to_string())
            )
        );
        assert_eq!(
            parsed[1],
            (
                "checkbox".to_string(),
                "cd3e".to_string(),
                Some("e187".to_string())
            )
        );
    }

    #[test]
    fn only_actions_that_can_navigate_are_url_checked() {
        for one in [
            "{\"action\":\"click\",\"ref\":\"@e1\"}",
            "{\"action\":\"press\",\"key\":\"Enter\"}",
            "{\"action\":\"type\",\"ref\":\"@e1\",\"text\":\"x\",\"enter\":true}",
            "{\"action\":\"eval\",\"script\":\"location.href='https://x/'\"}",
            "{\"action\":\"navigate\",\"url\":\"https://x/\"}",
            "{\"action\":\"back\"}",
        ] {
            assert!(may_navigate(&action(one)), "{one} must be URL-checked");
        }
        for one in [
            "{\"action\":\"fill\",\"ref\":\"@e1\",\"text\":\"x\"}",
            "{\"action\":\"type\",\"ref\":\"@e1\",\"text\":\"x\"}",
            "{\"action\":\"scroll\",\"delta_y\":10}",
            "{\"action\":\"read\"}",
            "{\"action\":\"press\",\"key\":\"Tab\"}",
        ] {
            assert!(
                !may_navigate(&action(one)),
                "{one} must not cost a URL request"
            );
        }
    }

    #[test]
    fn flags_mark_navigations_and_tab_changes() {
        let navigate = success_outcome(
            "navigate",
            &action("{\"action\":\"navigate\",\"url\":\"https://x/\"}"),
            &json!({}),
        );
        assert!(navigate.url_changed && !navigate.tab_changed);
        let switch = success_outcome(
            "tab_switch",
            &action("{\"action\":\"tab_switch\",\"tab_id\":\"t1\"}"),
            &json!({}),
        );
        assert!(switch.tab_changed && !switch.url_changed);
        let close = success_outcome(
            "tab_close",
            &action("{\"action\":\"tab_close\",\"tab_id\":\"t1\"}"),
            &json!({}),
        );
        assert!(close.tab_changed && !close.url_changed);
        let new = success_outcome("tab_new", &action("{\"action\":\"tab_new\"}"), &json!({}));
        assert!(new.tab_changed && !new.url_changed);
        let click = success_outcome(
            "click",
            &action("{\"action\":\"click\",\"ref\":\"@e1\"}"),
            &json!({}),
        );
        assert!(!click.url_changed && !click.tab_changed && !click.failed);
    }
}
