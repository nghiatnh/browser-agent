//! DeepSeek client: chat JSON (brain), vision (eyes), action parsing and
//! validation.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

use crate::config::LlmEndpoint;

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Navigate {
        url: String,
    },
    Snapshot {
        #[serde(default)]
        full: bool,
    },
    Click {
        #[serde(rename = "ref")]
        element: String,
    },
    Fill {
        #[serde(rename = "ref")]
        element: String,
        text: String,
    },
    #[serde(rename = "type")]
    TypeText {
        #[serde(rename = "ref")]
        element: String,
        text: String,
        #[serde(default)]
        enter: bool,
    },
    Press {
        key: String,
    },
    Select {
        #[serde(rename = "ref")]
        element: String,
        value: String,
    },
    Scroll {
        #[serde(alias = "deltaY", alias = "amount")]
        delta_y: f64,
    },
    Back,
    Wait {
        ms: u64,
    },
    WaitFor {
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        state: Option<String>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        text_gone: Option<String>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default, alias = "fn")]
        script: Option<String>,
        #[serde(default, alias = "timeout")]
        timeout_ms: Option<u64>,
    },
    Read {
        #[serde(default)]
        selector: Option<String>,
    },
    Eval {
        script: String,
    },
    TabNew {
        #[serde(default)]
        url: Option<String>,
    },
    TabList,
    TabSwitch {
        tab_id: String,
    },
    TabClose {
        #[serde(default)]
        tab_id: Option<String>,
    },
    Look {
        question: String,
    },
    Finish {
        final_answer: String,
    },
}

impl Action {
    pub fn name(&self) -> &'static str {
        match self {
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
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub latency: Duration,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    endpoint: LlmEndpoint,
}

impl LlmClient {
    pub fn new(endpoint: LlmEndpoint) -> Result<Self> {
        if endpoint.base_url.trim().is_empty() {
            bail!("the model base URL is empty (set DEEPSEEK_BASE_URL)");
        }
        if endpoint.model.trim().is_empty() {
            bail!("the model name is empty (set DEEPSEEK_MODEL)");
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(180))
            .build()
            .context("building the HTTP client")?;
        Ok(Self { http, endpoint })
    }

    pub fn model(&self) -> &str {
        &self.endpoint.model
    }

    /// One non-streaming chat completion; `messages` is the OpenAI-shaped array
    /// the API expects. Returns the text plus token/latency stats for the log.
    pub async fn chat_json(&self, messages: &[Value], max_tokens: u32) -> Result<(String, Stats)> {
        let url = format!(
            "{}/chat/completions",
            self.endpoint.base_url.trim_end_matches('/')
        );
        let body = json!({
            "model": self.endpoint.model,
            "messages": messages,
            "max_tokens": max_tokens,
            "temperature": 0,
            "stream": false,
        });
        let started = Instant::now();
        let response = self
            .http
            .post(&url)
            .bearer_auth(&self.endpoint.api_key)
            .json(&body)
            .send()
            .await
            .with_context(|| format!("POST {url} (model {})", self.endpoint.model))?;
        let status = response.status();
        let text = response.text().await.context("reading the model reply")?;
        if !status.is_success() {
            bail!("model API returned {status}: {}", preview(&text, 500));
        }
        let value: Value = serde_json::from_str(&text)
            .with_context(|| format!("model API reply is not JSON: {}", preview(&text, 300)))?;
        let content = value
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                anyhow!(
                    "model reply has no choices[0].message.content: {}",
                    preview(&text, 300)
                )
            })?
            .to_string();
        let tokens = |path: &str| {
            value
                .pointer(path)
                .and_then(Value::as_u64)
                .unwrap_or_default()
        };
        Ok((
            content,
            Stats {
                latency: started.elapsed(),
                prompt_tokens: tokens("/usage/prompt_tokens"),
                completion_tokens: tokens("/usage/completion_tokens"),
            },
        ))
    }

    /// Eyes: one image plus a question, text back. The image travels inline as a
    /// `data:` URI so nothing is written to disk on the way to the model.
    pub async fn chat_vision(
        &self,
        jpeg_b64: &str,
        prompt: &str,
        max_tokens: u32,
    ) -> Result<String> {
        let messages = vec![json!({
            "role": "user",
            "content": [
                {"type": "text", "text": prompt},
                {
                    "type": "image_url",
                    "image_url": {"url": format!("data:image/jpeg;base64,{jpeg_b64}")}
                }
            ]
        })];
        let (content, _stats) = self.chat_json(&messages, max_tokens).await?;
        Ok(content.trim().to_string())
    }
}

