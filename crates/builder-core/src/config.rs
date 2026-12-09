pub mod import;
pub mod location;
pub mod overrides;
pub mod pipeline;
pub use overrides::{
    OverrideAction, ProfileOverrides, describe_profile_setting, displayed_keys, supported_keys,
};
pub use pipeline::PipelineSettings;
mod secret;
pub use secret::Secret;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    pub pipeline: PipelineSettings,
    /// Wire protocol spoken by `base_url`. See [`Api`].
    #[serde(skip_serializing_if = "Api::is_default")]
    pub api: Api,
    pub base_url: String,
    pub model: String,
    pub api_key_env: Option<String>,
    pub api_key: Option<Secret>,
    pub headers: BTreeMap<String, Secret>,
    pub roles: Vec<ModelRole>,
    /// Optional swap-minimizing macro-phase model/profile routing
    /// (`planner` → single swap → `implementer`, plus optional cloud `reviewer`).
    #[serde(default, skip_serializing_if = "RoleRouting::is_empty")]
    pub routing: RoleRouting,
    pub completion: CompletionOptions,
    pub extra_body: BTreeMap<String, serde_json::Value>,
    pub stream: bool,
    /// Ask streamed OpenAI-compatible responses to include token usage
    /// (`stream_options.include_usage`), which calibrates the context budget.
    /// Set false for servers that reject `stream_options`. Anthropic always
    /// reports usage, so this does not apply there. Turning it off leaves the
    /// estimate uncalibrated at the conservative byte count (about twice the
    /// real prompt), so automatic compaction starts earlier.
    pub stream_usage: bool,
    pub tools: bool,
    pub context_tokens: usize,
    pub max_output_tokens: usize,
    pub auto_compact: bool,
    pub compact_at_percent: u8,
    pub max_attempts: u32,
    pub connect_timeout_secs: u64,
    pub idle_timeout_secs: u64,
    pub request_timeout_secs: u64,
    /// Whether earlier-turn reasoning is sent back with the history. See
    /// [`ReasoningHistory`].
    pub reasoning_history: ReasoningHistory,
}
impl Default for Profile {
    fn default() -> Self {
        Self {
            pipeline: PipelineSettings::default(),
            api: Api::default(),
            base_url: "http://localhost:11434/v1".into(),
            model: "qwen3:8b".into(),
            api_key_env: None,
            api_key: None,
            headers: BTreeMap::new(),
            roles: vec![ModelRole::Chat],
            routing: RoleRouting::default(),
            completion: CompletionOptions::default(),
            extra_body: BTreeMap::new(),
            stream: true,
            stream_usage: true,
            tools: true,
            context_tokens: 65536,
            max_output_tokens: 16384,
            auto_compact: true,
            compact_at_percent: 75,
            max_attempts: 5,
            connect_timeout_secs: 10,
            idle_timeout_secs: 300,
            request_timeout_secs: 900,
            reasoning_history: ReasoningHistory::Strip,
        }
    }
}
/// The request/response protocol a profile's endpoint speaks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Api {
    /// OpenAI-compatible `/chat/completions` (llama.cpp, Ollama, vLLM, gateways).
    #[default]
    OpenAi,
    /// Anthropic Messages API (`/messages`). Authenticates with a Claude API
    /// key (`x-api-key`) or a Claude Pro/Max OAuth token (`sk-ant-oat…`, sent
    /// as a bearer token with the OAuth beta), the same way pi and Claude Code
    /// do. Without a profile credential, `ANTHROPIC_OAUTH_TOKEN` and then
    /// `ANTHROPIC_API_KEY` are used.
    Anthropic,
}
impl Api {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}
/// Default endpoint for [`Api::Anthropic`] profiles.
pub const ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com/v1";

