//! The step loop: observe, ask the brain, run the actions safely.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::llm::{parse_action_list, validate_actions, Action, LlmClient};
use crate::observation::{collect_refs, Observation};

/// Leaves room for a thought plus a handful of actions.
const MAX_TOKENS: u32 = 1200;
/// History safety valve: past this, the oldest steps are dropped. The system
/// prompt and the task always stay.
const HISTORY_CHARS: usize = 180_000;
/// Soft cap: past this many characters the history is reset to the pinned
/// messages plus a fresh full page dump and the latest action results. This
/// keeps long runs from paying for the same page tree over and over. A fresh
/// reset already holds a full tree dump, so do not compact again immediately.
const HISTORY_SOFT_CHARS: usize = 24_000;
/// Minimum steps between two history resets unless the history is twice the
/// soft cap; otherwise a large full tree makes the reset trigger every step.
const COMPACT_COOLDOWN_STEPS: usize = 3;
/// Action results kept across a history reset.
const CARRY_NOTES_CHARS: usize = 3_000;
/// Messages that are never trimmed: the system prompt and the task.
const PINNED_MESSAGES: usize = 2;

/// What one executed action did, in terms of whether the cached tree still
/// describes the page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// One line for the model, e.g. `click @e3 ok` or the daemon error.
    pub detail: String,
    /// The page navigated: the next tree must be full.
    pub url_changed: bool,
    /// Tabs switched/closed/opened, or the tab is gone: the next tree must be
    /// full.
    pub tab_changed: bool,
    pub failed: bool,
}

impl Outcome {
    /// Map one daemon reply for `action` onto what the loop needs to know.
    /// Which actions invalidate the cached tree when they succeed.
    pub(crate) fn flags(action: &str) -> (bool, bool) {
        (
            matches!(action, "navigate" | "back" | "reload"),
            matches!(action, "tab_new" | "tab_switch" | "tab_close"),
        )
    }

    pub fn from_reply(action: &str, reply: crate::daemon::DaemonReply) -> Self {
        if reply.success {
            let (url_changed, tab_changed) = Self::flags(action);
            return Self {
                detail: format!("{action} ok"),
                url_changed,
                tab_changed,
                failed: false,
            };
        }
        let error = reply.error_text();
        let code = reply.code.as_deref().unwrap_or_default();
        let lower = error.to_lowercase();
        let mut detail = format!("{action} failed: {error}");
        if lower.contains("covered by") {
            detail.push_str(
                " (a dialog, tour or tooltip blocks this element; dismiss it first by clicking \
                 its Close, Skip, OK or Got it button from the tree, then retry)",
            );
        }
        Self {
            detail,
            url_changed: false,
            // `tab_gone` and a stale ref both mean the cached tree describes a
            // page that is no longer there.
            tab_changed: code == "tab_gone"
                || lower.contains("tab_gone")
                || lower.contains("no longer loaded")
                || lower.contains("stale"),
            failed: true,
        }
    }
}

/// The browser side of the loop, small enough for tests to fake.
#[async_trait::async_trait]
pub trait Driver: Send {
    /// Current page: url, tabs and tree (delta applied when possible).
    async fn observe(&mut self, force_full: bool) -> Result<Observation>;
    async fn act(&mut self, action: &Action) -> Result<Outcome>;
    /// Screenshot analysed by the eyes model; text back, image dropped.
    async fn look(&mut self, question: &str) -> Result<String>;

    /// False when `--look false`, the budget is spent, or the eyes model
    /// already rejected an image: then the prompt must not advertise `look`.
    fn look_ready(&self) -> bool {
        false
    }
}

