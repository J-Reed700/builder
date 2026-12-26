//! Lazy MCP server connection pool and namespaced tool dispatcher.

use super::{
    client::McpClient,
    config::{McpConfig, McpServerConfig, parse_namespaced_tool},
    schema::{
        McpCallOutput, McpServerInfo, McpServerStatus, McpToolList, McpToolSpec, ToolDefinition,
    },
};
use anyhow::{Context, Result, bail, ensure};
use builder_config::Gated;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Mutex;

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
