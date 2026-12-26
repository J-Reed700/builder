//! Model Context Protocol (MCP) stdio JSON-RPC 2.0 client and connection pool.
//!
//! Discovers optional MCP server configurations from `~/.config/builder/mcp.json`
//! (user-global) and `<workspace>/.builder/mcp.json` (workspace-local, overriding
//! user-global entries by server name). When no `mcp.json` exists, discovery is a
//! zero-overhead no-op.
//!
//! Security & reliability invariants:
//! - Child processes run with [`crate::security::env::apply_scrubbed_env`] plus only the
//!   explicit per-server `env` overrides declared in `mcp.json`.
//! - Every JSON-RPC request has a bounded deadline (`timeout_secs`, default 30s).
//! - Tool outputs are mechanically redacted via [`crate::security::redact::redact_secrets`]
//!   and bounded in size, spilling oversized outputs (> 12 KiB) to
//!   `<workspace>/.builder/tool-outputs/mcp-<id>.log` so the model can inspect
//!   slices via `read_file` without blowing context.
//! - On Unix, each server runs in its own process group owned by `ProcessGroup`,
//!   guaranteeing clean teardown on shutdown, timeout, or drop.
//! - Exposed tool definitions are deterministically sorted (`mcp__<server>__<tool>`)
//!   to preserve prompt KV-cache stability across turns.

mod client;
mod config;
mod manager;
mod schema;
#[cfg(test)]
mod tests;
mod transport;

pub use client::McpClient;
pub use config::{
    DEFAULT_TIMEOUT_SECS, MAX_TIMEOUT_SECS, MCP_PROTOCOL_VERSION, McpConfig, McpServerConfig,
    is_mcp_tool_name, parse_namespaced_tool, validate_server_name,
};
pub use manager::McpManager;
pub use schema::{
    McpCallOutput, McpServerInfo, McpServerStatus, McpToolList, McpToolSpec, ToolDefinition,
};
