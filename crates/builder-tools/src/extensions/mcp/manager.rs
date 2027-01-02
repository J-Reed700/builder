//! Lazy MCP server connection pool and namespaced tool/resource/prompt dispatcher.

use super::{
    client::{McpClient, workspace_roots},
    config::url_without_secrets,
    config::{McpConfig, McpServerConfig, parse_namespaced_tool},
    schema::{
        McpCallOutput, McpPrompt, McpPromptResult, McpResource, McpResourceContent, McpRoot,
        McpServerInfo, McpServerStatus, McpToolList, McpToolSpec, ToolDefinition,
    },
};
use crate::security::sandbox::SandboxPolicy;
use anyhow::{Context, Result, bail, ensure};
use builder_config::Gated;
use futures_util::future::join_all;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};
use tokio::sync::{Mutex, RwLock};

type ClientSlot = Arc<Mutex<Option<McpClient>>>;

#[derive(Default)]
struct McpMetadataCache {
    tools: BTreeMap<String, Vec<McpToolSpec>>,
    ui_tools: HashMap<String, BTreeMap<String, String>>,
    info: HashMap<String, McpServerInfo>,
    last_errors: HashMap<String, String>,
    tool_warnings: BTreeMap<String, Vec<String>>,
    /// Servers whose tools could not be listed.
    unavailable: BTreeMap<String, Unavailable>,
}

struct Unavailable {
    error: String,
    retry_at: Instant,
}

/// A server that did not answer is asked again once this many times as long
/// has passed as it took to fail: one that hangs must not hold up every
/// message, and one that fails at once costs nothing to try again.
const RETRY_AFTER_FACTOR: u32 = 20;

/// Lazy connection pool and namespaced dispatcher across configured MCP servers.
pub struct McpManager {
    workspace_root: PathBuf,
    config: McpConfig,
    sandbox: SandboxPolicy,
    slots: Mutex<HashMap<String, ClientSlot>>,
    metadata: RwLock<McpMetadataCache>,
}

impl McpManager {
    /// Construct a manager for `workspace_root` with an explicit [`McpConfig`].
    pub fn new(workspace_root: PathBuf, config: McpConfig) -> Self {
        Self {
            workspace_root,
            config,
            sandbox: SandboxPolicy::default(),
            slots: Mutex::new(HashMap::new()),
            metadata: RwLock::new(McpMetadataCache::default()),
        }
    }

    /// Attach an OS [`SandboxPolicy`] applied when spawning stdio MCP servers.
    pub fn with_sandbox(mut self, sandbox: SandboxPolicy) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// Active OS [`SandboxPolicy`] used for stdio MCP server processes.
    pub fn sandbox(&self) -> &SandboxPolicy {
        &self.sandbox
    }

    /// Discover MCP servers from explicit `user_config_dir` plus the
    /// workspace's own `.buildog/mcp.json` as `workspace_mcp` (what the trust
    /// gate honored, so nothing for an untrusted workspace). `workspace_root`
    /// is the servers' working directory and advertised root either way, and
    /// `sandbox` governs stdio server sandboxing.
    pub fn from_paths(
        user_config_dir: Option<&Path>,
        workspace_root: &Path,
        workspace_mcp: &Gated,
        sandbox: SandboxPolicy,
    ) -> Result<Self> {
        let config = McpConfig::load(user_config_dir, workspace_mcp)?;
        Ok(Self::new(workspace_root.to_path_buf(), config).with_sandbox(sandbox))
    }

    /// Add `servers` to the configured ones, which keep their names: a server
    /// called like one already here is left out with a warning.
    pub fn add_servers(&mut self, servers: McpConfig) {
        self.config.merge_client(servers);
    }

    /// Configuration-level warnings recorded while loading MCP configs.
    pub fn config_warnings(&self) -> &[String] {
        self.config.warnings()
    }

    /// Access the merged [`McpConfig`].
    pub fn config(&self) -> &McpConfig {
        &self.config
    }

    /// Workspace roots advertised to connected MCP servers via `roots/list`.
    pub fn roots(&self) -> Vec<McpRoot> {
        workspace_roots(&self.workspace_root)
    }

    /// Returns true when no enabled MCP servers are configured.
    pub fn is_empty(&self) -> bool {
        self.config.is_empty()
    }

