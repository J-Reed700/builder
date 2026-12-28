//! MCP server configuration loading, merging, validation, and tool name namespacing.

use crate::safe_io;
use anyhow::{Context, Result, ensure};
use builder_config::{Gated, trust::MCP_FILE};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, path::Path, time::Duration};

/// Default MCP JSON-RPC protocol version advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
/// Default per-request deadline in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Maximum allowed per-request deadline in seconds.
pub const MAX_TIMEOUT_SECS: u64 = 300;
/// Maximum `mcp.json` file size (1 MiB).
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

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
    let symlink_err = format!("MCP config file cannot be a symlink: {}", path.display());
    let not_regular_err = format!("MCP config path is not a regular file: {}", path.display());
    let changed_err = format!("MCP config changed after verification: {}", path.display());
    let size_err = format!("MCP config exceeds 1 MiB limit: {}", path.display());
    let Some(raw) = safe_io::read_optional_regular_utf8(
        path,
        MAX_CONFIG_BYTES,
        &symlink_err,
        &not_regular_err,
        &changed_err,
        &size_err,
    )
    .with_context(|| format!("Failed to read MCP config {}", path.display()))?
    else {
        return Ok(None);
    };
    let cfg = McpConfig::from_json(&raw)
        .with_context(|| format!("Failed to parse MCP config {}", path.display()))?;
    Ok(Some(cfg))
}