/// What happens to an assistant turn's reasoning when the history goes back
/// to the server.
///
/// Reasoning is stored with the transcript either way. Sent back, it is
/// usually most of the prompt in a long run (several times the visible output
/// per round), and it buys no prompt-cache reuse: request-only context trails
/// the durable history, so the server's cached prefix ends before the turn it
/// just generated and that turn is re-processed whether or not it carries its
/// reasoning. Some servers also reject the field.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningHistory {
    /// Return `reasoning_content` with each assistant turn. Token estimates,
    /// and so automatic compaction, then count it.
    Send,
    /// Keep the history to visible output. `auto`, the earlier default that
    /// sent reasoning to llama.cpp, is read as this.
    #[default]
    #[serde(alias = "auto")]
    Strip,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelRole {
    Chat,
    Edit,
    Apply,
    Embed,
    Autocomplete,
    Rerank,
}

/// Target profile and/or model for a macro-phase orchestration role.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoleTarget {
    /// Optional profile name from `config.profiles` (e.g. `"claude"` for cloud escalation).
    /// When `None`, stays on the active profile's endpoint and switches only `model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Optional model override for this role. When `None` and `profile` is set,
    /// uses that target profile's configured `model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl RoleTarget {
    pub fn is_empty(&self) -> bool {
        self.profile.is_none() && self.model.is_none()
    }

    pub fn validate(&self, role_name: &str) -> Result<()> {
        ensure!(
            !self.is_empty(),
            "routing.{role_name} must specify at least one of profile or model"
        );
        if let Some(profile) = &self.profile {
            ensure!(
                !profile.trim().is_empty(),
                "routing.{role_name}.profile cannot be empty"
            );
        }
        if let Some(model) = &self.model {
            ensure!(
                !model.trim().is_empty(),
                "routing.{role_name}.model cannot be empty"
            );
        }
        Ok(())
    }
}

/// Optional swap-minimizing macro-phase routing configuration for a [`Profile`].
///
/// Existing configs without `[profiles.<name>.routing]` default to empty and
/// preserve single-model behavior identically.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoleRouting {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planner: Option<RoleTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub implementer: Option<RoleTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<RoleTarget>,
    /// Automatically escalate to `reviewer` (typically a cloud profile, which
    /// leaves the local model loaded) when repeated stall recovery triggers.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub escalate_on_stall: bool,
}

impl RoleRouting {
    pub fn is_empty(&self) -> bool {
        self.planner.is_none()
            && self.implementer.is_none()
            && self.reviewer.is_none()
            && !self.escalate_on_stall
    }

    pub fn is_configured(&self) -> bool {
        self.planner.is_some() || self.implementer.is_some() || self.reviewer.is_some()
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(target) = &self.planner {
            target.validate("planner")?;
        }
        if let Some(target) = &self.implementer {
            target.validate("implementer")?;
        }
        if let Some(target) = &self.reviewer {
            target.validate("reviewer")?;
        }
        Ok(())
    }
}

/// Config-level tool and shell command prefix allowlists.
///
/// Never overrides `ApprovalMode::ReadOnly`; only auto-approves matching
/// actions when interactive confirmation (`ApprovalMode::Ask`) would prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionsConfig {
    /// Shell command prefixes allowed without prompting (e.g. `["cargo test", "git status"]`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_shell_prefixes: Vec<String>,
    /// Canonical tool names allowed without prompting (e.g. `["edit_file", "write_file"]`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_tools: Vec<String>,
}

