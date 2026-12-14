//! Chrome/CDP layer: launch or attach, screencast, DOM observation, action
//! execution.
//!
//! The model never touches the DOM directly; it references numeric ids that
//! `som.js` tagged with `data-ba-id` during the last observation. Actions are
//! executed with raw CDP input events, so the page sees real mouse/keyboard
//! input (important for React/Vue controlled inputs and for anti-bot checks).

use crate::config::Config;
use crate::llm::{truncate, BrowserAction, ReadScope, MAX_READ_CHARS};
use crate::vision::VisionPipeline;
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::input::{
    DispatchKeyEventParams, DispatchKeyEventType, DispatchMouseEventParams, DispatchMouseEventType,
    InsertTextParams, MouseButton,
};
use chromiumoxide::cdp::browser_protocol::page::{
    EventScreencastFrame, ScreencastFrameAckParams, StartScreencastFormat, StartScreencastParams,
    StopScreencastParams,
};
use chromiumoxide::cdp::browser_protocol::target::TargetId;
use chromiumoxide::handler::viewport::Viewport;
use chromiumoxide::page::Page;
use futures::StreamExt;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

const SOM_JS: &str = include_str!("som.js");
const LOAD_TIMEOUT_MS: u64 = 5_000;
const QUIET_MS: u64 = 300;
const CLICK_SETTLE_MS: u64 = 400;
const FIRST_TAB_ID: u32 = 1;

/// Pages worth adopting: real documents. `chrome://`, `devtools://` and blank
/// targets are Chrome internals, never part of the task.
fn is_adoptable(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://") || url.starts_with("file://")
}

fn popup_note(tab: Option<u32>) -> String {
    match tab {
        Some(id) => format!(" (a popup opened tab [{id}], which is now active)"),
        None => String::new(),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElementInfo {
    pub id: u32,
    pub tag: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub placeholder: String,
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub onscreen: bool,
    #[serde(default)]
    pub in_dialog: bool,
    #[serde(default)]
    pub w: f64,
    #[serde(default)]
    pub h: f64,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub checked: Option<bool>,
    #[serde(default)]
    pub options: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DomSnapshot {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub scroll_y: f64,
    #[serde(default)]
    pub doc_h: f64,
    #[serde(default)]
    pub viewport_h: f64,
    #[serde(default)]
    pub dialog_open: bool,
    #[serde(default)]
    pub count: usize,
    #[serde(default)]
    pub elements: Vec<ElementInfo>,
}

impl DomSnapshot {
    pub fn element_ids(&self) -> HashSet<u32> {
        self.elements.iter().map(|e| e.id).collect()
    }

    /// Compact, token-cheap rendering for the brain prompt.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "URL: {}\nTITLE: {}\nSCROLL: y={:.0} of {:.0} (viewport {:.0}px)\n",
            self.url,
            truncate(&self.title, 120),
            self.scroll_y,
            self.doc_h,
            self.viewport_h
        ));
        if self.dialog_open {
            out.push_str("DIALOG: a modal/dialog is OPEN; elements marked [dialog] are inside it\n");
        }
        out.push_str(&format!("DOM ({} interactive elements):\n", self.elements.len()));
        if self.elements.is_empty() {
            out.push_str("(none - the page may still be loading, or it only has non-interactive content; use read_text)\n");
        }
        for e in &self.elements {
            out.push_str(&format!(
                "[{}] {}",
                e.id,
                if e.kind.is_empty() {
                    e.tag.clone()
                } else {
                    format!("{}[{}]", e.tag, e.kind)
                }
            ));
            let label = if e.text.is_empty() {
                e.placeholder.clone()
            } else {
                e.text.clone()
            };
            if !label.is_empty() {
                out.push_str(&format!(" \"{}\"", truncate(&label, 80)));
            }
            if let Some(v) = e.value.as_ref().filter(|v| !v.is_empty()) {
                out.push_str(&format!(" value=\"{}\"", truncate(v, 40)));
            }
            if let Some(true) = e.checked {
                out.push_str(" [checked]");
            }
            if let Some(opts) = e.options.as_ref().filter(|o| !o.is_empty()) {
                out.push_str(&format!(
                    " options=[{}]",
                    opts.iter()
                        .take(8)
                        .map(|o| format!("\"{}\"", truncate(o, 24)))
                        .collect::<Vec<_>>()
                        .join(",")
                ));
            }
            out.push_str(&format!(
                " at ({:.0},{:.0}){}{}",
                e.x,
                e.y,
                if e.onscreen { "" } else { " offscreen" },
                if e.in_dialog { " [dialog]" } else { "" }
            ));
            out.push('\n');
        }
        out
    }
}

#[derive(Debug, Default)]
pub struct ActionOutcome {
    pub detail: String,
    pub mutated: bool,
    pub url_changed: bool,
    /// The active tab changed (explicit tab action or an adopted popup), so the
    /// element ids of the current step are stale and the batch must stop.
    pub tab_changed: bool,
}

/// One open tab as shown to the brain.
#[derive(Debug, Clone)]
pub struct TabInfo {
    pub id: u32,
    pub title: String,
    pub url: String,
    pub active: bool,
}

struct TabHandle {
    id: u32,
    page: Page,
    target: TargetId,
    /// Last url/title we saw, used when a CDP roundtrip fails.
    url: String,
    title: String,
    /// Tabs the user already had open before we connected are never adopted,
    /// but the flag also guards shutdown in attached mode.
    created_by_us: bool,
}

struct Screencast {
    tab_id: u32,
    task: JoinHandle<()>,
}

pub struct BrowserSession {
    tabs: Vec<TabHandle>,
    active: u32,
    next_tab_id: u32,
    /// Tabs that existed before this session started (attached mode: the user's
    /// own tabs) - never adopted, never closed.
    ignore_targets: HashSet<TargetId>,
    snapshot: DomSnapshot,
    shot_tx: watch::Sender<Option<Vec<u8>>>,
    shot_rx: watch::Receiver<Option<Vec<u8>>>,
    screencast: Option<Screencast>,
    vision: Option<Arc<VisionPipeline>>,
    screenshot_dir: PathBuf,
    tasks: Vec<JoinHandle<()>>,
    browser: Option<Browser>,
    connected: bool,
    /// Set once the session performed its first action. Until then a page we
    /// do not know about is more likely a late discovery of the user's tabs
    /// than a popup, so adoption stays off.
    acted: bool,
    viewport: (u32, u32),
}

