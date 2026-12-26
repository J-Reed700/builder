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

use crate::{
    security::env,
    security::redact,
    workspace::{SPILL_THRESHOLD_BYTES, maybe_spill},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use builder_config::{Gated, trust::MCP_FILE};
use builder_core::text::{ELLIPSIS, clip_marked, excerpt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    io::Read as _,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
    sync::Mutex,
};

/// OpenAI/Builder function-tool definition JSON value:
/// `{"type": "function", "function": {"name": ..., "description": ..., "parameters": ...}}`.
pub type ToolDefinition = Value;

/// Default MCP JSON-RPC protocol version advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
/// Default per-request deadline in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Maximum allowed per-request deadline in seconds.
pub const MAX_TIMEOUT_SECS: u64 = 300;
/// Maximum `mcp.json` file size (1 MiB).
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
/// Maximum single JSON-RPC frame size accepted from a server (4 MiB).
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Maximum header block size when tolerating `Content-Length` framing (8 KiB).
const MAX_HEADER_BYTES: usize = 8 * 1024;
/// Maximum interleaved notifications/requests before a response is required.
const MAX_INTERLEAVED_MESSAGES: usize = 256;
/// Maximum `tools/list` pages followed per server.
const MAX_TOOL_LIST_PAGES: usize = 16;
/// Maximum tools accepted from a single MCP server.
const MAX_TOOLS_PER_SERVER: usize = 512;
/// Maximum serialized `inputSchema` bytes for one tool. Larger schemas are
/// dropped with a warning rather than flooding the prompt or tripping provider
/// request limits.
const MAX_TOOL_SCHEMA_BYTES: usize = 16 * 1024;
/// Maximum total serialized `inputSchema` bytes accepted from one server. Tools
/// are admitted in name order until this budget is spent.
const MAX_SERVER_SCHEMA_BYTES: usize = 128 * 1024;
/// Most per-tool drop warnings kept per server; the rest are summarized.
const MAX_TOOL_WARNINGS: usize = 8;
/// Maximum tool description bytes exposed to the model.
const MAX_TOOL_DESCRIPTION_BYTES: usize = 2048;
/// Graceful wait before force-killing on explicit shutdown.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(250);

fn default_enabled() -> bool {
    true
}

/// Configuration for a single stdio MCP server entry in `mcp.json`.
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct McpServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

impl fmt::Debug for McpServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_env: BTreeMap<&str, &str> = self
            .env
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();
        f.debug_struct("McpServerConfig")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &redacted_env)
            .field("timeout_secs", &self.timeout_secs)
            .field("enabled", &self.enabled)
            .finish()
    }
}

impl McpServerConfig {
    /// Effective clamped request timeout for this server.
    pub fn timeout(&self) -> Duration {
        let secs = self
            .timeout_secs
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);
        Duration::from_secs(secs)
    }
}

/// Merged MCP configuration loaded from user-global and workspace `mcp.json`.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct McpConfig {
    #[serde(rename = "mcpServers", alias = "mcp_servers")]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
}

impl McpConfig {
    /// Parse and validate an `mcp.json` document from a JSON string.
    pub fn from_json(raw: &str) -> Result<Self> {
        let config: Self = serde_json::from_str(raw).context("Invalid MCP JSON configuration")?;
        config.validate()?;
        Ok(config)
    }

    /// Validate all server names and invocations.
    pub fn validate(&self) -> Result<()> {
        for (name, server) in &self.mcp_servers {
            validate_server_name(name)?;
            ensure!(
                !server.command.trim().is_empty() && server.command.len() <= 1024,
                "MCP server '{name}' command must be non-empty and at most 1024 bytes"
            );
            ensure!(
                server.args.len() <= 64 && server.args.iter().all(|a| a.len() <= 4096),
                "MCP server '{name}' arguments exceed bounds"
            );
        }
        Ok(())
    }

    /// Merge `override_cfg` into `self` (entries in `override_cfg` win by server name).
    pub fn merge(&mut self, override_cfg: Self) {
        for (name, server) in override_cfg.mcp_servers {
            self.mcp_servers.insert(name, server);
        }
    }

    /// Load and merge MCP configs from the optional `user_config_dir`
    /// (`<dir>/mcp.json`) and the workspace's `.builder/mcp.json` as the trust
    /// gate read it: `workspace` is [`builder_config::Gate::honored`] for
    /// [`MCP_FILE`], which is nothing for an untrusted workspace. A workspace
    /// file that was refused (a link, too large) is an error.
    ///
    /// Missing files are ignored cleanly. Workspace entries override user-global
    /// entries with the same server name.
    pub fn load(user_config_dir: Option<&Path>, workspace: &Gated) -> Result<Self> {
        let mut combined = Self::default();

        if let Some(user_dir) = user_config_dir {
            let user_path = user_dir.join("mcp.json");
            if let Some(cfg) = read_config_file_if_present(user_dir, &user_path)? {
                combined.merge(cfg);
            }
        }

        if let Some(raw) = workspace.text(format_args!("MCP config {MCP_FILE}"))? {
            let cfg = Self::from_json(raw)
                .with_context(|| format!("Failed to parse MCP config {MCP_FILE}"))?;
            combined.merge(cfg);
        }

        combined.validate()?;
        Ok(combined)
    }

    /// Iterate over all enabled server entries in deterministic name order.
    pub fn enabled_servers(&self) -> impl Iterator<Item = (&str, &McpServerConfig)> {
        self.mcp_servers
            .iter()
            .filter(|(_, cfg)| cfg.enabled)
            .map(|(name, cfg)| (name.as_str(), cfg))
    }

