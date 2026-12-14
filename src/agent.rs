//! Observe -> Think -> Act -> Finish loop.
//!
//! The brain is text-only. Every step it receives the pruned Set-of-Mark DOM
//! (element ids, labels, coordinates), the vision timeline (English
//! descriptions of what the screen looked like, in capture order) and the full
//! action/result history. It answers with a JSON action batch, which is
//! validated, executed in order, and verified after every page-mutating action.

use crate::browser::BrowserSession;
use crate::config::Config;
use crate::llm::{
    parse_agent_response, truncate, BrowserAction, LlmClient, MAX_BATCH_ACTIONS,
};
use crate::vision::VisionPipeline;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::sync::Arc;
use tracing::{debug, info, warn};

pub const SYSTEM_PROMPT: &str = r#"You are a fast, precise browser automation agent. You control Chrome through a closed set of JSON actions. You cannot run shell commands, read or write files, or call any other API.

Every turn you get:
- TASK: the user's goal, and the language its final answer must use.
- STEP: current step and the step budget.
- TABS: every open tab as `[id] title - url`, the active one marked with `*`. Element ids in the DOM block belong to the ACTIVE tab only.
- DOM: the interactive elements of the page with numeric ids, tag/type, label text, current value, center coordinates and an `offscreen` marker. `[data-ba-id]` tags are refreshed on every turn, so ids are only valid for the DOM block you are looking at.
- VISION TIMELINE: short English descriptions of what the screen showed, oldest first. Use it for popups, cookie banners, toasts, errors, loading states and blockage. It is not a source of exact text or numbers.
- HISTORY: your previous thoughts, actions and their results.
- LAST STEP NOTE: why the previous batch stopped (navigation, missing element, error).

Reply with exactly ONE JSON object, no markdown, no prose:
{"thought":"<=2 sentences: what you see and what you will do now","actions":[ ... ]}

Available actions (executed strictly in order):
- {"action":"navigate","url":"https://..."}            absolute http(s) URL
- {"action":"click","element_id":12}
- {"action":"click_coords","x":100,"y":200}            only when no element id fits
- {"action":"type","element_id":4,"text":"hello","press_enter":false}
- {"action":"select_option","element_id":9,"value":"Economy"}   visible text or option value
- {"action":"hover","element_id":3}
- {"action":"press_key","key":"Enter"}                 Enter|Tab|Escape|Backspace|ArrowUp|ArrowDown|ArrowLeft|ArrowRight|PageDown|PageUp|Home|End|Space
- {"action":"scroll","delta_y":600}                    positive scrolls down
- {"action":"wait","ms":800}
- {"action":"read_text","scope":"page"|"viewport"|"element","element_id":7,"max_chars":6000}
- {"action":"back"}
- {"action":"new_tab","url":"https://..."}             url optional; the new tab becomes active
- {"action":"switch_tab","tab_id":2}
- {"action":"close_tab","tab_id":2}                    tab_id optional (defaults to the active tab)
- {"action":"write_log","message":"..."}
- {"action":"save_error_screenshot","reason":"..."}
- {"action":"finish","final_answer":"..."}

Operating rules:
1. BATCH AGGRESSIVELY. Fill several fields and submit in ONE actions array instead of one action per turn. Put actions that may navigate (submit, link, Enter) LAST in the batch.
2. Only use element_id values that appear in the current DOM block. Never invent ids.
3. Elements marked offscreen are below/above the fold: clicking them auto-scrolls, so prefer that over blind scrolling.
4. If VISION TIMELINE mentions a cookie banner, modal, consent wall, captcha or error toast, clear it first. When the DOM block says `DIALOG: ... OPEN`, interact with `[dialog]` elements only (the modal is on top); press_key Escape dismisses most modals.
5. Use read_text when the answer needs exact text or numbers (prices, titles, dates, times). Use VISION for layout/state, DOM for targeting.
6. If an action failed, do not repeat it unchanged: pick a different element, scroll, read the page, or dismiss the obstruction.
7. FINISH AS SOON AS YOU HAVE THE ANSWER. final_answer must be plain text, in the language of TASK, with the concrete values you actually read and the source URL. No markdown, no preamble, no guesses.
8. Never claim numbers you did not read from the page. If the task is impossible (blocked, login required, page dead), finish with a short explanation of what blocked you.
9. Be economical: prefer 1 batch per step, at most 8 actions per batch.
10. Do not repeat a finished sub-goal; keep track of progress in the HISTORY block.
11. Tabs: an OAuth/login popup or a target=_blank link switches the active tab automatically - the result says "a popup opened tab [N], which is now active". Continue the flow in that tab (pick the account, type credentials, allow), then use switch_tab to return where you started. Tab actions invalidate every element id, so a tab action stops its batch; put it last or alone."#;