fn preview(text: &str, limit: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(limit) {
        Some((idx, _)) => format!("{}...", &text[..idx]),
        None => text.to_string(),
    }
}

/// Pull the first JSON object/array out of a model reply that may wrap it in
/// prose or a fenced block, then read its `actions` array.
pub fn parse_action_list(raw: &str) -> Result<Vec<Action>> {
    let candidate = extract_json(raw)
        .ok_or_else(|| anyhow!("model reply has no JSON object: {}", preview(raw, 300)))?;
    let value: Value = serde_json::from_str(&candidate).with_context(|| {
        format!(
            "model reply is not valid JSON: {}",
            preview(&candidate, 300)
        )
    })?;
    let actions = match &value {
        Value::Object(map) => map.get("actions").cloned().ok_or_else(|| {
            anyhow!(
                "model reply JSON has no `actions` array: {}",
                preview(&candidate, 300)
            )
        })?,
        Value::Array(items) => Value::Array(items.clone()),
        other => bail!(
            "model reply JSON must be an object with `actions`, got {}",
            preview(&other.to_string(), 120)
        ),
    };
    let actions: Vec<Action> = serde_json::from_value(actions).with_context(|| {
        format!(
            "cannot read `actions` in the model reply: {}",
            preview(&candidate, 400)
        )
    })?;
    Ok(actions)
}

/// First balanced JSON value in `raw`, so prose or a ``` fence around it does
/// not matter. Scans every `{`/`[` in case the prose itself contains one.
fn extract_json(raw: &str) -> Option<String> {
    for (index, ch) in raw.char_indices() {
        if ch != '{' && ch != '[' {
            continue;
        }
        let rest = &raw[index..];
        let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
        if let Some(Ok(value)) = stream.next() {
            return serde_json::to_string(&value).ok();
        }
    }
    None
}

/// `@e1` and `e1` name the same element; the snapshot keys carry no `@`.
fn normalize_ref(raw: &str) -> String {
    raw.trim().trim_start_matches('@').to_string()
}

/// `1` and `t1` name the same tab.
fn normalize_tab(raw: &str) -> String {
    let raw = raw.trim();
    if raw.chars().all(|c| c.is_ascii_digit()) && !raw.is_empty() {
        format!("t{raw}")
    } else {
        raw.to_string()
    }
}

