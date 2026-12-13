//! High-speed realtime browser agent CLI.
//!
//! Library surface so the loop can be tested without the binary: the binary is
//! a thin wrapper in `main.rs` that prints only the final answer on stdout.

pub mod agent;
pub mod browser;
pub mod config;
pub mod llm;
pub mod vision;

pub use agent::run;