pub async fn run_agent(cfg: Config, driver: &mut dyn Driver, brain: LlmClient) -> Result<String> {
    let mut messages: Vec<Value> = vec![
        json!({"role": "system", "content": crate::prompt::system_prompt(driver.look_ready())}),
        json!({"role": "user", "content": format!("TASK: {}", cfg.prompt)}),
    ];
    // The first dump is always full; afterwards the daemon delta is applied to
    // the cached tree unless a navigation made the baseline invalid.
    let mut force_full = true;
    let mut last_tree_step: Option<usize> = None;
    let mut results: Vec<String> = Vec::new();
    let mut carry_notes = String::new();
    let mut last_compact_step = 0usize;

    for step in 1..=cfg.max_steps {
        // If the conversation has grown past the soft cap, reset it and pay
        // for one full page dump instead of carrying every old tree forever.
        let message_chars = messages_chars(&messages);
        let compact = step > 1
            && message_chars > HISTORY_SOFT_CHARS
            && (step >= last_compact_step + COMPACT_COOLDOWN_STEPS
                || message_chars > HISTORY_SOFT_CHARS * 2);
        if compact {
            last_compact_step = step;
            let fresh = collect_action_results(&messages);
            append_carry_notes(&mut carry_notes, &fresh);
            let dropped = messages_chars(&messages);
            messages.truncate(PINNED_MESSAGES);
            info!(
                step,
                dropped_chars = dropped,
                carry_chars = carry_notes.len(),
                "compacting history; taking a full snapshot"
            );
        }
        let observation = driver
            .observe(force_full || compact)
            .await
            .with_context(|| format!("step {step}: observing the page"))?;
        force_full = false;
        let tree_chars: usize = observation
            .tree
            .iter()
            .map(|line| line.chars().count() + 1)
            .sum();
        info!(
            step,
            url = %observation.url,
            tabs = observation.tabs.len(),
            lines = observation.tree.len(),
            tree_chars,
            delta = observation.delta.kind(),
            note = ?observation.note,
            "observation"
        );
        if let Some(note) = &observation.note {
            warn!(step, note, "snapshot response was incomplete");
        }

        let mut prompt =
            crate::prompt::build_user_prompt(step, &observation, last_tree_step, &results);
        if compact && !carry_notes.is_empty() {
            prompt = format!(
                "EARLIER ACTION RESULTS (kept from before a context reset):\n{}\n\n{prompt}",
                carry_notes
            );
        }
        results.clear();
        info!(step, chars = prompt.len(), "step prompt");
        push_message(&mut messages, json!({"role": "user", "content": prompt}));

        let actions = request_actions(&brain, &mut messages, &observation, step).await?;
        info!(
            step,
            actions = %actions.iter().map(|action| action.name()).collect::<Vec<_>>().join(","),
            "actions planned"
        );
        last_tree_step = Some(step);
        let mut changed = false;

        for action in &actions {
            // Once the page or tab changed, old refs are suspect; a wait_for
            // does not use refs, so it may still finish the batch and save a
            // whole model round.
            if changed && !matches!(action, Action::WaitFor { .. }) {
                debug!(step, "batch stopped early");
                break;
            }
            match action {
                Action::Finish { final_answer } => return Ok(final_answer.trim().to_string()),
                Action::Snapshot { full } => {
                    // Nothing after this in the batch can use refs the model
                    // has not seen yet. A plain snapshot still uses the daemon
                    // delta; only full:true pays for the whole tree again.
                    info!(step, full, "model asked for a snapshot");
                    force_full |= *full;
                    break;
                }
                Action::Look { question } => match driver.look(question).await {
                    Ok(text) => {
                        info!(step, chars = text.len(), "look answered");
                        results.push(format!("look({question}) -> {text}"));
                    }
                    Err(err) => {
                        warn!(step, error = %format!("{err:#}"), "look failed");
                        results.push(format!("look({question}) failed: {err:#}"));
                    }
                },
                other => {
                    let outcome = driver
                        .act(other)
                        .await
                        .with_context(|| format!("step {step}: running an action"))?;
                    let arg = action_arg(other);
                    info!(step, action = other.name(), arg = %arg, detail = %outcome.detail, "action");
                    results.push(outcome.detail.clone());
                    if outcome.url_changed || outcome.tab_changed {
                        // The daemon's delta snapshot resets to a full tree on
                        // a new document, so a URL change alone is not a reason
                        // to pay for a forced full snapshot; SPA route changes
                        // keep their refs and their delta.
                        changed = true;
                    }
                    if outcome.failed {
                        // The next observation shows the page; an automatic
                        // screenshot would only add latency and vision tokens.
                        debug!(step, "batch stopped early");
                        break;
                    }
                }
            }
        }
    }

    bail!(
        "hit the step limit (--max-steps {}) without a finish action",
        cfg.max_steps
    )
}

