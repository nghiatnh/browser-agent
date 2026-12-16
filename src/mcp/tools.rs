//! MCP tool result types, tool schemas, and argument decoding.

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

use crate::llm::{validate_action_semantics, Action};

/// Result of one MCP `tools/call`.
#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub content: Vec<Value>,
    pub is_error: bool,
}

impl ToolOutcome {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![json!({"type": "text", "text": text.into()})],
            is_error: false,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            content: vec![json!({"type": "text", "text": text.into()})],
            is_error: true,
        }
    }

    pub fn image_base64(text: impl Into<String>, data: String, mime_type: &str) -> Self {
        Self {
            content: vec![
                json!({"type": "text", "text": text.into()}),
                json!({"type": "image", "data": data, "mimeType": mime_type}),
            ],
            is_error: false,
        }
    }

    pub fn into_result(self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("content".to_string(), Value::Array(self.content));
        if self.is_error {
            object.insert("isError".to_string(), Value::Bool(true));
        }
        Value::Object(object)
    }
}

#[async_trait::async_trait]
pub trait ToolExecutor: Send {
    async fn call_tool(&mut self, name: &str, args: Value) -> ToolOutcome;
}

const REF_PROP: &str = "Element ref from browser_snapshot, e.g. @e12 (e12 is also accepted).";

fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

pub fn tool_names() -> Vec<&'static str> {
    vec![
        "browser_navigate",
        "browser_navigate_back",
        "browser_snapshot",
        "browser_click",
        "browser_fill",
        "browser_type",
        "browser_select",
        "browser_press",
        "browser_scroll",
        "browser_wait_for",
        "browser_read",
        "browser_eval",
        "browser_tabs",
        "browser_take_screenshot",
        "browser_cookies",
        "browser_storage",
        "browser_storage_state",
        "browser_auth",
    ]
}

pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "browser_navigate",
            "description": "Navigate the active tab to an http(s), file or about:blank URL. Returns the action status plus a full compact page observation.",
            "inputSchema": object_schema(json!({
                "url": {"type": "string", "description": "Target URL (http://, https://, file:// or about:blank)."}
            }), &["url"])
        }),
        json!({
            "name": "browser_navigate_back",
            "description": "Go back in browser history. Returns the action status plus a full page observation.",
            "inputSchema": object_schema(json!({}), &[])
        }),
        json!({
            "name": "browser_snapshot",
            "description": "Get the compact accessibility tree with @eN refs. By default returns a delta against the previous observation (or an unchanged note); full=true returns the whole tree. Call this first or when refs are stale.",
            "inputSchema": object_schema(json!({
                "full": {"type": "boolean", "description": "Force the complete tree instead of a delta."}
            }), &[])
        }),
        json!({
            "name": "browser_click",
            "description": "Click an element by ref. Automatically recovers once from a stale ref. Returns status plus updated page observation.",
            "inputSchema": object_schema(json!({
                "ref": {"type": "string", "description": REF_PROP}
            }), &["ref"])
        }),
        json!({
            "name": "browser_fill",
            "description": "Clear and fill an input/textarea by ref. Returns status plus updated page observation.",
            "inputSchema": object_schema(json!({
                "ref": {"type": "string", "description": REF_PROP},
                "text": {"type": "string", "description": "Text to set."}
            }), &["ref", "text"])
        }),
        json!({
            "name": "browser_type",
            "description": "Type text into an element by ref, optionally pressing Enter (submit=true). Returns status plus updated page observation.",
            "inputSchema": object_schema(json!({
                "ref": {"type": "string", "description": REF_PROP},
                "text": {"type": "string", "description": "Text to type."},
                "submit": {"type": "boolean", "description": "Press Enter after typing."}
            }), &["ref", "text"])
        }),
        json!({
            "name": "browser_select",
            "description": "Select an option in a dropdown by ref. Returns status plus updated page observation.",
            "inputSchema": object_schema(json!({
                "ref": {"type": "string", "description": REF_PROP},
                "value": {"type": "string", "description": "Option value/label to select."}
            }), &["ref", "value"])
        }),
        json!({
            "name": "browser_press",
            "description": "Press a keyboard key (e.g. Enter, Escape). Returns status plus updated page observation.",
            "inputSchema": object_schema(json!({
                "key": {"type": "string", "description": "Key name, e.g. Enter or Escape."}
            }), &["key"])
        }),
        json!({
            "name": "browser_scroll",
            "description": "Scroll the page; positive delta_y scrolls down, negative scrolls up. Returns status plus updated page observation.",
            "inputSchema": object_schema(json!({
                "delta_y": {"type": "number", "description": "Pixels to scroll (negative = up)."}
            }), &["delta_y"])
        }),
        json!({
            "name": "browser_wait_for",
            "description": "Wait until exactly one browser-side condition is true, then return status plus updated observation. Conditions: selector (+ state visible|hidden|attached|detached), text, text_gone, url (glob), or script (JS expression). timeout_ms defaults to 15000 and must be 1..60000. Bare millisecond waits are not supported.",
            "inputSchema": object_schema(json!({
                "selector": {"type": "string", "description": "CSS selector to wait for."},
                "state": {"type": "string", "enum": ["visible", "hidden", "attached", "detached"], "description": "Element state; only valid with selector."},
                "text": {"type": "string", "description": "Wait until this text appears in the page."},
                "text_gone": {"type": "string", "description": "Wait until this text disappears from the page."},
                "url": {"type": "string", "description": "URL glob to wait for."},
                "script": {"type": "string", "description": "JS expression to wait until truthy."},
                "timeout_ms": {"type": "integer", "minimum": 1, "maximum": 60000, "description": "Timeout in milliseconds (default 15000)."}
            }), &[])
        }),
        json!({
            "name": "browser_read",
            "description": "Read visible page text, or the text of a CSS selector (selector is CSS only, not @eN; omit it for the whole page). Returns text without an observation.",
            "inputSchema": object_schema(json!({
                "selector": {"type": "string", "description": "Optional CSS selector; omit to read the whole page."}
            }), &[])
        }),
        json!({
            "name": "browser_eval",
            "description": "Evaluate a JavaScript expression in the page and return its result (truncated). Returns result without an observation.",
            "inputSchema": object_schema(json!({
                "script": {"type": "string", "description": "JavaScript to evaluate in the page."}
            }), &["script"])
        }),
        json!({
            "name": "browser_tabs",
            "description": "List or manage tabs: action=list returns tab ids/titles/urls; action=new opens a tab (optional url); action=switch/close use tab_id. Mutation actions return status plus a full observation.",
            "inputSchema": object_schema(json!({
                "action": {"type": "string", "enum": ["list", "new", "switch", "close"], "description": "Tab operation."},
                "tab_id": {"type": "string", "description": "Tab id such as t1; required for switch, optional for close."},
                "url": {"type": "string", "description": "URL for action=new only."}
            }), &["action"])
        }),
        json!({
            "name": "browser_take_screenshot",
            "description": "Capture a JPEG screenshot of the page and return it as MCP image content (plus metadata text). Does not include a page observation.",
            "inputSchema": object_schema(json!({
                "full_page": {"type": "boolean", "description": "Capture the full scrollable page instead of the viewport."}
            }), &[])
        }),
        json!({
            "name": "browser_cookies",
            "description": "Manage browser cookies: get all cookies, set one cookie (requires name and value; optional url/domain/path/http_only/secure/same_site/expires), or clear all cookies. Values are returned to the caller for get.",
            "inputSchema": object_schema(json!({
                "action": {"type": "string", "enum": ["get", "set", "clear"], "description": "Cookie operation."},
                "name": {"type": "string", "description": "Cookie name (set only)."},
                "value": {"type": "string", "description": "Cookie value (set only)."},
                "url": {"type": "string", "description": "URL the cookie applies to (set only)."},
                "domain": {"type": "string", "description": "Cookie domain (set only)."},
                "path": {"type": "string", "description": "Cookie path (set only)."},
                "http_only": {"type": "boolean", "description": "HttpOnly flag (set only)."},
                "secure": {"type": "boolean", "description": "Secure flag (set only)."},
                "same_site": {"type": "string", "enum": ["Strict", "Lax", "None"], "description": "SameSite policy (set only)."},
                "expires": {"type": "number", "description": "Expiration Unix timestamp in seconds (set only)."}
            }), &["action"])
        }),
        json!({
            "name": "browser_storage",
            "description": "Manage web storage: get all keys or one key, set a key/value, or clear storage for kind=local (default) or kind=session.",
            "inputSchema": object_schema(json!({
                "action": {"type": "string", "enum": ["get", "set", "clear"], "description": "Storage operation."},
                "kind": {"type": "string", "enum": ["local", "session"], "description": "Storage kind (default local)."},
                "key": {"type": "string", "description": "Key for get/set."},
                "value": {"type": "string", "description": "Value for set."}
            }), &["action"])
        }),
        json!({
            "name": "browser_storage_state",
            "description": "Save, load, list or inspect Playwright-style storage state files (cookies + origins) inside --state-dir. Names are restricted to [A-Za-z0-9._-]+ and never contain path separators. show returns metadata only, not cookie values.",
            "inputSchema": object_schema(json!({
                "action": {"type": "string", "enum": ["save", "load", "list", "show"], "description": "Storage state operation."},
                "name": {"type": "string", "description": "State file name matching [A-Za-z0-9._-]+ (save/load/show)."}
            }), &["action"])
        }),
        json!({
            "name": "browser_auth",
            "description": "Use saved agent-browser auth vault profiles: list, show metadata (no passwords), login using a saved profile (optional url/no_navigate), or delete a profile. Passwords cannot be supplied here; create profiles via CLI agent-browser auth save --password-stdin.",
            "inputSchema": object_schema(json!({
                "action": {"type": "string", "enum": ["list", "show", "login", "delete"], "description": "Auth vault operation."},
                "name": {"type": "string", "description": "Profile name (show/login/delete)."},
                "url": {"type": "string", "description": "Optional login URL override (login only)."},
                "no_navigate": {"type": "boolean", "description": "Use the active page instead of navigating (login only)."}
            }), &["action"])
        }),
    ]
}

