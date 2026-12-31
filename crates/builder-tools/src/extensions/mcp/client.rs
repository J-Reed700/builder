//! Live MCP JSON-RPC 2.0 client supporting stdio, Streamable HTTP (`2025-03-26`),
//! and legacy HTTP+SSE (`2024-11-05`) transports, plus protocol negotiation,
//! Resources, Prompts, and client Roots (`roots/list`).

use super::{
    config::{
        MCP_FALLBACK_PROTOCOL_VERSION, MCP_PROTOCOL_VERSION, McpServerConfig, McpTransportKind,
        validate_server_name,
    },
    http_transport::{LegacySseTransport, StreamableHttpTransport},
    schema::{
        MAX_PROMPTS_PER_SERVER, MAX_RESOURCES_PER_SERVER, MAX_TOOL_DESCRIPTION_BYTES,
        MAX_TOOL_WARNINGS, MAX_TOOLS_PER_SERVER, McpCallOutput, McpPrompt, McpPromptArgument,
        McpPromptMessage, McpPromptResult, McpResource, McpResourceContent, McpRoot,
        McpServerCapabilities, McpServerInfo, McpToolList, McpToolSpec, check_tool_spec,
        extract_call_content, extract_content_item, extract_tool_ui_uri, json_type_name,
        normalize_input_schema, resolve_listing,
    },
    transport::{read_json_frame, write_json_line},
};
use crate::{
    security::{
        redact,
        sandbox::{self, SandboxPolicy, SandboxedCommand},
    },
    workspace::{SPILL_THRESHOLD_BYTES, maybe_spill},
};
use anyhow::{Context, Result, anyhow, ensure};
use builder_core::text::{ELLIPSIS, clip_marked, excerpt};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStderr, ChildStdin, ChildStdout},
    task::JoinHandle,
};
use url::Url;

/// Maximum interleaved notifications/requests before a response is required.
const MAX_INTERLEAVED_MESSAGES: usize = 256;
/// Maximum paginated pages followed per `*/list` call.
const MAX_LIST_PAGES: usize = 16;
/// Graceful wait before force-killing a stdio subprocess on explicit shutdown.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(250);
/// Maximum inline resource text bytes returned from `resources/read`.
const MAX_RESOURCE_TEXT_BYTES: usize = 64 * 1024;
/// How much of the end of a stdio server's stderr is kept.
const STDERR_KEPT_BYTES: usize = 8 * 1024;
/// How much of it a connect error shows.
const STDERR_SHOWN_BYTES: usize = 2 * 1024;
/// How long a failed connect waits for the last of the server's stderr.
const STDERR_GRACE: Duration = Duration::from_millis(250);
/// The shortest `env` value hidden from a server's stderr. Hiding a shorter
/// one, such as `1`, would blank out unrelated text.
const MIN_HIDDEN_ENV_BYTES: usize = 4;

struct StdioTransport {
    child: Child,
    #[cfg(unix)]
    group: crate::workspace::ProcessGroup,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr: StderrTail,
    /// The sandbox's egress proxy and temp directory, which the server uses
    /// for as long as it runs. Last, so they go after the child does.
    _sandbox: SandboxedCommand,
}

/// The end of a stdio server's stderr, read all the time so that a server that
/// writes a lot is never blocked on a full pipe.
struct StderrTail {
    kept: Arc<Mutex<KeptStderr>>,
    reader: JoinHandle<()>,
}

#[derive(Default)]
struct KeptStderr {
    bytes: VecDeque<u8>,
    /// Whether earlier output was dropped.
    cut: bool,
}

impl StderrTail {
    fn follow(mut stderr: ChildStderr) -> Self {
        let kept = Arc::new(Mutex::new(KeptStderr::default()));
        let sink = kept.clone();
        let reader = tokio::spawn(async move {
            let mut chunk = [0; 4096];
            while let Ok(read @ 1..) = stderr.read(&mut chunk).await {
                let mut kept = sink.lock().unwrap_or_else(PoisonError::into_inner);
                kept.bytes.extend(&chunk[..read]);
                let excess = kept.bytes.len().saturating_sub(STDERR_KEPT_BYTES);
                if excess > 0 {
                    kept.bytes.drain(..excess);
                    kept.cut = true;
                }
            }
        });
        Self { kept, reader }
    }