pub async fn run(cfg: Config) -> Result<String> {
    let vision = if cfg.enable_vision {
        let client = LlmClient::new(cfg.eyes.clone())?;
        Some(Arc::new(VisionPipeline::new(client, true)))
    } else {
        info!("vision pipeline disabled (--enable-vision false)");
        None
    };

    let browser = BrowserSession::start(&cfg, vision.clone())
        .await
        .context("starting browser session")?;
    let brain = LlmClient::new(cfg.brain.clone())?;
    info!(
        brain = %cfg.brain.model,
        eyes = %cfg.eyes.model,
        max_steps = cfg.max_steps,
        vision = cfg.enable_vision,
        "agent ready"
    );

    let mut agent = Agent {
        cfg,
        brain,
        browser,
        vision,
    };
    let result = agent.run_loop().await;
    agent.browser.shutdown().await;
    result
}

struct Agent {
    cfg: Config,
    brain: LlmClient,
    browser: BrowserSession,
    vision: Option<Arc<VisionPipeline>>,
}

impl Agent {
    async fn run_loop(&mut self) -> Result<String> {
        let mut messages: Vec<Value> = vec![json!({"role": "system", "content": SYSTEM_PROMPT})];
        let mut history: Vec<String> = Vec::new();
        let mut note: Option<String> = None;

        for step in 1..=self.cfg.max_steps {
            self.browser
                .observe()
                .await
                .with_context(|| format!("observe failed at step {step}"))?;

            let timeline = match &self.vision {
                Some(pipeline) => pipeline.timeline(1200).await,
                None => Vec::new(),
            };
            for (i, text) in timeline.iter().enumerate() {
                debug!(step, frame = i, "vision: {text}");
            }

            let tabs = self.browser.tabs_info().await;
            let observation = build_observation(&Observation {
                prompt: &self.cfg.prompt,
                step,
                max_steps: self.cfg.max_steps,
                tabs: &tabs,
                snapshot: self.browser.snapshot(),
                timeline: &timeline,
                history: &history,
                note: note.as_deref(),
            });
            messages.push(json!({"role": "user", "content": observation}));

            let (response, response_json) = self.think(step, &mut messages).await?;
            messages.push(json!({"role": "assistant", "content": response_json}));

            info!(
                step,
                thought = %truncate(&response.thought, 240),
                actions = %response
                    .actions
                    .iter()
                    .map(|a| a.summary())
                    .collect::<Vec<_>>()
                    .join(" | "),
                "brain decision"
            );
            history.push(format!(
                "step {step}: thought: {} || actions: {}",
                truncate(&response.thought, 220),
                response
                    .actions
                    .iter()
                    .map(|a| a.summary())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));

            let mut step_results: Vec<String> = Vec::new();
            let mut finished: Option<String> = None;
            note = None;

            for (idx, action) in response.actions.iter().enumerate() {
                if let BrowserAction::Finish { final_answer } = action {
                    finished = Some(final_answer.clone());
                    break;
                }

                // Hybrid batch safety: before running an id-based action, make
                // sure the page still contains that element. A click that
                // navigated invalidates every remaining coordinate in the batch.
                if idx > 0 {
                    if let Some(id) = action.id() {
                        if !self.browser.element_exists(id).await {
                            let prev = &response.actions[idx - 1];
                            note = Some(format!(
                                "batch aborted: element [{id}] disappeared after '{}'; re-observe and continue",
                                prev.summary()
                            ));
                            step_results.push(note.clone().unwrap());
                            break;
                        }
                    }
                }

                match self.browser.execute(action).await {
                    Ok(outcome) => {
                        debug!(step, action = %action.summary(), detail = %outcome.detail, "action ok");
                        step_results.push(format!("{} -> ok ({})", action.summary(), outcome.detail));
                        if outcome.tab_changed && idx + 1 < response.actions.len() {
                            note = Some(format!(
                                "the active tab changed right after '{}'; remaining actions in the batch were skipped because element ids belong to another tab",
                                action.summary()
                            ));
                            step_results.push(note.clone().unwrap());
                            break;
                        }
                        if outcome.url_changed && idx + 1 < response.actions.len() {
                            note = Some(format!(
                                "page navigated right after '{}'; remaining actions in the batch were skipped",
                                action.summary()
                            ));
                            step_results.push(note.clone().unwrap());
                            break;
                        }
                    }
                    Err(err) => {
                        let reason = format!("{} failed: {err:#}", action.summary());
                        warn!(step, "{reason}");
                        match self.browser.save_error_screenshot(&reason).await {
                            Ok(path) => step_results
                                .push(format!("{reason} (screenshot: {})", path.display())),
                            Err(shot_err) => {
                                warn!("could not save error screenshot: {shot_err:#}");
                                step_results.push(format!("{reason} (no screenshot)"));
                            }
                        }
                        note = Some(format!(
                            "{reason}. Do not repeat it unchanged: re-plan from the current DOM."
                        ));
                        break;
                    }
                }
            }

            if let Some(answer) = finished {
                let answer = answer.trim().to_string();
                if answer.is_empty() {
                    bail!("model finished with an empty answer");
                }
                info!(step, chars = answer.len(), "agent finished");
                return Ok(answer);
            }

            if step_results.is_empty() {
                bail!("model returned no executable actions at step {step}");
            }
            history.push(format!("step {step} results: {}", step_results.join(" ; ")));
        }

        let reason = format!("max steps ({}) exhausted", self.cfg.max_steps);
        if let Ok(path) = self.browser.save_error_screenshot(&reason).await {
            warn!(path = %path.display(), "saved screenshot of the final state");
        }
        warn!(
            "last observed DOM:\n{}",
            truncate(&self.browser.snapshot().render(), 4000)
        );
        bail!(
            "max steps ({}) exhausted without a final answer; last history: {}",
            self.cfg.max_steps,
            truncate(&history.last().cloned().unwrap_or_default(), 300)
        )
    }