impl BrowserSession {
    pub async fn start(cfg: &Config, vision: Option<Arc<VisionPipeline>>) -> Result<Self> {
        let (browser, handler, connected) = match cfg.cdp_url.as_deref() {
            Some(url) => {
                info!(url, "attaching to existing Chrome over CDP");
                let (browser, handler) = Browser::connect(url.to_string())
                    .await
                    .with_context(|| format!("connecting to CDP endpoint {url}"))?;
                (browser, handler, true)
            }
            None => {
                let executable = resolve_chrome(cfg.chrome_path.as_deref())?;
                info!(chrome = %executable.display(), headless = cfg.headless, "launching Chrome");
                std::fs::create_dir_all(&cfg.profile_dir)
                    .with_context(|| format!("creating profile dir {}", cfg.profile_dir.display()))?;
                clear_stale_profile_lock(&cfg.profile_dir);
                let mut builder = BrowserConfig::builder()
                    .no_sandbox()
                    .window_size(cfg.viewport.0, cfg.viewport.1)
                    .viewport(Viewport {
                        width: cfg.viewport.0,
                        height: cfg.viewport.1,
                        device_scale_factor: Some(1.0),
                        emulating_mobile: false,
                        is_landscape: false,
                        has_touch: false,
                    })
                    .chrome_executable(&executable)
                    .user_data_dir(&cfg.profile_dir)
                    .launch_timeout(Duration::from_secs(30))
                    .arg("--disable-gpu")
                    .arg("--disable-dev-shm-usage")
                    .arg("--no-first-run")
                    .arg("--no-default-browser-check")
                    .arg("--disable-background-timer-throttling")
                    .arg("--disable-backgrounding-occluded-windows")
                    .arg("--disable-renderer-backgrounding")
                    .hide();
                if !cfg.headless {
                    builder = builder.with_head();
                }
                let browser_cfg = builder.build().map_err(|e| anyhow!("browser config: {e}"))?;
                let (browser, handler) = tokio::time::timeout(
                    Duration::from_secs(45),
                    Browser::launch(browser_cfg),
                )
                .await
                .map_err(|_| {
                    anyhow!(
                        "Chrome did not start within 45s; the profile {} may be locked by another instance",
                        cfg.profile_dir.display()
                    )
                })?
                .context("launching Chrome failed (is the profile locked by another Chrome?)")?;
                (browser, handler, false)
            }
        };

        // The handler must be polled or every CDP command hangs.
        let mut handler = handler;
        let handler_task = tokio::spawn(async move {
            while handler.next().await.is_some() {}
            debug!("CDP handler stream ended");
        });

        let page = browser.new_page("about:blank").await?;
        let _ = page.bring_to_front().await;

        // Tabs that predate this session are never adopted, switched to or
        // closed: in attached mode they are the user's own tabs. The handler
        // discovers existing targets asynchronously right after launch/connect,
        // so wait for the list to settle instead of trusting one early call.
        let own_target = page.target_id().clone();
        let mut ignore_targets = HashSet::new();
        let mut previous: HashSet<TargetId> = HashSet::new();
        let mut stable = 0;
        for _ in 0..30 {
            let current: HashSet<TargetId> = browser
                .pages()
                .await
                .unwrap_or_default()
                .iter()
                .map(|page| page.target_id().clone())
                .collect();
            if current == previous && !current.is_empty() {
                stable += 1;
                if stable >= 2 {
                    ignore_targets = current;
                    break;
                }
            } else {
                stable = 0;
            }
            previous = current;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if ignore_targets.is_empty() {
            ignore_targets = previous;
        }
        ignore_targets.remove(&own_target);

        let (tx, rx) = watch::channel(None::<Vec<u8>>);
        let tasks = vec![handler_task];

        let mut session = Self {
            tabs: vec![TabHandle {
                id: FIRST_TAB_ID,
                target: page.target_id().clone(),
                page,
                url: String::new(),
                title: String::new(),
                created_by_us: true,
            }],
            active: FIRST_TAB_ID,
            next_tab_id: FIRST_TAB_ID + 1,
            ignore_targets,
            snapshot: DomSnapshot::default(),
            shot_tx: tx,
            shot_rx: rx,
            screencast: None,
            vision,
            screenshot_dir: cfg.screenshot_dir.clone(),
            tasks,
            browser: Some(browser),
            connected,
            acted: false,
            viewport: cfg.viewport,
        };
        session.start_screencast().await?;
        Ok(session)
    }

    pub fn snapshot(&self) -> &DomSnapshot {
        &self.snapshot
    }

    /// Page of the active tab.
    pub fn page(&self) -> &Page {
        &self.active_tab().page
    }

    fn active_tab(&self) -> &TabHandle {
        self.tabs
            .iter()
            .find(|tab| tab.id == self.active)
            .unwrap_or_else(|| &self.tabs[0])
    }

    /// Ids of every open tab, for action validation.
    pub fn tab_ids(&self) -> HashSet<u32> {
        self.tabs.iter().map(|tab| tab.id).collect()
    }

    /// Every open tab with title/url, for the TABS block in the prompt.
    pub async fn tabs_info(&self) -> Vec<TabInfo> {
        let mut out = Vec::with_capacity(self.tabs.len());
        for tab in &self.tabs {
            let is_active = tab.id == self.active;
            // The active tab usually has a fresh snapshot; a tab that was just
            // activated does not, so fall back to a live query.
            let mut url = if is_active {
                self.snapshot.url.clone()
            } else {
                tab.url.clone()
            };
            let mut title = if is_active {
                self.snapshot.title.clone()
            } else {
                tab.title.clone()
            };
            if !url.is_empty() && !is_active {
                out.push(TabInfo {
                    id: tab.id,
                    title,
                    url,
                    active: false,
                });
                continue;
            }
            // A dead tab must never stall the loop.
            if let Ok(Ok(Some(fresh))) =
                tokio::time::timeout(Duration::from_millis(1500), tab.page.url()).await
            {
                if !fresh.is_empty() {
                    url = fresh;
                }
            }
            if let Ok(Ok(fresh)) = tokio::time::timeout(
                Duration::from_millis(1500),
                tab.page.evaluate("document.title"),
            )
            .await
            {
                if let Ok(fresh) = fresh.into_value::<String>() {
                    title = fresh;
                }
            }
            out.push(TabInfo {
                id: tab.id,
                title,
                url,
                active: is_active,
            });
        }
        out
    }

    /// True once at least one screencast frame has reached the watch channel.
    pub fn has_screencast_frame(&self) -> bool {
        self.shot_rx.borrow().is_some()
    }

    /// Observe: re-tag interactive elements and read the page metadata.
    pub async fn observe(&mut self) -> Result<()> {
        // A popup opened by a previous action (window.open + late navigation)
        // is followed here, before the prompt is built, so the model never
        // sees a stale tab twice in a row.
        self.maybe_follow_popup().await;
        let raw = self
            .page()
            .evaluate(SOM_JS)
            .await
            .context("evaluating som.js")?
            .into_value::<String>()
            .context("som.js did not return a JSON string")?;
        let snapshot: DomSnapshot =
            serde_json::from_str(&raw).with_context(|| format!("bad som.js payload: {}", truncate(&raw, 300)))?;
        debug!(
            url = %snapshot.url,
            elements = snapshot.elements.len(),
            "observation ready"
        );
        let (url, title) = (snapshot.url.clone(), snapshot.title.clone());
        self.snapshot = snapshot;
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == self.active) {
            tab.url = url;
            tab.title = title;
        }
        Ok(())
    }