    /// What the server last wrote, once its stderr has closed or a moment has
    /// passed, without the values of `env` and other recognizable secrets.
    async fn last_words(&mut self, env: &BTreeMap<String, String>) -> Option<String> {
        let _ = tokio::time::timeout(STDERR_GRACE, &mut self.reader).await;
        let text = {
            let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
            let bytes: Vec<u8> = kept.bytes.iter().copied().collect();
            // A first line without its beginning could hold the end of a
            // secret that no longer reads as one.
            let whole = if kept.cut {
                let newline = bytes.iter().position(|byte| *byte == b'\n')?;
                &bytes[newline + 1..]
            } else {
                &bytes
            };
            String::from_utf8_lossy(whole).into_owned()
        };
        // Longest first: one value may contain another.
        let mut hidden: Vec<&str> = env
            .values()
            .flat_map(|value| value.lines())
            .map(str::trim)
            .filter(|value| value.len() >= MIN_HIDDEN_ENV_BYTES)
            .collect();
        hidden.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
        let mut text = text;
        for value in hidden {
            text = text.replace(value, "[REDACTED]");
        }
        // Shown in a terminal, so nothing but text and line breaks.
        let text: String = redact::redact_secrets(&text)
            .chars()
            .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
            .collect();
        let text = text.trim();
        let shown = match text.len().checked_sub(STDERR_SHOWN_BYTES) {
            Some(excess) if excess > 0 => {
                let start = (excess..).find(|at| text.is_char_boundary(*at))?;
                Cow::Owned(format!("{ELLIPSIS}{}", &text[start..]))
            }
            _ => Cow::Borrowed(text),
        };
        (!shown.is_empty()).then(|| shown.into_owned())
    }
}

impl Drop for StderrTail {
    fn drop(&mut self) {
        // A process the server left behind may still hold the pipe open.
        self.reader.abort();
    }
}

enum ClientTransport {
    Stdio(Box<StdioTransport>),
    StreamableHttp(StreamableHttpTransport),
    LegacySse(LegacySseTransport),
}

/// Live JSON-RPC 2.0 client for a single MCP server (stdio, Streamable HTTP, or legacy SSE).
pub struct McpClient {
    server_name: String,
    transport: ClientTransport,
    next_id: u64,
    timeout: Duration,
    workspace_root: PathBuf,
    roots: Vec<McpRoot>,
    server_info: Option<McpServerInfo>,
}

/// Build the client's MCP `roots/list` entry for `workspace_root`.
pub fn workspace_roots(workspace_root: &Path) -> Vec<McpRoot> {
    let canonical =
        dunce::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let uri = Url::from_directory_path(&canonical)
        .or_else(|()| Url::from_file_path(&canonical))
        .map(String::from)
        .unwrap_or_else(|()| format!("file://{}", canonical.display()));
    let name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().into_owned());
    vec![McpRoot { uri, name }]
}

impl McpClient {
    /// Connect to the configured MCP server (spawning a stdio subprocess or
    /// opening a Streamable HTTP / legacy SSE transport) and complete the
    /// `initialize` -> `notifications/initialized` handshake.
    pub async fn connect(
        server_name: &str,
        config: &McpServerConfig,
        workspace_root: &Path,
        sandbox: &SandboxPolicy,
    ) -> Result<Self> {
        validate_server_name(server_name)?;
        let transport = match config.effective_transport() {
            McpTransportKind::Stdio => ClientTransport::Stdio(Box::new(
                spawn_stdio(server_name, config, workspace_root, sandbox).await?,
            )),
            McpTransportKind::StreamableHttp => {
                ClientTransport::StreamableHttp(StreamableHttpTransport::new(server_name, config)?)
            }
            McpTransportKind::Sse => {
                ClientTransport::LegacySse(LegacySseTransport::connect(server_name, config).await?)
            }
        };

        let mut client = Self {
            server_name: server_name.to_owned(),
            transport,
            next_id: 1,
            timeout: config.timeout(),
            workspace_root: workspace_root.to_path_buf(),
            roots: workspace_roots(workspace_root),
            server_info: None,
        };

        if let Err(error) = client.handshake().await {
            // Why a server did not start is usually on its stderr alone.
            if let ClientTransport::Stdio(stdio) = &mut client.transport
                && let Some(stderr) = stdio.stderr.last_words(&config.env).await
            {
                return Err(anyhow!("{error:#}\nThe server's stderr:\n{stderr}"));
            }
            return Err(error);
        }
        Ok(client)
    }

