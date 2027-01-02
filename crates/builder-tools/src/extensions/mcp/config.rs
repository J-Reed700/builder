//! MCP server configuration loading, merging, validation, and tool name namespacing.

use crate::{safe_io, security::redact::redact_secrets};
use anyhow::{Context, Result, bail, ensure};
use builder_config::{Gated, SandboxConfig, Secret, trust::MCP_FILE};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, btree_map::Entry},
    fmt,
    path::Path,
    time::Duration,
};
use url::Url;

/// Preferred MCP JSON-RPC protocol version advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
/// Fallback MCP JSON-RPC protocol version used when a server rejects `2025-03-26`.
pub const MCP_FALLBACK_PROTOCOL_VERSION: &str = "2024-11-05";
/// Default per-request deadline in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Maximum allowed per-request deadline in seconds.
pub const MAX_TIMEOUT_SECS: u64 = 300;
/// Maximum `mcp.json` file size (1 MiB).
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
/// Maximum custom HTTP headers configured per remote MCP server.
const MAX_HEADERS_PER_SERVER: usize = 32;

fn default_enabled() -> bool {
    true
}

/// Transport protocol used to communicate with an MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpTransportKind {
    /// Local child process communicating over stdin/stdout JSON-RPC 2.0.
    Stdio,
    /// Modern MCP Streamable HTTP (`2025-03-26`): POST JSON-RPC with JSON or SSE
    /// response stream and `Mcp-Session-Id` session tracking.
    #[serde(alias = "streamable_http", alias = "http")]
    StreamableHttp,
    /// Legacy MCP HTTP+SSE (`2024-11-05`): GET SSE stream providing an `endpoint`
    /// URL for JSON-RPC POST requests.
    Sse,
}

impl McpTransportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::StreamableHttp => "streamable-http",
            Self::Sse => "sse",
        }
    }
}

/// OAuth 2.0 / Bearer token configuration for a remote MCP server.
///
/// Supports static bearer tokens (`access_token` with `Secret` env expansion)
/// as well as automatic token acquisition and refresh against `token_url`
/// using `refresh_token` or `client_credentials` grants.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct McpOAuthConfig {
    /// OAuth 2.0 token endpoint URL (e.g. `https://auth.example.com/oauth/token`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_url: Option<String>,
    /// OAuth client identifier (literal or `env:VAR` / `${VAR}`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<Secret>,
    /// OAuth client secret (literal or `env:VAR` / `${VAR}`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<Secret>,
    /// Static or initial bearer access token (literal or `env:VAR` / `${VAR}`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<Secret>,
    /// OAuth refresh token used to obtain fresh access tokens from `token_url`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<Secret>,
    /// Optional OAuth scopes requested during token exchange.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
}

impl fmt::Debug for McpOAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpOAuthConfig")
            .field("token_url", &self.token_url)
            .field("client_id", &self.client_id.as_ref().map(|_| "[REDACTED]"))
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl PartialEq for McpOAuthConfig {
    fn eq(&self, other: &Self) -> bool {
        self.token_url == other.token_url
            && opt_secret_eq(&self.client_id, &other.client_id)
            && opt_secret_eq(&self.client_secret, &other.client_secret)
            && opt_secret_eq(&self.access_token, &other.access_token)
            && opt_secret_eq(&self.refresh_token, &other.refresh_token)
            && self.scopes == other.scopes
    }
}

impl Eq for McpOAuthConfig {}

impl McpOAuthConfig {
    /// Validate URL syntax and secret reference templates without reading env vars.
    pub fn validate(&self, server_name: &str) -> Result<()> {
        if let Some(token_url) = &self.token_url {
            validate_http_url(
                token_url,
                &format!("MCP server '{server_name}' oauth.token_url"),
            )?;
        }
        for (field, secret) in [
            ("client_id", &self.client_id),
            ("client_secret", &self.client_secret),
            ("access_token", &self.access_token),
            ("refresh_token", &self.refresh_token),
        ] {
            if let Some(secret) = secret {
                secret.validate().with_context(|| {
                    format!("MCP server '{server_name}' has invalid oauth.{field} reference")
                })?;
            }
        }
        let has_static = self.access_token.is_some();
        let has_exchange = self.token_url.is_some()
            && (self.refresh_token.is_some()
                || (self.client_id.is_some() && self.client_secret.is_some()));
        ensure!(
            has_static || has_exchange,
            "MCP server '{server_name}' oauth config must provide access_token, or token_url with refresh_token or client_id+client_secret"
        );
        Ok(())
    }
}