    pub async fn current_url(&self) -> String {
        self.page()
            .evaluate("location.href")
            .await
            .ok()
            .and_then(|r| r.into_value::<String>().ok())
            .unwrap_or_default()
    }

    pub async fn element_exists(&self, id: u32) -> bool {
        let expr = format!("!!document.querySelector('[data-ba-id=\"{id}\"]')");
        self.page()
            .evaluate(expr.as_str())
            .await
            .ok()
            .and_then(|r| r.into_value::<bool>().ok())
            .unwrap_or(false)
    }

    pub async fn execute(&mut self, action: &BrowserAction) -> Result<ActionOutcome> {
        let outcome = self.execute_inner(action).await?;
        self.acted = true;
        Ok(outcome)
    }

    async fn execute_inner(&mut self, action: &BrowserAction) -> Result<ActionOutcome> {
        match action {
            BrowserAction::Navigate { url } => {
                let before = self.current_url().await;
                self.page()
                    .goto(url.as_str())
                    .await
                    .with_context(|| format!("navigate to {url}"))?;
                self.settle(LOAD_TIMEOUT_MS).await;
                let after = self.current_url().await;
                Ok(ActionOutcome {
                    detail: format!("navigated to {after}"),
                    mutated: true,
                    url_changed: after != before,
                    tab_changed: false,
                })
            }
            BrowserAction::Click { element_id } => {
                let center = self.center_of(*element_id).await?;
                let before = self.current_url().await;
                self.click_point(center.x, center.y).await?;
                tokio::time::sleep(Duration::from_millis(CLICK_SETTLE_MS)).await;
                let after = self.current_url().await;
                let url_changed = after != before;
                if url_changed {
                    self.settle(LOAD_TIMEOUT_MS).await;
                }
                let popup = self.maybe_follow_popup().await;
                Ok(ActionOutcome {
                    detail: format!(
                        "clicked [{element_id}] <{}>{}{}",
                        center.tag,
                        if url_changed { " -> navigated" } else { "" },
                        popup_note(popup)
                    ),
                    mutated: true,
                    url_changed,
                    tab_changed: popup.is_some(),
                })
            }
            BrowserAction::ClickCoords { x, y } => {
                let before = self.current_url().await;
                self.click_point(*x, *y).await?;
                tokio::time::sleep(Duration::from_millis(CLICK_SETTLE_MS)).await;
                let after = self.current_url().await;
                let url_changed = after != before;
                if url_changed {
                    self.settle(LOAD_TIMEOUT_MS).await;
                }
                let popup = self.maybe_follow_popup().await;
                Ok(ActionOutcome {
                    detail: format!("clicked coords ({x:.0},{y:.0}){}", popup_note(popup)),
                    mutated: true,
                    url_changed,
                    tab_changed: popup.is_some(),
                })
            }
            BrowserAction::Type {
                element_id,
                text,
                press_enter,
            } => {
                let center = self.center_of(*element_id).await?;
                self.click_point(center.x, center.y).await?;
                // Select existing content so insertText replaces it.
                let _ = self
                    .page()
                    .evaluate(format!(
                        "(()=>{{const el=document.querySelector('[data-ba-id=\"{element_id}\"]');if(el&&el.select)el.select();return true;}})()"
                    ))
                    .await;

                let before = self.current_url().await;
                self.page()
                    .execute(InsertTextParams::new(text.clone()))
                    .await
                    .context("Input.insertText")?;
                tokio::time::sleep(Duration::from_millis(80)).await;

                let after_value = self.element_value(*element_id).await.unwrap_or_default();
                if after_value != *text {
                    debug!(
                        element_id,
                        current = %truncate(&after_value, 40),
                        "insertText did not stick; falling back to native value setter"
                    );
                    let expr = native_set_value_expr(*element_id, text);
                    self.page()
                        .evaluate(expr.as_str())
                        .await
                        .context("native setter fallback")?;
                }

                let mut url_changed = false;
                if *press_enter {
                    self.press_key("Enter").await?;
                    tokio::time::sleep(Duration::from_millis(CLICK_SETTLE_MS)).await;
                    let after = self.current_url().await;
                    url_changed = after != before;
                    if url_changed {
                        self.settle(LOAD_TIMEOUT_MS).await;
                    }
                }
                let popup = if *press_enter {
                    self.maybe_follow_popup().await
                } else {
                    None
                };
                Ok(ActionOutcome {
                    detail: format!(
                        "typed {} chars into [{element_id}]{}",
                        text.chars().count(),
                        if *press_enter { " + Enter" } else { "" }
                    ),
                    mutated: true,
                    url_changed,
                    tab_changed: popup.is_some(),
                })
            }
            BrowserAction::SelectOption { element_id, value } => {
                let expr = select_option_expr(*element_id, value);
                let result: Option<SelectResult> = self.eval_json(&expr).await?;
                match result {
                    Some(r) if r.ok => Ok(ActionOutcome {
                        detail: format!("selected \"{value}\" in [{element_id}]"),
                        mutated: true,
                        url_changed: false,
                        tab_changed: false,
                    }),
                    Some(r) => bail!(
                        "select [{element_id}]: no option matched \"{value}\" (available: {})",
                        r.options.join(" | ")
                    ),
                    None => bail!("select [{element_id}]: element no longer exists"),
                }
            }
            BrowserAction::Hover { element_id } => {
                let center = self.center_of(*element_id).await?;
                self.mouse_move(center.x, center.y).await?;
                tokio::time::sleep(Duration::from_millis(250)).await;
                Ok(ActionOutcome {
                    detail: format!("hovered [{element_id}]"),
                    mutated: false,
                    url_changed: false,
                    tab_changed: false,
                })
            }
            BrowserAction::PressKey { key } => {
                let before = self.current_url().await;
                self.press_key(key).await?;
                tokio::time::sleep(Duration::from_millis(CLICK_SETTLE_MS)).await;
                let after = self.current_url().await;
                let url_changed = after != before;
                if url_changed {
                    self.settle(LOAD_TIMEOUT_MS).await;
                }
                let popup = self.maybe_follow_popup().await;
                Ok(ActionOutcome {
                    detail: format!("pressed {key}{}", popup_note(popup)),
                    mutated: true,
                    url_changed,
                    tab_changed: popup.is_some(),
                })
            }
            BrowserAction::Scroll { delta_y } => {
                let (vw, vh) = self.viewport;
                let params = DispatchMouseEventParams::builder()
                    .r#type(DispatchMouseEventType::MouseWheel)
                    .x(vw as f64 / 2.0)
                    .y(vh as f64 / 2.0)
                    .delta_x(0.0)
                    .delta_y(*delta_y)
                    .build()
                    .map_err(|e| anyhow!("mouseWheel params: {e}"))?;
                self.page().execute(params).await.context("mouseWheel")?;
                tokio::time::sleep(Duration::from_millis(300)).await;
                Ok(ActionOutcome {
                    detail: format!("scrolled {delta_y:.0}px"),
                    mutated: true,
                    url_changed: false,
                    tab_changed: false,
                })
            }
            BrowserAction::Wait { ms } => {
                tokio::time::sleep(Duration::from_millis((*ms).min(30_000))).await;
                Ok(ActionOutcome {
                    detail: format!("waited {ms}ms"),
                    mutated: false,
                    url_changed: false,
                    tab_changed: false,
                })
            }
            BrowserAction::ReadText {
                scope,
                element_id,
                max_chars,
            } => {
                let limit = max_chars.unwrap_or(MAX_READ_CHARS).min(MAX_READ_CHARS) as usize;
                let expr = read_text_expr(*scope, *element_id);
                let text: Option<String> = self.eval_json(&expr).await?;
                let text = text.unwrap_or_default();
                let text = truncate(&text, limit);
                Ok(ActionOutcome {
                    detail: if text.is_empty() {
                        format!("read_text {scope:?}: (empty)")
                    } else {
                        format!("read_text {scope:?}:\n{text}")
                    },
                    mutated: false,
                    url_changed: false,
                    tab_changed: false,
                })
            }
            BrowserAction::Back => {
                let before = self.current_url().await;
                self.page()
                    .evaluate("history.back(); 'ok'")
                    .await
                    .context("history.back()")?;
                tokio::time::sleep(Duration::from_millis(CLICK_SETTLE_MS)).await;
                let after = self.current_url().await;
                let url_changed = after != before;
                if url_changed {
                    self.settle(LOAD_TIMEOUT_MS).await;
                }
                Ok(ActionOutcome {
                    detail: format!("went back to {after}"),
                    mutated: true,
                    url_changed,
                    tab_changed: false,
                })
            }
            BrowserAction::NewTab { url } => {
                let id = self.open_tab().await?;
                let mut url_changed = false;
                if let Some(url) = url {
                    let page = self.page().clone();
                    page.goto(url.as_str())
                        .await
                        .with_context(|| format!("opening {url} in a new tab"))?;
                    self.settle(LOAD_TIMEOUT_MS).await;
                    url_changed = true;
                }
                Ok(ActionOutcome {
                    detail: format!("opened tab [{id}] -> {}", self.current_url().await),
                    mutated: true,
                    url_changed,
                    tab_changed: true,
                })
            }
            BrowserAction::SwitchTab { tab_id } => {
                let switched = self.activate_tab(*tab_id).await?;
                Ok(ActionOutcome {
                    detail: format!(
                        "{} tab [{tab_id}] -> {}",
                        if switched { "switched to" } else { "already on" },
                        self.current_url().await
                    ),
                    mutated: false,
                    url_changed: false,
                    tab_changed: switched,
                })
            }
            BrowserAction::CloseTab { tab_id } => {
                let id = tab_id.unwrap_or(self.active);
                let switched = self.close_tab(id).await?;
                Ok(ActionOutcome {
                    detail: format!(
                        "closed tab [{id}]{}",
                        if switched {
                            format!("; active is now [{}]", self.active)
                        } else {
                            String::new()
                        }
                    ),
                    mutated: false,
                    url_changed: false,
                    tab_changed: switched,
                })
            }
            BrowserAction::WriteLog { message } => {
                info!(target: "agent", "{message}");
                Ok(ActionOutcome {
                    detail: "logged".into(),
                    mutated: false,
                    url_changed: false,
                    tab_changed: false,
                })
            }
            BrowserAction::SaveErrorScreenshot { reason } => {
                let path = self.save_error_screenshot(reason).await?;
                Ok(ActionOutcome {
                    detail: format!("screenshot saved to {}", path.display()),
                    mutated: false,
                    url_changed: false,
                    tab_changed: false,
                })
            }
            BrowserAction::Finish { .. } => Ok(ActionOutcome {
                detail: "finish".into(),
                mutated: false,
                url_changed: false,
                tab_changed: false,
            }),
        }
    }

