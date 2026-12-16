//! DeepSeek agent CLI on top of the `agent-browser` daemon (v2).

pub mod agent;
pub mod config;
pub mod daemon;
pub mod llm;
pub mod mcp;
pub mod observation;
pub mod prompt;

pub mod browser;
pub mod eyes;
#[cfg(test)]
pub mod testutil;
