//! Brain / Eyes clients and the closed action toolset.
//!
//! Everything the agent can do is described by [`BrowserAction`]. There is no
//! shell, no file access and no arbitrary HTTP: the model can only drive the
//! browser, ask for a screenshot of the current failure, or write to the log.

use crate::config::LlmEndpoint;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

/// Hard cap for text returned by `read_text`.
pub const MAX_READ_CHARS: u32 = 6000;
/// Hard cap for a single action batch.
pub const MAX_BATCH_ACTIONS: usize = 8;
const LLM_TIMEOUT: Duration = Duration::from_secs(90);

pub const ALLOWED_KEYS: &[&str] = &[
    "Enter",
    "Tab",
    "Escape",
    "Backspace",
    "ArrowUp",
    "ArrowDown",
    "ArrowLeft",
    "ArrowRight",
    "PageDown",
    "PageUp",
    "Home",
    "End",
    "Space",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadScope {
    #[default]
    Page,
    Viewport,
    Element,
}

/// The complete tool surface of the agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BrowserAction {
    Navigate {
        url: String,
    },
    Click {
        element_id: u32,
    },
    ClickCoords {
        x: f64,
        y: f64,
    },
    Type {
        element_id: u32,
        text: String,
        #[serde(default)]
        press_enter: bool,
    },
    SelectOption {
        element_id: u32,
        value: String,
    },
    Hover {
        element_id: u32,
    },
    PressKey {
        key: String,
    },
    Scroll {
        delta_y: f64,
    },
    Wait {
        ms: u64,
    },
    ReadText {
        #[serde(default)]
        scope: ReadScope,
        #[serde(default)]
        element_id: Option<u32>,
        #[serde(default)]
        max_chars: Option<u32>,
    },
    Back,
    NewTab {
        #[serde(default)]
        url: Option<String>,
    },
    SwitchTab {
        tab_id: u32,
    },
    CloseTab {
        #[serde(default)]
        tab_id: Option<u32>,
    },
    WriteLog {
        message: String,
    },
    SaveErrorScreenshot {
        reason: String,
    },
    Finish {
        final_answer: String,
    },
}

impl BrowserAction {
    /// Human readable one-liner for the history block.
    pub fn summary(&self) -> String {
        match self {
            BrowserAction::Navigate { url } => format!("navigate {url}"),
            BrowserAction::Click { element_id } => format!("click [{element_id}]"),
            BrowserAction::ClickCoords { x, y } => format!("click_coords ({x:.0},{y:.0})"),
            BrowserAction::Type {
                element_id,
                text,
                press_enter,
            } => {
                let mut t = text.chars().take(40).collect::<String>();
                if text.chars().count() > 40 {
                    t.push('…');
                }
                format!(
                    "type [{element_id}] \"{t}\"{}",
                    if *press_enter { " + enter" } else { "" }
                )
            }
            BrowserAction::SelectOption { element_id, value } => {
                format!("select [{element_id}] = \"{value}\"")
            }
            BrowserAction::Hover { element_id } => format!("hover [{element_id}]"),
            BrowserAction::PressKey { key } => format!("press {key}"),
            BrowserAction::Scroll { delta_y } => format!("scroll {delta_y:.0}"),
            BrowserAction::Wait { ms } => format!("wait {ms}ms"),
            BrowserAction::ReadText { scope, .. } => format!("read_text ({scope:?})"),
            BrowserAction::Back => "back".to_string(),
            BrowserAction::NewTab { url } => match url {
                Some(url) => format!("new_tab {url}"),
                None => "new_tab".to_string(),
            },
            BrowserAction::SwitchTab { tab_id } => format!("switch_tab [{tab_id}]"),
            BrowserAction::CloseTab { tab_id } => match tab_id {
                Some(id) => format!("close_tab [{id}]"),
                None => "close_tab (current)".to_string(),
            },
            BrowserAction::WriteLog { message } => format!("log \"{message}\""),
            BrowserAction::SaveErrorScreenshot { reason } => format!("screenshot \"{reason}\""),
            BrowserAction::Finish { .. } => "finish".to_string(),
        }
    }