    /// Error shot straight from the screencast buffer (no CDP roundtrip).
    pub async fn save_error_screenshot(&self, reason: &str) -> Result<PathBuf> {
        std::fs::create_dir_all(&self.screenshot_dir)
            .with_context(|| format!("creating {}", self.screenshot_dir.display()))?;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let path = self.screenshot_dir.join(format!("err_{ts}.jpg"));

        match self.shot_rx.borrow().clone() {
            Some(bytes) => {
                std::fs::write(&path, bytes).context("writing screencast frame")?;
                warn!(
                    target: "agent",
                    reason,
                    path = %path.display(),
                    "error screenshot written from screencast buffer"
                );
            }
            None => {
                // vision disabled (no screencast): fall back to one CDP capture
                let bytes = self
                    .page()
                    .screenshot(
                        chromiumoxide::page::ScreenshotParams::builder()
                            .format(
                                chromiumoxide::cdp::browser_protocol::page::CaptureScreenshotFormat::Jpeg,
                            )
                            .quality(60)
                            .build(),
                    )
                    .await
                    .context("captureScreenshot fallback")?;
                std::fs::write(&path, bytes).context("writing screenshot")?;
                warn!(
                    target: "agent",
                    reason,
                    path = %path.display(),
                    "error screenshot written via CDP capture (screencast disabled)"
                );
            }
        }
        Ok(path)
    }