    /// Returns true if no enabled MCP servers are configured.
    pub fn is_empty(&self) -> bool {
        self.enabled_servers().next().is_none()
    }
}

/// Validate a server name for safe `mcp__<server>__<tool>` namespacing.
pub fn validate_server_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && name.len() <= 64,
        "MCP server name '{name}' must be 1..=64 characters"
    );
    ensure!(
        !name.contains("__"),
        "MCP server name '{name}' cannot contain '__' (reserved namespace separator)"
    );
    ensure!(
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
        "MCP server name '{name}' may only contain ASCII letters, digits, '-' or '_'"
    );
    Ok(())
}

/// Parse an OpenAI/Builder namespaced MCP tool name (`mcp__<server>__<tool>`)
/// into `(server_name, raw_tool_name)`.
pub fn parse_namespaced_tool(namespaced: &str) -> Option<(&str, &str)> {
    let rest = namespaced.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server, tool))
}

/// Returns true if `name` is a valid `mcp__<server>__<tool>` namespaced tool name.
pub fn is_mcp_tool_name(name: &str) -> bool {
    parse_namespaced_tool(name).is_some()
}

/// Server metadata returned by an MCP `initialize` handshake.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerInfo {
    pub name: String,
    pub version: Option<String>,
    pub protocol_version: Option<String>,
}

/// Specification of a single tool exposed by an MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpToolSpec {
    pub server: String,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

impl McpToolSpec {
    /// Namespaced tool identifier exposed to the LLM (`mcp__<server>__<tool>`).
    pub fn namespaced_name(&self) -> String {
        format!("mcp__{}__{}", self.server, self.name)
    }

    /// Convert to an OpenAI/Builder function-tool definition JSON object.
    pub fn to_tool_definition(&self) -> ToolDefinition {
        let description = if self.description.trim().is_empty() {
            format!("[MCP:{}] Tool '{}'", self.server, self.name)
        } else {
            format!("[MCP:{}] {}", self.server, self.description.trim())
        };
        json!({
            "type": "function",
            "function": {
                "name": self.namespaced_name(),
                "description": clip_marked(&description, MAX_TOOL_DESCRIPTION_BYTES, ELLIPSIS),
                "parameters": normalize_input_schema(&self.input_schema),
            }
        })
    }
}

/// Tools accepted from one server's `tools/list`, plus why any were dropped.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct McpToolList {
    pub tools: Vec<McpToolSpec>,
    /// Human-readable reasons tools were dropped (invalid or duplicate name,
    /// oversized schema), bounded in count.
    pub warnings: Vec<String>,
}

/// Returns true if `name` is a valid provider function name,
/// `^[A-Za-z0-9_-]{1,64}$`.
fn is_valid_function_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

/// Output returned by an MCP `tools/call` invocation after secret redaction and bounding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCallOutput {
    pub text: String,
    pub is_error: bool,
    pub spilled_path: Option<String>,
}

/// Diagnostic snapshot of a single configured MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpServerStatus {
    pub name: String,
    pub command: String,
    pub enabled: bool,
    pub connected: bool,
    pub timeout_secs: u64,
    pub tool_count: usize,
    pub server_info: Option<McpServerInfo>,
    pub last_error: Option<String>,
    /// Tools dropped from the last `tools/list` and why (see [`McpToolList`]).
    pub warnings: Vec<String>,
}

/// Live stdio JSON-RPC 2.0 client for a single MCP server process.
pub struct McpClient {
    server_name: String,
    child: Child,
    #[cfg(unix)]
    group: crate::workspace::ProcessGroup,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    timeout: Duration,
    workspace_root: PathBuf,
    server_info: Option<McpServerInfo>,
}

impl McpClient {
    /// Spawn the configured MCP server subprocess and complete the
    /// `initialize` -> `notifications/initialized` handshake.
    pub async fn connect(
        server_name: &str,
        config: &McpServerConfig,
        workspace_root: &Path,
    ) -> Result<Self> {
        validate_server_name(server_name)?;
        ensure!(
            !config.command.trim().is_empty(),
            "MCP server '{server_name}' has an empty command"
        );

        let mut command = tokio::process::Command::new(&config.command);
        // Scrub host environment first so unrelated credentials never leak, then
        // apply only the explicit per-server overrides from mcp.json.
        env::apply_scrubbed_env(&mut command);
        command.envs(&config.env);
        command
            .args(&config.args)
            .current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);

        let mut child = command.spawn().with_context(|| {
            format!(
                "Failed to spawn MCP server '{}' (command '{}')",
                server_name, config.command
            )
        })?;
        #[cfg(unix)]
        let group = crate::workspace::ProcessGroup::new(
            child
                .id()
                .with_context(|| format!("Missing PID for MCP server '{server_name}'"))?,
        );
        let stdin = child
            .stdin
            .take()
            .with_context(|| format!("Missing stdin for MCP server '{server_name}'"))?;
        let stdout = child
            .stdout
            .take()
            .with_context(|| format!("Missing stdout for MCP server '{server_name}'"))?;

        let mut client = Self {
            server_name: server_name.to_owned(),
            child,
            #[cfg(unix)]
            group,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
            timeout: config.timeout(),
            workspace_root: workspace_root.to_path_buf(),
            server_info: None,
        };

