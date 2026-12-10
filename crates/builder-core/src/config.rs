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

    /// The configured targets with their role names, in role order.
    pub fn targets(&self) -> impl Iterator<Item = (&'static str, &RoleTarget)> {
        [
            ("planner", &self.planner),
            ("implementer", &self.implementer),
            ("reviewer", &self.reviewer),
        ]
        .into_iter()
        .filter_map(|(role, target)| target.as_ref().map(|target| (role, target)))
    }

    pub fn validate(&self) -> Result<()> {
        self.targets()
            .try_for_each(|(role, target)| target.validate(role))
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
/// The exact bytes of `config.toml` a [`Config`] was parsed from, as a digest
/// (`None` when there was no file). [`Config::update`] refuses to write over a
/// file whose bytes differ, whatever the difference: a comment edit counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigBaseline(Option<String>);

impl ConfigBaseline {
    fn of(source: Option<&str>) -> Self {
        Self(source.map(|source| crate::memory::digest(source.as_bytes())))
    }
}

impl Config {
    pub fn load(home: &Path) -> Result<Self> {
        Self::load_with_baseline(home).map(|(config, _)| config)
    }

    /// Load the config together with the baseline of the bytes that were
    /// parsed: the file is read once, so no edit can fall between the two.
    ///
    /// Loading does not check that profile references resolve, so a config
    /// with a dangling one can still be loaded and repaired with
    /// `builder config`; see [`Config::check_references`].
    pub fn load_with_baseline(home: &Path) -> Result<(Self, ConfigBaseline)> {
        let path = home.join("config.toml");
        let source = match location::read_source(&path) {
            Ok(source) => Some(source),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        let config = match &source {
            // Parser diagnostics can quote credential-bearing source lines.
            Some(source) => toml::from_str(source).map_err(|_| anyhow::anyhow!("Invalid config: {} (TOML syntax or unsupported field/type; source hidden to protect credentials)", path.display()))?,
            None => Self::default(),
        };
        Ok((config, ConfigBaseline::of(source.as_deref())))
    }

    /// Every profile this run will use through a setting must exist. Call it
    /// where an agent starts, with the profile it starts on: only the
    /// references that run follows are checked, so one that nothing reads (an
    /// embedding profile under another backend, the routing of a profile that
    /// is not selected) never blocks it. The error names the setting and how
    /// to fix it.
    pub fn check_references(&self, profile_name: &str) -> Result<()> {
        let missing = |setting: String, name: &str| {
            let known = self.profiles.keys().cloned().collect::<Vec<_>>().join(", ");
            anyhow::anyhow!(
                "{setting} names unknown profile '{name}'. Add it with `builder config add {name} --base-url <URL> --model <MODEL>`, or point the setting at one of: {known}"
            )
        };
        if let Some(profile) = self.profiles.get(profile_name) {
            for (role, target) in profile.routing.targets() {
                if let Some(target) = target.profile.as_deref()
                    && !self.profiles.contains_key(target)
                {
                    return Err(missing(
                        format!("profiles.{profile_name}.routing.{role}.profile"),
                        target,
                    ));
                }
            }
        }
        if !self.memory.enabled {
            return Ok(());
        }
        // Extraction trims and ignores a blank name; embedding looks it up as written.
        let extraction = self
            .memory
            .extraction_profile
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let embedding = (self.memory.embedding_backend == EmbeddingBackend::Remote)
            .then_some(self.memory.embedding_profile.as_deref())
            .flatten();
        for (setting, name) in [
            ("memory.extraction_profile", extraction),
            ("memory.embedding_profile", embedding),
        ] {
            if let Some(name) = name
                && !self.profiles.contains_key(name)
            {
                return Err(missing(setting.into(), name));
            }
        }
        Ok(())
    }

    /// The one way to change `config.toml`: under an exclusive lock held from
    /// the read to the write, check the file is still what `baseline` says
    /// (when the caller has one), apply `mutate` to the config as it is now,
    /// and replace the file atomically. `self` becomes the saved config and
    /// `baseline` the saved bytes. A `mutate` that changes nothing writes
    /// nothing, so a no-op never reformats a hand-edited file; a missing file
    /// is created either way. The write renders the parsed config, so comments
    /// in the file are not preserved.
    ///
    /// When the update fails, whether because the file changed since
    /// `baseline`, `mutate` refused, or the write failed, the file's current
    /// contents are loaded into `self` and `baseline`, so retrying the command
    /// starts from what is on disk.
    pub fn update<T>(
        &mut self,
        home: &Path,
        mut baseline: Option<&mut ConfigBaseline>,
        mutate: impl FnOnce(&mut Config) -> Result<T>,
    ) -> Result<T> {
        let _lock = Self::lock(home)?;
        let (latest, current) = Self::load_with_baseline(home)?;
        if let Some(expected) = baseline.as_deref_mut()
            && *expected != current
        {
            *self = latest;
            *expected = current;
            bail!("config.toml changed elsewhere; its new contents were loaded, retry the command");
        }
        let mut staged = latest.clone();
        let saved = (|| {
            let before = toml::to_string_pretty(&staged)?;
            let output = mutate(&mut staged)?;
            let after = toml::to_string_pretty(&staged)?;
            if after != before || current.0.is_none() {
                Self::write(home, &after)?;
                return Ok((output, Some(after)));
            }
            Ok((output, None))
        })();
        match saved {
            Ok((output, written)) => {
                if let (Some(baseline), Some(after)) = (baseline, written) {
                    *baseline = ConfigBaseline::of(Some(&after));
                }
                *self = staged;
                Ok(output)
            }
            // Whatever refused the edit (a conflict the caller detected, a
            // validation, the write), the caller's copy was what it was based
            // on, so it must start again from the file as it is.
            Err(error) => {
                *self = latest;
                if let Some(baseline) = baseline {
                    *baseline = current;
                }
                Err(error)
            }
        }
    }

    /// Take the exclusive advisory lock that serializes writes of
    /// `config.toml` across processes, waiting briefly before failing rather
    /// than hanging. Released when the returned file is dropped.
    fn lock(home: &Path) -> Result<std::fs::File> {
        use fs2::FileExt;
        ensure_home(home)?;
        let file = crate::lockfile::private_lock_options().open(home.join("config.lock"))?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(file),
                Err(error) if crate::lockfile::lock_contended(&error) => {
                    ensure!(
                        std::time::Instant::now() < deadline,
                        "Another Builder process is updating config.toml; retry the command"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Write this config as `config.toml` without taking the lock or checking
    /// what is on disk, for fixtures that build a config from scratch. It
    /// exists only in tests; the application changes the file with
    /// [`Config::update`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn save(&self, home: &Path) -> Result<()> {
        Self::write(home, &toml::to_string_pretty(self)?)
    }

    fn write(home: &Path, source: &str) -> Result<()> {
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
            // The file has changed once the rename has happened, so a
            // directory that cannot be flushed afterwards is not a failed
            // write: the new config is in place, only its survival of a crash
            // is in doubt.
            let _unflushed = crate::atomic_file::replace_file(&tmp, &home.join("config.toml"))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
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
    /// The profile an agent starts on, resolved by `name` (the default when
    /// `None`) with every reference it will follow checked: the one way every
    /// start (a run, a schedule, a remote run, `/profile`) gets its profile.
    pub fn profile_for_run(&self, name: Option<&str>) -> Result<(String, Profile)> {
        let (name, profile) = self.profile(name)?;
        self.check_references(&name)?;
        Ok((name, profile))
    }

    pub fn profile(&self, name: Option<&str>) -> Result<(String, Profile)> {
        let name = name.unwrap_or(&self.default_profile);
        match self.profiles.get(name) {
            Some(profile) => {
                profile.validate()?;
                Ok((name.into(), profile.clone()))
            }
            None => {
                let known = self.profiles.keys().cloned().collect::<Vec<_>>().join(", ");
                bail!(
                    "Unknown profile '{name}'. Available profiles: {known}. Use builder config add."
                )
            }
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

    fn config_from(source: &str) -> Config {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("config.toml"), source).unwrap();
        Config::load(home.path()).expect("loading never checks references")
    }

    #[test]
    fn a_dangling_reference_still_loads_so_the_config_commands_can_repair_it() {
        let config = config_from(
            "default_profile = \"local\"\n[memory]\nenabled = true\nextraction_profile = \"nope\"\n[profiles.local]\n[profiles.local.routing.planner]\nprofile = \"clod\"\n",
        );
        assert!(config.check_references("local").is_err());
    }

    #[test]
    fn check_references_names_the_setting_the_profile_and_the_fix() {
        let config = config_from(
            "default_profile = \"local\"\n[profiles.local]\n[profiles.local.routing.planner]\nprofile = \"clod\"\n[profiles.claude]\n",
        );
        let message = format!("{:#}", config.check_references("local").unwrap_err());
        assert!(
            message.contains("profiles.local.routing.planner.profile")
                && message.contains("'clod'")
                && message.contains("builder config add clod")
                && message.contains("claude, local"),
            "{message}"
        );
        // Only the routing of the profile the run starts on is followed.
        config.check_references("claude").unwrap();
    }

    #[test]
    fn a_profile_for_a_run_is_resolved_with_its_references_checked() {
        let config = config_from(
            "default_profile = \"local\"\n[profiles.local]\n[profiles.local.routing.planner]\nprofile = \"clod\"\n[profiles.claude]\n",
        );
        // The profile itself is fine; what it points at is not.
        config.profile(Some("local")).unwrap();
        let message = format!("{:#}", config.profile_for_run(None).unwrap_err());
        assert!(message.contains("'clod'"), "{message}");
        let (name, _) = config.profile_for_run(Some("claude")).unwrap();
        assert_eq!(name, "claude");
        let message = format!("{:#}", config.profile_for_run(Some("ghost")).unwrap_err());
        assert!(
            message.contains("Unknown profile 'ghost'") && message.contains("claude, local"),
            "{message}"
        );
    }

    #[test]
    fn check_references_skips_settings_the_run_never_reads() {
        let memory = |settings: &str| {
            config_from(&format!(
                "default_profile = \"local\"\n[memory]\n{settings}\n[profiles.local]\n"
            ))
        };
        // A leftover embedding profile is unread unless the backend is remote.
        for backend in ["local", "lexical"] {
            memory(&format!(
                "enabled = true\nembedding_backend = \"{backend}\"\nembedding_profile = \"nope\""
            ))
            .check_references("local")
            .unwrap();
        }
        let message = format!(
            "{:#}",
            memory("enabled = true\nembedding_backend = \"remote\"\nembedding_profile = \"nope\"")
                .check_references("local")
                .unwrap_err()
        );
        assert!(
            message.contains("memory.embedding_profile") && message.contains("'nope'"),
            "{message}"
        );

        let message = format!(
            "{:#}",
            memory("enabled = true\nextraction_profile = \"nope\"")
                .check_references("local")
                .unwrap_err()
        );
        assert!(message.contains("memory.extraction_profile"), "{message}");
        // A blank extraction profile means "share the chat profile", as at runtime.
        memory("enabled = true\nextraction_profile = \"  \"")
            .check_references("local")
            .unwrap();
        // Nothing reads memory settings while memory is off.
        memory("extraction_profile = \"nope\"")
            .check_references("local")
            .unwrap();
    }

    fn saved_default(home: &Path) -> (Config, ConfigBaseline) {
        Config::default().save(home).unwrap();
        Config::load_with_baseline(home).unwrap()
    }

    #[test]
    fn the_baseline_is_the_digest_of_the_bytes_that_were_parsed() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(
            Config::load_with_baseline(home.path()).unwrap().1,
            ConfigBaseline(None)
        );
        let (_, baseline) = saved_default(home.path());
        let bytes = std::fs::read(home.path().join("config.toml")).unwrap();
        assert_eq!(baseline.0, Some(crate::memory::digest(&bytes)));
    }

    #[test]
    fn update_saves_the_edit_and_moves_the_baseline_to_the_saved_bytes() {
        let home = tempfile::tempdir().unwrap();
        let (mut config, mut baseline) = saved_default(home.path());
        config
            .update(home.path(), Some(&mut baseline), |latest| {
                latest.profiles.get_mut("local").unwrap().model = "qwen4".into();
                Ok(())
            })
            .unwrap();
        assert_eq!(config.profiles["local"].model, "qwen4");
        let (reloaded, loaded_baseline) = Config::load_with_baseline(home.path()).unwrap();
        assert_eq!(reloaded.profiles["local"].model, "qwen4");
        assert_eq!(baseline, loaded_baseline);
        // The refreshed baseline lets the next update through.
        config
            .update(home.path(), Some(&mut baseline), |latest| {
                latest.default_profile = "local".into();
                Ok(())
            })
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_update_whose_directory_cannot_be_flushed_is_still_saved() {
        let home = tempfile::tempdir().unwrap();
        let (mut config, mut baseline) = saved_default(home.path());
        let Some(unflushable) = crate::atomic_file::unflushable_directory(home.path()) else {
            return;
        };

        let result = config.update(home.path(), Some(&mut baseline), |latest| {
            latest.profiles.get_mut("local").unwrap().model = "qwen4".into();
            Ok(())
        });

        drop(unflushable);
        result.expect("the file was replaced, so the update did not fail");
        assert_eq!(config.profiles["local"].model, "qwen4");
        let (reloaded, loaded_baseline) = Config::load_with_baseline(home.path()).unwrap();
        assert_eq!(reloaded.profiles["local"].model, "qwen4");
        assert_eq!(baseline, loaded_baseline);
    }

    #[test]
    fn update_refuses_a_file_that_changed_in_any_byte_and_reloads_it() {
        let home = tempfile::tempdir().unwrap();
        let (mut config, mut baseline) = saved_default(home.path());
        let path = home.path().join("config.toml");
        let source = std::fs::read_to_string(&path).unwrap();
        // Same parsed values, different bytes.
        std::fs::write(&path, format!("# edited by hand\n{source}")).unwrap();

        let error = config
            .update(home.path(), Some(&mut baseline), |latest| {
                latest.default_profile = "stale".into();
                Ok(())
            })
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("changed elsewhere"),
            "{error:#}"
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .starts_with("# edited by hand")
        );
        // The conflict is not sticky: the caller now holds what is on disk.
        config
            .update(home.path(), Some(&mut baseline), |latest| {
                latest.profiles.get_mut("local").unwrap().model = "retried".into();
                Ok(())
            })
            .unwrap();
        assert_eq!(
            Config::load(home.path()).unwrap().profiles["local"].model,
            "retried"
        );
    }

    #[test]
    fn a_refused_update_loads_the_current_file_whatever_the_reason() {
        let home = tempfile::tempdir().unwrap();
        let (mut config, _) = saved_default(home.path());
        // Someone else adds a profile; this copy does not know it.
        Config::default()
            .update(home.path(), None, |latest| {
                let extra = latest.profiles["local"].clone();
                latest.profiles.insert("elsewhere".into(), extra);
                Ok(())
            })
            .unwrap();
        assert!(!config.profiles.contains_key("elsewhere"));

        // The caller's own check refuses the edit: what it was based on is
        // gone. It must be able to start again from what is on disk.
        let refused = config.update(home.path(), None, |_| -> Result<()> {
            bail!("settings changed elsewhere; reopen")
        });
        assert!(refused.is_err());
        assert!(config.profiles.contains_key("elsewhere"));
    }

    #[test]
    fn an_update_that_changes_nothing_keeps_a_hand_edited_file_as_it_is() {
        let home = tempfile::tempdir().unwrap();
        let (mut config, _) = saved_default(home.path());
        let path = home.path().join("config.toml");
        let edited = format!("# mine\n{}", std::fs::read_to_string(&path).unwrap());
        std::fs::write(&path, &edited).unwrap();
        let (_, mut baseline_after_edit) = Config::load_with_baseline(home.path()).unwrap();
        config
            .update(home.path(), Some(&mut baseline_after_edit), |_| Ok(()))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);

        // A missing file is created even by a no-op.
        let empty = tempfile::tempdir().unwrap();
        Config::default()
            .update(empty.path(), None, |_| Ok(()))
            .unwrap();
        assert!(empty.path().join("config.toml").exists());
    }

    #[test]
    fn a_failed_mutation_writes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let (mut config, mut baseline) = saved_default(home.path());
        let before = std::fs::read(home.path().join("config.toml")).unwrap();
        let result: Result<()> = config.update(home.path(), Some(&mut baseline), |latest| {
            latest.default_profile = "half-applied".into();
            bail!("refused")
        });
        assert!(result.is_err());
        assert_eq!(
            std::fs::read(home.path().join("config.toml")).unwrap(),
            before
        );
        assert_eq!(config.default_profile, "local");
    }

    #[test]
    fn concurrent_updates_cannot_both_read_the_same_config_and_overwrite_each_other() {
        let home = tempfile::tempdir().unwrap();
        let (_, baseline) = saved_default(home.path());
        let (inside_tx, inside_rx) = std::sync::mpsc::channel();

        let first = {
            let path = home.path().to_owned();
            let mut baseline = baseline.clone();
            std::thread::spawn(move || {
                Config::default().update(&path, Some(&mut baseline), |latest| {
                    inside_tx.send(()).unwrap();
                    // Hold the lock long enough for the second writer to arrive.
                    std::thread::sleep(std::time::Duration::from_millis(400));
                    latest.profiles.insert("first".into(), Profile::default());
                    Ok(())
                })
            })
        };
        inside_rx.recv().unwrap();
        let mut baseline = baseline;
        let second = Config::default().update(home.path(), Some(&mut baseline), |latest| {
            latest.profiles.insert("second".into(), Profile::default());
            Ok(())
        });

        first.join().unwrap().unwrap();
        let error = second.unwrap_err();
        assert!(
            format!("{error:#}").contains("changed elsewhere"),
            "{error:#}"
        );
        let saved = Config::load(home.path()).unwrap();
        assert!(saved.profiles.contains_key("first"));
        assert!(!saved.profiles.contains_key("second"), "no lost update");
    }

    #[test]
    fn writers_without_a_baseline_still_serialize_on_the_lock() {
        let home = tempfile::tempdir().unwrap();
        saved_default(home.path());
        let (inside_tx, inside_rx) = std::sync::mpsc::channel();
        let slow = {
            let path = home.path().to_owned();
            std::thread::spawn(move || {
                Config::default().update(&path, None, |latest| {
                    inside_tx.send(()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    latest.profiles.insert("slow".into(), Profile::default());
                    Ok(())
                })
            })
        };
        inside_rx.recv().unwrap();
        Config::default()
            .update(home.path(), None, |latest| {
                latest.profiles.insert("quick".into(), Profile::default());
                Ok(())
            })
            .unwrap();
        slow.join().unwrap().unwrap();
        let saved = Config::load(home.path()).unwrap();
        assert!(saved.profiles.contains_key("slow") && saved.profiles.contains_key("quick"));
    }
}