    async fn handshake(&mut self) -> Result<()> {
        let init_for = |protocol_version: &str| {
            json!({
                "protocolVersion": protocol_version,
                "capabilities": {
                    "roots": {
                        "listChanged": false,
                    }
                },
                "clientInfo": {
                    "name": "buildog",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            })
        };

        // Negotiate `2025-03-26` first, falling back gracefully to `2024-11-05`
        // if an older server rejects the newer protocol version.
        let result = match self
            .request("initialize", init_for(MCP_PROTOCOL_VERSION))
            .await
        {
            Ok(res) => res,
            Err(primary_err) => {
                if !self.is_alive() {
                    return Err(primary_err).with_context(|| {
                        format!("MCP server '{}' failed initialize", self.server_name)
                    });
                }
                self.request("initialize", init_for(MCP_FALLBACK_PROTOCOL_VERSION))
                    .await
                    .with_context(|| {
                        format!(
                            "MCP server '{}' failed initialize (2025-03-26 error: {}; 2024-11-05 fallback also failed)",
                            self.server_name, primary_err
                        )
                    })?
            }
        };

        let negotiated_version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let (ClientTransport::StreamableHttp(http), Some(version)) =
            (&mut self.transport, negotiated_version.as_ref())
        {
            http.set_protocol_version(version.clone());
        }

        let caps = result.get("capabilities");
        let capabilities = McpServerCapabilities {
            tools: caps.and_then(|c| c.get("tools")).is_some(),
            resources: caps.and_then(|c| c.get("resources")).is_some(),
            prompts: caps.and_then(|c| c.get("prompts")).is_some(),
        };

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
            protocol_version: negotiated_version,
            capabilities,
        };
        self.server_info = Some(info);

        // Complete the MCP handshake with notifications/initialized.
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        });
        self.send_notification(&notif).await.with_context(|| {
            format!(
                "MCP server '{}' failed sending notifications/initialized",
                self.server_name
            )
        })?;
        Ok(())
    }

    async fn send_notification(&mut self, notif: &Value) -> Result<()> {
        match &mut self.transport {
            ClientTransport::Stdio(stdio) => {
                tokio::time::timeout(self.timeout, write_json_line(&mut stdio.stdin, notif))
                    .await
                    .with_context(|| {
                        format!(
                            "MCP server '{}' timed out sending notification",
                            self.server_name
                        )
                    })??;
                Ok(())
            }
            ClientTransport::StreamableHttp(http) => http.notify(notif).await,
            ClientTransport::LegacySse(sse) => sse.notify(notif).await,
        }
    }

    /// Child process OS identifier for stdio servers, or `None` for remote servers.
    pub fn pid(&self) -> Option<u32> {
        match &self.transport {
            ClientTransport::Stdio(stdio) => stdio.child.id(),
            ClientTransport::StreamableHttp(_) | ClientTransport::LegacySse(_) => None,
        }
    }

    /// Active Streamable HTTP session ID (`Mcp-Session-Id`), if assigned by the server.
    pub fn session_id(&self) -> Option<&str> {
        match &self.transport {
            ClientTransport::StreamableHttp(http) => http.session_id(),
            ClientTransport::Stdio(_) | ClientTransport::LegacySse(_) => None,
        }
    }

    /// Workspace roots advertised to the server when it calls `roots/list`.
    pub fn roots(&self) -> &[McpRoot] {
        &self.roots
    }

    /// Returns true if the transport is still alive and usable.
    pub fn is_alive(&mut self) -> bool {
        match &mut self.transport {
            ClientTransport::Stdio(stdio) => match stdio.child.try_wait() {
                Ok(None) => true,
                Ok(Some(_)) => {
                    #[cfg(unix)]
                    stdio.group.release();
                    false
                }
                Err(_) => false,
            },
            ClientTransport::StreamableHttp(http) => !http.session_ended(),
            ClientTransport::LegacySse(sse) => sse.is_alive(),
        }
    }

    /// Server metadata reported during `initialize`.
    pub fn server_info(&self) -> Option<&McpServerInfo> {
        self.server_info.as_ref()
    }

    /// List tools exposed by this server (following optional `nextCursor` pagination).
    pub async fn list_tools(&mut self) -> Result<McpToolList> {
        Ok(self.list_tools_with_ui().await?.0)
    }

    /// List tools and any `_meta.ui.resourceUri` / `_meta["ui/resourceUri"]` links.
    pub async fn list_tools_with_ui(&mut self) -> Result<(McpToolList, BTreeMap<String, String>)> {
        let mut specs: Vec<McpToolSpec> = Vec::new();
        let mut ui_links: BTreeMap<String, String> = BTreeMap::new();
        let mut warnings: Vec<String> = Vec::new();
        let mut cursor: Option<String> = None;

        for _ in 0..MAX_LIST_PAGES {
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
                    Ok(()) => {
                        if let Some(uri) = extract_tool_ui_uri(entry) {
                            ui_links.insert(spec.name.clone(), uri);
                        }
                        specs.push(spec);
                    }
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
        Ok((
            McpToolList {
                tools: specs,
                warnings,
            },
            ui_links,
        ))
    }

    /// List resources exposed by this server via `resources/list` (with pagination).
    pub async fn list_resources(&mut self) -> Result<Vec<McpResource>> {
        let mut resources = Vec::new();
        let mut cursor: Option<String> = None;

        for _ in 0..MAX_LIST_PAGES {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let result = self.request("resources/list", params).await?;
            let items = result
                .get("resources")
                .and_then(Value::as_array)
                .with_context(|| {
                    format!(
                        "MCP server '{}' returned invalid resources/list result (missing 'resources' array)",
                        self.server_name
                    )
                })?;

            for item in items {
                if resources.len() >= MAX_RESOURCES_PER_SERVER {
                    break;
                }
                let Some(uri) = item.get("uri").and_then(Value::as_str) else {
                    continue;
                };
                if uri.trim().is_empty() {
                    continue;
                }
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(uri)
                    .to_owned();
                let description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(|raw| {
                        clip_marked(
                            &redact::redact_secrets(raw),
                            MAX_TOOL_DESCRIPTION_BYTES,
                            ELLIPSIS,
                        )
                        .into_owned()
                    });
                let mime_type = item
                    .get("mimeType")
                    .or_else(|| item.get("mime_type"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                resources.push(McpResource {
                    server: self.server_name.clone(),
                    uri: uri.to_owned(),
                    name,
                    description,
                    mime_type,
                });
            }

            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_owned);
            if cursor.is_none() || resources.len() >= MAX_RESOURCES_PER_SERVER {
                break;
            }
        }

        resources.sort_by(|a, b| a.uri.cmp(&b.uri).then_with(|| a.name.cmp(&b.name)));
        Ok(resources)
    }

    /// Read one resource URI via `resources/read`, applying secret redaction and bounding.
    pub async fn read_resource(&mut self, uri: &str) -> Result<Vec<McpResourceContent>> {
        ensure!(!uri.trim().is_empty(), "MCP resource URI cannot be empty");
        let result = self
            .request("resources/read", json!({ "uri": uri }))
            .await?;
        let contents = result
            .get("contents")
            .and_then(Value::as_array)
            .with_context(|| {
                format!(
                    "MCP server '{}' returned invalid resources/read result (missing 'contents' array)",
                    self.server_name
                )
            })?;

        let mut out = Vec::with_capacity(contents.len());
        for item in contents {
            let item_uri = item
                .get("uri")
                .and_then(Value::as_str)
                .unwrap_or(uri)
                .to_owned();
            let mime_type = item
                .get("mimeType")
                .or_else(|| item.get("mime_type"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let text = item.get("text").and_then(Value::as_str).map(|raw| {
                let redacted = redact::redact_secrets(raw);
                excerpt(
                    &redacted,
                    MAX_RESOURCE_TEXT_BYTES,
                    "\n[... resource truncated ...]\n",
                )
                .into_owned()
            });
            let blob_bytes = item.get("blob").and_then(Value::as_str).map(str::len);
            out.push(McpResourceContent {
                uri: item_uri,
                mime_type,
                text,
                blob_bytes,
            });
        }
        Ok(out)
    }

    /// List prompts exposed by this server via `prompts/list` (with pagination).
    pub async fn list_prompts(&mut self) -> Result<Vec<McpPrompt>> {
        let mut prompts = Vec::new();
        let mut cursor: Option<String> = None;

        for _ in 0..MAX_LIST_PAGES {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let result = self.request("prompts/list", params).await?;
            let items = result
                .get("prompts")
                .and_then(Value::as_array)
                .with_context(|| {
                    format!(
                        "MCP server '{}' returned invalid prompts/list result (missing 'prompts' array)",
                        self.server_name
                    )
                })?;

            for item in items {
                if prompts.len() >= MAX_PROMPTS_PER_SERVER {
                    break;
                }
                let Some(name) = item.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if name.trim().is_empty() {
                    continue;
                }
                let description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(|raw| {
                        clip_marked(
                            &redact::redact_secrets(raw),
                            MAX_TOOL_DESCRIPTION_BYTES,
                            ELLIPSIS,
                        )
                        .into_owned()
                    });
                let arguments = item
                    .get("arguments")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|arg| {
                                let arg_name = arg.get("name").and_then(Value::as_str)?;
                                Some(McpPromptArgument {
                                    name: arg_name.to_owned(),
                                    description: arg
                                        .get("description")
                                        .and_then(Value::as_str)
                                        .map(|d| redact::redact_secrets(d).into_owned()),
                                    required: arg
                                        .get("required")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                prompts.push(McpPrompt {
                    server: self.server_name.clone(),
                    name: name.to_owned(),
                    description,
                    arguments,
                });
            }

            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_owned);
            if cursor.is_none() || prompts.len() >= MAX_PROMPTS_PER_SERVER {
                break;
            }
        }

        prompts.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(prompts)
    }

    /// Resolve a prompt via `prompts/get`, redacting secrets in returned messages.
    pub async fn get_prompt(
        &mut self,
        name: &str,
        arguments: BTreeMap<String, String>,
    ) -> Result<McpPromptResult> {
        ensure!(!name.trim().is_empty(), "MCP prompt name cannot be empty");
        let params = if arguments.is_empty() {
            json!({ "name": name })
        } else {
            json!({ "name": name, "arguments": arguments })
        };
        let result = self.request("prompts/get", params).await?;
        let description = result
            .get("description")
            .and_then(Value::as_str)
            .map(|d| redact::redact_secrets(d).into_owned());
        let raw_messages = result
            .get("messages")
            .and_then(Value::as_array)
            .with_context(|| {
                format!(
                    "MCP server '{}' returned invalid prompts/get result (missing 'messages' array)",
                    self.server_name
                )
            })?;
        let mut messages = Vec::with_capacity(raw_messages.len());
        for msg in raw_messages {
            let role = msg
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("user")
                .to_owned();
            let raw_content = match msg.get("content") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Object(_)) => {
                    extract_content_item(msg.get("content").unwrap()).unwrap_or_default()
                }
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(extract_content_item)
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            messages.push(McpPromptMessage {
                role,
                content: redact::redact_secrets(&raw_content).into_owned(),
            });
        }
        Ok(McpPromptResult {
            description,
            messages,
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
    /// to the server (`true`) or was never taken by it (`false`, safe to
    /// reconnect and send once): the pipe was dead, or the session had ended.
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

    /// Build a JSON-RPC 2.0 reply to a server-initiated request (`ping` and `roots/list`).
    fn build_server_request_reply(roots: &[McpRoot], req_method: &str, req_id: &Value) -> Value {
        match req_method {
            "ping" => json!({"jsonrpc": "2.0", "id": req_id, "result": {}}),
            "roots/list" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "roots": roots,
                }
            }),
            _ => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32601,
                    "message": "Client does not handle server-initiated request"
                }
            }),
        }
    }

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

        let roots = self.roots.clone();
        match &mut self.transport {
            ClientTransport::Stdio(stdio) => {
                let server_name = self.server_name.clone();
                let timeout = self.timeout;
                let work = async {
                    if let Err(err) = write_json_line(&mut stdio.stdin, &payload).await {
                        let is_broken_pipe = err
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe);
                        return Err((err, !is_broken_pipe));
                    }
                    for _ in 0..MAX_INTERLEAVED_MESSAGES {
                        let message = read_json_frame(&mut stdio.stdout)
                            .await
                            .map_err(|err| (err, true))?;
                        if message.get("method").is_none() && message.get("id") == Some(&json!(id))
                        {
                            if let Some(error) = message.get("error").filter(|v| !v.is_null()) {
                                let code =
                                    error.get("code").and_then(Value::as_i64).unwrap_or(-32000);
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

                        if let Some(req_method) = message.get("method").and_then(Value::as_str)
                            && let Some(req_id) = message.get("id")
                        {
                            let reply =
                                Self::build_server_request_reply(&roots, req_method, req_id);
                            write_json_line(&mut stdio.stdin, &reply)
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
            ClientTransport::StreamableHttp(http) => {
                let result = http
                    .request(id, method, &payload, |req_method, req_id| {
                        Self::build_server_request_reply(&roots, req_method, req_id)
                    })
                    .await;
                result.map_err(|err| (err, !http.session_ended()))
            }
            ClientTransport::LegacySse(sse) => sse
                .request(id, method, &payload, |req_method, req_id| {
                    Self::build_server_request_reply(&roots, req_method, req_id)
                })
                .await
                .map_err(|err| (err, true)),
        }
    }

    /// Gracefully shut down the underlying transport (closing stdin & reaping
    /// process groups for stdio, sending DELETE for Streamable HTTP sessions,
    /// or aborting the SSE stream reader).
    pub async fn shutdown(self) {
        match self.transport {
            ClientTransport::Stdio(mut stdio) => {
                let _ = stdio.stdin.shutdown().await;
                drop(stdio.stdin);
                let reaped = matches!(
                    tokio::time::timeout(SHUTDOWN_GRACE, stdio.child.wait()).await,
                    Ok(Ok(_))
                );
                if reaped {
                    #[cfg(unix)]
                    stdio.group.release();
                } else {
                    let _ = stdio.child.start_kill();
                    #[cfg(unix)]
                    stdio.group.kill_now();
                    if matches!(
                        tokio::time::timeout(SHUTDOWN_GRACE, stdio.child.wait()).await,
                        Ok(Ok(_))
                    ) {
                        #[cfg(unix)]
                        stdio.group.release();
                    }
                }
            }
            ClientTransport::StreamableHttp(http) => http.shutdown().await,
            ClientTransport::LegacySse(sse) => sse.shutdown().await,
        }
    }
}

async fn spawn_stdio(
    server_name: &str,
    config: &McpServerConfig,
    workspace_root: &Path,
    sandbox: &SandboxPolicy,
) -> Result<StdioTransport> {
    ensure!(
        !config.command.trim().is_empty(),
        "MCP server '{server_name}' has an empty command"
    );

    let own_policy = config
        .sandbox
        .as_ref()
        .map(|extra| sandbox.with_extra(extra));
    let mut prepared = sandbox::wrap_program_command_async(
        workspace_root,
        &config.command,
        &config.args,
        own_policy.as_ref().unwrap_or(sandbox),
    )
    .await?;
    let command = &mut prepared.command;
    command.envs(&config.env);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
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
    let stderr = child
        .stderr
        .take()
        .with_context(|| format!("Missing stderr for MCP server '{server_name}'"))?;

    Ok(StdioTransport {
        child,
        #[cfg(unix)]
        group,
        stdin,
        stdout: BufReader::new(stdout),
        stderr: StderrTail::follow(stderr),
        _sandbox: prepared,
    })
}