        client.handshake().await?;
        Ok(client)
    }

    async fn handshake(&mut self) -> Result<()> {
        let init_params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "builder",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let result = self
            .request("initialize", init_params)
            .await
            .with_context(|| format!("MCP server '{}' failed initialize", self.server_name))?;

        let info = McpServerInfo {
            name: result
                .pointer("/serverInfo/name")
                .and_then(Value::as_str)
                .unwrap_or(&self.server_name)
                .to_owned(),
            version: result
                .pointer("/serverInfo/version")
                .and_then(Value::as_str)
                .map(str::to_owned),
            protocol_version: result
                .get("protocolVersion")
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        self.server_info = Some(info);

        // Complete the MCP handshake with notifications/initialized.
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        });
        tokio::time::timeout(self.timeout, write_json_line(&mut self.stdin, &notif))
            .await
            .with_context(|| {
                format!(
                    "MCP server '{}' timed out sending notifications/initialized",
                    self.server_name
                )
            })??;
        Ok(())
    }

    /// Child process OS identifier, if still known.
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Returns true if the child server process has not exited yet.
    pub fn is_alive(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) => {
                #[cfg(unix)]
                self.group.release();
                false
            }
            Err(_) => false,
        }
    }

    /// Server metadata reported during `initialize`.
    pub fn server_info(&self) -> Option<&McpServerInfo> {
        self.server_info.as_ref()
    }

    /// List tools exposed by this server (following optional `nextCursor` pagination).
    ///
    /// A tool is dropped, with a warning, when its provider-facing function name
    /// (`mcp__<server>__<tool>`) is not `^[A-Za-z0-9_-]{1,64}$`, repeats another
    /// tool's name, or carries an `inputSchema` over [`MAX_TOOL_SCHEMA_BYTES`]
    /// or beyond the server's [`MAX_SERVER_SCHEMA_BYTES`] budget. Which of
    /// several same-named tools survives, and which tools fit the budget, does
    /// not depend on the order the server listed them (see [`resolve_listing`]).
    pub async fn list_tools(&mut self) -> Result<McpToolList> {
        let mut specs: Vec<McpToolSpec> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        let mut cursor: Option<String> = None;

        for _ in 0..MAX_TOOL_LIST_PAGES {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let result = self.request("tools/list", params).await?;
            let tools = result
                .get("tools")
                .and_then(Value::as_array)
                .with_context(|| {
                    format!(
                        "MCP server '{}' returned invalid tools/list result (missing 'tools' array)",
                        self.server_name
                    )
                })?;

            for entry in tools {
                if specs.len() >= MAX_TOOLS_PER_SERVER {
                    break;
                }
                let Some(name) = entry.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if name.trim().is_empty() {
                    continue;
                }
                let raw_desc = entry
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let safe_desc = clip_marked(
                    &redact::redact_secrets(raw_desc),
                    MAX_TOOL_DESCRIPTION_BYTES,
                    ELLIPSIS,
                )
                .into_owned();
                let schema = entry
                    .get("inputSchema")
                    .or_else(|| entry.get("input_schema"))
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));

                let spec = McpToolSpec {
                    server: self.server_name.clone(),
                    name: name.to_owned(),
                    description: safe_desc,
                    input_schema: normalize_input_schema(&schema),
                };
                match check_tool_spec(&spec) {
                    Ok(()) => specs.push(spec),
                    Err(reason) => warnings.push(format!(
                        "dropped tool {:?}: {reason}",
                        clip_marked(name, 64, ELLIPSIS)
                    )),
                }
            }

            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_owned);
            if cursor.is_none() || specs.len() >= MAX_TOOLS_PER_SERVER {
                break;
            }
        }

        resolve_listing(&mut specs, &mut warnings);
        if warnings.len() > MAX_TOOL_WARNINGS {
            let more = warnings.len() - MAX_TOOL_WARNINGS;
            warnings.truncate(MAX_TOOL_WARNINGS);
            warnings.push(format!("... and {more} more dropped tools"));
        }
        Ok(McpToolList {
            tools: specs,
            warnings,
        })
    }

    /// Invoke a tool on this server with JSON arguments, applying secret
    /// redaction and spill-to-disk output bounding.
    pub async fn call_tool(&mut self, tool_name: &str, arguments: Value) -> Result<McpCallOutput> {
        self.call_tool_tracked(tool_name, arguments)
            .await
            .map_err(|(err, _)| err)
    }

    /// Invoke a tool and also report whether the request was already dispatched
    /// to the server's stdin (`true`) or failed before delivery on a dead pipe
    /// (`false`, safe to respawn and send once).
    async fn call_tool_tracked(
        &mut self,
        tool_name: &str,
        arguments: Value,
    ) -> std::result::Result<McpCallOutput, (anyhow::Error, bool)> {
        if tool_name.trim().is_empty() {
            return Err((anyhow!("MCP tool name cannot be empty"), false));
        }
        let args = match arguments {
            Value::Null => json!({}),
            Value::Object(_) => arguments,
            other => {
                return Err((
                    anyhow!(
                        "MCP tool '{}' expects JSON object arguments, got {}",
                        tool_name,
                        json_type_name(&other)
                    ),
                    false,
                ));
            }
        };

        let result = self
            .request_tracked(
                "tools/call",
                json!({
                    "name": tool_name,
                    "arguments": args,
                }),
            )
            .await?;

        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // Redacted once, here; every bounding path below works on this text.
        let redacted = redact::redact_secrets(&extract_call_content(&result)).into_owned();
        // Oversized output spills to `.builder/tool-outputs/`; if the spill cannot
        // be written the model still gets a bounded inline head and tail.
        let prefix = format!("mcp-{}-{}", self.server_name, tool_name);
        let (bounded_text, spilled_path) = match maybe_spill(
            &self.workspace_root,
            &prefix,
            &redacted,
            SPILL_THRESHOLD_BYTES,
            SPILL_THRESHOLD_BYTES,
        ) {
            Ok(Some(spilled)) => (spilled.excerpt, Some(spilled.relative_path)),
            Ok(None) => (redacted, None),
            Err(_) => (
                excerpt(
                    &redacted,
                    SPILL_THRESHOLD_BYTES,
                    "\n[... middle truncated ...]\n",
                )
                .into_owned(),
                None,
            ),
        };

        Ok(McpCallOutput {
            text: bounded_text,
            is_error,
            spilled_path,
        })
    }

    /// Send a JSON-RPC 2.0 request and wait for the matching response within `self.timeout`.
    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.request_tracked(method, params)
            .await
            .map_err(|(err, _)| err)
    }

    /// Send a JSON-RPC 2.0 request, returning `Err((error, dispatched))` where
    /// `dispatched` is `false` only when the connection was already closed
    /// before the request could be written (`BrokenPipe` on stdin).
    async fn request_tracked(
        &mut self,
        method: &str,
        params: Value,
    ) -> std::result::Result<Value, (anyhow::Error, bool)> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let server_name = self.server_name.clone();
        let timeout = self.timeout;
        let work = async {
            if let Err(err) = write_json_line(&mut self.stdin, &payload).await {
                let is_broken_pipe = err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe);
                return Err((err, !is_broken_pipe));
            }
            for _ in 0..MAX_INTERLEAVED_MESSAGES {
                let message = read_json_frame(&mut self.stdout)
                    .await
                    .map_err(|err| (err, true))?;
                if message.get("method").is_none() && message.get("id") == Some(&json!(id)) {
                    if let Some(error) = message.get("error").filter(|v| !v.is_null()) {
                        let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32000);
                        let msg = error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown MCP error");
                        let safe_msg = redact::redact_secrets(msg);
                        return Err((
                            anyhow!(
                                "MCP server '{server_name}' error on '{method}' (code {code}): {safe_msg}"
                            ),
                            true,
                        ));
                    }
                    return Ok(message.get("result").cloned().unwrap_or(Value::Null));
                }

                // Respond politely to server-initiated requests (e.g. ping) so
                // servers do not stall waiting for our reply.
                if let Some(req_method) = message.get("method").and_then(Value::as_str)
                    && let Some(req_id) = message.get("id")
                {
                    let reply = if req_method == "ping" {
                        json!({"jsonrpc": "2.0", "id": req_id, "result": {}})
                    } else {
                        json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": {
                                "code": -32601,
                                "message": "Client does not handle server-initiated requests"
                            }
                        })
                    };
                    write_json_line(&mut self.stdin, &reply)
                        .await
                        .map_err(|err| (err, true))?;
                }
            }
            Err((
                anyhow!(
                    "MCP server '{server_name}' exceeded {MAX_INTERLEAVED_MESSAGES} messages without replying to '{method}'"
                ),
                true,
            ))
        };

        match tokio::time::timeout(timeout, work).await {
            Ok(result) => result,
            Err(_) => Err((
                anyhow!(
                    "MCP server '{}' timed out after {}s on '{}'",
                    self.server_name,
                    timeout.as_secs(),
                    method
                ),
                true,
            )),
        }
    }

    /// Gracefully close stdin and wait briefly before forcing process-group teardown.
    pub async fn shutdown(mut self) {
        let _ = self.stdin.shutdown().await;
        drop(self.stdin);
        let reaped = matches!(
            tokio::time::timeout(SHUTDOWN_GRACE, self.child.wait()).await,
            Ok(Ok(_))
        );
        if reaped {
            #[cfg(unix)]
            self.group.release();
        } else {
            let _ = self.child.start_kill();
            #[cfg(unix)]
            self.group.kill_now();
            if matches!(
                tokio::time::timeout(SHUTDOWN_GRACE, self.child.wait()).await,
                Ok(Ok(_))
            ) {
                #[cfg(unix)]
                self.group.release();
            }
        }
    }
}

