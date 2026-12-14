//! `Driver` on top of the daemon: one snapshot plus one tab list per step.

use anyhow::{bail, Context, Result};
use serde_json::json;
use serde_json::Value;
use tracing::{debug, info, warn};

use crate::agent::{Driver, Outcome};
use crate::config::Config;
use crate::daemon::DaemonClient;
use crate::eyes::Eyes;
use crate::llm::Action;
use crate::observation::{Observation, TabInfo};

/// What `read` puts into one prompt before the rest is cut off.
const READ_CHARS: usize = 8000;
/// Enough of an `eval` result to be useful, little enough to never blow up a
/// prompt.
const EVAL_CHARS: usize = 2000;

pub struct BrowserDriver {
    daemon: DaemonClient,
    eyes: Option<Eyes>,
    tree: Vec<String>,
    tabs: Vec<TabInfo>,
    step: usize,
    screenshot_dir: std::path::PathBuf,
}

impl BrowserDriver {
    /// Connect (starting the daemon when needed) and reset the session to one
    /// blank tab, so a run never observes the leftovers of the previous run.
    pub async fn connect(cfg: &Config) -> Result<Self> {
        let env: std::collections::HashMap<String, String> = std::env::vars().collect();
        let dir = crate::daemon::socket_dir(&env);
        Self::connect_in(&dir, cfg).await
    }

    /// Same, with an explicit socket directory (tests keep it out of the user's
    /// session directory).
    pub async fn connect_in(dir: &std::path::Path, cfg: &Config) -> Result<Self> {
        let daemon = DaemonClient::connect_in(dir, cfg).await?;
        let mut driver = Self {
            daemon,
            eyes: Eyes::new(cfg),
            tree: Vec::new(),
            tabs: Vec::new(),
            step: 0,
            screenshot_dir: cfg.screenshot_dir.clone(),
        };
        driver.reset_session().await?;
        Ok(driver)
    }

