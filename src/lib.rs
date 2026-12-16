//! DeepSeek agent CLI on top of the `agent-browser` daemon (v2).

pub mod agent;
pub mod config;
pub mod daemon;
pub mod llm;
pub mod mcp;
pub mod observation;
pub mod prompt;

#[cfg(test)]
pub mod testutil;
pub mod eyes;
pub mod browser;