    /// Returns true when at least one configured MCP server is enabled.
    pub fn has_enabled_servers(&self) -> bool {
        self.config.enabled_servers().next().is_some()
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

    /// Execute a read-only/idempotent operation on a lazily-connected server,
    /// transparently reconnecting once if a warm connection dropped.
    async fn with_connected_client<T, F>(&self, server_name: &str, op: F) -> Result<T>
    where
        F: for<'a> Fn(
            &'a mut McpClient,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<T>> + Send + 'a>,
        >,
    {
        let cfg = self.server_config(server_name)?.clone();
        let slot = self.get_or_create_slot(server_name).await;
        let mut guard = slot.lock().await;

        let existing = guard.take().and_then(|mut c| c.is_alive().then_some(c));
        let (mut client, result) = match existing {
            Some(mut warm) => match op(&mut warm).await {
                Ok(val) => (warm, val),
                Err(_) => {
                    drop(warm);
                    let mut fresh =
                        McpClient::connect(server_name, &cfg, &self.workspace_root, &self.sandbox)
                            .await?;
                    let val = op(&mut fresh).await?;
                    (fresh, val)
                }
            },
            None => {
                let mut fresh =
                    McpClient::connect(server_name, &cfg, &self.workspace_root, &self.sandbox)
                        .await?;
                let val = op(&mut fresh).await?;
                (fresh, val)
            }
        };

        let info = client.server_info().cloned();
        if client.is_alive() {
            *guard = Some(client);
        }
        drop(guard);
        let mut meta = self.metadata.write().await;
        if let Some(info) = info {
            meta.info.insert(server_name.to_owned(), info);
        }
        meta.last_errors.remove(server_name);
        Ok(result)
    }

    /// List tools for one configured server (lazily connecting it if needed).
    pub async fn list_tools(&self, server_name: &str) -> Result<Vec<McpToolSpec>> {
        let started = Instant::now();
        let listed: Result<(McpToolList, BTreeMap<String, String>)> = self
            .with_connected_client(server_name, |client| Box::pin(client.list_tools_with_ui()))
            .await;
        let mut meta = self.metadata.write().await;
        let (McpToolList { tools, warnings }, ui_links) = match listed {
            Ok(listed) => listed,
            Err(error) => {
                let now = Instant::now();
                meta.unavailable.insert(
                    server_name.to_owned(),
                    Unavailable {
                        error: format!("{error:#}"),
                        retry_at: now + (now - started) * RETRY_AFTER_FACTOR,
                    },
                );
                return Err(error);
            }
        };
        meta.unavailable.remove(server_name);
        meta.tool_warnings.insert(server_name.to_owned(), warnings);
        meta.ui_tools.insert(server_name.to_owned(), ui_links);
        meta.tools.insert(server_name.to_owned(), tools.clone());
        Ok(tools)
    }

    /// Discover tools across all enabled servers concurrently. Failures on
    /// individual servers are captured in the returned error list without
    /// blocking healthy servers.
    pub async fn discover_all_tools(&self) -> (Vec<McpToolSpec>, Vec<(String, String)>) {
        let server_names: Vec<String> = self
            .config
            .enabled_servers()
            .map(|(name, _)| name.to_owned())
            .collect();

        let results = join_all(server_names.into_iter().map(|name| async move {
            let res = self.list_tools(&name).await;
            (name, res)
        }))
        .await;

        let mut all_tools = Vec::new();
        let mut errors = Vec::new();
        let mut error_updates = Vec::new();
        for (name, result) in results {
            match result {
                Ok(tools) => all_tools.extend(tools),
                Err(err) => {
                    let msg = format!("{err:#}");
                    error_updates.push((name.clone(), msg.clone()));
                    errors.push((name, msg));
                }
            }
        }
        if !error_updates.is_empty() {
            let mut meta = self.metadata.write().await;
            for (name, msg) in error_updates {
                meta.last_errors.insert(name, msg);
            }
        }
        all_tools.sort_by(|a, b| a.server.cmp(&b.server).then_with(|| a.name.cmp(&b.name)));
        (all_tools, errors)
    }

    /// List resources exposed by one configured server via `resources/list`.
    pub async fn list_resources(&self, server_name: &str) -> Result<Vec<McpResource>> {
        self.with_connected_client(server_name, |client| Box::pin(client.list_resources()))
            .await
    }

    /// Discover resources across all enabled servers concurrently.
    pub async fn discover_all_resources(&self) -> (Vec<McpResource>, Vec<(String, String)>) {
        let server_names: Vec<String> = self
            .config
            .enabled_servers()
            .map(|(name, _)| name.to_owned())
            .collect();

        let results = join_all(server_names.into_iter().map(|name| async move {
            let res = self.list_resources(&name).await;
            (name, res)
        }))
        .await;

        let mut all = Vec::new();
        let mut errors = Vec::new();
        for (name, result) in results {
            match result {
                Ok(items) => all.extend(items),
                Err(err) => errors.push((name, format!("{err:#}"))),
            }
        }
        all.sort_by(|a, b| a.server.cmp(&b.server).then_with(|| a.uri.cmp(&b.uri)));
        (all, errors)
    }

    /// Discover `ui://` MCP App resources across all enabled servers.
    pub async fn discover_ui_apps(&self) -> (Vec<McpResource>, Vec<(String, String)>) {
        let (resources, errors) = self.discover_all_resources().await;
        let apps = resources
            .into_iter()
            .filter(McpResource::is_ui_app)
            .collect();
        (apps, errors)
    }

    /// Cached `(server, tool_name) -> ui://...` links observed from `tools/list`.
    pub async fn ui_tool_links(&self) -> BTreeMap<(String, String), String> {
        let meta = self.metadata.read().await;
        let mut out = BTreeMap::new();
        for (server, tools) in &meta.ui_tools {
            for (tool, uri) in tools {
                out.insert((server.clone(), tool.clone()), uri.clone());
            }
        }
        out
    }

    /// Read one resource URI from a named MCP server via `resources/read`.
    pub async fn read_resource(
        &self,
        server_name: &str,
        uri: &str,
    ) -> Result<Vec<McpResourceContent>> {
        let uri_owned = uri.to_owned();
        self.with_connected_client(server_name, move |client| {
            let u = uri_owned.clone();
            Box::pin(async move { client.read_resource(&u).await })
        })
        .await
    }

    /// List prompts exposed by one configured server via `prompts/list`.
    pub async fn list_prompts(&self, server_name: &str) -> Result<Vec<McpPrompt>> {
        self.with_connected_client(server_name, |client| Box::pin(client.list_prompts()))
            .await
    }

    /// Discover prompts across all enabled servers concurrently.
    pub async fn discover_all_prompts(&self) -> (Vec<McpPrompt>, Vec<(String, String)>) {
        let server_names: Vec<String> = self
            .config
            .enabled_servers()
            .map(|(name, _)| name.to_owned())
            .collect();

        let results = join_all(server_names.into_iter().map(|name| async move {
            let res = self.list_prompts(&name).await;
            (name, res)
        }))
        .await;

        let mut all = Vec::new();
        let mut errors = Vec::new();
        for (name, result) in results {
            match result {
                Ok(items) => all.extend(items),
                Err(err) => errors.push((name, format!("{err:#}"))),
            }
        }
        all.sort_by(|a, b| a.server.cmp(&b.server).then_with(|| a.name.cmp(&b.name)));
        (all, errors)
    }

    /// Render a prompt from a named MCP server via `prompts/get`.
    pub async fn get_prompt(
        &self,
        server_name: &str,
        prompt_name: &str,
        arguments: BTreeMap<String, String>,
    ) -> Result<McpPromptResult> {
        let prompt_owned = prompt_name.to_owned();
        self.with_connected_client(server_name, move |client| {
            let name = prompt_owned.clone();
            let args = arguments.clone();
            Box::pin(async move { client.get_prompt(&name, args).await })
        })
        .await
    }

    /// What keeps configured tools from being offered, for the user: servers
    /// left out of the configuration, servers that did not start, and tools
    /// that were dropped. Each comes with a key that stays the same while the
    /// problem does.
    pub async fn problems(&self) -> Vec<(String, String)> {
        let meta = self.metadata.read().await;
        let configured = self
            .config
            .warnings()
            .iter()
            .map(|warning| (warning.clone(), warning.clone()));
        let unavailable = meta.unavailable.iter().map(|(name, problem)| {
            (
                format!("unavailable {name}"),
                format!(
                    "The MCP server '{name}' is not available, so its tools are missing: {}",
                    problem.error
                ),
            )
        });
        let dropped = meta.tool_warnings.iter().flat_map(|(name, warnings)| {
            warnings.iter().map(move |warning| {
                let line = format!("MCP server '{name}': {warning}");
                (line.clone(), line)
            })
        });
        configured.chain(unavailable).chain(dropped).collect()
    }

    /// Return OpenAI/Builder [`ToolDefinition`] schemas for all enabled servers,
    /// fetching any uncached servers concurrently. One that failed is left
    /// alone for a while ([`RETRY_AFTER_FACTOR`]).
    pub async fn tool_definitions(&self) -> Vec<ToolDefinition> {
        let enabled: Vec<String> = self
            .config
            .enabled_servers()
            .map(|(name, _)| name.to_owned())
            .collect();

        let mut specs = Vec::new();
        let mut missing = Vec::new();
        {
            let meta = self.metadata.read().await;
            for name in enabled {
                if let Some(list) = meta.tools.get(&name) {
                    specs.extend(list.iter().cloned());
                } else if meta
                    .unavailable
                    .get(&name)
                    .is_none_or(|problem| problem.retry_at <= Instant::now())
                {
                    missing.push(name);
                }
            }
        }

        if !missing.is_empty() {
            let fetched = join_all(missing.into_iter().map(|name| async move {
                let res = self.list_tools(&name).await;
                (name, res)
            }))
            .await;
            let mut error_updates = Vec::new();
            for (name, result) in fetched {
                match result {
                    Ok(list) => specs.extend(list),
                    Err(err) => error_updates.push((name, format!("{err:#}"))),
                }
            }
            if !error_updates.is_empty() {
                let mut meta = self.metadata.write().await;
                for (name, msg) in error_updates {
                    meta.last_errors.insert(name, msg);
                }
            }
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
                    // was delivered: the server may have already performed
                    // non-idempotent side effects before crashing or timing out.
                    // Only reconnect when the server never took the request: the
                    // idle connection was already dead before it was written, or
                    // a remote server had ended the session and refused it.
                    let dead_before_write = !dispatched && !warm.is_alive();
                    drop(warm);
                    if dead_before_write {
                        let mut fresh = McpClient::connect(
                            server_name,
                            &cfg,
                            &self.workspace_root,
                            &self.sandbox,
                        )
                        .await?;
                        let out = fresh.call_tool(tool_name, arguments).await?;
                        (fresh, out)
                    } else {
                        self.metadata
                            .write()
                            .await
                            .last_errors
                            .insert(server_name.to_owned(), format!("{first_err:#}"));
                        return Err(first_err);
                    }
                }
            },
            None => {
                let mut fresh =
                    McpClient::connect(server_name, &cfg, &self.workspace_root, &self.sandbox)
                        .await?;
                let out = fresh.call_tool(tool_name, arguments).await?;
                (fresh, out)
            }
        };