type ClientSlot = Arc<Mutex<Option<McpClient>>>;

/// Lazy connection pool and namespaced tool dispatcher across configured MCP servers.
pub struct McpManager {
    workspace_root: PathBuf,
    config: McpConfig,
    slots: Mutex<HashMap<String, ClientSlot>>,
    tool_cache: Mutex<BTreeMap<String, Vec<McpToolSpec>>>,
    info_cache: Mutex<HashMap<String, McpServerInfo>>,
    last_errors: Mutex<HashMap<String, String>>,
    tool_warnings: Mutex<HashMap<String, Vec<String>>>,
}

impl McpManager {
    /// Construct a manager for `workspace_root` with an explicit [`McpConfig`].
    pub fn new(workspace_root: PathBuf, config: McpConfig) -> Self {
        Self {
            workspace_root,
            config,
            slots: Mutex::new(HashMap::new()),
            tool_cache: Mutex::new(BTreeMap::new()),
            info_cache: Mutex::new(HashMap::new()),
            last_errors: Mutex::new(HashMap::new()),
            tool_warnings: Mutex::new(HashMap::new()),
        }
    }

    /// Discover MCP servers from explicit `user_config_dir` plus the
    /// workspace's own `.builder/mcp.json` as `workspace_mcp` (what the trust
    /// gate honored, so nothing for an untrusted workspace). `workspace_root`
    /// is the servers' working directory either way.
    pub fn from_paths(
        user_config_dir: Option<&Path>,
        workspace_root: &Path,
        workspace_mcp: &Gated,
    ) -> Result<Self> {
        let config = McpConfig::load(user_config_dir, workspace_mcp)?;
        Ok(Self::new(workspace_root.to_path_buf(), config))
    }