impl PermissionsConfig {
    pub fn is_empty(&self) -> bool {
        self.allow_shell_prefixes.is_empty() && self.allow_tools.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompletionOptions {
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<u32>,
    pub min_p: Option<f64>,
    pub presence_penalty: Option<f64>,
    pub frequency_penalty: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stop: Vec<String>,
}

/// Whether a request lets the model call the tools it is sent. `None` keeps
/// the definitions in the request and asks the server not to use them, so the
/// tool-definition prefix stays the same; Anthropic counts a change of
/// `tool_choice` against its cached message content, so a request that flips
/// it re-reads the conversation. A server that rejects the field gets the
/// request again without it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
}

/// Request-scoped runtime configuration separated from immutable HTTP transport
/// settings (`api`, `base_url`, credentials, headers, and client timeouts).
///
/// Keeping these separate gives `Agent` and `Endpoint` a single source of truth
/// for per-request model/budget/sampling choices without rebuilding
/// `reqwest::Client` on `/model`, `/set`, or `/settings`.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRuntimeConfig {
    /// Whether this request lets the model call the tools it is sent. Not a
    /// profile setting: a run withholds tools for a forced conclusion.
    pub tool_choice: ToolChoice,
    pub model: String,
    pub stream: bool,
    pub stream_usage: bool,
    pub tools: bool,
    pub context_tokens: usize,
    pub max_output_tokens: usize,
    pub max_attempts: u32,
    pub reasoning_history: ReasoningHistory,
    pub completion: CompletionOptions,
    pub extra_body: BTreeMap<String, serde_json::Value>,
}

impl SessionRuntimeConfig {
    pub fn from_profile(profile: &Profile) -> Self {
        Self {
            tool_choice: ToolChoice::Auto,
            model: profile.model.clone(),
            stream: profile.stream,
            stream_usage: profile.stream_usage,
            tools: profile.tools,
            context_tokens: profile.context_tokens,
            max_output_tokens: profile.max_output_tokens,
            max_attempts: profile.max_attempts,
            reasoning_history: profile.reasoning_history,
            completion: profile.completion.clone(),
            extra_body: profile.extra_body.clone(),
        }
    }

    pub fn sends_reasoning(&self) -> bool {
        self.reasoning_history == ReasoningHistory::Send
    }
}

impl From<&Profile> for SessionRuntimeConfig {
    fn from(profile: &Profile) -> Self {
        Self::from_profile(profile)
    }
}
impl Profile {
    pub fn supports_chat(&self) -> bool {
        self.roles
            .iter()
            .any(|r| matches!(r, ModelRole::Chat | ModelRole::Edit | ModelRole::Apply))
    }

    pub fn sends_reasoning(&self) -> bool {
        self.reasoning_history == ReasoningHistory::Send
    }

    pub fn validate(&self) -> Result<()> {
        self.pipeline.validate()?;
        self.routing.validate()?;
        validate_base_url(&self.base_url)?;
        ensure!(!self.model.trim().is_empty(), "Model cannot be empty");
        ensure!(
            (1..=20).contains(&self.max_attempts),
            "max_attempts must be between 1 and 20"
        );
        ensure!(
            self.max_output_tokens > 0
                && self.context_tokens.saturating_sub(self.max_output_tokens) > 1024,
            "Context budget must exceed output budget by more than 1024 tokens"
        );
        ensure!(
            (50..=90).contains(&self.compact_at_percent),
            "compact_at_percent must be between 50 and 90"
        );
        ensure!(
            self.connect_timeout_secs > 0
                && self.idle_timeout_secs > 0
                && self.request_timeout_secs > 0,
            "Timeouts must be positive"
        );
        ensure!(
            self.api_key.is_none() || self.api_key_env.is_none(),
            "Use either api_key or api_key_env, not both"
        );
        ensure!(
            !self.roles.is_empty(),
            "A model must have at least one role"
        );
        for (value, min, max, name) in [
            (self.completion.temperature, 0.0, 2.0, "temperature"),
            (self.completion.top_p, 0.0, 1.0, "top_p"),
            (self.completion.min_p, 0.0, 1.0, "min_p"),
            (
                self.completion.presence_penalty,
                -2.0,
                2.0,
                "presence_penalty",
            ),
            (
                self.completion.frequency_penalty,
                -2.0,
                2.0,
                "frequency_penalty",
            ),
        ] {
            ensure!(
                value.is_none_or(|v| v.is_finite() && (min..=max).contains(&v)),
                "Invalid {name} range"
            );
        }
        let mut header_names = std::collections::BTreeSet::new();
        for (name, value) in &self.headers {
            ensure!(
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)),
                "Invalid custom header name"
            );
            let lower = name.to_ascii_lowercase();
            ensure!(
                header_names.insert(lower.clone()),
                "Duplicate custom header (names are case-insensitive)"
            );
            ensure!(
                !matches!(
                    lower.as_str(),
                    "host" | "content-length" | "transfer-encoding" | "connection"
                ),
                "Custom headers cannot override HTTP routing or framing"
            );
            if let Secret::Literal(value) = value {
                ensure!(
                    !value.bytes().any(|b| b == 127 || (b < 32 && b != b'\t')),
                    "Invalid custom header value; expected a single-line HTTP header"
                );
            }
        }
        for name in self.extra_body.keys() {
            validate_extra_body_key(name)?;
        }
        Ok(())
    }
    pub fn endpoint(&self, suffix: &str) -> String {
        format!("{}/{}", self.base_url.trim_end_matches('/'), suffix)
    }
}