    pub async fn reset_session(&mut self) -> Result<()> {
        let reply = self
            .daemon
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
        if let Some(keep) = &keep {
            for tab in &self.tabs {
                if &tab.id != keep {
                    if let Err(err) = self
                        .daemon
                        .call("tab_close", json!({ "tabId": tab.id }))
                        .await
                    {
                        warn!(tab = %tab.id, error = %format!("{err:#}"), "closing a leftover tab failed");
                    }
                }
            }
            let _ = self
                .daemon
                .call("tab_switch", json!({ "tabId": keep }))
                .await;
        }
        let blank = self
            .daemon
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
            .daemon
            .call(
                "snapshot",
                json!({ "interactive": true, "delta": !force_full }),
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

        match self.daemon.call("tab_list", json!({})).await {
            Ok(reply) if reply.success => {
                if let Some(tabs) = reply.data().get("tabs") {
                    merged["tabs"] = tabs.clone();
                }
                self.tabs = tabs_from(reply.data());
            }
            Ok(reply) => warn!(error = %reply.error_text(), "tab_list failed next to the snapshot"),
            Err(err) => warn!(error = %format!("{err:#}"), "tab_list failed next to the snapshot"),
        }

        Observation::parse(&merged, &self.tree, force_full)
    }

    /// Leave the last tree and a fresh screenshot next to the run, so a failed
    /// or timed-out run can be inspected without repeating it.
    pub async fn save_debug_artifacts(&mut self) -> Result<Vec<std::path::PathBuf>> {
        std::fs::create_dir_all(&self.screenshot_dir).with_context(|| {
            format!("creating {}", self.screenshot_dir.display())
        })?;
        let stamp = std::process::id();
        let tree_path = self.screenshot_dir.join(format!("last-{stamp}.txt"));
        std::fs::write(&tree_path, self.tree.join("\n"))
            .with_context(|| format!("writing {}", tree_path.display()))?;
        let shot_path = self.screenshot_dir.join(format!("last-{stamp}.jpg"));
        let reply = self
            .daemon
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
}

#[async_trait::async_trait]
impl Driver for BrowserDriver {
    async fn observe(&mut self, force_full: bool) -> Result<Observation> {
        self.step += 1;
        match self.snapshot(force_full).await {
            Ok(observation) => {
                self.tree = observation.tree.clone();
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
        let Some((name, params)) = request_for(action, &self.tabs)? else {
            return Ok(Outcome {
                detail: format!("{name_hint} is handled by the loop, not the browser", name_hint = action_hint(action)),
                failed: true,
                ..Outcome::default()
            });
        };
        let reply = self
            .daemon
            .call(name, params)
            .await
            .with_context(|| format!("daemon request `{name}`"))?;
        let mut outcome = if reply.success {
            success_outcome(name, action, reply.data())
        } else {
            Outcome::from_reply(name, reply)
        };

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

        if matches!(
            action,
            Action::TabNew { .. } | Action::TabSwitch { .. } | Action::TabClose { .. }
        ) {
            if let Ok(reply) = self.daemon.call("tab_list", json!({})).await {
                if reply.success {
                    self.tabs = tabs_from(reply.data());
                }
            }
        }

        debug!(action = name, detail = %outcome.detail, "browser action");
        Ok(outcome)
    }

    async fn look(&mut self, question: &str) -> Result<String> {
        let step = self.step;
        let Some(eyes) = self.eyes.as_mut() else {
            bail!("look is off for this run (--look false or no eyes model)");
        };
        std::fs::create_dir_all(eyes.dir())
            .with_context(|| format!("creating {}", eyes.dir().display()))?;
        let path = eyes.path_for(step);
        let reply = self
            .daemon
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
        // The image is only needed until the eyes model has seen it.
        let _ = tokio::fs::remove_file(&path).await;
        eyes.look(&bytes, question).await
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

fn tabs_from(data: &Value) -> Vec<TabInfo> {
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

fn read_script(selector: &str) -> String {
    let quoted = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        "(() => {{ const el = document.querySelector({quoted}); return el ? (el.innerText ?? el.textContent ?? '') : ''; }})()"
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
            ("scroll", json!({ "direction": direction, "amount": amount }))
        }
        Action::Back => ("back", json!({})),
        Action::Wait { ms } => ("wait", json!({ "timeout": ms })),
        Action::Read { selector: None } => ("read", json!({ "timeout": 10000 })),
        Action::Read {
            selector: Some(selector),
        } => ("evaluate", json!({ "script": read_script(selector) })),
        Action::Eval { script } => ("evaluate", json!({ "script": script })),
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
        Action::Snapshot { .. } | Action::Look { .. } | Action::Finish { .. } => return Ok(None),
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
        let (name, params) = request("{\"action\":\"type\",\"ref\":\"@e3\",\"text\":\"abc\",\"enter\":true}");
        assert_eq!(name, "type");
        assert_eq!(params, json!({"selector": "@e3", "text": "abc"}));
        assert!(params.get("enter").is_none(), "the daemon has no enter flag: {params}");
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
        assert_eq!(request("{\"action\":\"navigate\",\"url\":\"https://x/\"}"), ("navigate", json!({"url": "https://x/"})));
        assert_eq!(request("{\"action\":\"back\"}"), ("back", json!({})));
        assert_eq!(request("{\"action\":\"press\",\"key\":\"Enter\"}"), ("press", json!({"key": "Enter"})));
        assert_eq!(request("{\"action\":\"wait\",\"ms\":500}"), ("wait", json!({"timeout": 500})));
        assert_eq!(request("{\"action\":\"read\"}"), ("read", json!({"timeout": 10000})));
        assert_eq!(request("{\"action\":\"eval\",\"script\":\"1+1\"}"), ("evaluate", json!({"script": "1+1"})));
        assert_eq!(request("{\"action\":\"tab_list\"}"), ("tab_list", json!({})));
        assert_eq!(request("{\"action\":\"tab_new\"}"), ("tab_new", json!({})));
        assert_eq!(request("{\"action\":\"tab_new\",\"url\":\"https://x/\"}"), ("tab_new", json!({"url": "https://x/"})));
    }

    #[test]
    fn reading_one_element_goes_through_evaluate() {
        let (name, params) = request("{\"action\":\"read\",\"selector\":\"main > p\"}");
        assert_eq!(name, "evaluate");
        let script = params["script"].as_str().unwrap();
        assert!(script.contains("querySelector"), "{script}");
        assert!(script.contains("\"main > p\""), "the selector must be quoted as JSON: {script}");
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
            assert!(request_for(&action(one), &tabs()).unwrap().is_none(), "{one}");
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
        assert!(outcome.detail.contains("Hello\nWorld"), "{}", outcome.detail);
    }

    #[test]
    fn an_eval_result_carries_the_value_to_the_model() {
        let outcome = success_outcome(
            "evaluate",
            &action("{\"action\":\"eval\",\"script\":\"document.title\"}"),
            &json!({"result": "Example Domain"}),
        );
        assert!(outcome.detail.contains("Example Domain"), "{}", outcome.detail);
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
        let new = success_outcome(
            "tab_new",
            &action("{\"action\":\"tab_new\"}"),
            &json!({}),
        );
        assert!(new.tab_changed && !new.url_changed);
        let click = success_outcome(
            "click",
            &action("{\"action\":\"click\",\"ref\":\"@e1\"}"),
            &json!({}),
        );
        assert!(!click.url_changed && !click.tab_changed && !click.failed);
    }
}