/// One validated MCP tool call, ready to execute against the browser session.
#[derive(Debug, Clone, PartialEq)]
pub enum CookieOp {
    Get,
    Set { cookie: Value },
    Clear,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StorageOp {
    Get {
        kind: String,
        key: Option<String>,
    },
    Set {
        kind: String,
        key: String,
        value: String,
    },
    Clear {
        kind: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum StateOp {
    Save { name: String },
    Load { name: String },
    List,
    Show { name: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum AuthOp {
    List,
    Show {
        name: String,
    },
    Login {
        name: String,
        url: Option<String>,
        no_navigate: bool,
    },
    Delete {
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum DecodedCall {
    Action(Action),
    Snapshot { full: bool },
    TabsList,
    Screenshot { full_page: bool },
    Cookies(CookieOp),
    Storage(StorageOp),
    StorageState(StateOp),
    Auth(AuthOp),
}

pub fn decode_tool_call(name: &str, args: &Value) -> Result<DecodedCall, String> {
    let map = args
        .as_object()
        .ok_or_else(|| format!("{name}: arguments must be an object"))?;
    match name {
        "browser_navigate" => {
            reject_unknown(name, map, &["url"])?;
            let url = required_string(name, map, "url")?;
            into_action(Action::Navigate { url })
        }
        "browser_navigate_back" => {
            reject_unknown(name, map, &[])?;
            into_action(Action::Back)
        }
        "browser_snapshot" => {
            reject_unknown(name, map, &["full"])?;
            Ok(DecodedCall::Snapshot {
                full: optional_bool(name, map, "full")?.unwrap_or(false),
            })
        }
        "browser_click" => {
            reject_unknown(name, map, &["ref"])?;
            let element = ref_arg(name, map)?;
            into_action(Action::Click { element })
        }
        "browser_fill" => {
            reject_unknown(name, map, &["ref", "text"])?;
            let element = ref_arg(name, map)?;
            let text = required_string(name, map, "text")?;
            into_action(Action::Fill { element, text })
        }
        "browser_type" => {
            reject_unknown(name, map, &["ref", "text", "submit"])?;
            let element = ref_arg(name, map)?;
            let text = required_string(name, map, "text")?;
            let enter = optional_bool(name, map, "submit")?.unwrap_or(false);
            into_action(Action::TypeText {
                element,
                text,
                enter,
            })
        }
        "browser_select" => {
            reject_unknown(name, map, &["ref", "value"])?;
            let element = ref_arg(name, map)?;
            let value = required_string(name, map, "value")?;
            into_action(Action::Select { element, value })
        }
        "browser_press" => {
            reject_unknown(name, map, &["key"])?;
            let key = required_string(name, map, "key")?;
            into_action(Action::Press { key })
        }
        "browser_scroll" => {
            reject_unknown(name, map, &["delta_y"])?;
            let delta_y = match map.get("delta_y") {
                Some(Value::Number(number)) => number
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .ok_or_else(|| format!("{name}.delta_y must be a finite number"))?,
                Some(_) => return Err(format!("{name}.delta_y must be a finite number")),
                None => return Err(format!("{name}.delta_y is required")),
            };
            into_action(Action::Scroll { delta_y })
        }
        "browser_wait_for" => {
            reject_unknown(
                name,
                map,
                &[
                    "selector",
                    "state",
                    "text",
                    "text_gone",
                    "url",
                    "script",
                    "timeout_ms",
                ],
            )?;
            let selector = optional_string(name, map, "selector")?;
            let state = optional_string(name, map, "state")?;
            let mut text = optional_string(name, map, "text")?;
            let text_gone = match map.get("text_gone") {
                None => None,
                Some(Value::String(value)) => Some(value.clone()),
                Some(Value::Bool(true)) => Some(text.take().ok_or_else(|| {
                    format!("{name}.text_gone=true needs {name}.text to wait until it disappears")
                })?),
                Some(Value::Bool(false)) => None,
                Some(_) => return Err(format!("{name}.text_gone must be a string")),
            };
            let url = optional_string(name, map, "url")?;
            let script = optional_string(name, map, "script")?;
            let timeout_ms = optional_u64(name, map, "timeout_ms")?;
            into_action(Action::WaitFor {
                selector,
                state,
                text,
                text_gone,
                url,
                script,
                timeout_ms,
            })
        }
        "browser_read" => {
            reject_unknown(name, map, &["selector"])?;
            let selector = optional_string(name, map, "selector")?;
            into_action(Action::Read { selector })
        }
        "browser_eval" => {
            reject_unknown(name, map, &["script"])?;
            let script = required_string(name, map, "script")?;
            into_action(Action::Eval { script })
        }
        "browser_tabs" => {
            reject_unknown(name, map, &["action", "tab_id", "url"])?;
            let action = required_string(name, map, "action")?;
            match action.as_str() {
                "list" => {
                    reject_for_action(name, map, &["tab_id", "url"], "list")?;
                    Ok(DecodedCall::TabsList)
                }
                "new" => {
                    reject_for_action(name, map, &["tab_id"], "new")?;
                    let url = optional_string(name, map, "url")?;
                    into_action(Action::TabNew { url })
                }
                "switch" => {
                    reject_for_action(name, map, &["url"], "switch")?;
                    let tab_id = required_non_empty_string(name, map, "tab_id")?;
                    into_action(Action::TabSwitch { tab_id })
                }
                "close" => {
                    reject_for_action(name, map, &["url"], "close")?;
                    let tab_id = optional_string(name, map, "tab_id")?;
                    if let Some(id) = &tab_id {
                        if id.trim().is_empty() {
                            return Err(format!(
                                "{name}.tab_id must be a non-empty tab id such as t1"
                            ));
                        }
                    }
                    into_action(Action::TabClose { tab_id })
                }
                other => Err(format!(
                    "{name}.action must be list, new, switch or close (got `{other}`)"
                )),
            }
        }
        "browser_take_screenshot" => {
            reject_unknown(name, map, &["full_page"])?;
            Ok(DecodedCall::Screenshot {
                full_page: optional_bool(name, map, "full_page")?.unwrap_or(false),
            })
        }
        "browser_cookies" => decode_cookies(name, map),
        "browser_storage" => decode_storage(name, map),
        "browser_storage_state" => decode_storage_state(name, map),
        "browser_auth" => decode_auth(name, map),
        other => Err(format!("unknown tool: {other}")),
    }
}

fn decode_cookies(name: &str, map: &Map<String, Value>) -> Result<DecodedCall, String> {
    let action = required_string(name, map, "action")?;
    match action.as_str() {
        "get" => {
            reject_unknown(name, map, &["action"])?;
            Ok(DecodedCall::Cookies(CookieOp::Get))
        }
        "clear" => {
            reject_unknown(name, map, &["action"])?;
            Ok(DecodedCall::Cookies(CookieOp::Clear))
        }
        "set" => {
            reject_unknown(
                name,
                map,
                &[
                    "action",
                    "name",
                    "value",
                    "url",
                    "domain",
                    "path",
                    "http_only",
                    "secure",
                    "same_site",
                    "expires",
                ],
            )?;
            let cookie_name = required_non_empty_string(name, map, "name")?;
            let value = required_string(name, map, "value")?;
            let mut cookie = Map::new();
            cookie.insert("name".to_string(), json!(cookie_name));
            cookie.insert("value".to_string(), json!(value));
            for field in ["url", "domain", "path"] {
                if let Some(value) = optional_string(name, map, field)? {
                    cookie.insert(field.to_string(), json!(value));
                }
            }
            if let Some(value) = optional_bool(name, map, "http_only")? {
                cookie.insert("httpOnly".to_string(), json!(value));
            }
            if let Some(value) = optional_bool(name, map, "secure")? {
                cookie.insert("secure".to_string(), json!(value));
            }
            if let Some(same_site) = optional_string(name, map, "same_site")? {
                if !matches!(same_site.as_str(), "Strict" | "Lax" | "None") {
                    return Err(format!("{name}.same_site must be Strict, Lax or None"));
                }
                cookie.insert("sameSite".to_string(), json!(same_site));
            }
            if let Some(expires) = map.get("expires") {
                if !expires.as_f64().is_some_and(f64::is_finite) {
                    return Err(format!("{name}.expires must be a number"));
                }
                cookie.insert("expires".to_string(), expires.clone());
            }
            Ok(DecodedCall::Cookies(CookieOp::Set {
                cookie: Value::Object(cookie),
            }))
        }
        other => Err(format!(
            "{name}.action must be get, set or clear (got `{other}`)"
        )),
    }
}

fn storage_kind(name: &str, map: &Map<String, Value>) -> Result<String, String> {
    let kind = optional_string(name, map, "kind")?.unwrap_or_else(|| "local".to_string());
    if !matches!(kind.as_str(), "local" | "session") {
        return Err(format!(
            "{name}.kind must be local or session (got `{kind}`)"
        ));
    }
    Ok(kind)
}

fn decode_storage(name: &str, map: &Map<String, Value>) -> Result<DecodedCall, String> {
    let action = required_string(name, map, "action")?;
    match action.as_str() {
        "get" => {
            reject_unknown(name, map, &["action", "kind", "key"])?;
            let kind = storage_kind(name, map)?;
            let key = optional_string(name, map, "key")?;
            Ok(DecodedCall::Storage(StorageOp::Get { kind, key }))
        }
        "set" => {
            reject_unknown(name, map, &["action", "kind", "key", "value"])?;
            let kind = storage_kind(name, map)?;
            let key = required_non_empty_string(name, map, "key")?;
            let value = required_string(name, map, "value")?;
            Ok(DecodedCall::Storage(StorageOp::Set { kind, key, value }))
        }
        "clear" => {
            reject_unknown(name, map, &["action", "kind"])?;
            let kind = storage_kind(name, map)?;
            Ok(DecodedCall::Storage(StorageOp::Clear { kind }))
        }
        other => Err(format!(
            "{name}.action must be get, set or clear (got `{other}`)"
        )),
    }
}

fn decode_storage_state(name: &str, map: &Map<String, Value>) -> Result<DecodedCall, String> {
    let action = required_string(name, map, "action")?;
    match action.as_str() {
        "list" => {
            reject_unknown(name, map, &["action"])?;
            Ok(DecodedCall::StorageState(StateOp::List))
        }
        "save" | "load" | "show" => {
            reject_unknown(name, map, &["action", "name"])?;
            let state_name = required_non_empty_string(name, map, "name")?;
            validate_state_name(&state_name)?;
            let op = match action.as_str() {
                "save" => StateOp::Save { name: state_name },
                "load" => StateOp::Load { name: state_name },
                _ => StateOp::Show { name: state_name },
            };
            Ok(DecodedCall::StorageState(op))
        }
        other => Err(format!(
            "{name}.action must be save, load, list or show (got `{other}`)"
        )),
    }
}

fn decode_auth(name: &str, map: &Map<String, Value>) -> Result<DecodedCall, String> {
    let action = required_string(name, map, "action")?;
    match action.as_str() {
        "list" => {
            reject_unknown(name, map, &["action"])?;
            Ok(DecodedCall::Auth(AuthOp::List))
        }
        "show" => {
            reject_unknown(name, map, &["action", "name"])?;
            let profile = required_non_empty_string(name, map, "name")?;
            Ok(DecodedCall::Auth(AuthOp::Show { name: profile }))
        }
        "delete" => {
            reject_unknown(name, map, &["action", "name"])?;
            let profile = required_non_empty_string(name, map, "name")?;
            Ok(DecodedCall::Auth(AuthOp::Delete { name: profile }))
        }
        "login" => {
            reject_unknown(name, map, &["action", "name", "url", "no_navigate"])?;
            let profile = required_non_empty_string(name, map, "name")?;
            let url = optional_string(name, map, "url")?;
            let no_navigate = optional_bool(name, map, "no_navigate")?.unwrap_or(false);
            Ok(DecodedCall::Auth(AuthOp::Login {
                name: profile,
                url,
                no_navigate,
            }))
        }
        other => Err(format!(
            "{name}.action must be list, show, login or delete (got `{other}`)"
        )),
    }
}

pub fn validate_state_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 128
        || name == "."
        || name == ".."
        || name.contains("..")
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return Err(format!(
            "invalid storage state name `{name}`: use 1-128 characters from [A-Za-z0-9._-] with no `..`"
        ));
    }
    Ok(())
}

pub fn state_file_path(state_dir: &Path, name: &str) -> Result<PathBuf, String> {
    validate_state_name(name)?;
    let filename = if name.ends_with(".json") {
        name.to_string()
    } else {
        format!("{name}.json")
    };
    Ok(state_dir.join(filename))
}

pub fn state_summary(json: &Value) -> Result<String, String> {
    let object = json
        .as_object()
        .ok_or_else(|| "storage state must be a JSON object".to_string())?;
    let empty = Vec::new();
    let cookies = match object.get("cookies") {
        Some(Value::Array(items)) => items,
        Some(_) => return Err("storage state `cookies` must be an array".to_string()),
        None => &empty,
    };
    let origins = match object.get("origins") {
        Some(Value::Array(items)) => items,
        Some(_) => return Err("storage state `origins` must be an array".to_string()),
        None => &empty,
    };
    let mut out = format!(
        "storage state: {} cookie(s), {} origin(s)\n",
        cookies.len(),
        origins.len()
    );
    if cookies.is_empty() {
        out.push_str("cookies: none\n");
    } else {
        out.push_str("cookies:\n");
        for cookie in cookies {
            let name = cookie.get("name").and_then(Value::as_str).unwrap_or("?");
            let domain = cookie.get("domain").and_then(Value::as_str).unwrap_or("?");
            let path = cookie.get("path").and_then(Value::as_str).unwrap_or("/");
            out.push_str(&format!("  - {name} (domain={domain} path={path})\n"));
        }
    }
    if origins.is_empty() {
        out.push_str("origins: none\n");
    } else {
        out.push_str("origins:\n");
        for origin in origins {
            let origin = origin.get("origin").and_then(Value::as_str).unwrap_or("?");
            out.push_str(&format!("  - {origin}\n"));
        }
    }
    Ok(out)
}

fn into_action(action: Action) -> Result<DecodedCall, String> {
    let problems = validate_action_semantics(&action);
    if problems.is_empty() {
        Ok(DecodedCall::Action(action))
    } else {
        Err(problems.join("; "))
    }
}

fn reject_unknown(name: &str, map: &Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("{name}: unknown argument `{key}`"));
        }
    }
    Ok(())
}

fn reject_for_action(
    name: &str,
    map: &Map<String, Value>,
    rejected: &[&str],
    action: &str,
) -> Result<(), String> {
    for key in rejected {
        if map.contains_key(*key) {
            return Err(format!(
                "{name}: argument `{key}` is not valid for action `{action}`"
            ));
        }
    }
    Ok(())
}

fn required_string(name: &str, map: &Map<String, Value>, field: &str) -> Result<String, String> {
    match map.get(field) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(format!("{name}.{field} must be a string")),
        None => Err(format!("{name}.{field} is required")),
    }
}

fn required_non_empty_string(
    name: &str,
    map: &Map<String, Value>,
    field: &str,
) -> Result<String, String> {
    let value = required_string(name, map, field)?;
    if value.trim().is_empty() {
        Err(format!("{name}.{field} must be a non-empty string"))
    } else {
        Ok(value)
    }
}

fn ref_arg(name: &str, map: &Map<String, Value>) -> Result<String, String> {
    let value = required_string(name, map, "ref")?;
    if value.trim().is_empty() {
        Err(format!(
            "{name}.ref must be a non-empty ref such as @e12 from browser_snapshot"
        ))
    } else {
        Ok(value)
    }
}

fn optional_string(
    name: &str,
    map: &Map<String, Value>,
    field: &str,
) -> Result<Option<String>, String> {
    match map.get(field) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("{name}.{field} must be a string")),
    }
}