/// Configuration for a single MCP server entry in `mcp.json` (stdio,
/// Streamable HTTP, or legacy SSE).
#[derive(Clone, Deserialize, Serialize)]
pub struct McpServerConfig {
    /// Executable path/name for `stdio` servers (empty for remote HTTP/SSE servers).
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Remote MCP endpoint URL (`http://` or `https://`) for Streamable HTTP or SSE.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Explicit transport kind. Inferred as `stdio` when `command` is set or
    /// `streamable-http` when `url` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<McpTransportKind>,
    /// Custom HTTP headers for remote servers. Values support `Secret` env
    /// expansion (`env:VAR`, `${VAR}`, or `{"env": "VAR"}`) without leaking in logs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, Secret>,
    /// Optional OAuth 2.0 / Bearer token configuration for remote servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<McpOAuthConfig>,
    /// What this stdio server may do beyond the `[sandbox]` policy when the
    /// sandbox is on. Only the user-global `mcp.json` can set it:
    /// [`McpConfig::merge_workspace`] drops it from a workspace's servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxConfig>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            url: None,
            transport: None,
            headers: BTreeMap::new(),
            oauth: None,
            sandbox: None,
            timeout_secs: None,
            enabled: default_enabled(),
        }
    }
}

impl PartialEq for McpServerConfig {
    fn eq(&self, other: &Self) -> bool {
        self.command == other.command
            && self.args == other.args
            && self.env == other.env
            && self.url == other.url
            && self.transport == other.transport
            && self.headers.len() == other.headers.len()
            && self
                .headers
                .iter()
                .zip(other.headers.iter())
                .all(|((k1, v1), (k2, v2))| k1 == k2 && secret_eq(v1, v2))
            && self.oauth == other.oauth
            && self.sandbox == other.sandbox
            && self.timeout_secs == other.timeout_secs
            && self.enabled == other.enabled
    }
}

impl Eq for McpServerConfig {}

impl fmt::Debug for McpServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_env: BTreeMap<&str, &str> = self
            .env
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();
        let redacted_headers: BTreeMap<&str, &str> = self
            .headers
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();
        f.debug_struct("McpServerConfig")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &redacted_env)
            .field("url", &self.url.as_deref().map(url_without_secrets))
            .field("transport", &self.transport)
            .field("headers", &redacted_headers)
            .field("oauth", &self.oauth)
            .field("sandbox", &self.sandbox)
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

    /// Effective transport kind for this server.
    pub fn effective_transport(&self) -> McpTransportKind {
        match self.transport {
            Some(kind) => kind,
            None if self.url.is_some() => McpTransportKind::StreamableHttp,
            None => McpTransportKind::Stdio,
        }
    }

    /// Returns true if this server uses a remote HTTP/SSE transport rather than stdio.
    pub fn is_remote(&self) -> bool {
        !matches!(self.effective_transport(), McpTransportKind::Stdio)
    }
}

/// Merged MCP configuration loaded from user-global and workspace `mcp.json`.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct McpConfig {
    #[serde(rename = "mcpServers", alias = "mcp_servers")]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    /// Non-fatal diagnostics recorded while loading/merging (e.g. a workspace
    /// server ignored because it would shadow a user-global server).
    #[serde(skip)]
    pub warnings: Vec<String>,
}

impl McpConfig {
    /// Parse and validate an `mcp.json` document from a JSON string.
    ///
    /// # Errors
    /// A document that is not one, or any server in it that is not valid.
    pub fn from_json(raw: &str) -> Result<Self> {
        let (config, mut invalid) = Self::read(raw)?;
        match invalid.is_empty() {
            true => Ok(config),
            false => Err(invalid.swap_remove(0).1),
        }
    }

    /// Like [`Self::from_json`], leaving out a server that is not valid, with a
    /// warning that names it: the others still work.
    ///
    /// # Errors
    /// A document that is not an `mcp.json` at all.
    pub fn from_json_valid_servers(raw: &str) -> Result<Self> {
        let (mut config, invalid) = Self::read(raw)?;
        for (name, error) in invalid {
            config.warnings.push(format!(
                "Skipped the MCP server {name:?}: {}",
                redact_secrets(&format!("{error:#}"))
            ));
        }
        Ok(config)
    }