fn action_arg(action: &Action) -> String {
    match action {
        Action::Click { element }
        | Action::Fill { element, .. }
        | Action::TypeText { element, .. }
        | Action::Select { element, .. } => element.clone(),
        Action::WaitFor {
            selector,
            text,
            text_gone,
            url,
            script,
            ..
        } => selector
            .as_deref()
            .or(text.as_deref())
            .or(text_gone.as_deref())
            .or(url.as_deref())
            .or(script.as_deref())
            .unwrap_or_default()
            .chars()
            .take(60)
            .collect(),
        Action::Read { selector } => selector.clone().unwrap_or_default(),
        Action::Navigate { url } => url.clone(),
        Action::TabSwitch { tab_id } => tab_id.clone(),
        Action::TabNew { url } => url.clone().unwrap_or_default(),
        Action::TabClose { tab_id } => tab_id.clone().unwrap_or_default(),
        Action::Snapshot { .. }
        | Action::Press { .. }
        | Action::Scroll { .. }
        | Action::Back
        | Action::Wait { .. }
        | Action::Eval { .. }
        | Action::TabList
        | Action::Look { .. }
        | Action::Finish { .. } => String::new(),
    }
}

fn messages_chars(messages: &[Value]) -> usize {
    messages
        .iter()
        .map(|message| match message.get("content") {
            Some(Value::String(text)) => text.chars().count(),
            Some(other) => other.to_string().chars().count(),
            None => 0,
        })
        .sum()
}