    pub fn id(&self) -> Option<u32> {
        match self {
            BrowserAction::Click { element_id }
            | BrowserAction::Type { element_id, .. }
            | BrowserAction::SelectOption { element_id, .. }
            | BrowserAction::Hover { element_id } => Some(*element_id),
            BrowserAction::ReadText {
                scope: ReadScope::Element,
                element_id,
                ..
            } => *element_id,
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AgentResponse {
    #[serde(default)]
    pub thought: String,
    #[serde(default)]
    pub actions: Vec<BrowserAction>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
}

#[derive(Debug, Clone, Default)]
pub struct ChatStats {
    pub latency: Duration,
    pub usage: Usage,
}

#[derive(Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    endpoint: LlmEndpoint,
}

impl std::fmt::Debug for LlmClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmClient")
            .field("base_url", &self.endpoint.base_url)
            .field("model", &self.endpoint.model)
            .finish()
    }
}

impl LlmClient {
    pub fn new(endpoint: LlmEndpoint) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(LLM_TIMEOUT)
            .connect_timeout(Duration::from_secs(15))
            .build()
            .context("building http client")?;
        Ok(Self { http, endpoint })
    }

    pub fn model(&self) -> &str {
        &self.endpoint.model
    }

    async fn post(&self, body: &Value) -> Result<Value> {
        let url = self.endpoint.chat_completions_url();
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.endpoint.api_key)
            .json(body)
            .send()
            .await
            .with_context(|| format!("POST {url} failed"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!(
                "LLM API {} returned {}: {}",
                url,
                status,
                truncate(&text, 400)
            );
        }
        serde_json::from_str(&text).with_context(|| {
            format!("LLM API returned non-JSON body: {}", truncate(&text, 200))
        })
    }

    /// JSON-mode completion. Returns the raw assistant content.
    pub async fn chat_json(&self, messages: &[Value], max_tokens: u32) -> Result<(String, ChatStats)> {
        let started = Instant::now();
        let body = json!({
            "model": self.endpoint.model,
            "messages": messages,
            "response_format": { "type": "json_object" },
            "temperature": 0.1,
            "max_tokens": max_tokens,
            "stream": false,
        });
        let value = self.post(&body).await?;
        let content = extract_content(&value)?;
        let usage: Usage = serde_json::from_value(value.get("usage").cloned().unwrap_or(json!({})))
            .unwrap_or_default();
        let stats = ChatStats {
            latency: started.elapsed(),
            usage,
        };
        debug!(
            model = %self.endpoint.model,
            latency_ms = stats.latency.as_millis() as u64,
            prompt_tokens = stats.usage.prompt_tokens,
            completion_tokens = stats.usage.completion_tokens,
            "brain reply"
        );
        Ok((content, stats))
    }

    /// Text-only completion (same endpoint, used for the vision worker prompt).
    pub async fn describe_image(&self, image_b64: &str, prompt: &str) -> Result<String> {
        let body = json!({
            "model": self.endpoint.model,
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": prompt },
                    { "type": "image_url", "image_url": { "url": format!("data:image/jpeg;base64,{image_b64}") } }
                ]
            }],
            "temperature": 0.0,
            "max_tokens": 120,
            "stream": false,
        });
        let value = self.post(&body).await?;
        extract_content(&value)
    }
}