    pub async fn shutdown(&mut self) {
        // Stop the screencast so Chrome stops producing frames before teardown.
        self.stop_screencast().await;
        // Close pages/browser *while* the CDP handler is still alive,
        // otherwise the close command is never answered.
        if self.connected {
            // Attached mode: the browser belongs to the user. Only the tabs we
            // opened are closed; theirs stay exactly as they were.
            for tab in std::mem::take(&mut self.tabs) {
                if tab.created_by_us {
                    if let Err(err) = tab.page.close().await {
                        debug!(tab = tab.id, "closing attached tab failed: {err:#}");
                    }
                }
            }
        } else if let Some(browser) = self.browser.as_mut() {
            if let Err(err) = browser.close().await {
                debug!("closing browser failed: {err:#}");
            }
            // Let Chrome finish its own shutdown so it removes the profile
            // SingletonLock by itself; drop kills the child if it lingers.
            let _ = tokio::time::timeout(Duration::from_secs(5), browser.wait()).await;
        }
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }

    // ---- tabs ------------------------------------------------------------

    async fn open_tab(&mut self) -> Result<u32> {
        let Some(browser) = self.browser.as_ref() else {
            bail!("browser is gone, cannot open a tab");
        };
        let page = browser
            .new_page("about:blank")
            .await
            .context("Target.createTarget")?;
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(TabHandle {
            id,
            target: page.target_id().clone(),
            page,
            url: "about:blank".into(),
            title: String::new(),
            created_by_us: true,
        });
        self.activate_tab(id).await?;
        info!(tab = id, "opened new tab");
        Ok(id)
    }

    /// Adopt every page we do not know yet (window.open, target=_blank, OAuth
    /// popups). Returns the ids in creation order.
    async fn adopt_new_pages(&mut self) -> Result<Vec<u32>> {
        if !self.acted {
            return Ok(Vec::new());
        }
        let Some(browser) = self.browser.as_ref() else {
            return Ok(Vec::new());
        };
        let pages = browser.pages().await.context("Target.getTargets")?;
        let known: HashSet<TargetId> = self.tabs.iter().map(|t| t.target.clone()).collect();
        let mut opened = Vec::new();
        for page in pages {
            let target = page.target_id().clone();
            if known.contains(&target) || self.ignore_targets.contains(&target) {
                continue;
            }
            let url = page.url().await.ok().flatten().unwrap_or_default();
            if !is_adoptable(&url) {
                // chrome://new-tab-page and friends: never an automation target,
                // and Chrome's own startup tab must not hijack the session.
                debug!(%url, "ignoring a non-web target");
                continue;
            }
            let id = self.next_tab_id;
            self.next_tab_id += 1;
            let title = page
                .evaluate("document.title")
                .await
                .ok()
                .and_then(|r| r.into_value::<String>().ok())
                .unwrap_or_default();
            info!(tab = id, %url, "adopted a new tab (popup/window.open)");
            self.tabs.push(TabHandle {
                id,
                target,
                page,
                url,
                title,
                created_by_us: true,
            });
            opened.push(id);
        }
        Ok(opened)
    }

    /// Adopt + activate a popup if one appeared while the action ran.
    async fn maybe_follow_popup(&mut self) -> Option<u32> {
        let opened = match self.adopt_new_pages().await {
            Ok(ids) => ids,
            Err(err) => {
                debug!("could not reconcile tabs: {err:#}");
                return None;
            }
        };
        let id = *opened.last()?;
        if let Err(err) = self.activate_tab(id).await {
            warn!(tab = id, "activating a popup failed: {err:#}");
            return None;
        }
        Some(id)
    }

    /// Returns false when `id` was already the active tab.
    async fn activate_tab(&mut self, id: u32) -> Result<bool> {
        let idx = self
            .tabs
            .iter()
            .position(|tab| tab.id == id)
            .ok_or_else(|| anyhow!("tab [{id}] does not exist (open: {:?})", self.tab_ids()))?;
        if self.active == id {
            return Ok(false);
        }
        self.stop_screencast().await;
        self.active = id;
        let page = self.tabs[idx].page.clone();
        let _ = page.bring_to_front().await;
        // Element ids belong to the previous tab: drop them so a stale id can
        // never resolve against the wrong document.
        self.snapshot = DomSnapshot::default();
        self.start_screencast().await?;
        info!(tab = id, "active tab changed");
        Ok(true)
    }