/// Every reason the model's actions cannot be executed as written. Empty means
/// safe to run; each string is shown back to the model verbatim.
pub fn validate_actions(
    actions: &[Action],
    refs: &std::collections::HashSet<String>,
    tab_ids: &std::collections::HashSet<String>,
) -> Vec<String> {
    let mut problems = Vec::new();
    let ref_known = |raw: &str| {
        let bare = normalize_ref(raw);
        refs.contains(&bare) || refs.contains(&format!("@{bare}")) || refs.contains(raw.trim())
    };
    let tab_known = |raw: &str| tab_ids.contains(&normalize_tab(raw));

    fn check_ref(problems: &mut Vec<String>, known: impl Fn(&str) -> bool, element: &str) {
        if !known(element) {
            problems.push(format!(
                "ref `{element}` is not in the current snapshot; take a new snapshot before using it"
            ));
        }
    }

    for action in actions {
        match action {
            Action::Click { element } | Action::Fill { element, .. } => {
                check_ref(&mut problems, ref_known, element)
            }
            Action::TypeText { element, .. } | Action::Select { element, .. } => {
                check_ref(&mut problems, ref_known, element)
            }
            Action::TabSwitch { tab_id } => {
                if !tab_known(tab_id) {
                    problems.push(format!(
                        "tab_id `{tab_id}` is not open; call tab_list for the current ids"
                    ));
                }
            }
            Action::TabClose { tab_id } => {
                let closing = tab_id.as_deref().map(normalize_tab);
                if let Some(id) = &closing {
                    if !tab_ids.contains(id) {
                        problems.push(format!(
                            "tab_id `{id}` is not open; call tab_list for the current ids"
                        ));
                    }
                }
                let left = match &closing {
                    Some(id) => tab_ids
                        .len()
                        .saturating_sub(usize::from(tab_ids.contains(id))),
                    None => tab_ids.len().saturating_sub(1),
                };
                if left == 0 {
                    problems.push(
                        "cannot close the last tab: the agent would have no page left to observe; navigate instead"
                            .to_string(),
                    );
                }
            }
            _ => {}
        }
        problems.extend(validate_action_semantics(action));
    }
    problems
}

