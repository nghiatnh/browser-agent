//! Lazy browser session that owns the browser driver for MCP tool calls.

use serde_json::Value;
use std::path::PathBuf;

use crate::config::McpConfig;
use crate::mcp::tools::{ToolExecutor, ToolOutcome};

pub struct McpSession {
    pub(crate) cfg: McpConfig,
    pub(crate) socket_dir: PathBuf,
}

impl McpSession {
    pub fn new(cfg: McpConfig, socket_dir: PathBuf) -> Self {
        Self { cfg, socket_dir }
    }
}

#[async_trait::async_trait]
impl ToolExecutor for McpSession {
    async fn call_tool(&mut self, name: &str, _args: Value) -> ToolOutcome {
        ToolOutcome::error(format!("tool {name} is not implemented yet"))
    }
}