fn extract_content(value: &Value) -> Result<String> {
    let choice = value
        .get("choices")
        .and_then(|c| c.get(0))
        .ok_or_else(|| anyhow!("LLM response has no choices: {}", truncate(&value.to_string(), 200)))?;
    let content = choice
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .unwrap_or_default()
        .to_string();
    if content.trim().is_empty() {
        // Some gateways return only reasoning for short answers; surface it instead of failing.
        if let Some(reasoning) = choice
            .get("message")
            .and_then(|m| m.get("reasoning_content"))
            .and_then(|c| c.as_str())
        {
            if !reasoning.trim().is_empty() {
                warn!("LLM returned empty content, falling back to reasoning_content");
                return Ok(reasoning.to_string());
            }
        }
        bail!("LLM returned an empty message");
    }
    Ok(content)
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// Pull the first JSON object out of a possibly fenced / chatty reply.
pub fn extract_json_object(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let without_fences = if let Some(rest) = trimmed.strip_prefix("```") {
        let rest = rest.strip_prefix("json").unwrap_or(rest);
        rest.trim_start_matches([' ', '\n', '\r'])
            .trim_end()
            .trim_end_matches("```")
            .trim()
    } else {
        trimmed
    };
    let start = without_fences
        .find('{')
        .ok_or_else(|| anyhow!("reply contains no JSON object"))?;
    let end = without_fences
        .rfind('}')
        .ok_or_else(|| anyhow!("reply contains no closing JSON brace"))?;
    if end < start {
        bail!("reply has an inverted JSON range");
    }
    Ok(without_fences[start..=end].to_string())
}

pub fn parse_agent_response(raw: &str) -> Result<(AgentResponse, String)> {
    let json_text = extract_json_object(raw)?;
    let parsed: AgentResponse = serde_json::from_str(&json_text)
        .with_context(|| format!("invalid AgentResponse JSON: {}", truncate(&json_text, 300)))?;
    Ok((parsed, json_text))
}

/// Semantic validation against the DOM snapshot the model just saw.
pub fn validate_actions(
    actions: &[BrowserAction],
    element_ids: &HashSet<u32>,
    tab_ids: &HashSet<u32>,
) -> Vec<String> {
    let mut problems = Vec::new();
    if actions.is_empty() {
        problems.push("actions array is empty: always include at least one action".to_string());
        return problems;
    }
    if actions.len() > MAX_BATCH_ACTIONS {
        problems.push(format!(
            "too many actions ({}); send at most {MAX_BATCH_ACTIONS} per batch",
            actions.len()
        ));
    }
    let finish_positions: Vec<usize> = actions
        .iter()
        .enumerate()
        .filter(|(_, a)| matches!(a, BrowserAction::Finish { .. }))
        .map(|(i, _)| i)
        .collect();
    if let Some(&first) = finish_positions.first() {
        if first + 1 != actions.len() {
            problems.push(
                "finish must be the last action of its batch and nothing may follow it".to_string(),
            );
        }
    }
    if finish_positions.len() > 1 {
        problems.push("only one finish action is allowed".to_string());
    }

    for (i, action) in actions.iter().enumerate() {
        let label = format!("action #{i} ({})", action.summary());
        if let Some(id) = action.id() {
            if !element_ids.contains(&id) {
                problems.push(format!(
                    "{label}: element_id {id} is not in the current DOM block (valid ids: {})",
                    summarize_ids(element_ids)
                ));
            }
        }
        match action {
            BrowserAction::Navigate { url } => {
                if !(url.starts_with("http://")
                    || url.starts_with("https://")
                    || url.starts_with("about:blank")
                    || url.starts_with("file://"))
                {
                    problems.push(format!("{label}: url must be absolute http(s)"));
                }
            }
            BrowserAction::NewTab { url } => {
                let absolute = url.as_deref().is_none_or(|url| {
                    url.starts_with("http://")
                        || url.starts_with("https://")
                        || url.starts_with("about:blank")
                        || url.starts_with("file://")
                });
                if !absolute {
                    problems.push(format!("{label}: url must be absolute http(s)"));
                }
            }
            BrowserAction::SwitchTab { tab_id } => {
                if !tab_ids.contains(tab_id) {
                    problems.push(format!(
                        "{label}: tab_id {tab_id} does not exist (open tabs: {})",
                        summarize_ids(tab_ids)
                    ));
                }
            }
            BrowserAction::CloseTab { tab_id } => {
                if let Some(id) = tab_id {
                    if !tab_ids.contains(id) {
                        problems.push(format!(
                            "{label}: tab_id {id} does not exist (open tabs: {})",
                            summarize_ids(tab_ids)
                        ));
                    }
                }
                if tab_ids.len() <= 1 {
                    problems.push(format!("{label}: cannot close the last open tab"));
                }
            }
            BrowserAction::ClickCoords { x, y } => {
                if !x.is_finite() || !y.is_finite() {
                    problems.push(format!("{label}: non-finite coordinates"));
                }
            }
            BrowserAction::Type { text, .. } => {
                if text.is_empty() {
                    problems.push(format!("{label}: text is empty"));
                }
            }
            BrowserAction::PressKey { key } => {
                let ok = ALLOWED_KEYS
                    .iter()
                    .any(|k| k.eq_ignore_ascii_case(key.trim()));
                if !ok {
                    problems.push(format!(
                        "{label}: key \"{key}\" is not allowed; use one of {ALLOWED_KEYS:?}"
                    ));
                }
            }
            BrowserAction::Scroll { delta_y } => {
                if !delta_y.is_finite() || delta_y.abs() > 6000.0 {
                    problems.push(format!("{label}: |delta_y| must be <= 6000"));
                }
            }
            BrowserAction::Wait { ms } => {
                if *ms > 30_000 {
                    problems.push(format!("{label}: ms must be <= 30000"));
                }
            }
            BrowserAction::ReadText {
                scope,
                element_id,
                max_chars,
            } => {
                if *scope == ReadScope::Element && element_id.is_none() {
                    problems.push(format!("{label}: element scope requires element_id"));
                }
                if let Some(m) = max_chars {
                    if *m == 0 || *m > MAX_READ_CHARS {
                        problems.push(format!(
                            "{label}: max_chars must be 1..={MAX_READ_CHARS}"
                        ));
                    }
                }
            }
            BrowserAction::WriteLog { message } => {
                if message.trim().is_empty() {
                    problems.push(format!("{label}: message is empty"));
                }
            }
            BrowserAction::SaveErrorScreenshot { reason } => {
                if reason.trim().is_empty() {
                    problems.push(format!("{label}: reason is empty"));
                }
            }
            BrowserAction::Finish { final_answer } => {
                if final_answer.trim().is_empty() {
                    problems.push(format!("{label}: final_answer is empty"));
                }
            }
            _ => {}
        }
    }
    problems
}

fn summarize_ids(ids: &HashSet<u32>) -> String {
    let mut v: Vec<u32> = ids.iter().copied().collect();
    v.sort_unstable();
    if v.is_empty() {
        return "none".to_string();
    }
    let head: Vec<String> = v.iter().take(12).map(|i| i.to_string()).collect();
    if v.len() > 12 {
        format!("{} … ({} total)", head.join(","), v.len())
    } else {
        head.join(",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[u32]) -> HashSet<u32> {
        v.iter().copied().collect()
    }

    #[test]
    fn parses_fenced_json() {
        let raw = "```json\n{\"thought\":\"t\",\"actions\":[{\"action\":\"back\"}]}\n```";
        let (resp, _) = parse_agent_response(raw).unwrap();
        assert_eq!(resp.actions.len(), 1);
        assert_eq!(resp.actions[0], BrowserAction::Back);
    }

    #[test]
    fn parses_extra_prose() {
        let raw = "Sure! {\"thought\":\"t\",\"actions\":[{\"action\":\"click\",\"element_id\":3}]} done.";
        let (resp, _) = parse_agent_response(raw).unwrap();
        assert_eq!(resp.actions[0], BrowserAction::Click { element_id: 3 });
    }

    #[test]
    fn rejects_missing_ids_and_bad_keys() {
        let actions = vec![
            BrowserAction::Click { element_id: 99 },
            BrowserAction::PressKey { key: "F13".into() },
            BrowserAction::Finish {
                final_answer: "x".into(),
            },
        ];
        let problems = validate_actions(&actions, &ids(&[1, 2]), &ids(&[1]));
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].contains("element_id 99"));
        assert!(problems[1].contains("not allowed"));
    }

    #[test]
    fn finish_must_be_last() {
        let actions = vec![
            BrowserAction::Finish {
                final_answer: "a".into(),
            },
            BrowserAction::Back,
        ];
        let problems = validate_actions(&actions, &ids(&[]), &ids(&[1]));
        assert!(problems.iter().any(|p| p.contains("finish must be the last")));
    }

    #[test]
    fn read_text_element_requires_id() {
        let actions = vec![BrowserAction::ReadText {
            scope: ReadScope::Element,
            element_id: None,
            max_chars: None,
        }];
        let problems = validate_actions(&actions, &ids(&[]), &ids(&[1]));
        assert!(problems.iter().any(|p| p.contains("requires element_id")));
    }

    #[test]
    fn action_roundtrip_snake_case() {
        let a = BrowserAction::SelectOption {
            element_id: 7,
            value: "Economy".into(),
        };
        let s = serde_json::to_string(&a).unwrap();
        assert!(s.contains("\"action\":\"select_option\""), "{s}");
        let back: BrowserAction = serde_json::from_str(&s).unwrap();
        assert_eq!(a, back);
    }

    #[test]
    fn extracts_json_from_noise() {
        assert_eq!(
            extract_json_object("prefix {\"a\":1} suffix").unwrap(),
            "{\"a\":1}"
        );
    }
}