    /// Ask the brain, validate, allow exactly one corrective retry.
    async fn think(&self, step: usize, messages: &mut Vec<Value>) -> Result<(crate::llm::AgentResponse, String)> {
        let ids = self.browser.snapshot().element_ids();
        let tab_ids = self.browser.tab_ids();
        let mut last_problems = String::new();

        for attempt in 1..=2 {
            let (raw, stats) = self
                .brain
                .chat_json(messages, 1400)
                .await
                .with_context(|| format!("brain call failed at step {step}"))?;
            info!(
                step,
                attempt,
                latency_ms = stats.latency.as_millis() as u64,
                prompt_tokens = stats.usage.prompt_tokens,
                completion_tokens = stats.usage.completion_tokens,
                "brain exchange"
            );

            match parse_agent_response(&raw) {
                Ok((response, json_text)) => {
                    let problems =
                        crate::llm::validate_actions(&response.actions, &ids, &tab_ids);
                    if problems.is_empty() {
                        return Ok((response, json_text));
                    }
                    last_problems = problems.join("\n");
                    warn!(step, attempt, "rejected model output: {last_problems}");
                    messages.push(json!({"role": "assistant", "content": json_text}));
                    messages.push(json!({"role": "user", "content": format!(
                        "Your previous reply was rejected because:\n{last_problems}\nReply again with ONE corrected JSON object using only element ids from the DOM block above. No prose."
                    )}));
                }
                Err(err) => {
                    last_problems = format!("{err:#}");
                    warn!(step, attempt, "unparseable model output: {last_problems}");
                    messages.push(json!({"role": "assistant", "content": raw}));
                    messages.push(json!({"role": "user", "content": format!(
                        "Your previous reply was not valid JSON ({last_problems}). Reply again with ONE JSON object shaped as {{\"thought\":\"...\",\"actions\":[...]}}. No prose."
                    )}));
                }
            }
        }

        bail!("model output rejected twice at step {step}: {last_problems}")
    }
}

/// Everything one prompt turn needs; grouped to keep the signature honest.
struct Observation<'a> {
    prompt: &'a str,
    step: usize,
    max_steps: usize,
    tabs: &'a [crate::browser::TabInfo],
    snapshot: &'a crate::browser::DomSnapshot,
    timeline: &'a [String],
    history: &'a [String],
    note: Option<&'a str>,
}

