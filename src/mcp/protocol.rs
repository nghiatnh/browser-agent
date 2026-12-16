//! Minimal JSON-RPC 2.0 framing for the MCP stdio transport.

use serde_json::{json, Value};

pub const LATEST_PROTOCOL_VERSION: &str = "2025-06-18";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];

#[derive(Debug, Clone, PartialEq)]
pub enum IncomingMessage {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    /// A ready-to-send JSON-RPC error response with `id: null`.
    Invalid(Value),
}

pub fn parse_line(line: &str) -> IncomingMessage {
    let value: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(_) => return IncomingMessage::Invalid(error_response(Value::Null, -32700, "Parse error")),
    };
    let Some(object) = value.as_object() else {
        return IncomingMessage::Invalid(error_response(Value::Null, -32600, "Invalid Request"));
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        let id = object.get("id").cloned().unwrap_or(Value::Null);
        return IncomingMessage::Invalid(error_response(id, -32600, "Invalid Request"));
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        let id = object.get("id").cloned().unwrap_or(Value::Null);
        return IncomingMessage::Invalid(error_response(id, -32600, "Invalid Request"));
    };
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    match object.get("id") {
        Some(id) => IncomingMessage::Request {
            id: id.clone(),
            method: method.to_string(),
            params,
        },
        None => IncomingMessage::Notification {
            method: method.to_string(),
            params,
        },
    }
}

pub fn initialize_result(requested_version: Option<&str>) -> Value {
    let version = requested_version
        .filter(|version| SUPPORTED_PROTOCOL_VERSIONS.contains(version))
        .unwrap_or(LATEST_PROTOCOL_VERSION);
    json!({
        "protocolVersion": version,
        "capabilities": {
            "tools": { "listChanged": false }
        },
        "serverInfo": {
            "name": "browser-agent",
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

pub fn ok_response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn initialize_negotiates_supported_version_or_latest() {
        let result = initialize_result(Some("2025-03-26"));
        assert_eq!(result["protocolVersion"], "2025-03-26");
        assert_eq!(result["capabilities"]["tools"]["listChanged"], false);
        assert_eq!(result["serverInfo"]["name"], "browser-agent");

        let result = initialize_result(Some("1999-01-01"));
        assert_eq!(result["protocolVersion"], LATEST_PROTOCOL_VERSION);
        let result = initialize_result(None);
        assert_eq!(result["protocolVersion"], LATEST_PROTOCOL_VERSION);
    }

    #[test]
    fn notifications_are_parsed_without_an_id() {
        let line = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        match parse_line(line) {
            IncomingMessage::Notification { method, .. } => {
                assert_eq!(method, "notifications/initialized")
            }
            _ => panic!("expected notification"),
        }
        let line = r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#;
        match parse_line(line) {
            IncomingMessage::Notification { method, .. } => {
                assert_eq!(method, "notifications/cancelled")
            }
            _ => panic!("expected notification"),
        }
    }

    #[test]
    fn malformed_json_and_bad_shape_are_protocol_errors() {
        match parse_line("{not json") {
            IncomingMessage::Invalid(value) => {
                assert_eq!(value["id"], Value::Null);
                assert_eq!(value["error"]["code"], -32700);
            }
            _ => panic!("expected parse error"),
        }
        match parse_line("[]") {
            IncomingMessage::Invalid(value) => {
                assert_eq!(value["error"]["code"], -32600);
            }
            _ => panic!("expected invalid request"),
        }
        match parse_line(r#"{"jsonrpc":"2.0","id":1}"#) {
            IncomingMessage::Invalid(value) => {
                assert_eq!(value["error"]["code"], -32600);
            }
            _ => panic!("expected invalid request"),
        }
    }

    #[test]
    fn request_parses_id_method_and_params() {
        let line = r#"{"jsonrpc":"2.0","id":7,"method":"ping","params":{"x":1}}"#;
        match parse_line(line) {
            IncomingMessage::Request {
                id,
                method,
                params,
            } => {
                assert_eq!(id, json!(7));
                assert_eq!(method, "ping");
                assert_eq!(params, json!({"x": 1}));
            }
            _ => panic!("expected request"),
        }
    }
}