    /// Returns true when the active tab had to be switched to another one.
    async fn close_tab(&mut self, id: u32) -> Result<bool> {
        if self.tabs.len() <= 1 {
            bail!("refusing to close the last open tab");
        }
        let idx = self
            .tabs
            .iter()
            .position(|tab| tab.id == id)
            .ok_or_else(|| anyhow!("tab [{id}] does not exist (open: {:?})", self.tab_ids()))?;
        let was_active = id == self.active;
        if was_active {
            self.stop_screencast().await;
        }
        let tab = self.tabs.remove(idx);
        if let Err(err) = tab.page.close().await {
            debug!(tab = id, "closing tab failed: {err:#}");
        }
        if !was_active {
            return Ok(false);
        }
        let next_idx = idx.saturating_sub(1).min(self.tabs.len() - 1);
        let next = self.tabs[next_idx].id;
        self.activate_tab(next).await?;
        Ok(true)
    }

    // ---- screencast ------------------------------------------------------

    /// Start screencast + vision timeline for the ACTIVE tab.
    ///
    /// The listener is registered before streaming starts: a static page only
    /// emits a frame or two and anything sent before registration is lost
    /// forever (no vision timeline, no error shot).
    async fn start_screencast(&mut self) -> Result<()> {
        let Some(pipeline) = self.vision.clone() else {
            return Ok(());
        };
        // everyNthFrame stays at 1: with 3, a static page that only paints once
        // or twice never produces a frame at all. API spam is already
        // prevented by the 400ms throttle and the 3% pixel diff.
        let params = StartScreencastParams::builder()
            .format(StartScreencastFormat::Jpeg)
            .quality(60i64)
            .every_nth_frame(1i64)
            .max_width(self.viewport.0 as i64)
            .max_height(self.viewport.1 as i64)
            .build();

        let page = self.page().clone();
        let tx = self.shot_tx.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<bool>();
        let sc_page = page.clone();
        let task = tokio::spawn(async move {
            let mut events = match sc_page.event_listener::<EventScreencastFrame>().await {
                Ok(stream) => {
                    let _ = ready_tx.send(true);
                    stream
                }
                Err(err) => {
                    warn!("screencast listener failed: {err:#}");
                    let _ = ready_tx.send(false);
                    return;
                }
            };
            while let Some(frame) = events.next().await {
                let b64: &str = frame.data.as_ref();
                let decoded = base64::engine::general_purpose::STANDARD.decode(b64).ok();
                if let Some(bytes) = decoded {
                    // 1. newest frame -> error-shot slot (0 ms latency)
                    tx.send_replace(Some(bytes.clone()));
                    // 2. ack immediately so Chrome keeps streaming
                    if let Err(err) = sc_page
                        .execute(ScreencastFrameAckParams::new(frame.session_id))
                        .await
                    {
                        debug!("screencast ack failed: {err:#}");
                    }
                    // 3. throttle + pixel-diff + async vision call
                    pipeline.submit(bytes);
                } else {
                    let _ = sc_page
                        .execute(ScreencastFrameAckParams::new(frame.session_id))
                        .await;
                }
            }
            debug!("screencast stream ended");
        });

        if ready_rx.await.unwrap_or(false) {
            page.execute(params).await.context("Page.startScreencast")?;
        } else {
            task.abort();
            return Ok(());
        }
        self.screencast = Some(Screencast {
            tab_id: self.active,
            task,
        });
        Ok(())
    }

    async fn stop_screencast(&mut self) {
        let Some(sc) = self.screencast.take() else {
            return;
        };
        if let Some(tab) = self.tabs.iter().find(|tab| tab.id == sc.tab_id) {
            let _ = tab.page.execute(StopScreencastParams::default()).await;
        }
        sc.task.abort();
        // A frame from the other tab must never be used as an error shot.
        self.shot_tx.send_replace(None);
    }

    // ---- internals -------------------------------------------------------

    async fn settle(&self, max_ms: u64) {
        let start = std::time::Instant::now();
        loop {
            let ready = self
                .page()
                .evaluate("document.readyState")
                .await
                .ok()
                .and_then(|r| r.into_value::<String>().ok())
                .unwrap_or_default();
            if ready == "complete" || start.elapsed() >= Duration::from_millis(max_ms) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(QUIET_MS)).await;
    }