pub(crate) fn validate_base_url(base_url: &str) -> Result<()> {
    let url = url::Url::parse(base_url).context("Invalid endpoint URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
        "Endpoint must be an HTTP(S) URL"
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Keep credentials and query parameters out of base_url; use api_key_env"
    );
    Ok(())
}

pub(crate) fn validate_extra_body_key(name: &str) -> Result<()> {
    ensure!(
        !matches!(
            name,
            "model"
                | "messages"
                | "stream"
                | "stream_options"
                | "tools"
                | "tool_choice"
                | "max_tokens"
                | "max_completion_tokens"
                | "n"
                | "system"
        ),
        "extra_body cannot override protocol field {name}"
    );
    Ok(())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingBackend {
    #[default]
    Local,
    Remote,
    Lexical,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemorySettings {
    pub enabled: bool,
    pub embedding_profile: Option<String>,
    /// Optional dedicated profile for background memory extraction (avoids sharing
    /// a single-slot local GPU KV cache or triggering `llama-gate` swaps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extraction_profile: Option<String>,
    pub embedding_backend: EmbeddingBackend,
    pub local_model_dir: Option<std::path::PathBuf>,
    pub query_prefix: String,
    pub document_prefix: String,
    /// Change when the serving weights change under the same model name.
    pub embedding_revision: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub memory: MemorySettings,
    #[serde(default, skip_serializing_if = "PermissionsConfig::is_empty")]
    pub permissions: PermissionsConfig,
    /// Canonical workspace roots whose `.builder/hooks.toml` and
    /// `.builder/mcp.json` Builder may honor. Both files run commands, so a
    /// cloned repository's copies are ignored until the user lists it here.
    /// Only this user-global file can grant trust.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_workspaces: Vec<PathBuf>,
    pub default_profile: String,
    pub profiles: BTreeMap<String, Profile>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            memory: MemorySettings::default(),
            permissions: PermissionsConfig::default(),
            trusted_workspaces: Vec::new(),
            default_profile: "local".into(),
            profiles: BTreeMap::from([("local".into(), Profile::default())]),
        }
    }
}
/// Holds the advisory lock from [`Config::lock`]; dropping it closes the file,
/// which releases the lock.
#[derive(Debug)]
pub struct ConfigLock {
    _file: std::fs::File,
}
impl Config {
    pub fn load(home: &Path) -> Result<Self> {
        let path = home.join("config.toml");
        if !path.exists() {
            return Ok(Self::default());
        }
        let source = location::read_source(&path)?;
        // Parser diagnostics can quote credential-bearing source lines.
        let config: Self = toml::from_str(&source).map_err(|_| anyhow::anyhow!("Invalid config: {} (TOML syntax or unsupported field/type; source hidden to protect credentials)", path.display()))?;
        config
            .validate_references()
            .with_context(|| format!("Invalid config: {}", path.display()))?;
        Ok(config)
    }
    /// Every setting that names another profile must name one that exists, so a
    /// typo fails when the config loads instead of when a role, memory
    /// extraction or embedding first needs it.
    fn validate_references(&self) -> Result<()> {
        for (name, profile) in &self.profiles {
            let routing = &profile.routing;
            for (role, target) in [
                ("planner", &routing.planner),
                ("implementer", &routing.implementer),
                ("reviewer", &routing.reviewer),
            ] {
                if let Some(target_profile) = target.as_ref().and_then(|t| t.profile.as_ref()) {
                    ensure!(
                        self.profiles.contains_key(target_profile),
                        "profiles.{name}.routing.{role}.profile names unknown profile '{target_profile}'"
                    );
                }
            }
        }
        // Extraction trims and ignores a blank name; embedding looks it up as written.
        let extraction = self
            .memory
            .extraction_profile
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        for (setting, name) in [
            ("memory.extraction_profile", extraction),
            (
                "memory.embedding_profile",
                self.memory.embedding_profile.as_deref(),
            ),
        ] {
            if let Some(name) = name {
                ensure!(
                    self.profiles.contains_key(name),
                    "{setting} names unknown profile '{name}'"
                );
            }
        }
        Ok(())
    }
    /// SHA-256 digest of the exact bytes of `config.toml`, or `None` when the
    /// file does not exist. Two reads that return the same digest saw the same
    /// file, comments and formatting included.
    pub fn source_digest(home: &Path) -> Result<Option<String>> {
        match location::read_source(&home.join("config.toml")) {
            Ok(source) => Ok(Some(crate::memory::digest(source.as_bytes()))),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
    /// Take the exclusive advisory lock that serializes read-modify-write
    /// cycles of `config.toml` across processes. A plain [`Config::save`] is
    /// atomic but does not take it; hold the lock from the read you compare
    /// against until the save. Waits briefly, then fails rather than hang.
    pub fn lock(home: &Path) -> Result<ConfigLock> {
        use fs2::FileExt;
        ensure_home(home)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(home.join("config.lock"))?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(ConfigLock { _file: file }),
                Err(error)
                    if error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(error)
                    if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
                {
                    bail!("Another Builder process is updating config.toml; retry the command")
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    pub fn save(&self, home: &Path) -> Result<()> {
        let source = toml::to_string_pretty(self)?;
        ensure!(
            source.len() <= 1024 * 1024,
            "Config exceeds the 1 MiB limit; existing config unchanged"
        );
        ensure_home(home)?;
        let tmp = home.join(format!("config-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| -> Result<()> {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(source.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&tmp, home.join("config.toml"))?;
            #[cfg(unix)]
            std::fs::File::open(home)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result?;
        Ok(())
    }
    pub fn redacted(&self) -> Self {
        let mut result = self.clone();
        for profile in result.profiles.values_mut() {
            profile.api_key = profile.api_key.as_ref().map(Secret::redacted);
            for value in profile.headers.values_mut() {
                *value = value.redacted();
            }
        }
        result
    }
    pub fn profile(&self, name: Option<&str>) -> Result<(String, Profile)> {
        let name = name.unwrap_or(&self.default_profile);
        match self.profiles.get(name) {
            Some(profile) => {
                profile.validate()?;
                Ok((name.into(), profile.clone()))
            }
            None => bail!("Unknown profile '{name}'. Use builder config add."),
        }
    }
}
pub(crate) fn ensure_home(home: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(home)?;
    Ok(())
}
pub fn home(override_path: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = override_path {
        return Ok(path);
    }
    let dirs = directories::ProjectDirs::from("dev", "builder", "builder")
        .context("Cannot find data directory; set BUILDER_HOME")?;
    Ok(dirs.data_local_dir().to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_without_routing_or_permissions_remains_compatible() {
        let legacy = r#"
default_profile = "local"

[profiles.local]
base_url = "http://127.0.0.1:8080/v1"
model = "qwen4-27b"
roles = ["chat"]
"#;
        let parsed: Config = toml::from_str(legacy).expect("legacy config should parse");
        assert!(parsed.permissions.is_empty());
        assert!(parsed.profiles["local"].routing.is_empty());
        parsed.profiles["local"].validate().unwrap();
        let rendered = toml::to_string_pretty(&parsed).unwrap();
        assert!(!rendered.contains("[permissions]"));
        assert!(!rendered.contains(".routing]"));
    }

    #[test]
    fn trusted_workspaces_round_trip_and_stay_out_of_default_files() {
        let parsed: Config = toml::from_str(
            "trusted_workspaces = [\"/work/repo\"]\ndefault_profile = \"local\"\n[profiles.local]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n",
        )
        .unwrap();
        assert_eq!(parsed.trusted_workspaces, [PathBuf::from("/work/repo")]);
        assert!(
            toml::to_string_pretty(&parsed)
                .unwrap()
                .contains("trusted_workspaces")
        );
        assert!(
            !toml::to_string_pretty(&Config::default())
                .unwrap()
                .contains("trusted_workspaces")
        );
    }

    #[test]
    fn routing_and_permissions_toml_round_trip_and_validate() {
        let toml_src = r#"
default_profile = "local"

[permissions]
allow_shell_prefixes = ["cargo test", "git status"]
allow_tools = ["edit_file"]

[profiles.local]
base_url = "http://127.0.0.1:8080/v1"
model = "qwen4-27b"
roles = ["chat"]

[profiles.local.routing]
escalate_on_stall = true

[profiles.local.routing.planner]
model = "qwen4-27b"

[profiles.local.routing.implementer]
model = "qwen4-35b-a3b"

[profiles.local.routing.reviewer]
profile = "claude"

[profiles.claude]
api = "anthropic"
base_url = "https://api.anthropic.com/v1"
model = "claude-sonnet-4-5"
roles = ["chat"]
"#;
        let parsed: Config = toml::from_str(toml_src).expect("routing+permissions should parse");
        assert_eq!(
            parsed.permissions.allow_shell_prefixes,
            vec!["cargo test", "git status"]
        );
        assert_eq!(parsed.permissions.allow_tools, vec!["edit_file"]);
        let routing = &parsed.profiles["local"].routing;
        assert!(routing.escalate_on_stall);
        assert_eq!(
            routing.planner.as_ref().and_then(|t| t.model.as_deref()),
            Some("qwen4-27b")
        );
        assert_eq!(
            routing
                .implementer
                .as_ref()
                .and_then(|t| t.model.as_deref()),
            Some("qwen4-35b-a3b")
        );
        assert_eq!(
            routing.reviewer.as_ref().and_then(|t| t.profile.as_deref()),
            Some("claude")
        );
        parsed.profiles["local"].validate().unwrap();

        // Empty RoleTarget fails validation.
        let mut invalid = parsed.profiles["local"].clone();
        invalid.routing.planner = Some(RoleTarget::default());
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn load_rejects_references_to_profiles_that_do_not_exist() {
        let load = |extra: &str, profile_extra: &str| {
            let home = tempfile::tempdir().unwrap();
            let source = format!(
                "default_profile = \"local\"\n{extra}\n[profiles.local]\n{profile_extra}\n"
            );
            std::fs::write(home.path().join("config.toml"), source).unwrap();
            Config::load(home.path())
        };
        assert!(load("", "").is_ok());

        let err = load("", "[profiles.local.routing.planner]\nprofile = \"clod\"").unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("routing.planner.profile") && message.contains("'clod'"),
            "{message}"
        );

        let message = format!(
            "{:#}",
            load("[memory]\nextraction_profile = \"nope\"", "").unwrap_err()
        );
        assert!(message.contains("memory.extraction_profile") && message.contains("'nope'"));

        let message = format!(
            "{:#}",
            load("[memory]\nembedding_profile = \"nope\"", "").unwrap_err()
        );
        assert!(message.contains("memory.embedding_profile"), "{message}");

        // A blank extraction profile means "share the chat profile", as at runtime.
        assert!(load("[memory]\nextraction_profile = \"  \"", "").is_ok());
    }
}