/// Pull the "WHAT YOUR LAST ACTIONS DID" blocks out of old step prompts so a
/// context reset keeps what earlier reads/evaluates found.
fn collect_action_results(messages: &[Value]) -> String {
    const MARKER: &str = "WHAT YOUR LAST ACTIONS DID:\n";
    let mut out = String::new();
    for message in messages.iter().skip(PINNED_MESSAGES) {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(content) = message.get("content").and_then(Value::as_str) else {
            continue;
        };
        let Some(start) = content.find(MARKER) else {
            continue;
        };
        let rest = &content[start + MARKER.len()..];
        let block = rest.split("\n\nSTEP ").next().unwrap_or(rest);
        for line in block.lines() {
            if !line.trim().is_empty() {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

fn append_carry_notes(carry: &mut String, fresh: &str) {
    if fresh.trim().is_empty() {
        return;
    }
    if !carry.is_empty() {
        carry.push('\n');
    }
    carry.push_str(fresh.trim());
    let count = carry.chars().count();
    if count > CARRY_NOTES_CHARS {
        let skip = count - CARRY_NOTES_CHARS;
        let byte = carry
            .char_indices()
            .nth(skip)
            .map(|(index, _)| index)
            .unwrap_or(0);
        *carry = carry[byte..].to_string();
    }
}

fn push_message(messages: &mut Vec<Value>, message: Value) {
    messages.push(message);
    compact_history(messages);
}

/// Keep the oldest pin (system + task) and the newest steps under the budget.
fn compact_history(messages: &mut Vec<Value>) {
    fn chars(message: &Value) -> usize {
        match message.get("content") {
            Some(Value::String(text)) => text.chars().count(),
            Some(other) => other.to_string().chars().count(),
            None => 0,
        }
    }
    let mut total: usize = messages.iter().map(chars).sum();
    while messages.len() > PINNED_MESSAGES + 1 && total > HISTORY_CHARS {
        let dropped = messages.remove(PINNED_MESSAGES);
        total -= chars(&dropped);
    }
}

/// Ask the brain for actions, allowing exactly one repair round when the reply
/// is not JSON or asks for something unsafe.
async fn request_actions(
    brain: &LlmClient,
    messages: &mut Vec<Value>,
    observation: &Observation,
    step: usize,
) -> Result<Vec<Action>> {
    let refs = collect_refs(&observation.tree);
    let tab_ids: HashSet<String> = observation.tabs.iter().map(|tab| tab.id.clone()).collect();
    let mut last_problem = String::from("the model never replied");

    for attempt in 0..2 {
        let (content, stats) = brain
            .chat_json(messages, MAX_TOKENS)
            .await
            .with_context(|| format!("step {step}: asking the brain (attempt {})", attempt + 1))?;
        info!(
            step,
            model = brain.model(),
            latency_ms = stats.latency.as_millis() as u64,
            prompt_tokens = stats.prompt_tokens,
            completion_tokens = stats.completion_tokens,
            "brain reply"
        );
        push_message(messages, json!({"role": "assistant", "content": content}));

        let actions = match parse_action_list(&content) {
            Ok(actions) => actions,
            Err(err) => {
                last_problem = format!("{err:#}");
                push_message(
                    messages,
                    json!({
                        "role": "user",
                        "content": format!(
                            "Your reply could not be used: {last_problem}\n\
                             Reply again with exactly one JSON object and nothing else."
                        ),
                    }),
                );
                continue;
            }
        };

        let problems = validate_actions(&actions, &refs, &tab_ids);
        if problems.is_empty() {
            return Ok(actions);
        }
        last_problem = problems.join("; ");
        warn!(step, problems = %last_problem, "actions rejected before running");
        push_message(
            messages,
            json!({
                "role": "user",
                "content": format!(
                    "These actions cannot run as written:\n- {}\n\
                     Fix exactly these problems and reply with the JSON object again. \
                     Only refs listed in the page above exist.",
                    problems.join("\n- ")
                ),
            }),
        );
    }

    bail!("the model did not produce a runnable action list after one retry: {last_problem}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LlmEndpoint;
    use crate::daemon::DaemonReply;
    use crate::observation::{TabInfo, TreeDelta};
    use crate::testutil::ChatServer;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    // ---------- fake browser ----------

    #[derive(Default)]
    struct FakeState {
        calls: Vec<String>,
        observes: Vec<bool>,
        looks: Vec<String>,
        fail_on: HashMap<String, String>,
    }

    #[derive(Clone, Default)]
    struct FakeDriver {
        state: Arc<Mutex<FakeState>>,
    }

    impl FakeDriver {
        fn new() -> Self {
            Self::default()
        }

        fn fail_on(self, action: &str, error: &str) -> Self {
            self.state
                .lock()
                .unwrap()
                .fail_on
                .insert(action.to_string(), error.to_string());
            self
        }

        fn calls(&self) -> Vec<String> {
            self.state.lock().unwrap().calls.clone()
        }

        fn observes(&self) -> Vec<bool> {
            self.state.lock().unwrap().observes.clone()
        }

        fn looks(&self) -> Vec<String> {
            self.state.lock().unwrap().looks.clone()
        }
    }

    fn sample_observation() -> Observation {
        Observation {
            url: "https://example.com/".to_string(),
            title: "Example".to_string(),
            tabs: vec![TabInfo {
                id: "t1".to_string(),
                title: "Example".to_string(),
                url: "https://example.com/".to_string(),
                active: true,
            }],
            delta: TreeDelta::Full(vec![
                "- link \"A\" [ref=e1]".to_string(),
                "- link \"B\" [ref=e2]".to_string(),
            ]),
            tree: vec![
                "- link \"A\" [ref=e1]".to_string(),
                "- link \"B\" [ref=e2]".to_string(),
            ],
            removed: Vec::new(),
            note: None,
        }
    }

    fn action_name(action: &Action) -> &'static str {
        match action {
            Action::Navigate { .. } => "navigate",
            Action::Snapshot { .. } => "snapshot",
            Action::Click { .. } => "click",
            Action::Fill { .. } => "fill",
            Action::TypeText { .. } => "type",
            Action::Press { .. } => "press",
            Action::Select { .. } => "select",
            Action::Scroll { .. } => "scroll",
            Action::Back => "back",
            Action::Wait { .. } => "wait",
            Action::WaitFor { .. } => "wait_for",
            Action::Read { .. } => "read",
            Action::Eval { .. } => "eval",
            Action::TabNew { .. } => "tab_new",
            Action::TabList => "tab_list",
            Action::TabSwitch { .. } => "tab_switch",
            Action::TabClose { .. } => "tab_close",
            Action::Look { .. } => "look",
            Action::Finish { .. } => "finish",
        }
    }

    fn action_arg(action: &Action) -> String {
        match action {
            Action::Click { element }
            | Action::Fill { element, .. }
            | Action::TypeText { element, .. }
            | Action::Select { element, .. } => element.clone(),
            Action::Navigate { url } => url.clone(),
            Action::Press { key } => key.clone(),
            Action::Eval { script } => script.clone(),
            Action::TabSwitch { tab_id }
            | Action::TabClose {
                tab_id: Some(tab_id),
            } => tab_id.clone(),
            _ => String::new(),
        }
    }

    #[async_trait::async_trait]
    impl Driver for FakeDriver {
        async fn observe(&mut self, force_full: bool) -> Result<Observation> {
            self.state.lock().unwrap().observes.push(force_full);
            Ok(sample_observation())
        }

        async fn act(&mut self, action: &Action) -> Result<Outcome> {
            let name = action_name(action);
            let mut state = self.state.lock().unwrap();
            state.calls.push(format!("{name}:{}", action_arg(action)));
            if let Some(error) = state.fail_on.get(name).cloned() {
                let code = (error == "tab_gone").then(|| "tab_gone".to_string());
                return Ok(Outcome::from_reply(
                    name,
                    DaemonReply {
                        success: false,
                        error: Some(error),
                        code,
                        ..DaemonReply::default()
                    },
                ));
            }
            Ok(Outcome {
                detail: format!("{name} ok"),
                url_changed: name == "navigate",
                tab_changed: false,
                failed: false,
            })
        }

        async fn look(&mut self, question: &str) -> Result<String> {
            self.state.lock().unwrap().looks.push(question.to_string());
            Ok("a blue button".to_string())
        }

        fn look_ready(&self) -> bool {
            true
        }
    }

    // ---------- helpers ----------

    fn cfg(max_steps: usize) -> Config {
        let endpoint = LlmEndpoint {
            base_url: "http://127.0.0.1:9/v1".to_string(),
            api_key: "sk-test".to_string(),
            model: "test-model".to_string(),
        };
        Config {
            prompt: "test".to_string(),
            max_steps,
            timeout: Duration::from_secs(30),
            headed: false,
            look_enabled: true,
            log_file: None,
            session: "test".to_string(),
            browser_bin: PathBuf::from("/bin/true"),
            chrome: PathBuf::from("/bin/true"),
            brain: endpoint.clone(),
            eyes: endpoint,
            screenshot_dir: PathBuf::from("/tmp"),
        }
    }

    fn brain(server: &ChatServer) -> LlmClient {
        LlmClient::new(LlmEndpoint {
            base_url: server.base_url.clone(),
            api_key: "sk-test".to_string(),
            model: "test-model".to_string(),
        })
        .unwrap()
    }

    fn reply(actions: &str) -> String {
        format!("{{\"thought\":\"t\",\"actions\":[{actions}]}}")
    }

    fn finish(answer: &str) -> String {
        reply(&format!(
            "{{\"action\":\"finish\",\"final_answer\":\"{answer}\"}}"
        ))
    }

    fn click(element: &str) -> String {
        format!("{{\"action\":\"click\",\"ref\":\"{element}\"}}")
    }

    // ---------- tests ----------

    #[tokio::test]
    async fn finishes_with_the_answer_only() {
        let server = ChatServer::start(vec![finish("42")]).await;
        let driver = FakeDriver::new();
        let answer = run_agent(cfg(1), &mut driver.clone(), brain(&server))
            .await
            .unwrap();
        assert_eq!(answer, "42");
        assert!(
            driver.calls().is_empty(),
            "finish must not touch the browser"
        );
    }

    #[tokio::test]
    async fn a_failed_action_stops_the_batch_and_reports_it() {
        let server = ChatServer::start(vec![
            reply(&format!("{},{}", click("@e1"), click("@e2"))),
            finish("done"),
        ])
        .await;
        let driver = FakeDriver::new().fail_on("click", "element is covered by another element");
        let answer = run_agent(cfg(2), &mut driver.clone(), brain(&server))
            .await
            .unwrap();
        assert_eq!(answer, "done");
        assert_eq!(driver.calls(), vec!["click:@e1"], "@e2 must never run");
        let second = server.request(1).unwrap();
        let text = second.to_string();
        assert!(
            text.contains("covered"),
            "the failure must reach the model: {text}"
        );
        assert!(
            driver.observes() == vec![true, false],
            "a failed click does not change pages: {:?}",
            driver.observes()
        );
    }

    #[tokio::test]
    async fn a_failed_action_does_not_pay_for_an_automatic_look() {
        let server = ChatServer::start(vec![reply(&click("@e1")), finish("done")]).await;
        let driver = FakeDriver::new().fail_on("click", "the page did something odd");
        run_agent(cfg(2), &mut driver.clone(), brain(&server))
            .await
            .unwrap();
        assert!(
            driver.looks().is_empty(),
            "the next observation shows the page; only an explicit look should ask the eyes"
        );
    }

    #[tokio::test]
    async fn tab_gone_aborts_the_batch_and_forces_a_full_snapshot() {
        let server = ChatServer::start(vec![
            reply(&format!("{},{}", click("@e1"), click("@e2"))),
            finish("done"),
        ])
        .await;
        let driver = FakeDriver::new().fail_on("click", "tab_gone");
        run_agent(cfg(2), &mut driver.clone(), brain(&server))
            .await
            .unwrap();
        assert_eq!(driver.calls(), vec!["click:@e1"]);
        assert_eq!(
            driver.observes(),
            vec![true, false],
            "the daemon's delta snapshot resets to a full tree on a new tab"
        );
    }

    #[tokio::test]
    async fn a_navigation_does_not_force_a_full_snapshot_by_itself() {
        let server = ChatServer::start(vec![
            reply("{\"action\":\"navigate\",\"url\":\"https://other.test/\"}"),
            finish("done"),
        ])
        .await;
        let driver = FakeDriver::new();
        run_agent(cfg(2), &mut driver.clone(), brain(&server))
            .await
            .unwrap();
        assert_eq!(
            driver.observes(),
            vec![true, false],
            "the daemon answers full when the document changed and delta on SPA routes"
        );
    }

    #[tokio::test]
    async fn one_bad_json_reply_gets_exactly_one_retry() {
        let server = ChatServer::start(vec!["not json at all".to_string(), finish("ok")]).await;
        let answer = run_agent(cfg(1), &mut FakeDriver::new(), brain(&server))
            .await
            .unwrap();
        assert_eq!(answer, "ok");
        assert_eq!(server.calls(), 2, "one retry, not more");
    }

    #[tokio::test]
    async fn two_bad_json_replies_fail_the_run() {
        let server = ChatServer::start(vec!["nope".to_string(), "still nope".to_string()]).await;
        let err = run_agent(cfg(1), &mut FakeDriver::new(), brain(&server))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("JSON"), "{err:#}");
        assert_eq!(server.calls(), 2);
    }

    #[tokio::test]
    async fn an_unknown_ref_is_sent_back_to_the_model_instead_of_being_clicked() {
        let server = ChatServer::start(vec![reply(&click("@e9")), finish("fixed")]).await;
        let driver = FakeDriver::new();
        let answer = run_agent(cfg(1), &mut driver.clone(), brain(&server))
            .await
            .unwrap();
        assert_eq!(answer, "fixed");
        assert!(
            driver.calls().is_empty(),
            "an unknown ref must not reach the browser"
        );
        let second = server.request(1).unwrap().to_string();
        assert!(
            second.contains("@e9"),
            "the model must see which ref was wrong: {second}"
        );
    }

    #[tokio::test]
    async fn a_snapshot_action_skips_the_rest_of_the_batch() {
        let server = ChatServer::start(vec![
            reply(&format!(
                "{},{}",
                "{\"action\":\"snapshot\",\"full\":true}",
                click("@e1")
            )),
            finish("done"),
        ])
        .await;
        let driver = FakeDriver::new();
        run_agent(cfg(2), &mut driver.clone(), brain(&server))
            .await
            .unwrap();
        assert!(
            driver.calls().is_empty(),
            "the click after snapshot must be dropped"
        );
        assert_eq!(driver.observes(), vec![true, true]);
    }

    #[tokio::test]
    async fn a_plain_snapshot_keeps_using_delta_observations() {
        let server =
            ChatServer::start(vec![reply("{\"action\":\"snapshot\"}"), finish("done")]).await;
        let driver = FakeDriver::new();
        run_agent(cfg(2), &mut driver.clone(), brain(&server))
            .await
            .unwrap();
        assert_eq!(driver.observes(), vec![true, false]);
    }

    #[tokio::test]
    async fn look_runs_and_its_text_reaches_the_next_prompt() {
        let server = ChatServer::start(vec![
            reply("{\"action\":\"look\",\"question\":\"what colour is the button?\"}"),
            finish("blue"),
        ])
        .await;
        let driver = FakeDriver::new();
        run_agent(cfg(2), &mut driver.clone(), brain(&server))
            .await
            .unwrap();
        assert_eq!(driver.looks(), vec!["what colour is the button?"]);
        let second = server.request(1).unwrap().to_string();
        assert!(second.contains("a blue button"), "{second}");
    }

    #[tokio::test]
    async fn the_task_text_reaches_the_brain() {
        let server = ChatServer::start(vec![finish("done")]).await;
        let mut config = cfg(1);
        config.prompt = "Book a flight to Tokyo".to_string();
        run_agent(config, &mut FakeDriver::new(), brain(&server))
            .await
            .unwrap();
        let first = server.request(0).unwrap().to_string();
        assert!(
            first.contains("Book a flight to Tokyo"),
            "the model cannot do the task it never sees: {first}"
        );
    }

    #[test]
    fn history_keeps_the_task_and_drops_the_oldest_steps() {
        let mut messages = vec![
            json!({"role": "system", "content": "rules"}),
            json!({"role": "user", "content": "TASK: do it"}),
        ];
        for step in 0..20 {
            push_message(
                &mut messages,
                json!({"role": "user", "content": "x".repeat(HISTORY_CHARS / 4) + &step.to_string()}),
            );
        }
        let total: usize = messages
            .iter()
            .map(|m| m["content"].as_str().unwrap().chars().count())
            .sum();
        assert!(total <= HISTORY_CHARS, "history is still {total} chars");
        assert_eq!(messages[0]["content"], "rules");
        assert_eq!(messages[1]["content"], "TASK: do it");
        assert!(messages.len() >= 3, "the newest step must survive");
    }

    #[tokio::test]
    async fn hitting_the_step_limit_is_an_error_with_an_empty_answer() {
        let server = ChatServer::start(vec![reply("{\"action\":\"back\"}")]).await;
        let driver = FakeDriver::new();
        let err = run_agent(cfg(2), &mut driver.clone(), brain(&server))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("step limit"), "{err:#}");
        assert_eq!(driver.calls().len(), 2);
    }

    // ---------- outcome mapping ----------

    #[test]
    fn daemon_codes_map_to_agent_flags() {
        let outcome = Outcome::from_reply(
            "click",
            DaemonReply {
                success: false,
                error: Some("tab gone".to_string()),
                code: Some("tab_gone".to_string()),
                ..DaemonReply::default()
            },
        );
        assert!(outcome.failed && outcome.tab_changed);
    }

    #[test]
    fn a_stale_ref_also_invalidates_the_cached_tree() {
        let outcome = Outcome::from_reply(
            "click",
            DaemonReply {
                success: false,
                error: Some(
                    "Ref @e1 is from a document that is no longer loaded (the page navigated or the frame was removed)"
                        .to_string(),
                ),
                ..DaemonReply::default()
            },
        );
        assert!(outcome.failed && outcome.tab_changed, "{outcome:?}");
    }

    #[test]
    fn a_successful_navigate_marks_the_url_as_changed() {
        let outcome = Outcome::from_reply(
            "navigate",
            DaemonReply {
                success: true,
                data: Some(serde_json::json!({"url": "https://x/", "lifecycle": {}})),
                ..DaemonReply::default()
            },
        );
        assert!(!outcome.failed && outcome.url_changed, "{outcome:?}");
    }
}