    async fn eval_json<T: DeserializeOwned>(&self, expr: &str) -> Result<Option<T>> {
        let result = self.page().evaluate(expr).await.context("evaluate")?;
        let value = result.value().cloned();
        match value {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(s)) => {
                let parsed: serde_json::Value =
                    serde_json::from_str(&s).context("JS payload is not JSON")?;
                if parsed.is_null() {
                    Ok(None)
                } else {
                    Ok(Some(serde_json::from_value(parsed)?))
                }
            }
            Some(other) => {
                if other.is_null() {
                    Ok(None)
                } else {
                    Ok(Some(serde_json::from_value(other)?))
                }
            }
        }
    }

    async fn center_of(&self, id: u32) -> Result<ElementCenter> {
        let expr = center_expr(id);
        match self.eval_json::<ElementCenter>(&expr).await? {
            Some(center) => Ok(center),
            None => bail!("element [{id}] no longer exists on the page"),
        }
    }

    async fn element_value(&self, id: u32) -> Option<String> {
        let expr = format!(
            "(()=>{{const el=document.querySelector('[data-ba-id=\"{id}\"]');if(!el)return null;return JSON.stringify(String(el.value===undefined?'':el.value));}})()"
        );
        self.eval_json::<String>(&expr).await.ok().flatten()
    }

    async fn mouse_move(&self, x: f64, y: f64) -> Result<()> {
        let params = DispatchMouseEventParams::builder()
            .r#type(DispatchMouseEventType::MouseMoved)
            .x(x)
            .y(y)
            .build()
            .map_err(|e| anyhow!("mouseMoved params: {e}"))?;
        self.page().execute(params).await.context("Input.dispatchMouseEvent")?;
        Ok(())
    }

    async fn click_point(&self, x: f64, y: f64) -> Result<()> {
        self.mouse_move(x, y).await?;
        let pressed = DispatchMouseEventParams::builder()
            .r#type(DispatchMouseEventType::MousePressed)
            .x(x)
            .y(y)
            .button(MouseButton::Left)
            .buttons(1i64)
            .click_count(1i64)
            .build()
            .map_err(|e| anyhow!("mousePressed params: {e}"))?;
        self.page().execute(pressed).await.context("mousePressed")?;
        let released = DispatchMouseEventParams::builder()
            .r#type(DispatchMouseEventType::MouseReleased)
            .x(x)
            .y(y)
            .button(MouseButton::Left)
            .buttons(0i64)
            .click_count(1i64)
            .build()
            .map_err(|e| anyhow!("mouseReleased params: {e}"))?;
        self.page().execute(released).await.context("mouseReleased")?;
        Ok(())
    }

    async fn press_key(&self, key: &str) -> Result<()> {
        let (name, code, vk) = key_spec(key)?;
        let base = |ty: DispatchKeyEventType| {
            DispatchKeyEventParams::builder()
                .r#type(ty)
                .key(name)
                .code(code)
                .windows_virtual_key_code(vk)
                .native_virtual_key_code(vk)
        };

        if name == "Enter" {
            // rawKeyDown + char + keyUp is what actually submits forms
            self.page()
                .execute(base(DispatchKeyEventType::RawKeyDown).build().map_err(|e| anyhow!("{e}"))?)
                .await?;
            self.page()
                .execute(
                    base(DispatchKeyEventType::Char)
                        .text("\r")
                        .unmodified_text("\r")
                        .build()
                        .map_err(|e| anyhow!("{e}"))?,
                )
                .await?;
            self.page()
                .execute(base(DispatchKeyEventType::KeyUp).build().map_err(|e| anyhow!("{e}"))?)
                .await?;
        } else {
            let down = if name == " " {
                base(DispatchKeyEventType::KeyDown)
                    .text(" ")
                    .unmodified_text(" ")
                    .build()
                    .map_err(|e| anyhow!("{e}"))?
            } else {
                base(DispatchKeyEventType::KeyDown)
                    .build()
                    .map_err(|e| anyhow!("{e}"))?
            };
            self.page().execute(down).await?;
            self.page()
                .execute(base(DispatchKeyEventType::KeyUp).build().map_err(|e| anyhow!("{e}"))?)
                .await?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
struct ElementCenter {
    x: f64,
    y: f64,
    #[serde(default)]
    tag: String,
}

#[derive(Debug, Clone, Deserialize)]
struct SelectResult {
    ok: bool,
    #[serde(default)]
    options: Vec<String>,
}

fn center_expr(id: u32) -> String {
    format!(
        r#"(()=>{{const el=document.querySelector('[data-ba-id="{id}"]');if(!el)return 'null';el.scrollIntoView({{block:'center',inline:'center'}});const r=el.getBoundingClientRect();return JSON.stringify({{x:r.left+r.width/2,y:r.top+r.height/2,tag:el.tagName.toLowerCase()}});}})()"#
    )
}

fn native_set_value_expr(id: u32, text: &str) -> String {
    let literal = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(()=>{{const el=document.querySelector('[data-ba-id="{id}"]');if(!el)return 'missing';const t={literal};
if(el.isContentEditable){{el.focus();document.execCommand('selectAll',false,null);document.execCommand('insertText',false,t);return 'ok';}}
const proto=el instanceof HTMLTextAreaElement?HTMLTextAreaElement.prototype:HTMLInputElement.prototype;
const setter=Object.getOwnPropertyDescriptor(proto,'value')?.set;
if(setter)setter.call(el,t);else el.value=t;
el.dispatchEvent(new Event('input',{{bubbles:true}}));el.dispatchEvent(new Event('change',{{bubbles:true}}));return 'ok';}})()"#
    )
}

fn select_option_expr(id: u32, value: &str) -> String {
    let literal = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(()=>{{const el=document.querySelector('[data-ba-id="{id}"]');if(!el)return 'null';
if(el.tagName!=='SELECT')return JSON.stringify({{ok:false,options:['not a <select> element']}});
const want={literal};
const opts=Array.from(el.options||[]);
const matchOpt=opts.find(o=>o.value===want)||opts.find(o=>o.text.trim()===want)||opts.find(o=>o.text.trim().toLowerCase()===String(want).toLowerCase());
if(!matchOpt)return JSON.stringify({{ok:false,options:opts.slice(0,15).map(o=>o.text.trim()+' | '+o.value)}});
el.value=matchOpt.value;
el.dispatchEvent(new Event('input',{{bubbles:true}}));el.dispatchEvent(new Event('change',{{bubbles:true}}));
return JSON.stringify({{ok:true,options:[]}});}})()"#
    )
}

fn read_text_expr(scope: ReadScope, element_id: Option<u32>) -> String {
    let id = element_id.unwrap_or(0);
    let collapse = r#"const collapse=(s)=>String(s||'').replace(/[ \t\u00a0]+/g,' ').replace(/\n{3,}/g,'\n\n').replace(/\n[ \t]+/g,'\n').trim();"#;
    match scope {
        ReadScope::Page => format!(
            r#"(()=>{{{collapse}const body=document.body;return JSON.stringify(body?collapse(body.innerText||''):'');}})()"#
        ),
        ReadScope::Element => format!(
            r#"(()=>{{{collapse}const el=document.querySelector('[data-ba-id="{id}"]');if(!el)return 'null';
const raw=(el.innerText!==undefined?el.innerText:'')||el.value||el.getAttribute('aria-label')||'';
return JSON.stringify(collapse(raw));}})()"#
        ),
        ReadScope::Viewport => format!(
            r#"(()=>{{{collapse}const vw=innerWidth,vh=innerHeight;const parts=[];
const walker=document.createTreeWalker(document.body||document.documentElement,NodeFilter.SHOW_TEXT,{{acceptNode(n){{
const p=n.parentElement;if(!p)return NodeFilter.FILTER_REJECT;const tag=p.tagName;
if(tag==='SCRIPT'||tag==='STYLE'||tag==='NOSCRIPT'||tag==='SVG'||tag==='HEAD')return NodeFilter.FILTER_REJECT;
const cs=getComputedStyle(p);if(cs.display==='none'||cs.visibility==='hidden'||parseFloat(cs.opacity||'1')===0)return NodeFilter.FILTER_REJECT;
return NodeFilter.FILTER_ACCEPT;}}}});
let n;while((n=walker.nextNode())){{const t=(n.textContent||'').trim();if(!t)continue;
const p=n.parentElement;const r=p.getBoundingClientRect();
if(r.width===0||r.height===0)continue;
if(r.bottom>0&&r.top<vh&&r.right>0&&r.left<vw)parts.push(t);}}
return JSON.stringify(collapse(parts.join('\n')));}})()"#
        ),
    }
}