    /// Access the merged [`McpConfig`].
    pub fn config(&self) -> &McpConfig {
        &self.config
    }

    /// Returns true when no enabled MCP servers are configured.
    pub fn is_empty(&self) -> bool {
        self.config.is_empty()
    }

    async fn get_or_create_slot(&self, server_name: &str) -> ClientSlot {
        let mut map = self.slots.lock().await;
        Arc::clone(
            map.entry(server_name.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(None))),
        )
    }

    fn server_config(&self, server_name: &str) -> Result<&McpServerConfig> {
        let cfg = self
            .config
            .mcp_servers
            .get(server_name)
            .with_context(|| format!("Unknown MCP server '{server_name}'"))?;
        ensure!(cfg.enabled, "MCP server '{server_name}' is disabled");
        Ok(cfg)
    }

    /// List tools for one configured server (lazily connecting it if needed).
    pub async fn list_tools(&self, server_name: &str) -> Result<Vec<McpToolSpec>> {
        let cfg = self.server_config(server_name)?.clone();
        let slot = self.get_or_create_slot(server_name).await;
        let mut guard = slot.lock().await;

        let existing = guard.take().and_then(|mut c| c.is_alive().then_some(c));
        let (mut client, listing) = match existing {
            Some(mut warm) => match warm.list_tools().await {
                Ok(listing) => (warm, listing),
                Err(_) => {
                    drop(warm);
                    let mut fresh =
                        McpClient::connect(server_name, &cfg, &self.workspace_root).await?;
                    let listing = fresh.list_tools().await?;
                    (fresh, listing)
                }
            },
            None => {
                let mut fresh = McpClient::connect(server_name, &cfg, &self.workspace_root).await?;
                let listing = fresh.list_tools().await?;
                (fresh, listing)
            }
        };

        if let Some(info) = client.server_info().cloned() {
            self.info_cache
                .lock()
                .await
                .insert(server_name.to_owned(), info);
        }
        // Keep client alive only if it is still healthy.
        if client.is_alive() {
            *guard = Some(client);
        }
        drop(guard);

        let McpToolList { tools, warnings } = listing;
        self.tool_warnings
            .lock()
            .await
            .insert(server_name.to_owned(), warnings);
        self.tool_cache
            .lock()
            .await
            .insert(server_name.to_owned(), tools.clone());
        self.last_errors.lock().await.remove(server_name);
        Ok(tools)
    }

    /// Discover tools across all enabled servers. Failures on individual servers
    /// are captured in the returned error list without blocking healthy servers.
    pub async fn discover_all_tools(&self) -> (Vec<McpToolSpec>, Vec<(String, String)>) {
        let mut all_tools = Vec::new();
        let mut errors = Vec::new();
        let server_names: Vec<String> = self
            .config
            .enabled_servers()
            .map(|(name, _)| name.to_owned())
            .collect();

        for name in server_names {
            match self.list_tools(&name).await {
                Ok(tools) => all_tools.extend(tools),
                Err(err) => {
                    let msg = format!("{err:#}");
                    self.last_errors
                        .lock()
                        .await
                        .insert(name.clone(), msg.clone());
                    errors.push((name, msg));
                }
            }
        }
        all_tools.sort_by(|a, b| a.server.cmp(&b.server).then_with(|| a.name.cmp(&b.name)));
        (all_tools, errors)
    }

    /// Return OpenAI/Builder [`ToolDefinition`] schemas for all enabled servers.
    ///
    /// Lazily connects any enabled server not yet in the tool cache and returns
    /// definitions in deterministic sorted order for KV-cache stability.
    pub async fn tool_definitions(&self) -> Vec<ToolDefinition> {
        let enabled: Vec<String> = self
            .config
            .enabled_servers()
            .map(|(name, _)| name.to_owned())
            .collect();

        let mut specs = Vec::new();
        for name in enabled {
            let cached = self.tool_cache.lock().await.get(&name).cloned();
            let server_specs = match cached {
                Some(list) => list,
                None => match self.list_tools(&name).await {
                    Ok(list) => list,
                    Err(err) => {
                        self.last_errors
                            .lock()
                            .await
                            .insert(name.clone(), format!("{err:#}"));
                        continue;
                    }
                },
            };
            specs.extend(server_specs);
        }

        specs.sort_by(|a, b| a.server.cmp(&b.server).then_with(|| a.name.cmp(&b.name)));
        specs.iter().map(McpToolSpec::to_tool_definition).collect()
    }

    /// Call a tool on a named MCP server, lazily connecting or transparently
    /// restarting once if an idle warm process exited before the request.
    pub async fn call_tool(
        &self,
        server_name: &str,
        tool_name: &str,
        arguments: Value,
    ) -> Result<McpCallOutput> {
        let cfg = self.server_config(server_name)?.clone();
        let slot = self.get_or_create_slot(server_name).await;
        let mut guard = slot.lock().await;

        let existing = guard.take().and_then(|mut c| c.is_alive().then_some(c));
        let (mut client, output) = match existing {
            Some(mut warm) => match warm.call_tool_tracked(tool_name, arguments.clone()).await {
                Ok(out) => (warm, out),
                Err((first_err, dispatched)) => {
                    // Never automatically retry a `tools/call` after the request
                    // was written to stdin: the server may have already performed
                    // non-idempotent side effects before crashing or timing out.
                    // Only respawn when the idle connection was already dead before
                    // the request could be written (`!dispatched && !warm.is_alive()`).
                    let dead_before_write = !dispatched && !warm.is_alive();
                    drop(warm);
                    if dead_before_write {
                        let mut fresh =
                            McpClient::connect(server_name, &cfg, &self.workspace_root).await?;
                        let out = fresh.call_tool(tool_name, arguments).await?;
                        (fresh, out)
                    } else {
                        self.last_errors
                            .lock()
                            .await
                            .insert(server_name.to_owned(), format!("{first_err:#}"));
                        return Err(first_err);
                    }
                }
            },
            None => {
                let mut fresh = McpClient::connect(server_name, &cfg, &self.workspace_root).await?;
                let out = fresh.call_tool(tool_name, arguments).await?;
                (fresh, out)
            }
        };

        if let Some(info) = client.server_info().cloned() {
            self.info_cache
                .lock()
                .await
                .insert(server_name.to_owned(), info);
        }
        if client.is_alive() {
            *guard = Some(client);
        }
        drop(guard);

        self.last_errors.lock().await.remove(server_name);
        Ok(output)
    }

    /// Dispatch a namespaced `mcp__<server>__<tool>` invocation and return its
    /// redacted, bounded text output. Returns `Err` if the MCP server reports
    /// `isError: true` or transport/protocol errors occur.
    pub async fn call_namespaced_tool(
        &self,
        namespaced_name: &str,
        arguments: Value,
    ) -> Result<String> {
        let (server, tool) = parse_namespaced_tool(namespaced_name).with_context(|| {
            format!("Invalid MCP tool name '{namespaced_name}'; expected 'mcp__<server>__<tool>'")
        })?;
        let output = self.call_tool(server, tool, arguments).await?;
        if output.is_error {
            bail!(
                "MCP tool '{}' returned an error: {}",
                namespaced_name,
                output.text
            );
        }
        Ok(output.text)
    }

    /// Return diagnostic status for every configured MCP server (enabled or disabled).
    pub async fn server_statuses(&self) -> Vec<McpServerStatus> {
        let mut statuses = Vec::with_capacity(self.config.mcp_servers.len());
        let slots_snapshot: HashMap<String, ClientSlot> = self.slots.lock().await.clone();
        let tool_cache = self.tool_cache.lock().await.clone();
        let info_cache = self.info_cache.lock().await.clone();
        let last_errors = self.last_errors.lock().await.clone();
        let tool_warnings = self.tool_warnings.lock().await.clone();

        for (name, cfg) in &self.config.mcp_servers {
            let connected = if let Some(slot) = slots_snapshot.get(name) {
                if let Ok(mut guard) = slot.try_lock() {
                    guard.as_mut().is_some_and(McpClient::is_alive)
                } else {
                    // Currently locked inside an active request => connected.
                    true
                }
            } else {
                false
            };
            statuses.push(McpServerStatus {
                name: name.clone(),
                command: cfg.command.clone(),
                enabled: cfg.enabled,
                connected,
                timeout_secs: cfg.timeout().as_secs(),
                tool_count: tool_cache.get(name).map_or(0, Vec::len),
                server_info: info_cache.get(name).cloned(),
                last_error: last_errors.get(name).cloned(),
                warnings: tool_warnings.get(name).cloned().unwrap_or_default(),
            });
        }
        statuses
    }

    /// Shut down one server connection (if currently running).
    pub async fn shutdown_server(&self, server_name: &str) {
        let slot = self.slots.lock().await.remove(server_name);
        if let Some(slot) = slot
            && let Some(client) = slot.lock().await.take()
        {
            client.shutdown().await;
        }
    }

    /// Gracefully shut down every active MCP server connection.
    pub async fn shutdown_all(&self) {
        let drained: Vec<ClientSlot> = {
            let mut map = self.slots.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for slot in drained {
            let client = slot.lock().await.take();
            if let Some(client) = client {
                client.shutdown().await;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// JSON-RPC 2.0 Stdio Framing
// ---------------------------------------------------------------------------

async fn write_json_line(sink: &mut (impl AsyncWrite + Unpin), value: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    sink.write_all(&bytes).await?;
    sink.flush().await?;
    Ok(())
}

/// Read one JSON-RPC 2.0 message from `reader`.
///
/// Primary format: newline-delimited JSON per the MCP stdio specification.
/// Fallback tolerance: `Content-Length: <n>\r\n\r\n<body>` framing if a server
/// speaks LSP-style headers.
async fn read_json_frame(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<Value> {
    loop {
        let mut line = Vec::new();
        let n = read_bounded_line(reader, &mut line, MAX_FRAME_BYTES).await?;
        if n == 0 {
            bail!("MCP server closed stdout unexpectedly (EOF)");
        }
        let text = std::str::from_utf8(&line).context("MCP server emitted non-UTF-8 output")?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Standard MCP stdio newline-delimited JSON.
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            return serde_json::from_str(trimmed)
                .context("Invalid JSON-RPC message from MCP server");
        }

        // Tolerate LSP-style Content-Length headers.
        if let Some((key, val)) = trimmed.split_once(':')
            && key.trim().eq_ignore_ascii_case("content-length")
        {
            let length: usize = val
                .trim()
                .parse()
                .context("Invalid Content-Length header from MCP server")?;
            ensure!(
                length <= MAX_FRAME_BYTES,
                "MCP Content-Length frame ({length} bytes) exceeds limit ({MAX_FRAME_BYTES})"
            );
            let mut header_bytes = line.len();
            loop {
                let mut hdr = Vec::new();
                let hn = read_bounded_line(reader, &mut hdr, MAX_HEADER_BYTES).await?;
                if hn == 0 {
                    bail!("MCP server closed stdout mid-headers");
                }
                header_bytes += hn;
                ensure!(
                    header_bytes <= MAX_HEADER_BYTES,
                    "MCP headers exceed {MAX_HEADER_BYTES} bytes"
                );
                if hdr == b"\r\n" || hdr == b"\n" {
                    break;
                }
            }
            let mut body = vec![0u8; length];
            reader
                .read_exact(&mut body)
                .await
                .context("MCP server closed stdout mid-frame")?;
            return serde_json::from_slice(&body)
                .context("Invalid Content-Length JSON-RPC body from MCP server");
        }

        bail!(
            "MCP server emitted unexpected non-JSON line on stdout: {}",
            clip_marked(&redact::redact_secrets(trimmed), 200, ELLIPSIS)
        );
    }
}

async fn read_bounded_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    buf: &mut Vec<u8>,
    limit: usize,
) -> Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            ensure!(
                total + take <= limit,
                "MCP JSON-RPC line exceeds {limit}-byte limit"
            );
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let len = available.len();
        ensure!(
            total + len <= limit,
            "MCP JSON-RPC line exceeds {limit}-byte limit"
        );
        buf.extend_from_slice(available);
        reader.consume(len);
        total += len;
    }
}

// ---------------------------------------------------------------------------
// Config Loading & Schema / Output Helpers
// ---------------------------------------------------------------------------

fn read_config_file_if_present(parent_dir: &Path, path: &Path) -> Result<Option<McpConfig>> {
    if !path.exists() && std::fs::symlink_metadata(path).is_err() {
        return Ok(None);
    }
    if let Ok(meta) = std::fs::symlink_metadata(parent_dir) {
        ensure!(
            !meta.file_type().is_symlink(),
            "MCP config directory cannot be a symlink: {}",
            parent_dir.display()
        );
    }
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("Failed to stat MCP config {}", path.display()))?;
    ensure!(
        !meta.file_type().is_symlink(),
        "MCP config file cannot be a symlink: {}",
        path.display()
    );
    ensure!(
        meta.is_file(),
        "MCP config path is not a regular file: {}",
        path.display()
    );
    ensure!(
        meta.len() <= MAX_CONFIG_BYTES,
        "MCP config exceeds 1 MiB limit: {}",
        path.display()
    );

    let file = std::fs::File::open(path)
        .with_context(|| format!("Failed to open MCP config {}", path.display()))?;
    let mut raw = String::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_string(&mut raw)
        .with_context(|| format!("Failed to read MCP config {}", path.display()))?;
    ensure!(
        raw.len() as u64 <= MAX_CONFIG_BYTES,
        "MCP config exceeds 1 MiB limit: {}",
        path.display()
    );
    let cfg = McpConfig::from_json(&raw)
        .with_context(|| format!("Failed to parse MCP config {}", path.display()))?;
    Ok(Some(cfg))
}