fn build_observation(obs: &Observation<'_>) -> String {
    let Observation {
        prompt,
        step,
        max_steps,
        tabs,
        snapshot,
        timeline,
        history,
        note,
    } = *obs;
    let mut out = String::new();
    out.push_str("TASK (answer in the same language as this task):\n");
    out.push_str(prompt);
    out.push_str(&format!("\n\nSTEP: {step}/{max_steps}\n\n"));
    out.push_str(&render_tabs(tabs));
    out.push('\n');
    out.push_str(&snapshot.render());

    out.push_str("\nVISION TIMELINE (oldest to newest, English):\n");
    if timeline.is_empty() {
        out.push_str("(no new vision frames this step)\n");
    } else {
        for item in timeline {
            out.push_str(&format!("- {item}\n"));
        }
    }

    if !history.is_empty() {
        out.push_str("\nHISTORY:\n");
        for item in compact_history(history) {
            out.push_str(&item);
            out.push('\n');
        }
    }

    if let Some(note) = note {
        out.push_str(&format!("\nLAST STEP NOTE: {note}\n"));
    }

    out.push_str(&format!(
        "\nReply with ONE JSON object: {{\"thought\":\"...\",\"actions\":[...]}} (max {MAX_BATCH_ACTIONS} actions).\n"
    ));
    out
}

/// `TABS:` block: which tabs exist and which one owns the element ids below.
fn render_tabs(tabs: &[crate::browser::TabInfo]) -> String {
    let mut out = format!(
        "TABS ({} open; * = active, element ids below belong to it):\n",
        tabs.len()
    );
    for tab in tabs {
        out.push_str(&format!(
            "{} [{}] {} - {}\n",
            if tab.active { "*" } else { " " },
            tab.id,
            truncate(&tab.title, 60),
            truncate(&tab.url, 120)
        ));
    }
    out
}

/// Full history is kept (the gateway model has a 300k context), but a safety
/// valve prevents a pathological run from blowing the request size.
fn compact_history(history: &[String]) -> Vec<String> {
    const SOFT_LIMIT_CHARS: usize = 180_000;
    let total: usize = history.iter().map(|h| h.len()).sum();
    if total <= SOFT_LIMIT_CHARS {
        return history.to_vec();
    }
    warn!(
        total,
        "history exceeds soft limit, only the most recent entries are sent"
    );
    let mut kept: Vec<String> = Vec::new();
    let mut size = 0usize;
    for item in history.iter().rev() {
        if size + item.len() > SOFT_LIMIT_CHARS / 2 {
            break;
        }
        size += item.len();
        kept.push(item.clone());
    }
    kept.reverse();
    let skipped = history.len() - kept.len();
    let mut out = vec![format!("({skipped} earlier steps omitted from this prompt)")];
    out.extend(kept);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::DomSnapshot;

    #[test]
    fn observation_contains_all_blocks() {
        let raw = r#"{"url":"https://x.test","title":"T","scrollY":0,"docH":900,"viewportH":800,"count":1,
          "elements":[{"id":1,"tag":"a","type":"","text":"Story","placeholder":"","x":5.0,"y":6.0,"onscreen":true,"w":50,"h":10}]}"#;
        let snapshot: DomSnapshot = serde_json::from_str(raw).unwrap();
        let tabs = vec![crate::browser::TabInfo {
            id: 1,
            title: "T".into(),
            url: "https://x.test".into(),
            active: true,
        }];
        let obs = build_observation(&Observation {
            prompt: "find the top story",
            step: 2,
            max_steps: 20,
            tabs: &tabs,
            snapshot: &snapshot,
            timeline: &["Page shows a list of links.".to_string()],
            history: &["step 1: thought: look || actions: click [1]".to_string()],
            note: Some("element [9] disappeared"),
        });
        assert!(obs.contains("TASK (answer in the same language as this task):"));
        assert!(obs.contains("[1] a \"Story\""));
        assert!(obs.contains("VISION TIMELINE"));
        assert!(obs.contains("HISTORY:"));
        assert!(obs.contains("LAST STEP NOTE: element [9] disappeared"));
        assert!(obs.contains("STEP: 2/20"));
        assert!(obs.contains("TABS (1 open; * = active"));
        assert!(obs.contains("* [1] T - https://x.test"));
    }

    #[test]
    fn history_is_kept_in_full_under_limit() {
        let history: Vec<String> = (0..5).map(|i| format!("step {i}")).collect();
        assert_eq!(compact_history(&history).len(), 5);
    }
}