pub fn key_spec(key: &str) -> Result<(&'static str, &'static str, i64)> {
    let k = key.trim();
    Ok(match k.to_ascii_lowercase().as_str() {
        "enter" => ("Enter", "Enter", 13),
        "tab" => ("Tab", "Tab", 9),
        "escape" | "esc" => ("Escape", "Escape", 27),
        "backspace" => ("Backspace", "Backspace", 8),
        "arrowup" | "up" => ("ArrowUp", "ArrowUp", 38),
        "arrowdown" | "down" => ("ArrowDown", "ArrowDown", 40),
        "arrowleft" | "left" => ("ArrowLeft", "ArrowLeft", 37),
        "arrowright" | "right" => ("ArrowRight", "ArrowRight", 39),
        "pagedown" => ("PageDown", "PageDown", 34),
        "pageup" => ("PageUp", "PageUp", 33),
        "home" => ("Home", "Home", 36),
        "end" => ("End", "End", 35),
        "space" | " " => (" ", "Space", 32),
        other => bail!("unsupported key: {other}"),
    })
}

/// Chrome leaves `SingletonLock`/`SingletonSocket` symlinks behind when it is
/// killed. The next launch then waits forever for a DevTools URL, so drop the
/// locks when the recorded PID is no longer alive.
#[cfg(target_os = "linux")]
pub fn clear_stale_profile_lock(profile: &Path) {
    let lock = profile.join("SingletonLock");
    let Ok(target) = std::fs::read_link(&lock) else {
        return;
    };
    let Some(name) = target.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let Some((_, pid)) = name.rsplit_once('-') else {
        return;
    };
    let Ok(pid) = pid.parse::<u32>() else {
        return;
    };
    if !Path::new("/proc").join(pid.to_string()).exists() {
        for file in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
            let _ = std::fs::remove_file(profile.join(file));
        }
        warn!(
            pid,
            profile = %profile.display(),
            "removed stale Chrome profile lock left by a dead process"
        );
    }
}

#[cfg(not(target_os = "linux"))]
pub fn clear_stale_profile_lock(_profile: &Path) {}

/// Locate a Chromium/Chrome binary: explicit path, CHROME env, common system
/// locations, then the Playwright cache.
pub fn resolve_chrome(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        if path.exists() {
            return Ok(path.to_path_buf());
        }
        bail!("CHROME_PATH does not exist: {}", path.display());
    }
    if let Ok(env) = std::env::var("CHROME") {
        if !env.trim().is_empty() && Path::new(env.trim()).exists() {
            return Ok(PathBuf::from(env.trim()));
        }
    }
    for candidate in [
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/snap/bin/chromium",
        "/opt/google/chrome/chrome",
    ] {
        let path = PathBuf::from(candidate);
        if path.exists() {
            return Ok(path);
        }
    }
    if let Some(found) = find_playwright_chrome() {
        return Ok(found);
    }
    bail!("no Chrome/Chromium found; set CHROME_PATH to the binary")
}

fn find_playwright_chrome() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    let base = Path::new(&home).join(".cache/ms-playwright");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&base)
        .ok()?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("chromium-"))
                .unwrap_or(false)
        })
        .collect();
    dirs.sort();
    for dir in dirs.into_iter().rev() {
        for rel in ["chrome-linux/chrome", "chrome-linux/headless_shell"] {
            let path = dir.join(rel);
            if path.exists() {
                return Some(path);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_parses_som_payload() {
        let raw = r#"{"url":"https://news.ycombinator.com","title":"HN","scrollY":0,"docH":2000,"viewportH":800,"count":2,
          "elements":[{"id":1,"tag":"a","type":"","text":"Top story","placeholder":"","x":10.5,"y":20.0,"onscreen":true,"w":100,"h":20},
                      {"id":2,"tag":"input","type":"text","text":"","placeholder":"Search","x":30.0,"y":40.0,"onscreen":false,"w":120,"h":24,"value":"rust"}]}"#;
        let snapshot: DomSnapshot = serde_json::from_str(raw).unwrap();
        assert_eq!(snapshot.elements.len(), 2);
        assert_eq!(snapshot.elements[0].text, "Top story");
        assert_eq!(snapshot.elements[1].value.as_deref(), Some("rust"));
        assert_eq!(snapshot.element_ids().len(), 2);
        let rendered = snapshot.render();
        assert!(rendered.contains("[1] a \"Top story\""));
        assert!(rendered.contains("offscreen"));
    }

    #[test]
    fn key_spec_maps_enter() {
        assert_eq!(key_spec("Enter").unwrap(), ("Enter", "Enter", 13));
        assert_eq!(key_spec("esc").unwrap().0, "Escape");
        assert!(key_spec("F13").is_err());
    }

    #[test]
    fn text_literals_are_escaped() {
        let expr = native_set_value_expr(3, "he said \"hi\"\n");
        assert!(expr.contains(r#""he said \"hi\"\n""#), "{expr}");
    }

    #[test]
    fn select_expr_escapes_quotes() {
        let expr = select_option_expr(2, "O'Reilly");
        assert!(expr.contains(r#""O'Reilly""#));
    }

    #[test]
    fn chrome_is_resolvable_in_this_environment() {
        let found = resolve_chrome(None);
        assert!(found.is_ok(), "no chrome binary: {found:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stale_profile_lock_is_cleared() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/lock_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join("SingletonLock");
        let _ = std::fs::remove_file(&lock);
        std::os::unix::fs::symlink("somehost-999999", &lock).unwrap();
        clear_stale_profile_lock(&dir);
        assert!(!lock.exists(), "stale lock should have been removed");
    }
}
