//! Live stdio JSON-RPC 2.0 client for a single MCP server process.

use super::{
    config::{MCP_PROTOCOL_VERSION, McpServerConfig, validate_server_name},
    schema::{
        MAX_TOOL_DESCRIPTION_BYTES, MAX_TOOL_WARNINGS, MAX_TOOLS_PER_SERVER, McpCallOutput,
        McpServerInfo, McpToolList, McpToolSpec, check_tool_spec, extract_call_content,
        json_type_name, normalize_input_schema, resolve_listing,
    },
    transport::{read_json_frame, write_json_line},
};
use crate::{
    security::{env, redact},
    workspace::{SPILL_THRESHOLD_BYTES, maybe_spill},
};
use anyhow::{Context, Result, anyhow, ensure};
use builder_core::text::{ELLIPSIS, clip_marked, excerpt};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
};

/// Maximum interleaved notifications/requests before a response is required.
const MAX_INTERLEAVED_MESSAGES: usize = 256;
/// Maximum `tools/list` pages followed per server.
const MAX_TOOL_LIST_PAGES: usize = 16;
/// Graceful wait before force-killing on explicit shutdown.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(250);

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
    /// tool's name, or carries an `inputSchema` over `MAX_TOOL_SCHEMA_BYTES`
    /// or beyond the server's `MAX_SERVER_SCHEMA_BYTES` budget. Which of
    /// several same-named tools survives, and which tools fit the budget, does
    /// not depend on the order the server listed them.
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
    pub(super) async fn call_tool_tracked(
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