    /// The valid servers of a document, and why each of the others is not.
    fn read(raw: &str) -> Result<(Self, Vec<(String, anyhow::Error)>)> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Document {
            #[serde(rename = "mcpServers", alias = "mcp_servers")]
            mcp_servers: BTreeMap<String, serde_json::Value>,
        }
        let document: Document =
            serde_json::from_str(raw).context("Invalid MCP JSON configuration")?;
        let mut config = Self::default();
        let mut invalid = Vec::new();
        for (name, entry) in document.mcp_servers {
            match read_server(&name, entry, &mut config.warnings) {
                Ok(server) => {
                    config.mcp_servers.insert(name, server);
                }
                Err(error) => invalid.push((name, error)),
            }
        }
        Ok((config, invalid))
    }

    /// Validate all server names, transports, endpoints, headers, and invocations.
    pub fn validate(&self) -> Result<()> {
        for (name, server) in &self.mcp_servers {
            validate_server(name, server)?;
        }
        Ok(())
    }

    /// Merge `override_cfg` into `self` (entries in `override_cfg` win by server name).
    pub fn merge(&mut self, override_cfg: Self) {
        for (name, server) in override_cfg.mcp_servers {
            self.mcp_servers.insert(name, server);
        }
        self.warnings.extend(override_cfg.warnings);
    }

    /// Merge workspace entries into `self` without allowing them to shadow
    /// existing user-global server names. Any attempted shadow is ignored and
    /// recorded in [`Self::warnings`]. So is a workspace server's `sandbox`: a
    /// repository, trusted or not, never loosens the user's sandbox.
    pub fn merge_workspace(&mut self, workspace_cfg: Self) {
        for (name, mut server) in workspace_cfg.mcp_servers {
            match self.mcp_servers.entry(name) {
                Entry::Occupied(occupied) => {
                    self.warnings.push(format!(
                        "Ignored workspace MCP server '{}' from {MCP_FILE} because it would shadow a user-global MCP server",
                        occupied.key()
                    ));
                }
                Entry::Vacant(vacant) => {
                    if server.sandbox.take().is_some() {
                        self.warnings.push(format!(
                            "Ignored the sandbox settings of workspace MCP server '{}' in {MCP_FILE}: only your own mcp.json can give a server more than the sandbox allows",
                            vacant.key()
                        ));
                    }
                    vacant.insert(server);
                }
            }
        }
        self.warnings.extend(workspace_cfg.warnings);
    }

    /// Merge the servers a client, such as an editor over ACP, gave for one
    /// session. They never replace a configured server.
    pub fn merge_client(&mut self, client: Self) {
        for (name, server) in client.mcp_servers {
            match self.mcp_servers.entry(name) {
                Entry::Occupied(taken) => self.warnings.push(format!(
                    "Ignored the client's MCP server '{}': one with that name is configured already",
                    taken.key()
                )),
                Entry::Vacant(free) => {
                    free.insert(server);
                }
            }
        }
        self.warnings.extend(client.warnings);
    }

    /// Non-fatal warnings recorded when loading/merging MCP configuration.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Load and merge MCP configs from the optional `user_config_dir`
    /// (`<dir>/mcp.json`) and the workspace's `.buildog/mcp.json` as the trust
    /// gate read it: `workspace` is [`builder_config::Gate::honored`] for
    /// [`MCP_FILE`], which is nothing for an untrusted workspace. A workspace
    /// file that was refused (a link, too large) is an error.
    ///
    /// Missing files are ignored cleanly. User-global entries take precedence
    /// and cannot be shadowed by workspace entries of the same server name
    /// (matching skills, custom commands, and custom agents). Untrusted
    /// repositories can never configure or connect either stdio or remote MCP
    /// servers.
    pub fn load(user_config_dir: Option<&Path>, workspace: &Gated) -> Result<Self> {
        let mut combined = Self::default();

        if let Some(user_dir) = user_config_dir {
            let user_path = user_dir.join("mcp.json");
            if let Some(cfg) = read_config_file_if_present(user_dir, &user_path)? {
                combined.merge(cfg);
            }
        }

        if let Some(raw) = workspace.text(format_args!("MCP config {MCP_FILE}"))? {
            let cfg = Self::from_json_valid_servers(raw)
                .with_context(|| format!("Failed to parse MCP config {MCP_FILE}"))?;
            combined.merge_workspace(cfg);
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

/// One server of an `mcp.json`. Other clients' files are read as they are:
/// `"disabled": true` turns a server off and `"type"` names its transport. A
/// field that means nothing here is ignored with a warning.
fn read_server(
    name: &str,
    mut entry: serde_json::Value,
    warnings: &mut Vec<String>,
) -> Result<McpServerConfig> {
    const FIELDS: [&str; 10] = [
        "command",
        "args",
        "env",
        "url",
        "transport",
        "headers",
        "oauth",
        "sandbox",
        "timeout_secs",
        "enabled",
    ];
    if let Some(fields) = entry.as_object_mut() {
        if let Some(disabled) = fields.remove("disabled") {
            let disabled = disabled.as_bool().with_context(|| {
                format!("MCP server '{name}' has a 'disabled' that is not true or false")
            })?;
            fields.entry("enabled").or_insert((!disabled).into());
        }
        if let Some(kind) = fields.remove("type") {
            fields.entry("transport").or_insert(kind);
        }
        let unknown = fields
            .keys()
            .filter(|field| !FIELDS.contains(&field.as_str()))
            .map(|field| format!("`{field}`"))
            .collect::<Vec<_>>();
        if !unknown.is_empty() {
            warnings.push(format!(
                "Ignored in MCP server '{name}', which has no such setting: {}",
                unknown.join(", ")
            ));
        }
    }
    let server: McpServerConfig = serde_json::from_value(entry)
        .with_context(|| format!("Invalid configuration of MCP server '{name}'"))?;
    validate_server(name, &server)?;
    Ok(server)
}

fn validate_server(name: &str, server: &McpServerConfig) -> Result<()> {
    validate_server_name(name)?;
    match server.effective_transport() {
        McpTransportKind::Stdio => {
            ensure!(
                server.url.is_none(),
                "MCP stdio server '{name}' cannot set both stdio transport and 'url'"
            );
            ensure!(
                !server.command.trim().is_empty() && server.command.len() <= 1024,
                "MCP server '{name}' command must be non-empty and at most 1024 bytes"
            );
            ensure!(
                server.args.len() <= 64 && server.args.iter().all(|a| a.len() <= 4096),
                "MCP server '{name}' arguments exceed bounds"
            );
            if let Some(sandbox) = &server.sandbox {
                ensure!(
                    sandbox.enabled.is_none(),
                    "MCP server '{name}' cannot set sandbox.enabled; only [sandbox] in the config turns the sandbox on or off"
                );
                sandbox
                    .validate()
                    .with_context(|| format!("MCP server '{name}' has invalid sandbox settings"))?;
            }
        }
        McpTransportKind::StreamableHttp | McpTransportKind::Sse => {
            ensure!(
                server.command.trim().is_empty(),
                "MCP remote server '{name}' cannot specify both 'url' and 'command'"
            );
            ensure!(
                server.sandbox.is_none(),
                "MCP remote server '{name}' cannot set 'sandbox'; it applies to a server started with 'command'"
            );
            let Some(url) = server.url.as_deref() else {
                bail!(
                    "MCP remote server '{name}' requires a 'url' for {} transport",
                    server.effective_transport().as_str()
                );
            };
            validate_http_url(url, &format!("MCP server '{name}' url"))?;
            ensure!(
                server.headers.len() <= MAX_HEADERS_PER_SERVER,
                "MCP server '{name}' exceeds {MAX_HEADERS_PER_SERVER} custom headers"
            );
            for (header_name, secret) in &server.headers {
                validate_header_name(header_name, name)?;
                secret.validate().with_context(|| {
                    format!(
                        "MCP server '{name}' has invalid header '{header_name}' secret reference"
                    )
                })?;
            }
            if let Some(oauth) = &server.oauth {
                oauth.validate(name)?;
            }
        }
    }
    Ok(())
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

/// `raw` as it may be shown: without the user info, query and fragment, where
/// some servers expect an API key.
pub(super) fn url_without_secrets(raw: &str) -> String {
    let Ok(mut url) = Url::parse(raw.trim()) else {
        return "[invalid URL]".to_owned();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

fn validate_http_url(raw: &str, label: &str) -> Result<Url> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= 2048,
        "{label} must be 1..=2048 bytes"
    );
    let parsed = Url::parse(trimmed).with_context(|| format!("{label} is not a valid URL"))?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "{label} must use http:// or https:// scheme"
    );
    ensure!(
        parsed.host_str().is_some_and(|h| !h.is_empty()),
        "{label} must include a host"
    );
    Ok(parsed)
}

fn validate_header_name(name: &str, server_name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && name.len() <= 128,
        "MCP server '{server_name}' header name must be 1..=128 bytes"
    );
    ensure!(
        name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        }),
        "MCP server '{server_name}' has invalid HTTP header name '{name}'"
    );
    Ok(())
}

fn secret_eq(a: &Secret, b: &Secret) -> bool {
    match (a, b) {
        (Secret::Literal(x), Secret::Literal(y)) => x == y,
        (Secret::Environment { env: x }, Secret::Environment { env: y }) => x == y,
        _ => false,
    }
}

fn opt_secret_eq(a: &Option<Secret>, b: &Option<Secret>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => secret_eq(x, y),
        (None, None) => true,
        _ => false,
    }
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
    let cfg = McpConfig::from_json_valid_servers(&raw)
        .with_context(|| format!("Failed to parse MCP config {}", path.display()))?;
    Ok(Some(cfg))
}
