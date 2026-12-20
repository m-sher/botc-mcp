//! Multi-agent TUI harness: shared engine + headless CLI-agent sessions + monitor UI.
//!
//! Architecture:
//! - The TUI owns a [`crate::mcp_server::SharedStore`] (one game).
//! - A Unix-socket RPC server exposes the same tools as the MCP stdio server.
//! - Each seat uses a token-bound `botc-agent-mcp` process. Grok and Claude Code
//!   use its stdio interface. Chat backends run their tool loop inside the proxy.
//! - The TUI polls host/public state and tails agent stdout for monitoring.

pub mod action_log;
pub mod agents;
pub mod balance;
pub mod benchmark;
pub mod debug_log;
pub mod nemotron;
pub mod ollama;
pub mod openrouter;
mod pacing;
pub mod prompts;
pub mod proxy_acl;
pub mod results_log;
pub mod scheduler;
pub mod socket;
pub mod strategy;
pub(super) mod trajectory;
pub mod tui;
pub mod wake;

pub use agents::{AgentConfig, AgentRole, Backend, HarnessConfig};
pub use tui::run_tui;