/// Serialized size of a tool's (normalized) `inputSchema`.
fn schema_bytes(spec: &McpToolSpec) -> usize {
    builder_core::text::json_byte_len(&spec.input_schema).unwrap_or(usize::MAX)
}

/// Put one server's valid tools in their final form: sorted by name, one tool
/// per name, and within [`MAX_SERVER_SCHEMA_BYTES`] of schema. Everything is
/// decided on the sorted order, never the order the server listed its tools, so
/// the surviving set and the prompt built from it are stable if the server
/// reorders its listing.
///
/// - Same-named tools are ordered by schema, then description; the first
///   survives and each other is dropped with a warning. (Servers cannot collide
///   with each other: the function name carries the server name, which cannot
///   contain the `__` separator.)
/// - Tools are then admitted in name order while their schema fits the budget
///   that remains. A tool that does not fit is dropped with a warning, and a
///   later, smaller tool can still be admitted.
fn resolve_listing(specs: &mut Vec<McpToolSpec>, warnings: &mut Vec<String>) {
    specs.sort_by_cached_key(|spec| {
        (
            spec.name.clone(),
            spec.input_schema.to_string(),
            spec.description.clone(),
        )
    });
    specs.dedup_by(|dropped, kept| {
        let duplicate = dropped.name == kept.name;
        if duplicate {
            warnings.push(format!(
                "dropped tool {:?}: duplicate tool name",
                clip_marked(&dropped.name, 64, ELLIPSIS)
            ));
        }
        duplicate
    });
    let mut budget = MAX_SERVER_SCHEMA_BYTES;
    specs.retain(|spec| {
        let bytes = schema_bytes(spec);
        if bytes > budget {
            warnings.push(format!(
                "dropped tool {:?}: server schema budget of {MAX_SERVER_SCHEMA_BYTES} bytes exhausted",
                clip_marked(&spec.name, 64, ELLIPSIS)
            ));
            return false;
        }
        budget -= bytes;
        true
    });
}