/// Action-local rules that do not depend on the current snapshot or tabs, so
/// both the agent loop and the MCP tool decoder can share them.
pub fn validate_action_semantics(action: &Action) -> Vec<String> {
    let mut problems = Vec::new();
    match action {
        Action::Navigate { url } => {
            let url = url.trim();
            let ok = url.starts_with("http://")
                || url.starts_with("https://")
                || url == "about:blank"
                || url.starts_with("file://");
            if !ok {
                problems.push(format!(
                    "navigate url `{url}` needs an http:// or https:// prefix"
                ));
            }
        }
        Action::Wait { .. } => problems.push(
            "wait ms is not allowed: use wait_for with a condition \
             (text, text_gone, selector, url or script) instead of guessing milliseconds"
                .to_string(),
        ),
        Action::WaitFor {
            selector,
            state,
            text,
            text_gone,
            url,
            script,
            timeout_ms,
        } => {
            let conditions = [
                selector
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty()),
                text.as_deref()
                    .is_some_and(|value| !value.trim().is_empty()),
                text_gone
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty()),
                url.as_deref().is_some_and(|value| !value.trim().is_empty()),
                script
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty()),
            ];
            if conditions.iter().filter(|set| **set).count() != 1 {
                problems.push(
                    "wait_for needs exactly one condition: selector, text, text_gone, url or script"
                        .to_string(),
                );
            }
            if state.is_some() && !conditions[0] {
                problems.push("wait_for state only applies together with selector".to_string());
            }
            if let Some(state) = state {
                if !matches!(
                    state.as_str(),
                    "visible" | "hidden" | "attached" | "detached"
                ) {
                    problems.push(format!(
                        "wait_for state `{state}` must be visible, hidden, attached or detached"
                    ));
                }
            }
            if let Some(timeout) = timeout_ms {
                if *timeout == 0 || *timeout > 60_000 {
                    problems.push(format!(
                        "wait_for timeout_ms must be between 1 and 60000, got {timeout}"
                    ));
                }
            }
        }
        Action::Press { key } if key.trim().is_empty() => {
            problems.push("press needs a key name, e.g. `Enter`".to_string());
        }
        Action::Eval { script } if script.trim().is_empty() => {
            problems.push("eval needs a script".to_string());
        }
        Action::Read {
            selector: Some(selector),
        } if selector.trim().starts_with('@') => problems.push(
            "read selector must be CSS, not a ref; use read without selector for the page text, \
             or eval with a CSS selector"
                .to_string(),
        ),
        Action::Look { question } if question.trim().is_empty() => {
            problems.push("look needs a question about the screenshot".to_string());
        }
        Action::Scroll { delta_y } if !delta_y.is_finite() || delta_y.abs() > 20_000.0 => {
            problems.push(format!(
                "scroll delta_y `{delta_y}` is out of range (|delta_y| <= 20000)"
            ));
        }
        Action::Finish { final_answer } if final_answer.trim().is_empty() => {
            problems.push(
                "finish final_answer is empty; write the answer the user asked for".to_string(),
            );
        }
        _ => {}
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn refs(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn client(base_url: &str) -> LlmClient {
        LlmClient::new(LlmEndpoint {
            base_url: base_url.to_string(),
            api_key: "sk-test".to_string(),
            model: "test-model".to_string(),
        })
        .unwrap()
    }

    /// One-shot HTTP mock: records each JSON body it receives and answers with
    /// `status` + `body`.
    async fn spawn_mock(status: u16, body: Value) -> (String, Arc<Mutex<Vec<Value>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_task = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let seen = Arc::clone(&seen_task);
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let read = match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..read]);
                        let Some(head) = find(&buf, b"\r\n\r\n") else {
                            continue;
                        };
                        let headers = String::from_utf8_lossy(&buf[..head]).to_ascii_lowercase();
                        let length = headers
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() < head + 4 + length {
                            continue;
                        }
                        let payload = &buf[head + 4..head + 4 + length];
                        if let Ok(parsed) = serde_json::from_slice::<Value>(payload) {
                            seen.lock().unwrap().push(parsed);
                        }
                        let payload = serde_json::to_string(&body).unwrap();
                        let response = format!(
                            "HTTP/1.1 {status} E2E\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = sock.write_all(response.as_bytes()).await;
                        let _ = sock.flush().await;
                        return;
                    }
                });
            }
        });
        (format!("http://{addr}/v1"), seen)
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    fn chat_reply(content: &str) -> Value {
        json!({
            "choices": [{"message": {"content": content}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        })
    }

    #[test]
    fn parses_a_json_object_wrapped_in_prose() {
        let raw = "here you go:\n{\"thought\":\"t\",\"actions\":[{\"action\":\"click\",\"ref\":\"@e1\"}]}\n";
        assert_eq!(parse_action_list(raw).unwrap().len(), 1);
    }

    #[test]
    fn parses_a_fenced_block() {
        let raw = "```json\n{\"thought\":\"t\",\"actions\":[{\"action\":\"back\"},{\"action\":\"finish\",\"final_answer\":\"ok\"}]}\n```";
        let actions = parse_action_list(raw).unwrap();
        assert_eq!(actions.len(), 2);
        assert!(matches!(actions[0], Action::Back));
        assert!(matches!(actions[1], Action::Finish { .. }));
    }

    #[test]
    fn parse_error_names_what_was_wrong_instead_of_panicking() {
        let err = parse_action_list("I cannot do that.").unwrap_err();
        assert!(
            format!("{err:#}").to_lowercase().contains("json"),
            "{err:#}"
        );
        let err = parse_action_list("{\"thought\":\"t\"}").unwrap_err();
        assert!(format!("{err:#}").contains("actions"), "{err:#}");
        let err = parse_action_list("{\"actions\":[{\"action\":\"fly\"}]}").unwrap_err();
        assert!(format!("{err:#}").contains("fly"), "{err:#}");
    }

    #[test]
    fn rejects_a_ref_that_is_not_in_the_snapshot() {
        let actions = parse_action_list(
            "{\"thought\":\"t\",\"actions\":[{\"action\":\"click\",\"ref\":\"@e9\"}]}",
        )
        .unwrap();
        let problems = validate_actions(&actions, &refs(&["e1"]), &refs(&[]));
        assert!(problems[0].contains("@e9"), "{problems:?}");
    }

    #[test]
    fn accepts_a_ref_that_is_in_the_snapshot() {
        let actions = parse_action_list(
            "{\"thought\":\"t\",\"actions\":[{\"action\":\"fill\",\"ref\":\"@e1\",\"text\":\"x\"}]}",
        )
        .unwrap();
        assert!(validate_actions(&actions, &refs(&["e1"]), &refs(&[])).is_empty());
        // A snapshot ref without the `@` prefix is the same element.
        assert!(validate_actions(&actions, &refs(&["@e1"]), &refs(&[])).is_empty());
    }

    #[test]
    fn rejects_closing_the_last_tab() {
        let actions =
            parse_action_list("{\"thought\":\"t\",\"actions\":[{\"action\":\"tab_close\"}]}")
                .unwrap();
        let problems = validate_actions(&actions, &refs(&[]), &refs(&["t1"]));
        assert!(problems[0].contains("last tab"), "{problems:?}");
    }

    #[test]
    fn rejects_an_unknown_or_missing_tab_id() {
        let actions = parse_action_list(
            "{\"thought\":\"t\",\"actions\":[{\"action\":\"tab_switch\",\"tab_id\":\"t7\"},{\"action\":\"tab_close\"}]}",
        )
        .unwrap();
        let problems = validate_actions(&actions, &refs(&[]), &refs(&["t1", "t2"]));
        assert_eq!(
            problems.len(),
            1,
            "closing the active tab is legal: {problems:?}"
        );
        assert!(problems[0].contains("t7"), "{problems:?}");
        let ok = parse_action_list(
            "{\"thought\":\"t\",\"actions\":[{\"action\":\"tab_switch\",\"tab_id\":\"t2\"},{\"action\":\"tab_close\",\"tab_id\":\"t2\"}]}",
        )
        .unwrap();
        assert!(validate_actions(&ok, &refs(&[]), &refs(&["t1", "t2"])).is_empty());
    }

    #[test]
    fn rejects_a_navigate_without_a_scheme() {
        let actions = parse_action_list(
            "{\"thought\":\"t\",\"actions\":[{\"action\":\"navigate\",\"url\":\"example.com\"}]}",
        )
        .unwrap();
        let problems = validate_actions(&actions, &refs(&[]), &refs(&[]));
        assert!(problems[0].contains("http"), "{problems:?}");
    }

    #[test]
    fn rejects_an_empty_final_answer() {
        let actions = parse_action_list(
            "{\"thought\":\"t\",\"actions\":[{\"action\":\"finish\",\"final_answer\":\"  \"}]}",
        )
        .unwrap();
        let problems = validate_actions(&actions, &refs(&[]), &refs(&[]));
        assert!(problems[0].contains("final_answer"), "{problems:?}");
    }

    #[test]
    fn rejects_an_absurd_wait() {
        let actions = parse_action_list(
            "{\"thought\":\"t\",\"actions\":[{\"action\":\"wait\",\"ms\":900000}]}",
        )
        .unwrap();
        let problems = validate_actions(&actions, &refs(&[]), &refs(&[]));
        assert!(problems[0].contains("ms"), "{problems:?}");
    }

    #[test]
    fn accepts_valid_wait_for_conditions() {
        for one in [
            "{\"action\":\"wait_for\",\"text\":\"Loaded\"}",
            "{\"action\":\"wait_for\",\"text_gone\":\"Loading\",\"timeout_ms\":20000}",
            "{\"action\":\"wait_for\",\"selector\":\"#results .row\",\"state\":\"hidden\"}",
            "{\"action\":\"wait_for\",\"url\":\"*tab=analysis*\"}",
            "{\"action\":\"wait_for\",\"script\":\"document.querySelectorAll('.dot').length > 0\"}",
        ] {
            let actions = parse_action_list(&format!("{{\"actions\":[{one}]}}")).unwrap();
            assert!(
                validate_actions(&actions, &refs(&[]), &refs(&[])).is_empty(),
                "{one}"
            );
        }
    }

    #[test]
    fn rejects_wait_for_without_exactly_one_condition() {
        for one in [
            "{\"action\":\"wait_for\"}",
            "{\"action\":\"wait_for\",\"text\":\"a\",\"url\":\"*b*\"}",
            "{\"action\":\"wait_for\",\"selector\":\"#a\",\"state\":\"nope\"}",
            "{\"action\":\"wait_for\",\"text\":\"a\",\"state\":\"hidden\"}",
            "{\"action\":\"wait_for\",\"text\":\"a\",\"timeout_ms\":90000}",
        ] {
            let actions = parse_action_list(&format!("{{\"actions\":[{one}]}}")).unwrap();
            let problems = validate_actions(&actions, &refs(&[]), &refs(&[]));
            assert!(!problems.is_empty(), "{one} must be rejected");
        }
    }

    #[test]
    fn rejects_a_ref_used_as_a_read_selector() {
        let actions =
            parse_action_list("{\"actions\":[{\"action\":\"read\",\"selector\":\"@e3\"}]}")
                .unwrap();
        let problems = validate_actions(&actions, &refs(&["e3"]), &refs(&[]));
        assert!(problems[0].contains("CSS"), "{problems:?}");
    }

    #[test]
    fn rejects_fixed_ms_wait_with_a_wait_for_hint() {
        let actions =
            parse_action_list("{\"actions\":[{\"action\":\"wait\",\"ms\":500}]}").unwrap();
        let problems = validate_actions(&actions, &refs(&[]), &refs(&[]));
        assert!(problems[0].contains("wait_for"), "{problems:?}");
    }

    #[tokio::test]
    async fn chat_json_posts_messages_and_returns_content() {
        let (base, seen) = spawn_mock(200, chat_reply("{\"thought\":\"x\",\"actions\":[]}")).await;
        let (content, stats) = client(&base)
            .chat_json(&[json!({"role": "user", "content": "hi"})], 100)
            .await
            .unwrap();
        assert!(content.contains("thought"));
        assert_eq!(stats.completion_tokens, 5);
        assert_eq!(stats.prompt_tokens, 10);
        let body = seen.lock().unwrap()[0].clone();
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["max_tokens"], 100);
        assert_eq!(body["messages"][0]["content"], "hi");
    }

    #[tokio::test]
    async fn chat_json_reports_the_http_status_and_body() {
        let (base, _seen) = spawn_mock(401, json!({"error": {"message": "bad key"}})).await;
        let err = client(&base)
            .chat_json(&[json!({"role": "user", "content": "hi"})], 10)
            .await
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("401"), "{text}");
        assert!(text.contains("bad key"), "{text}");
    }

    #[tokio::test]
    async fn chat_json_reports_a_reply_without_choices() {
        let (base, _seen) = spawn_mock(200, json!({"usage": {}})).await;
        let err = client(&base)
            .chat_json(&[json!({"role": "user", "content": "hi"})], 10)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("choices"), "{err:#}");
    }

    #[tokio::test]
    async fn chat_vision_inlines_the_image_as_a_data_uri() {
        let (base, seen) = spawn_mock(200, chat_reply("a blue button")).await;
        let answer = client(&base)
            .chat_vision("QUJD", "what is it?", 200)
            .await
            .unwrap();
        assert_eq!(answer, "a blue button");
        let body = seen.lock().unwrap()[0].clone();
        let parts = body["messages"][0]["content"].as_array().unwrap().clone();
        let image = parts
            .iter()
            .find(|part| part["type"] == "image_url")
            .expect("image part");
        assert_eq!(image["image_url"]["url"], "data:image/jpeg;base64,QUJD");
        assert!(parts.iter().all(|part| part.get("file").is_none()));
        assert!(parts.iter().any(|part| part["type"] == "text"));
        assert_eq!(body["max_tokens"], 200);
    }
}