        let info = client.server_info().cloned();
        if client.is_alive() {
            *guard = Some(client);
        }
        drop(guard);

        let mut meta = self.metadata.write().await;
        if let Some(info) = info {
            meta.info.insert(server_name.to_owned(), info);
        }
        meta.last_errors.remove(server_name);
        Ok(output)
    }

    /// Dispatch a namespaced `mcp__<server>__<tool>` invocation and return its
    /// redacted, bounded text output.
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
        let meta = self.metadata.read().await;

        for (name, cfg) in &self.config.mcp_servers {
            let connected = if let Some(slot) = slots_snapshot.get(name) {
                if let Ok(mut guard) = slot.try_lock() {
                    guard.as_mut().is_some_and(McpClient::is_alive)
                } else {
                    true
                }
            } else {
                false
            };
            let mut warnings = meta.tool_warnings.get(name).cloned().unwrap_or_default();
            let shadow_marker = format!("'{name}'");
            for w in self.config.warnings() {
                if w.contains(&shadow_marker) {
                    warnings.push(w.clone());
                }
            }
            statuses.push(McpServerStatus {
                name: name.clone(),
                transport: cfg.effective_transport().as_str().to_owned(),
                command: cfg.command.clone(),
                url: cfg.url.as_deref().map(url_without_secrets),
                enabled: cfg.enabled,
                connected,
                timeout_secs: cfg.timeout().as_secs(),
                tool_count: meta.tools.get(name).map_or(0, Vec::len),
                server_info: meta.info.get(name).cloned(),
                last_error: meta.last_errors.get(name).cloned(),
                warnings,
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