/// Reject a tool whose provider-facing name is invalid or whose schema exceeds
/// [`MAX_TOOL_SCHEMA_BYTES`].
fn check_tool_spec(spec: &McpToolSpec) -> Result<(), String> {
    let function_name = spec.namespaced_name();
    if !is_valid_function_name(&function_name) {
        return Err(format!(
            "function name {:?} is not ^[A-Za-z0-9_-]{{1,64}}$",
            clip_marked(&function_name, 80, ELLIPSIS)
        ));
    }
    let bytes = schema_bytes(spec);
    if bytes > MAX_TOOL_SCHEMA_BYTES {
        return Err(format!(
            "inputSchema is {bytes} bytes (limit {MAX_TOOL_SCHEMA_BYTES})"
        ));
    }
    Ok(())
}

fn normalize_input_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut normalized = map.clone();
            if !normalized.contains_key("type") {
                normalized.insert("type".to_owned(), json!("object"));
            }
            if normalized.get("type").and_then(Value::as_str) == Some("object")
                && !normalized.contains_key("properties")
            {
                normalized.insert("properties".to_owned(), json!({}));
            }
            Value::Object(normalized)
        }
        _ => json!({"type": "object", "properties": {}}),
    }
}

fn extract_call_content(result: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
            match kind {
                "text" => {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        parts.push(text.to_owned());
                    }
                }
                "image" | "audio" => {
                    let mime = item
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("application/octet-stream");
                    let bytes = item.get("data").and_then(Value::as_str).map_or(0, str::len);
                    parts.push(format!("[{kind}: {mime}, {bytes} base64 chars]"));
                }
                "resource" => {
                    if let Some(res) = item.get("resource") {
                        let uri = res.get("uri").and_then(Value::as_str).unwrap_or("");
                        if let Some(text) = res.get("text").and_then(Value::as_str) {
                            if uri.is_empty() {
                                parts.push(text.to_owned());
                            } else {
                                parts.push(format!("[resource: {uri}]\n{text}"));
                            }
                        } else {
                            parts.push(format!("[resource: {uri}]"));
                        }
                    }
                }
                _ => {
                    if let Ok(serialized) = serde_json::to_string(item) {
                        parts.push(serialized);
                    }
                }
            }
        }
    }

    if parts.is_empty() {
        if let Some(structured) = result.get("structuredContent").filter(|v| !v.is_null()) {
            return serde_json::to_string_pretty(structured).unwrap_or_else(|_| "{}".to_owned());
        }
        if !result.is_null() {
            return serde_json::to_string(result).unwrap_or_default();
        }
    }

    parts.join("\n")
}

fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, padding: usize) -> McpToolSpec {
        McpToolSpec {
            server: "s".into(),
            name: name.into(),
            description: String::new(),
            input_schema: json!({"type": "object", "properties": {}, "pad": "x".repeat(padding)}),
        }
    }

    #[test]
    fn same_named_tools_resolve_the_same_way_whatever_order_the_server_lists_them() {
        let mut small = spec("dup", 1);
        small.description = "small".into();
        let mut large = spec("dup", 100);
        large.description = "large".into();
        let other = spec("other", 0);

        let resolve = |listing: Vec<McpToolSpec>| {
            let mut specs = listing;
            let mut warnings = Vec::new();
            resolve_listing(&mut specs, &mut warnings);
            (specs, warnings)
        };
        let (forward, forward_warnings) =
            resolve(vec![small.clone(), large.clone(), other.clone()]);
        let (reversed, reversed_warnings) = resolve(vec![other, large, small.clone()]);

        assert_eq!(forward, reversed);
        assert_eq!(forward.len(), 2);
        assert_eq!(forward[0], small, "the smaller schema sorts first and wins");
        assert_eq!(forward_warnings, reversed_warnings);
        assert_eq!(forward_warnings.len(), 1, "{forward_warnings:?}");
        assert!(forward_warnings[0].contains("duplicate tool name"));
    }

    #[test]
    fn server_schema_budget_skips_a_tool_that_does_not_fit_and_admits_smaller_later_ones() {
        // Each schema is ~15 KiB, under the per-tool cap; nine exceed the 128 KiB budget.
        let mut specs: Vec<McpToolSpec> = (0..10)
            .rev()
            .map(|i| spec(&format!("tool{i}"), 15 * 1024))
            .collect();
        // Sorts after the tools that overflow the budget, yet still fits.
        specs.push(spec("zz", 0));
        assert!(specs.iter().all(|s| check_tool_spec(s).is_ok()));
        let mut warnings = Vec::new();
        resolve_listing(&mut specs, &mut warnings);
        let kept: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            kept,
            [
                "tool0", "tool1", "tool2", "tool3", "tool4", "tool5", "tool6", "tool7", "zz"
            ]
        );
        assert_eq!(warnings.len(), 2, "{warnings:?}");
    }

    #[test]
    fn function_names_are_checked_after_namespacing() {
        assert!(is_valid_function_name("mcp__srv__tool-1"));
        assert!(!is_valid_function_name("mcp__srv__bad.tool"));
        // A 64-character tool name overflows once `mcp__<server>__` is prepended.
        assert!(check_tool_spec(&spec(&"t".repeat(60), 0)).is_err());
        assert!(check_tool_spec(&spec(&"t".repeat(50), 0)).is_ok());
    }
}