fn optional_bool(
    name: &str,
    map: &Map<String, Value>,
    field: &str,
) -> Result<Option<bool>, String> {
    match map.get(field) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(format!("{name}.{field} must be a boolean")),
    }
}

fn optional_u64(name: &str, map: &Map<String, Value>, field: &str) -> Result<Option<u64>, String> {
    match map.get(field) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("{name}.{field} must be a non-negative integer")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_definition_lists_exact_18_names_and_object_schemas() {
        let mut names: Vec<String> = tool_definitions()
            .iter()
            .map(|def| def["name"].as_str().unwrap().to_string())
            .collect();
        names.sort();
        let mut expected = vec![
            "browser_auth",
            "browser_click",
            "browser_cookies",
            "browser_eval",
            "browser_fill",
            "browser_navigate",
            "browser_navigate_back",
            "browser_press",
            "browser_read",
            "browser_scroll",
            "browser_select",
            "browser_snapshot",
            "browser_storage",
            "browser_storage_state",
            "browser_tabs",
            "browser_take_screenshot",
            "browser_type",
            "browser_wait_for",
        ];
        expected.sort();
        assert_eq!(names, expected);
        assert_eq!(tool_names().len(), 18);
        for def in tool_definitions() {
            assert_eq!(def["inputSchema"]["type"], "object", "{def}");
        }
    }

    #[test]
    fn decode_maps_core_tools_to_expected_actions() {
        assert_eq!(
            decode_tool_call("browser_click", &json!({"ref": "e12"})).unwrap(),
            DecodedCall::Action(Action::Click {
                element: "e12".into()
            })
        );
        assert_eq!(
            decode_tool_call(
                "browser_type",
                &json!({"ref": "@e2", "text": "x", "submit": true})
            )
            .unwrap(),
            DecodedCall::Action(Action::TypeText {
                element: "@e2".into(),
                text: "x".into(),
                enter: true,
            })
        );
        assert_eq!(
            decode_tool_call("browser_type", &json!({"ref": "@e2", "text": "x"})).unwrap(),
            DecodedCall::Action(Action::TypeText {
                element: "@e2".into(),
                text: "x".into(),
                enter: false,
            })
        );
        assert_eq!(
            decode_tool_call("browser_scroll", &json!({"delta_y": -300})).unwrap(),
            DecodedCall::Action(Action::Scroll { delta_y: -300.0 })
        );
        assert_eq!(
            decode_tool_call("browser_wait_for", &json!({"text": "ready"})).unwrap(),
            DecodedCall::Action(Action::WaitFor {
                selector: None,
                state: None,
                text: Some("ready".into()),
                text_gone: None,
                url: None,
                script: None,
                timeout_ms: None,
            })
        );
        assert_eq!(
            decode_tool_call("browser_read", &json!({"selector": ".x"})).unwrap(),
            DecodedCall::Action(Action::Read {
                selector: Some(".x".into())
            })
        );
        assert_eq!(
            decode_tool_call("browser_navigate", &json!({"url": "https://example.com"})).unwrap(),
            DecodedCall::Action(Action::Navigate {
                url: "https://example.com".into()
            })
        );
        assert_eq!(
            decode_tool_call("browser_navigate_back", &json!({})).unwrap(),
            DecodedCall::Action(Action::Back)
        );
        assert_eq!(
            decode_tool_call("browser_fill", &json!({"ref": "@e1", "text": "Ada"})).unwrap(),
            DecodedCall::Action(Action::Fill {
                element: "@e1".into(),
                text: "Ada".into()
            })
        );
        assert_eq!(
            decode_tool_call("browser_select", &json!({"ref": "@e1", "value": "JP"})).unwrap(),
            DecodedCall::Action(Action::Select {
                element: "@e1".into(),
                value: "JP".into()
            })
        );
        assert_eq!(
            decode_tool_call("browser_press", &json!({"key": "Enter"})).unwrap(),
            DecodedCall::Action(Action::Press {
                key: "Enter".into()
            })
        );
        assert_eq!(
            decode_tool_call("browser_eval", &json!({"script": "document.title"})).unwrap(),
            DecodedCall::Action(Action::Eval {
                script: "document.title".into()
            })
        );
        assert_eq!(
            decode_tool_call("browser_snapshot", &json!({})).unwrap(),
            DecodedCall::Snapshot { full: false }
        );
        assert_eq!(
            decode_tool_call("browser_snapshot", &json!({"full": true})).unwrap(),
            DecodedCall::Snapshot { full: true }
        );
        assert_eq!(
            decode_tool_call("browser_take_screenshot", &json!({})).unwrap(),
            DecodedCall::Screenshot { full_page: false }
        );
        assert_eq!(
            decode_tool_call("browser_take_screenshot", &json!({"full_page": true})).unwrap(),
            DecodedCall::Screenshot { full_page: true }
        );
        assert_eq!(
            decode_tool_call("browser_tabs", &json!({"action": "list"})).unwrap(),
            DecodedCall::TabsList
        );
        assert_eq!(
            decode_tool_call("browser_tabs", &json!({"action": "new"})).unwrap(),
            DecodedCall::Action(Action::TabNew { url: None })
        );
        assert_eq!(
            decode_tool_call(
                "browser_tabs",
                &json!({"action": "new", "url": "https://x/"})
            )
            .unwrap(),
            DecodedCall::Action(Action::TabNew {
                url: Some("https://x/".into())
            })
        );
        assert_eq!(
            decode_tool_call("browser_tabs", &json!({"action": "switch", "tab_id": "t2"})).unwrap(),
            DecodedCall::Action(Action::TabSwitch {
                tab_id: "t2".into()
            })
        );
        assert_eq!(
            decode_tool_call("browser_tabs", &json!({"action": "close"})).unwrap(),
            DecodedCall::Action(Action::TabClose { tab_id: None })
        );
        assert_eq!(
            decode_tool_call("browser_tabs", &json!({"action": "close", "tab_id": "t2"})).unwrap(),
            DecodedCall::Action(Action::TabClose {
                tab_id: Some("t2".into())
            })
        );
        let err = decode_tool_call("browser_tabs", &json!({"action": "switch"})).unwrap_err();
        assert!(err.contains("tab_id"), "{err}");
    }

    #[test]
    fn decode_rejects_unknown_fields_and_missing_required_args() {
        let err = decode_tool_call("browser_click", &json!({})).unwrap_err();
        assert!(err.contains("ref"), "{err}");
        let err = decode_tool_call("browser_click", &json!({"ref": ""})).unwrap_err();
        assert!(err.contains("ref"), "{err}");
        let err = decode_tool_call("browser_navigate", &json!({"url": "https://x/", "typo": 1}))
            .unwrap_err();
        assert!(err.contains("typo"), "{err}");
        let err = decode_tool_call("browser_press", &json!({"key": ""})).unwrap_err();
        assert!(err.to_lowercase().contains("press"), "{err}");
        let err = decode_tool_call("browser_click", &json!({"ref": 5})).unwrap_err();
        assert!(err.contains("ref"), "{err}");
        let err = decode_tool_call("browser_read", &json!({"selector": 5})).unwrap_err();
        assert!(err.contains("selector"), "{err}");
    }

    #[test]
    fn decode_wait_for_requires_exactly_one_condition_and_state_with_selector() {
        assert!(decode_tool_call("browser_wait_for", &json!({})).is_err());
        assert!(decode_tool_call(
            "browser_wait_for",
            &json!({"text": "a", "url": "https://x/"})
        )
        .is_err());
        assert!(decode_tool_call(
            "browser_wait_for",
            &json!({"text": "a", "state": "visible"})
        )
        .is_err());
        assert!(decode_tool_call(
            "browser_wait_for",
            &json!({"selector": "#x", "timeout_ms": 0})
        )
        .is_err());
        assert!(decode_tool_call(
            "browser_wait_for",
            &json!({"selector": "#x", "timeout_ms": 60001})
        )
        .is_err());
        assert!(decode_tool_call(
            "browser_wait_for",
            &json!({"selector": "#x", "state": "bogus"})
        )
        .is_err());
        assert!(decode_tool_call(
            "browser_wait_for",
            &json!({"text": "a", "timeout_ms": 5000})
        )
        .is_ok());
        let decoded = decode_tool_call(
            "browser_wait_for",
            &json!({"text": "Loading", "text_gone": true}),
        )
        .unwrap();
        assert_eq!(
            decoded,
            DecodedCall::Action(Action::WaitFor {
                selector: None,
                state: None,
                text: None,
                text_gone: Some("Loading".to_string()),
                url: None,
                script: None,
                timeout_ms: None,
            })
        );
        let decoded = decode_tool_call(
            "browser_wait_for",
            &json!({"text": "Loading", "text_gone": false}),
        )
        .unwrap();
        assert!(matches!(
            decoded,
            DecodedCall::Action(Action::WaitFor {
                text: Some(ref t),
                text_gone: None,
                ..
            }) if t == "Loading"
        ));
    }

    #[test]
    fn decode_read_rejects_ref_selector_and_navigate_rejects_bad_scheme() {
        let err = decode_tool_call("browser_read", &json!({"selector": "@e1"})).unwrap_err();
        assert!(err.contains("CSS"), "{err}");
        let err = decode_tool_call("browser_navigate", &json!({"url": "ftp://x"})).unwrap_err();
        assert!(err.contains("http"), "{err}");
    }

    #[test]
    fn decode_accepts_type_without_submit_and_rejects_look_finish_wait() {
        assert!(matches!(
            decode_tool_call("browser_type", &json!({"ref": "e1", "text": "a"})).unwrap(),
            DecodedCall::Action(Action::TypeText { enter: false, .. })
        ));
        for name in ["browser_look", "browser_finish", "browser_wait"] {
            let err = decode_tool_call(name, &json!({})).unwrap_err();
            assert!(err.to_lowercase().contains("unknown tool"), "{name}: {err}");
        }
    }

    #[test]
    fn decode_cookies_validates_action_fields_and_maps_properties() {
        match decode_tool_call(
            "browser_cookies",
            &json!({
                "action": "set",
                "name": "sid",
                "value": "abc",
                "url": "https://example.com/",
                "http_only": true,
                "same_site": "Lax"
            }),
        )
        .unwrap()
        {
            DecodedCall::Cookies(CookieOp::Set { cookie }) => {
                assert_eq!(cookie["name"], "sid");
                assert_eq!(cookie["value"], "abc");
                assert_eq!(cookie["url"], "https://example.com/");
                assert_eq!(cookie["httpOnly"], true);
                assert_eq!(cookie["sameSite"], "Lax");
            }
            other => panic!("unexpected decode: {other:?}"),
        }
        assert_eq!(
            decode_tool_call("browser_cookies", &json!({"action": "get"})).unwrap(),
            DecodedCall::Cookies(CookieOp::Get)
        );
        assert_eq!(
            decode_tool_call("browser_cookies", &json!({"action": "clear"})).unwrap(),
            DecodedCall::Cookies(CookieOp::Clear)
        );
        assert!(decode_tool_call(
            "browser_cookies",
            &json!({"action": "set", "name": "n", "value": ""})
        )
        .is_ok());
        assert!(
            decode_tool_call("browser_cookies", &json!({"action": "get", "name": "x"})).is_err()
        );
        assert!(
            decode_tool_call("browser_cookies", &json!({"action": "clear", "name": "x"})).is_err()
        );
        assert!(
            decode_tool_call("browser_cookies", &json!({"action": "set", "value": "v"})).is_err()
        );
        assert!(
            decode_tool_call("browser_cookies", &json!({"action": "set", "name": "n"})).is_err()
        );
        assert!(decode_tool_call(
            "browser_cookies",
            &json!({"action": "set", "name": "", "value": "v"})
        )
        .is_err());
        assert!(decode_tool_call(
            "browser_cookies",
            &json!({"action": "set", "name": "n", "value": "v", "same_site": "Bogus"})
        )
        .is_err());
        assert!(decode_tool_call("browser_cookies", &json!({"action": "bogus"})).is_err());
    }

    #[test]
    fn decode_storage_defaults_to_local_and_requires_key_value_for_set() {
        assert_eq!(
            decode_tool_call("browser_storage", &json!({"action": "get"})).unwrap(),
            DecodedCall::Storage(StorageOp::Get {
                kind: "local".into(),
                key: None
            })
        );
        assert_eq!(
            decode_tool_call(
                "browser_storage",
                &json!({"action": "get", "kind": "session", "key": "k"})
            )
            .unwrap(),
            DecodedCall::Storage(StorageOp::Get {
                kind: "session".into(),
                key: Some("k".into())
            })
        );
        assert_eq!(
            decode_tool_call(
                "browser_storage",
                &json!({"action": "set", "key": "k", "value": "v"})
            )
            .unwrap(),
            DecodedCall::Storage(StorageOp::Set {
                kind: "local".into(),
                key: "k".into(),
                value: "v".into()
            })
        );
        assert_eq!(
            decode_tool_call(
                "browser_storage",
                &json!({"action": "clear", "kind": "session"})
            )
            .unwrap(),
            DecodedCall::Storage(StorageOp::Clear {
                kind: "session".into()
            })
        );
        assert!(
            decode_tool_call("browser_storage", &json!({"action": "set", "key": "k"})).is_err()
        );
        assert!(
            decode_tool_call("browser_storage", &json!({"action": "set", "value": "v"})).is_err()
        );
        assert!(decode_tool_call(
            "browser_storage",
            &json!({"action": "set", "key": "", "value": "v"})
        )
        .is_err());
        assert!(decode_tool_call("browser_storage", &json!({"action": "nope"})).is_err());
        assert!(decode_tool_call(
            "browser_storage",
            &json!({"action": "get", "kind": "bogus"})
        )
        .is_err());
        assert!(decode_tool_call("browser_storage", &json!({"action": "get", "typo": 1})).is_err());
    }

    #[test]
    fn decode_storage_state_validates_names_and_actions() {
        for bad in ["../x", "a/b", "a\\b", "..", ".", "", "x?y", "x y"] {
            assert!(
                decode_tool_call(
                    "browser_storage_state",
                    &json!({"action": "save", "name": bad})
                )
                .is_err(),
                "`{bad}` must be rejected"
            );
        }
        let long = "a".repeat(129);
        assert!(decode_tool_call(
            "browser_storage_state",
            &json!({"action": "save", "name": long})
        )
        .is_err());
        for good in ["e2e-auth", "a.b_c-1", "x.json"] {
            assert!(
                decode_tool_call(
                    "browser_storage_state",
                    &json!({"action": "save", "name": good})
                )
                .is_ok(),
                "`{good}` must be accepted"
            );
        }
        assert_eq!(
            decode_tool_call(
                "browser_storage_state",
                &json!({"action": "save", "name": "e2e-auth"})
            )
            .unwrap(),
            DecodedCall::StorageState(StateOp::Save {
                name: "e2e-auth".into()
            })
        );
        assert_eq!(
            decode_tool_call(
                "browser_storage_state",
                &json!({"action": "load", "name": "a"})
            )
            .unwrap(),
            DecodedCall::StorageState(StateOp::Load { name: "a".into() })
        );
        assert_eq!(
            decode_tool_call(
                "browser_storage_state",
                &json!({"action": "show", "name": "a"})
            )
            .unwrap(),
            DecodedCall::StorageState(StateOp::Show { name: "a".into() })
        );
        assert_eq!(
            decode_tool_call("browser_storage_state", &json!({"action": "list"})).unwrap(),
            DecodedCall::StorageState(StateOp::List)
        );
        assert!(decode_tool_call(
            "browser_storage_state",
            &json!({"action": "list", "name": "a"})
        )
        .is_err());
        assert!(decode_tool_call("browser_storage_state", &json!({"action": "save"})).is_err());
        assert!(decode_tool_call(
            "browser_storage_state",
            &json!({"action": "save", "name": "a", "extra": 1})
        )
        .is_err());
        assert!(decode_tool_call("browser_storage_state", &json!({"action": "bogus"})).is_err());

        let dir = std::path::Path::new("/tmp/states");
        assert_eq!(
            state_file_path(dir, "e2e-auth").unwrap(),
            dir.join("e2e-auth.json")
        );
        assert_eq!(state_file_path(dir, "x.json").unwrap(), dir.join("x.json"));
        assert!(state_file_path(dir, "../x").is_err());
    }

    #[test]
    fn decode_auth_actions_and_no_password_field() {
        assert_eq!(
            decode_tool_call("browser_auth", &json!({"action": "list"})).unwrap(),
            DecodedCall::Auth(AuthOp::List)
        );
        assert_eq!(
            decode_tool_call("browser_auth", &json!({"action": "show", "name": "p"})).unwrap(),
            DecodedCall::Auth(AuthOp::Show { name: "p".into() })
        );
        assert_eq!(
            decode_tool_call("browser_auth", &json!({"action": "delete", "name": "p"})).unwrap(),
            DecodedCall::Auth(AuthOp::Delete { name: "p".into() })
        );
        assert_eq!(
            decode_tool_call(
                "browser_auth",
                &json!({"action": "login", "name": "p", "url": "https://x/", "no_navigate": true})
            )
            .unwrap(),
            DecodedCall::Auth(AuthOp::Login {
                name: "p".into(),
                url: Some("https://x/".into()),
                no_navigate: true,
            })
        );
        assert!(decode_tool_call(
            "browser_auth",
            &json!({"action": "login", "name": "p", "password": "secret"})
        )
        .is_err());
        assert!(decode_tool_call("browser_auth", &json!({"action": "show"})).is_err());
        assert!(decode_tool_call("browser_auth", &json!({"action": "delete"})).is_err());
        assert!(decode_tool_call("browser_auth", &json!({"action": "login"})).is_err());
        assert!(decode_tool_call("browser_auth", &json!({"action": "list", "name": "p"})).is_err());
        assert!(decode_tool_call("browser_auth", &json!({"action": "bogus"})).is_err());
    }

    #[test]
    fn state_summary_reports_metadata_without_cookie_values() {
        let state = json!({
            "cookies": [{
                "name": "sid",
                "value": "secret-token",
                "domain": ".example.com",
                "path": "/"
            }],
            "origins": [{
                "origin": "https://example.com",
                "localStorage": [{"name": "token", "value": "hidden-value"}]
            }]
        });
        let text = state_summary(&state).unwrap();
        assert!(text.contains("sid"), "{text}");
        assert!(text.contains(".example.com"), "{text}");
        assert!(text.contains("https://example.com"), "{text}");
        assert!(!text.contains("secret-token"), "{text}");
        assert!(!text.contains("hidden-value"), "{text}");
        assert!(state_summary(&json!([])).is_err());
        assert!(state_summary(&json!({"cookies": "nope"})).is_err());
    }
}
