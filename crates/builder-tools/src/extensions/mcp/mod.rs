//! Model Context Protocol (MCP) JSON-RPC 2.0 client and connection pool
//! supporting stdio, Streamable HTTP (`2025-03-26`), and legacy HTTP+SSE
//! (`2024-11-05`) transports, OAuth/Bearer token refresh, Tools, Resources,
//! Prompts, and client Roots.
//!
//! Discovers optional MCP server configurations from `~/.config/builder/mcp.json`
//! (user-global) and `<workspace>/.builder/mcp.json` (workspace-local, trust-gated;
//! user-global entries take precedence and cannot be shadowed by workspace entries).
//! When no `mcp.json` exists, discovery is a zero-overhead no-op.
//!
//! Security & reliability invariants:
//! - Workspace `.builder/mcp.json` is strictly trust-gated so untrusted
//!   repositories can never spawn stdio servers or connect to remote HTTP/SSE servers.
//! - Child processes run with [`crate::security::env::apply_scrubbed_env`] plus only the
//!   explicit per-server `env` overrides declared in `mcp.json`.
//! - Remote HTTP/SSE headers and OAuth credentials use `builder_config::Secret`
//!   env expansion and are redacted in `Debug` and error messages.
//! - Every JSON-RPC request has a bounded deadline (`timeout_secs`, default 30s).
//! - Tool, resource, and prompt outputs are mechanically redacted via
//!   [`crate::security::redact::redact_secrets`] and bounded in size.
//! - Exposed tool definitions are deterministically sorted (`mcp__<server>__<tool>`)
//!   to preserve prompt KV-cache stability across turns.

mod client;
mod config;
mod http_transport;
mod manager;
mod oauth;
#[cfg(test)]
mod remote_tests;
mod schema;
#[cfg(test)]
mod tests;
mod transport;

pub use client::{McpClient, workspace_roots};
pub use config::{
    DEFAULT_TIMEOUT_SECS, MAX_TIMEOUT_SECS, MCP_FALLBACK_PROTOCOL_VERSION, MCP_PROTOCOL_VERSION,
    McpConfig, McpOAuthConfig, McpServerConfig, McpTransportKind, is_mcp_tool_name,
    parse_namespaced_tool, validate_server_name,
};
pub use manager::McpManager;
pub use schema::{
    McpCallOutput, McpPrompt, McpPromptArgument, McpPromptMessage, McpPromptResult, McpResource,
    McpResourceContent, McpRoot, McpServerCapabilities, McpServerInfo, McpServerStatus,
    McpToolList, McpToolSpec, ToolDefinition,
};
