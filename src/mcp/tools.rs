//! MCP tool result types, tool schemas, and argument decoding.

use serde_json::{json, Value};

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

const REF_PROP: &str =
    "Element ref from browser_snapshot, e.g. @e12 (e12 is also accepted).";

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
}
