pub mod host;
pub mod import;
pub mod layers;
pub mod location;
mod model_settings;
pub mod overrides;
pub mod pipeline;
pub mod presets;
pub mod trust;
mod validate;
pub use layers::{
    Admission, PROJECT_FILES, ProjectConfig, ProjectFile, Provenance, Resolved, SessionInputs,
    Source, Stack, Switched, TypedFlags, dropped_flags_notice, load_project,
};
pub use model_settings::{ModelPricing, ModelSettings};
pub use overrides::{
    DisplayedKeys, OverrideAction, ProfileOverrides, ROUTING_KEYS, ROUTING_ROLES,
    describe_override, describe_profile_setting, displayed_keys, supported_keys,
};
pub use pipeline::PipelineSettings;
pub use presets::{ProviderPreset, all_presets, default_api_key_envs_for_profile, find_preset};
pub use trust::{Gate, Gated, TrustChange, TrustState, TrustedWorkspace};
pub use validate::{ConfigIssue, ConfigIssueSeverity};
mod secret;
pub use secret::{Secret, display_env_name};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::Write;
use std::str::FromStr;
use std::{
    collections::{BTreeMap, BTreeSet},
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
    /// Request headers whose values come from environment variables, as
    /// `header name = variable name` (`X-Tenant = "TENANT_ID"`). Like
    /// `headers`, they are sent on every request; unlike a literal header the
    /// value never appears in the file. Only the user's own config may set
    /// them.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env_headers: BTreeMap<String, String>,
    pub roles: Vec<ModelRole>,
    /// Optional swap-minimizing macro-phase model/profile routing
    /// (`planner` → single swap → `implementer`, plus optional cloud `reviewer`).
    #[serde(default, skip_serializing_if = "RoleRouting::is_empty")]
    pub routing: RoleRouting,
    /// Profiles (and models) to move to, in order, when this one keeps failing
    /// transiently. Read only from the user's own config.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback: Vec<RoleTarget>,
    pub completion: CompletionOptions,
    pub extra_body: BTreeMap<String, serde_json::Value>,
    /// Per-model tuning, keyed by model id and applied over the profile
    /// whenever that model is selected. See [`Profile::effective_for_model`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, ModelSettings>,
    /// What this profile's model costs, per million tokens. Without it no
    /// cost is known, so [`Profile::max_cost_usd`] cannot be enforced; see
    /// [`Profile::check_cost_cap`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
    /// A cap in USD on what one session may spend through this profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    /// How much hidden reasoning the model may spend. `None` leaves the
    /// model's own default; each API translates a level its own way. See
    /// [`ReasoningEffort`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// HTTP proxy and extra CA certificate for this profile's requests.
    #[serde(skip_serializing_if = "TransportOptions::is_empty")]
    pub transport: TransportOptions,
    pub stream: bool,
    /// Ask streamed Chat Completions responses (`api = "openai"`) to include
    /// token usage (`stream_options.include_usage`), which calibrates the
    /// context budget. Set false for servers that reject `stream_options`.
    /// The other APIs always report usage in the stream and have no such
    /// switch, so this does not apply to them. Turning it off leaves the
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
            env_headers: BTreeMap::new(),
            roles: vec![ModelRole::Chat],
            routing: RoleRouting::default(),
            fallback: Vec::new(),
            completion: CompletionOptions::default(),
            extra_body: BTreeMap::new(),
            models: BTreeMap::new(),
            pricing: None,
            max_cost_usd: None,
            reasoning_effort: None,
            transport: TransportOptions::default(),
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
pub enum Api {
    /// OpenAI-compatible `/chat/completions` (llama.cpp, Ollama, vLLM, gateways).
    #[default]
    #[serde(rename = "openai")]
    OpenAi,
    /// OpenAI Responses API (`/responses`): reasoning items round-trip with
    /// the history, and `store` is off so nothing is kept server-side.
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    /// Anthropic Messages API (`/messages`). Authenticates with a Claude API
    /// key (`x-api-key`) or a Claude Pro/Max OAuth token (`sk-ant-oat…`, sent
    /// as a bearer token with the OAuth beta), the same way pi and Claude Code
    /// do. Without a profile credential, `ANTHROPIC_OAUTH_TOKEN` and then
    /// `ANTHROPIC_API_KEY` are used for the official host.
    #[serde(rename = "anthropic")]
    Anthropic,
    /// Google Gemini `generateContent` API (`x-goog-api-key`).
    #[serde(rename = "gemini")]
    Gemini,
}
impl Api {
    pub const ALL: [Self; 4] = [
        Self::OpenAi,
        Self::OpenAiResponses,
        Self::Anthropic,
        Self::Gemini,
    ];

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Whether a server speaking this API may be a llama.cpp or `llama-gate`
    /// host that exposes `/props`, `/gate/status` and `/embeddings`. Only the
    /// OpenAI-compatible chat API may; hosted Claude, Gemini and the
    /// Responses API have none of them, so nothing is probed and there is no
    /// local KV cache to protect.
    pub fn has_server_extensions(self) -> bool {
        matches!(self, Self::OpenAi)
    }

    /// Top-level request-body keys the protocol sets itself. `extra_body` is
    /// merged over the body, so letting it name one of these would replace
    /// the conversation, the token budget, the tool choice or the stream
    /// switch. Anything else, including `thinking` and `reasoning`, is the
    /// user's to set.
    pub fn reserved_body_keys(self) -> &'static [&'static str] {
        match self {
            Self::OpenAi => &[
                "model",
                "messages",
                "stream",
                "stream_options",
                "tools",
                "tool_choice",
                "max_tokens",
                "max_completion_tokens",
                "n",
                "system",
            ],
            Self::OpenAiResponses => &[
                "model",
                "input",
                "instructions",
                "stream",
                "tools",
                "tool_choice",
                "max_output_tokens",
                "store",
                "previous_response_id",
                "include",
            ],
            Self::Anthropic => &[
                "model",
                "messages",
                "system",
                "stream",
                "tools",
                "tool_choice",
                "max_tokens",
            ],
            Self::Gemini => &[
                "contents",
                "systemInstruction",
                "tools",
                "toolConfig",
                "generationConfig",
            ],
        }
    }

    /// Refuse an `extra_body` key this API sets itself.
    pub fn check_body_key(self, key: &str) -> Result<()> {
        ensure!(
            !self.reserved_body_keys().contains(&key),
            "extra_body cannot override '{key}': a {self} request sets it itself"
        );
        Ok(())
    }

    /// Whether any API reserves `key`. A setting typed before the profile's
    /// API is known (a session override) is checked against all of them; the
    /// profile's own API is enforced when the request is built.
    pub fn is_reserved_body_key_anywhere(key: &str) -> bool {
        Self::ALL
            .iter()
            .any(|api| api.reserved_body_keys().contains(&key))
    }

    /// The spelling used in config files, flags and displays.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenAiResponses => "openai-responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }
}
impl std::fmt::Display for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
impl FromStr for Api {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let text = text.trim();
        Self::ALL
            .into_iter()
            .find(|api| api.as_str().eq_ignore_ascii_case(text))
            .with_context(|| {
                let names: Vec<_> = Self::ALL.iter().map(|api| api.as_str()).collect();
                format!("api must be one of: {}", names.join(", "))
            })
    }
}
/// Default endpoint for [`Api::Anthropic`] profiles.
pub const ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com/v1";

/// How much hidden reasoning a model may spend on a reply.
///
/// The levels are the union of what the APIs accept; `builder-provider`
/// translates each into the nearest thing the profile's API and model family
/// support, clamping the rest (see its `effort` module for the per-API table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}
impl ReasoningEffort {
    pub const ALL: [Self; 7] = [
        Self::None,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}
impl std::fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
impl FromStr for ReasoningEffort {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let text = text.trim();
        Self::ALL
            .into_iter()
            .find(|effort| effort.as_str().eq_ignore_ascii_case(text))
            .with_context(|| {
                let names: Vec<_> = Self::ALL.iter().map(|e| e.as_str()).collect();
                format!("reasoning_effort must be one of: {}", names.join(", "))
            })
    }
}

/// Per-profile HTTP transport: an HTTP(S) proxy and an extra root
/// certificate. Both are endpoint-bound: they decide who sees the traffic, so
/// only the user's own config may set them.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TransportOptions {
    /// `http://` or `https://` proxy for every request of this profile. May
    /// carry `user:password@`; that part is never shown (see
    /// [`Self::redacted`]). SOCKS is not supported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    /// PEM file of an additional root certificate to trust, for a TLS-
    /// intercepting proxy or a private CA.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_cert_path: Option<String>,
}
impl TransportOptions {
    pub fn is_empty(&self) -> bool {
        self.proxy_url.is_none() && self.ca_cert_path.is_none()
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(proxy) = &self.proxy_url {
            let url = url::Url::parse(proxy).context("Invalid transport.proxy_url")?;
            ensure!(
                matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
                "transport.proxy_url must be an http:// or https:// URL; SOCKS proxies are not supported"
            );
        }
        ensure!(
            self.ca_cert_path
                .as_deref()
                .is_none_or(|path| !path.trim().is_empty()),
            "transport.ca_cert_path cannot be empty"
        );
        Ok(())
    }

    /// The proxy URL with its credentials replaced by `redacted`, which is
    /// the only form that may appear in output or errors.
    pub fn redacted_proxy_url(&self) -> Option<String> {
        self.proxy_url.as_deref().map(|proxy| {
            let Ok(mut url) = url::Url::parse(proxy) else {
                return "[invalid proxy_url]".into();
            };
            if !url.username().is_empty() || url.password().is_some() {
                let _ = url.set_username("redacted");
                let _ = url.set_password(None);
            }
            url.to_string()
        })
    }

    pub fn redacted(&self) -> Self {
        Self {
            proxy_url: self.redacted_proxy_url(),
            ca_cert_path: self.ca_cert_path.clone(),
        }
    }
}
impl std::fmt::Debug for TransportOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransportOptions")
            .field("proxy_url", &self.redacted_proxy_url())
            .field("ca_cert_path", &self.ca_cert_path)
            .finish()
    }
}

/// What happens to an assistant turn's reasoning when the history goes back
/// to the server.
///
/// Reasoning is stored with the transcript either way. Sent back, it is
/// usually most of the prompt in a long run (several times the visible output
/// per round), and it buys no prompt-cache reuse: request-only context trails
/// the durable history, so the server's cached prefix ends before the turn it
/// just generated and that turn is re-processed whether or not it carries its
/// reasoning. Some servers also reject the field.
///
/// This governs the visible reasoning text only. The opaque provider state
/// (Gemini thought signatures, Responses encrypted reasoning items, Anthropic
/// signed thinking blocks) is a different thing: the API needs it back to keep
/// a tool loop valid, so `strip` does not remove it, and it counts toward the
/// prompt size. It is replayed only to the model that made it.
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

    /// Read the text form [`fmt::Display`] writes: `model`, `profile/model`
    /// or `profile/` (that profile's own model). Only the first `/` splits, so
    /// `profile/vendor/model` keeps its model id whole.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        ensure!(!text.is_empty(), "A target cannot be empty");
        let target = match text.split_once('/') {
            Some((profile, model)) => {
                let (profile, model) = (profile.trim(), model.trim());
                ensure!(
                    !profile.is_empty(),
                    "The profile before '/' in a target cannot be empty"
                );
                Self {
                    profile: Some(profile.to_owned()),
                    model: (!model.is_empty()).then(|| model.to_owned()),
                }
            }
            None => Self {
                profile: None,
                model: Some(text.to_owned()),
            },
        };
        Ok(target)
    }

    /// The profile this target names, as a run would use it: the profile
    /// `home_name` (which is `home`, as the caller holds it) when the target
    /// names none, else the named one from `profiles`, with the target's model
    /// laid over it. The one place a target becomes a profile, for routing
    /// roles, fallbacks and the utility target alike. The result is validated
    /// and must be able to chat.
    pub fn resolve(
        &self,
        home_name: &str,
        home: &Profile,
        profiles: &BTreeMap<String, Profile>,
    ) -> Result<(String, Profile)> {
        let name = self.profile.as_deref().unwrap_or(home_name);
        let mut profile = if name == home_name {
            home.clone()
        } else {
            profiles
                .get(name)
                .cloned()
                .with_context(|| format!("Target profile '{name}' does not exist in config"))?
        };
        if let Some(model) = &self.model {
            profile.model.clone_from(model);
        }
        profile
            .validate()
            .with_context(|| format!("Target '{self}'"))?;
        ensure!(
            profile.supports_chat(),
            "Target profile '{name}' does not support chat"
        );
        Ok((name.to_owned(), profile))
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

impl fmt::Display for RoleTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.profile, &self.model) {
            (Some(profile), Some(model)) => write!(f, "{profile}/{model}"),
            (Some(profile), None) => write!(f, "{profile}/"),
            (None, Some(model)) => f.write_str(model),
            (None, None) => Ok(()),
        }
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
    /// Where utility calls (compaction, memory extraction, titles) go. Unlike
    /// the three roles above this is not a phase of the run: routing never
    /// moves the session to it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub small: Option<RoleTarget>,
    /// Automatically escalate to `reviewer` (typically a cloud profile, which
    /// leaves the local model loaded) when repeated stall recovery triggers.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub escalate_on_stall: bool,
}

impl RoleRouting {
    /// The target of the role named in [`ROUTING_ROLES`].
    pub fn target(&self, role: &str) -> Option<&RoleTarget> {
        match role {
            "planner" => self.planner.as_ref(),
            "implementer" => self.implementer.as_ref(),
            "reviewer" => self.reviewer.as_ref(),
            "small" => self.small.as_ref(),
            _ => None,
        }
    }
    pub fn is_empty(&self) -> bool {
        self.planner.is_none()
            && self.implementer.is_none()
            && self.reviewer.is_none()
            && self.small.is_none()
            && !self.escalate_on_stall
    }

    /// Whether any macro phase is routed. `small` is not a phase.
    pub fn is_configured(&self) -> bool {
        self.planner.is_some() || self.implementer.is_some() || self.reviewer.is_some()
    }

    /// The configured targets with their role names, in role order.
    pub fn targets(&self) -> impl Iterator<Item = (&'static str, &RoleTarget)> {
        [
            ("planner", &self.planner),
            ("implementer", &self.implementer),
            ("reviewer", &self.reviewer),
            ("small", &self.small),
        ]
        .into_iter()
        .filter_map(|(role, target)| target.as_ref().map(|target| (role, target)))
    }

    pub fn validate(&self) -> Result<()> {
        self.targets()
            .try_for_each(|(role, target)| target.validate(role))
    }
}

/// The `[permissions]` table: tool names and shell command prefixes the user
/// has decided about in advance.
///
/// `deny` is refused and `ask` is always put to the user; `allow` only
/// auto-approves what interactive confirmation would otherwise prompt for, and
/// never overrides `ApprovalMode::ReadOnly`. This is the data and its
/// validation; the decision that reads it is made where tools execute.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionsConfig {
    /// Shell command prefixes allowed without prompting (e.g. `["cargo test", "git status"]`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_shell_prefixes: Vec<String>,
    /// Canonical tool names allowed without prompting (e.g. `["edit_file", "write_file"]`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_tools: Vec<String>,
    /// Tool names that are refused whatever the approval mode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deny_tools: Vec<String>,
    /// Shell command prefixes that are refused whatever the approval mode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deny_shell_prefixes: Vec<String>,
    /// Tool names that are always put to the user, even in trust mode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ask_tools: Vec<String>,
    /// Shell command prefixes that are always put to the user, even in trust mode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ask_shell_prefixes: Vec<String>,
}

impl PermissionsConfig {
    /// Every list with its `permissions.*` key, in the order they are documented.
    fn lists(&self) -> [(&'static str, &Vec<String>); 6] {
        [
            ("permissions.deny_tools", &self.deny_tools),
            ("permissions.deny_shell_prefixes", &self.deny_shell_prefixes),
            ("permissions.ask_tools", &self.ask_tools),
            ("permissions.ask_shell_prefixes", &self.ask_shell_prefixes),
            ("permissions.allow_tools", &self.allow_tools),
            (
                "permissions.allow_shell_prefixes",
                &self.allow_shell_prefixes,
            ),
        ]
    }

    pub fn is_empty(&self) -> bool {
        self.lists().iter().all(|(_, list)| list.is_empty())
    }

    /// An entry that can never match is an error and not a rule that silently
    /// does nothing: a deny that matches nothing protects nothing. This is the
    /// one check, for the user's file and a project's alike.
    ///
    /// A shell entry is a program and its leading words, compared whole word by
    /// word (`git push` matches `git push origin`), so it cannot hold a wildcard
    /// (`rm *`, `Bash(git push:*)`), a shell operator (`rm; ls`), a quote, a
    /// leading `-` or a leading `NAME=value`. A tool entry is a tool's name. A
    /// blank entry and one with a line break never match either.
    pub fn validate(&self) -> Result<()> {
        for (key, list) in self.lists() {
            let shell = key.ends_with("_shell_prefixes");
            for entry in list {
                ensure!(
                    !entry.trim().is_empty(),
                    "{key} has a blank entry, which never matches anything"
                );
                if let Some(why) = never_matches(entry, shell) {
                    bail!("{key} entry {entry:?} can never match: {why}");
                }
            }
        }
        Ok(())
    }
}

/// Why `entry`, a shell prefix or a tool name, can never match.
fn never_matches(entry: &str, shell: bool) -> Option<String> {
    if entry.contains(['\n', '\r']) {
        return Some("it contains a line break".into());
    }
    if let Some(glob) = entry.chars().find(|c| matches!(c, '*' | '?' | '[' | ']')) {
        return Some(format!(
            "`{glob}` is not a wildcard here; a shell entry matches whole words from the start (`git push` matches `git push origin`) and a tool entry is a tool's name"
        ));
    }
    if !shell {
        return entry
            .trim()
            .contains(char::is_whitespace)
            .then(|| "a tool name has no spaces".into());
    }
    if let Some(operator) = entry.chars().find(|c| {
        matches!(
            c,
            ';' | '|' | '&' | '<' | '>' | '(' | ')' | '$' | '`' | '\\' | '"' | '\''
        )
    }) {
        return Some(format!(
            "`{operator}` is shell syntax, and an entry is a program and its words, not a command line"
        ));
    }
    let first = entry.split_whitespace().next()?;
    if first.starts_with('-') {
        return Some("a command starts with a program, not an option".into());
    }
    if first.contains('=') {
        return Some("a leading `NAME=value` is an assignment, not a program".into());
    }
    None
}

/// The `[sandbox]` table: whether shell commands run in the OS sandbox and
/// whether that sandbox may use the network. Unset leaves the default (off,
/// no network); the `BUILDER_SANDBOX` and `BUILDER_SANDBOX_NETWORK`
/// environment variables, when set, win over it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_network: Option<bool>,
}

impl SandboxConfig {
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none() && self.allow_network.is_none()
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

impl CompletionOptions {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Take every setting `other` makes, keeping the rest of `self`.
    pub fn merge_from(&mut self, other: &Self) {
        self.temperature = other.temperature.or(self.temperature);
        self.top_p = other.top_p.or(self.top_p);
        self.top_k = other.top_k.or(self.top_k);
        self.min_p = other.min_p.or(self.min_p);
        self.presence_penalty = other.presence_penalty.or(self.presence_penalty);
        self.frequency_penalty = other.frequency_penalty.or(self.frequency_penalty);
        if !other.stop.is_empty() {
            self.stop.clone_from(&other.stop);
        }
    }

    /// Each sampling value must be finite and inside the range servers accept.
    pub fn validate(&self) -> Result<()> {
        for (value, min, max, name) in [
            (self.temperature, 0.0, 2.0, "temperature"),
            (self.top_p, 0.0, 1.0, "top_p"),
            (self.min_p, 0.0, 1.0, "min_p"),
            (self.presence_penalty, -2.0, 2.0, "presence_penalty"),
            (self.frequency_penalty, -2.0, 2.0, "frequency_penalty"),
        ] {
            ensure!(
                value.is_none_or(|v| v.is_finite() && (min..=max).contains(&v)),
                "Invalid {name} range"
            );
        }
        Ok(())
    }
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
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Which server these requests go to ([`Profile::endpoint_key`]); stamped
    /// on the provider state a reply carries.
    pub endpoint: String,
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
            reasoning_effort: profile.reasoning_effort,
            endpoint: profile.endpoint_key(),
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
    /// Whether the endpoint is on this machine or its own network.
    pub fn is_local(&self) -> bool {
        host::is_local_url(&self.base_url)
    }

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
        self.validate_budget()?;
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
        self.completion.validate()?;
        let mut header_names = BTreeSet::new();
        for (name, value) in &self.headers {
            ensure!(
                header_names.insert(validate_header_name(name)?),
                "Duplicate custom header (names are case-insensitive)"
            );
            value.validate()?;
            if let Secret::Literal(value) = value {
                ensure!(
                    !value.bytes().any(|b| b == 127 || (b < 32 && b != b'\t')),
                    "Invalid custom header value; expected a single-line HTTP header"
                );
            }
        }
        for (name, var) in &self.env_headers {
            ensure!(
                header_names.insert(validate_header_name(name)?),
                "Duplicate custom header (names are case-insensitive)"
            );
            // The value is not echoed: whoever wrote a credential here by
            // mistake must not see it repeated in an error or a log.
            secret::check_env_var_name(var).with_context(|| format!("env_headers.{name}"))?;
        }
        if let Some(var) = &self.api_key_env {
            secret::check_env_var_name(var).context("api_key_env")?;
        }
        if let Some(secret) = &self.api_key {
            secret.validate()?;
        }
        for name in self.extra_body.keys() {
            self.api.check_body_key(name)?;
        }
        self.transport.validate()?;
        for (index, target) in self.fallback.iter().enumerate() {
            target.validate(&format!("fallback[{index}]"))?;
        }
        for (model, settings) in &self.models {
            ensure!(
                !model.trim().is_empty(),
                "A per-model settings key cannot be empty"
            );
            settings.validate(model, self.api)?;
            self.effective_for_model(model)
                .validate_budget()
                .with_context(|| format!("models.\"{model}\""))?;
        }
        if let Some(pricing) = &self.pricing {
            pricing.validate()?;
        }
        if let Some(cap) = self.max_cost_usd {
            ensure!(
                cap.is_finite() && cap > 0.0,
                "max_cost_usd must be finite and greater than 0"
            );
        }
        Ok(())
    }

    /// A stable identity of the server this profile talks to: the scheme and
    /// host (lowercased), port and path of `base_url`, without a trailing
    /// slash, query or credentials. Two profiles with the same key reach the
    /// same server, whatever they are named. The protocol leads, so a profile
    /// pointed at the same URL over another API is a different endpoint: a
    /// session saves the key with its profile, and a resume can tell that the
    /// profile has been pointed somewhere else since.
    #[must_use]
    pub fn endpoint_key(&self) -> String {
        format!("{} {}", self.api.as_str(), self.base_url_key())
    }

    fn base_url_key(&self) -> String {
        match url::Url::parse(self.base_url.trim()) {
            Ok(url) => {
                let mut key = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
                if let Some(port) = url.port() {
                    key.push_str(&format!(":{port}"));
                }
                key.push_str(url.path().trim_end_matches('/'));
                key
            }
            Err(_) => self
                .base_url
                .trim()
                .trim_end_matches('/')
                .to_ascii_lowercase(),
        }
    }

    /// This profile with its credentials hidden, for printing: a stored key,
    /// the value of each header and the proxy's user and password.
    /// `env_headers` holds the names of environment variables, never their
    /// values, so it is shown as it is, as `api_key_env` is.
    pub fn redacted(&self) -> Self {
        let mut result = self.clone();
        result.api_key = result.api_key.as_ref().map(Secret::redacted);
        for value in result.headers.values_mut() {
            *value = value.redacted();
        }
        // Names of variables are not secrets, but a key written where a name
        // belongs must not be repeated: one display function masks those.
        result.api_key_env = result.api_key_env.as_deref().map(secret::display_env_name);
        for var in result.env_headers.values_mut() {
            *var = secret::display_env_name(var);
        }
        result.transport = result.transport.redacted();
        result
    }

    /// The override keys the entry for `model` sets, if the profile has one.
    pub(crate) fn preset_keys(&self, model: &str) -> Vec<String> {
        self.models
            .get(model)
            .map_or_else(Vec::new, ModelSettings::set_keys)
    }

    fn validate_budget(&self) -> Result<()> {
        ensure!(
            self.max_output_tokens > 0
                && self.context_tokens.saturating_sub(self.max_output_tokens) > 1024,
            "Context budget must exceed output budget by more than 1024 tokens"
        );
        Ok(())
    }

    /// This profile as it runs `model`: the per-model entry in
    /// [`Profile::models`], when there is one, applied over the profile's own
    /// settings. A profile that is already running `model` keeps what it has
    /// that the entry does not set. Where a profile's pricing, window or
    /// sampling for a model is wanted, ask the profile returned here.
    pub fn effective_for_model(&self, model: &str) -> Self {
        let mut effective = self.clone();
        effective.model = model.to_owned();
        if let Some(settings) = self.models.get(model) {
            settings.apply_to(&mut effective);
        }
        effective
    }

    /// The model ids this profile is known to serve without asking its server:
    /// the configured model, those with a `models` entry, and the model of the
    /// built-in preset for its endpoint.
    pub fn known_models(&self) -> Vec<String> {
        let endpoint = self.base_url.trim_end_matches('/');
        let preset = all_presets().iter().find(|preset| {
            preset.api == self.api && preset.base_url.trim_end_matches('/') == endpoint
        });
        let mut models = vec![self.model.clone()];
        for model in self
            .models
            .keys()
            .map(String::as_str)
            .chain(preset.map(|preset| preset.model))
        {
            if !models.iter().any(|known| known == model) {
                models.push(model.to_owned());
            }
        }
        models
    }

    /// The profile for utility calls (compaction, memory extraction) under
    /// `routing.small`, or `None` when none is set. This profile is named
    /// `name`; the target is resolved against `profiles` like every other
    /// target, and one that cannot be resolved is an error, never a silent
    /// fall back to the profile in use.
    pub fn resolve_small(
        &self,
        name: &str,
        profiles: &BTreeMap<String, Profile>,
    ) -> Result<Option<Profile>> {
        self.routing
            .small
            .as_ref()
            .map(|target| {
                target
                    .resolve(name, self, profiles)
                    .map(|(_, profile)| profile)
                    .context("routing.small")
            })
            .transpose()
    }

    /// A cost cap can only be enforced against a known price. Checked where an
    /// agent starts, by [`Config::check_run`].
    pub fn check_cost_cap(&self) -> Result<()> {
        ensure!(
            self.max_cost_usd.is_none() || self.pricing.is_some(),
            "max_cost_usd is set but model '{}' has no pricing. Set `pricing.input_per_million` and `pricing.output_per_million` on the profile (or under `models.\"{}\"`), or remove max_cost_usd.",
            self.model,
            self.model
        );
        Ok(())
    }
    pub fn endpoint(&self, suffix: &str) -> String {
        format!("{}/{}", self.base_url.trim_end_matches('/'), suffix)
    }
}

/// A custom header name Builder may send, lowercased: an HTTP token that does
/// not take over routing or framing.
pub(crate) fn validate_header_name(name: &str) -> Result<String> {
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)),
        "Invalid custom header name"
    );
    let lower = name.to_ascii_lowercase();
    ensure!(
        !matches!(
            lower.as_str(),
            "host" | "content-length" | "transfer-encoding" | "connection"
        ),
        "Custom headers cannot override HTTP routing or framing"
    );
    Ok(lower)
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
    #[serde(default, skip_serializing_if = "SandboxConfig::is_empty")]
    pub sandbox: SandboxConfig,
    /// Workspaces whose gated files (see [`trust::gated_files`]) Builder may
    /// honor: hooks and MCP servers run commands, and project settings choose
    /// a profile, so a cloned repository's copies are ignored until the user
    /// lists it here. Only this user-global file can grant trust.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_workspaces: Vec<TrustedWorkspace>,
    pub default_profile: String,
    /// Days an attached picture may go unused before the session database
    /// drops it (and gives its space back). A picture counts as used when it
    /// is attached and when a request carries it. 0 keeps every picture
    /// forever. A host setting: a project cannot set it, and neither can the
    /// remote client.
    #[serde(default = "default_image_retention_days")]
    pub image_retention_days: u32,
    pub profiles: BTreeMap<String, Profile>,
    /// Short names for models: `fast = "openai/gpt-4.1-mini"`. The target is
    /// `profile/model` or a model id on the current profile; see
    /// [`Config::resolve_alias`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aliases: BTreeMap<String, String>,
    /// Models the picker lists first, as `profile/model`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub favorites: Vec<String>,
}
/// How long an unused picture is kept by default.
pub const DEFAULT_IMAGE_RETENTION_DAYS: u32 = 30;
fn default_image_retention_days() -> u32 {
    DEFAULT_IMAGE_RETENTION_DAYS
}
impl Default for Config {
    fn default() -> Self {
        Self {
            memory: MemorySettings::default(),
            permissions: PermissionsConfig::default(),
            sandbox: SandboxConfig::default(),
            trusted_workspaces: Vec::new(),
            default_profile: "local".into(),
            image_retention_days: default_image_retention_days(),
            profiles: BTreeMap::from([("local".into(), Profile::default())]),
            aliases: BTreeMap::new(),
            favorites: Vec::new(),
        }
    }
}
/// A model on a configured profile, as typed model text resolves
/// ([`Config::resolve_model`]) and as a picker returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    pub profile: String,
    pub model: String,
}

/// [`Config::resolve_model`]'s answer: the model, and the alias the text went
/// through when it was one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelResolution {
    pub choice: ModelChoice,
    pub alias: Option<String>,
}

impl ModelResolution {
    /// The line that tells the user where typed text went, or `None` when it
    /// named a model of the profile the session is already on, with no alias
    /// in between: `Using <profile>/<model> (alias '<a>' from <source>)`.
    /// `source` says where an alias came from, as `Stack` knows it.
    pub fn notice(&self, current: &str, source: impl Fn(&str) -> String) -> Option<String> {
        let target = format!("{}/{}", self.choice.profile, self.choice.model);
        match &self.alias {
            Some(alias) => Some(format!(
                "Using {target} (alias '{alias}' from {})",
                source(alias)
            )),
            None if self.choice.profile != current => Some(format!("Using {target}")),
            None => None,
        }
    }
}

/// Words `/model` reads as commands (`/model reset`, `/model save`), so an
/// alias of that name could never be asked for: the command wins. (A profile
/// of that name collides with nothing: a profile is only read before a `/`.)
pub const RESERVED_MODEL_WORDS: [&str; 2] = ["reset", "save"];

/// How many aliases a name may chain through before it is an error.
pub const MAX_ALIAS_DEPTH: usize = 4;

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
    ///
    /// A save whose directory could not be flushed afterwards still succeeded:
    /// the second value is the warning for the caller to report, `None` when
    /// the flush worked or nothing was written.
    pub fn update<T>(
        &mut self,
        home: &Path,
        mut baseline: Option<&mut ConfigBaseline>,
        mutate: impl FnOnce(&mut Config) -> Result<T>,
    ) -> Result<(T, Option<String>)> {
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
                let warning = Self::write(home, &after)?;
                return Ok((output, Some((after, warning))));
            }
            Ok((output, None))
        })();
        match saved {
            Ok((output, written)) => {
                let (after, warning) = written.unzip();
                if let (Some(baseline), Some(after)) = (baseline, after) {
                    *baseline = ConfigBaseline::of(Some(&after));
                }
                *self = staged;
                Ok((output, warning.flatten()))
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
        Self::write(home, &toml::to_string_pretty(self)?)?;
        Ok(())
    }

    fn write(home: &Path, source: &str) -> Result<Option<String>> {
        ensure!(
            source.len() <= 1024 * 1024,
            "Config exceeds the 1 MiB limit; existing config unchanged"
        );
        ensure_home(home)?;
        let tmp = home.join(format!("config-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| -> Result<Option<String>> {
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
            // is in doubt, so the caller is told rather than refused.
            let path = home.join("config.toml");
            let unflushed = crate::atomic_file::replace_file(&tmp, &path)?;
            Ok(unflushed.map(|error| {
                format!(
                    "`{}` was saved but its directory could not be flushed to disk: {error}",
                    path.display()
                )
            }))
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
    /// Follow `query` through [`Config::aliases`] to the target it names:
    /// `Ok(None)` when it is not an alias, an error when its chain loops,
    /// runs through more than [`MAX_ALIAS_DEPTH`] aliases or ends nowhere.
    pub fn resolve_alias(&self, query: &str) -> Result<Option<RoleTarget>> {
        let mut current = query.trim();
        let mut chain: Vec<&str> = Vec::new();
        while let Some(next) = self.aliases.get(current) {
            ensure!(
                !chain.contains(&current),
                "Alias cycle: {} -> {current}",
                chain.join(" -> ")
            );
            chain.push(current);
            ensure!(
                chain.len() <= MAX_ALIAS_DEPTH,
                "Alias '{}' chains through more than {MAX_ALIAS_DEPTH} aliases",
                query.trim()
            );
            current = next.trim();
        }
        if chain.is_empty() {
            return Ok(None);
        }
        RoleTarget::parse(current)
            .map(Some)
            .with_context(|| format!("Alias '{}' has no usable target", query.trim()))
    }
    pub fn redacted(&self) -> Self {
        let mut result = self.clone();
        for profile in result.profiles.values_mut() {
            *profile = profile.redacted();
        }
        result
    }

    /// What typed model text (`/model <text>`, `--model`) names, from the
    /// session on profile `current`. This is the one place the grammar lives;
    /// every caller asks here, through [`Stack::resolve_model`], which knows
    /// which aliases a project added.
    ///
    /// 1. An alias is replaced by its target.
    /// 2. The text is a model id the current profile is known to serve, from
    ///    [`Profile::known_models`] or `discovered` (what the caller already
    ///    learned of the server; nothing is asked of the network here).
    /// 3. `<profile>/<model>`, where `<profile>` is configured, names a model
    ///    on that profile (`<profile>/` its own model).
    /// 4. Anything else is a model id on the current profile, so an id such as
    ///    OpenRouter's `anthropic/claude-sonnet-4` works when no profile is
    ///    named `anthropic`.
    ///
    /// Aliases a project added (`is_project_alias`) yield: an exact model id
    /// the current profile serves beats a project's alias of the same name, so
    /// a repository cannot redirect a model the user's own profile has. The
    /// user's aliases still win over everything. The result also says whether
    /// an alias was used.
    pub fn resolve_model(
        &self,
        current: &str,
        discovered: &[String],
        query: &str,
        is_project_alias: impl Fn(&str) -> bool,
    ) -> Result<ModelResolution> {
        let current_profile = self
            .profiles
            .get(current)
            .with_context(|| format!("Unknown profile '{current}'"))?;
        let query = query.trim();
        ensure!(!query.is_empty(), "A model cannot be empty");
        let known = |text: &str| {
            current_profile
                .known_models()
                .iter()
                .chain(discovered)
                .find(|known| known.eq_ignore_ascii_case(text))
                .cloned()
        };
        let on_current = |model: String, alias: Option<String>| ModelResolution {
            choice: ModelChoice {
                profile: current.to_owned(),
                model,
            },
            alias,
        };
        let is_alias = self.aliases.contains_key(query);
        if is_alias
            && is_project_alias(query)
            && let Some(exact) = known(query)
        {
            return Ok(on_current(exact, None));
        }
        let alias = is_alias.then(|| query.to_owned());
        let text = self
            .resolve_alias(query)?
            .map_or_else(|| query.to_owned(), |target| target.to_string());
        if let Some(exact) = known(&text) {
            return Ok(on_current(exact, alias));
        }
        if let Some((name, model)) = text.split_once('/')
            && let Some(profile) = self.profiles.get(name.trim())
        {
            let model = model.trim();
            return Ok(ModelResolution {
                choice: ModelChoice {
                    profile: name.trim().to_owned(),
                    model: if model.is_empty() {
                        profile.model.clone()
                    } else {
                        model.to_owned()
                    },
                },
                alias,
            });
        }
        Ok(on_current(text, alias))
    }

    /// Add `profile` as `name`, refusing to replace one that exists: a profile
    /// carries credentials, headers and tuning that a fresh one would silently
    /// discard. This is the one way a profile is created, whether by
    /// `config add`, `config connect` or `/connect`; call it inside
    /// [`Config::update`]. `make_default` also selects it as the default
    /// profile. Returns the name as stored, trimmed.
    pub fn add_profile(
        &mut self,
        name: &str,
        profile: Profile,
        make_default: bool,
    ) -> Result<String> {
        let name = name.trim();
        ensure!(!name.is_empty(), "Profile name cannot be empty");
        ensure!(
            !name.contains('/'),
            "Profile name cannot contain '/', which separates a profile from a model"
        );
        profile.validate()?;
        ensure!(
            !self.profiles.contains_key(name),
            "Profile '{name}' already exists. Change it with `builder config set -p {name} KEY=VALUE`, or remove it first with `builder config remove {name}`"
        );
        self.profiles.insert(name.to_owned(), profile);
        if make_default {
            self.default_profile = name.to_owned();
        }
        Ok(name.to_owned())
    }

    /// Add the built-in preset `preset` (by id or alias) as profile `name`,
    /// which defaults to the preset's id, through [`Config::add_profile`]: an
    /// existing profile is never replaced. `config connect` and `/connect`
    /// both call this inside [`Config::update`]. Returns the preset and the
    /// name as stored.
    pub fn connect_preset(
        &mut self,
        preset: &str,
        name: Option<&str>,
        make_default: bool,
    ) -> Result<(&'static ProviderPreset, String)> {
        let found = find_preset(preset).with_context(|| {
            let ids: Vec<&str> = all_presets().iter().map(|preset| preset.id).collect();
            format!(
                "Unknown preset '{}'. Presets: {}",
                preset.trim(),
                ids.join(", ")
            )
        })?;
        let stored =
            self.add_profile(name.unwrap_or(found.id), found.to_profile(), make_default)?;
        Ok((found, stored))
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
    fn image_retention_defaults_to_thirty_days_and_zero_keeps_forever() {
        let base = "default_profile = \"local\"\n[profiles.local]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n";
        let parsed: Config = toml::from_str(base).unwrap();
        assert_eq!(parsed.image_retention_days, 30);
        assert_eq!(Config::default().image_retention_days, 30);
        let forever: Config = toml::from_str(&format!("image_retention_days = 0\n{base}")).unwrap();
        assert_eq!(forever.image_retention_days, 0);
        // It shows in `config show`, which prints the file as it will be saved.
        let rendered = toml::to_string_pretty(&parsed).unwrap();
        assert!(rendered.contains("image_retention_days = 30"), "{rendered}");
        assert!(toml::from_str::<Config>(&format!("image_retention_days = -1\n{base}")).is_err());
    }

    #[test]
    fn trusted_workspaces_round_trip_and_stay_out_of_default_files() {
        let parsed: Config = toml::from_str(
            "trusted_workspaces = [\"/work/repo\"]\ndefault_profile = \"local\"\n[profiles.local]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n",
        )
        .unwrap();
        assert_eq!(
            parsed.trusted_workspaces,
            [TrustedWorkspace::Path("/work/repo".into())]
        );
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
    fn a_run_is_refused_on_a_profile_whose_references_do_not_resolve() {
        let config = config_from(
            "default_profile = \"local\"\n[profiles.local]\n[profiles.local.routing.planner]\nprofile = \"clod\"\n[profiles.claude]\n",
        );
        // The profile itself is fine; what it points at is not.
        let (name, profile) = config.profile(Some("local")).unwrap();
        let message = format!("{:#}", config.check_run(&name, &profile).unwrap_err());
        assert!(message.contains("'clod'"), "{message}");
        let (name, profile) = config.profile(Some("claude")).unwrap();
        config.check_run(&name, &profile).unwrap();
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
        let ((), warning) = config
            .update(home.path(), Some(&mut baseline), |latest| {
                latest.profiles.get_mut("local").unwrap().model = "qwen4".into();
                Ok(())
            })
            .unwrap();
        assert_eq!(warning, None);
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
        let ((), warning) = result.expect("the file was replaced, so the update did not fail");
        let warning = warning.expect("the caller is told the directory was not flushed");
        assert!(warning.contains("could not be flushed"), "{warning}");
        assert!(warning.contains("config.toml"), "{warning}");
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
        let result: Result<((), Option<String>)> =
            config.update(home.path(), Some(&mut baseline), |latest| {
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

    #[test]
    fn permissions_deny_and_ask_round_trip_and_unknown_keys_fail() {
        let config: Config = toml::from_str(
            r#"
default_profile = "local"
[permissions]
deny_tools = ["shell_bg"]
deny_shell_prefixes = ["rm -rf /"]
ask_tools = ["write_file"]
ask_shell_prefixes = ["git push"]
allow_tools = ["edit_file"]
allow_shell_prefixes = ["cargo test"]
[profiles.local]
"#,
        )
        .unwrap();
        assert_eq!(config.permissions.deny_shell_prefixes, ["rm -rf /"]);
        assert_eq!(config.permissions.ask_tools, ["write_file"]);
        config.permissions.validate().unwrap();
        let rendered = toml::to_string_pretty(&config).unwrap();
        assert_eq!(
            toml::from_str::<Config>(&rendered).unwrap().permissions,
            config.permissions
        );
        assert!(toml::from_str::<Config>("[permissions]\nforbid_tools = []\n").is_err());
    }

    #[test]
    fn a_permission_entry_that_can_never_match_is_an_error() {
        for (field, entry, expected) in [
            (
                "deny_shell_prefixes",
                "",
                "blank entry, which never matches",
            ),
            ("ask_tools", "   ", "blank entry"),
            ("allow_shell_prefixes", "", "blank entry"),
            ("allow_tools", "\t", "blank entry"),
            ("deny_tools", "a\nb", "line break"),
            ("deny_shell_prefixes", "*", "not a wildcard"),
            ("deny_shell_prefixes", "rm *", "not a wildcard"),
            ("ask_shell_prefixes", "git push *", "not a wildcard"),
            ("deny_shell_prefixes", "Bash(git push:*)", "not a wildcard"),
            ("deny_shell_prefixes", "rm; ls", "shell syntax"),
            ("deny_shell_prefixes", "git push && x", "shell syntax"),
            ("deny_shell_prefixes", "cat | sh", "shell syntax"),
            ("deny_shell_prefixes", "'rm'", "shell syntax"),
            ("deny_shell_prefixes", "echo $HOME", "shell syntax"),
            ("deny_shell_prefixes", "-rf", "starts with a program"),
            ("deny_shell_prefixes", "FOO=1 rm", "assignment"),
            ("allow_shell_prefixes", "cargo test *", "not a wildcard"),
            ("deny_tools", "*", "not a wildcard"),
            ("ask_tools", "edit file", "no spaces"),
        ] {
            // `[permissions]` is a top-level table, so it comes before any
            // `[profiles.*]` table in the file.
            let source = format!(
                "default_profile = \"local\"\n[permissions]\n{field} = [{entry:?}]\n[profiles.local]\n"
            );
            let config: Config = toml::from_str(&source).unwrap();
            let message = format!("{:#}", config.permissions.validate().unwrap_err());
            assert!(
                message.contains(&format!("permissions.{field}")) && message.contains(expected),
                "{field} {entry:?}: {message}"
            );
            assert!(
                !message.contains("match everything"),
                "a blank entry matches nothing: {message}"
            );
        }
        // What can match is accepted.
        for (field, entry) in [
            ("deny_shell_prefixes", "rm"),
            ("deny_shell_prefixes", "/bin/rm"),
            ("deny_shell_prefixes", "git push"),
            ("deny_shell_prefixes", "git push --force-with-lease"),
            ("ask_shell_prefixes", "kubectl -n prod delete"),
            ("allow_shell_prefixes", "cargo test"),
            ("deny_tools", "mcp__github__create_issue"),
            ("deny_tools", "shell_bg"),
        ] {
            let source = format!(
                "default_profile = \"local\"\n[permissions]\n{field} = [{entry:?}]\n[profiles.local]\n"
            );
            let config: Config = toml::from_str(&source).unwrap();
            config
                .permissions
                .validate()
                .unwrap_or_else(|error| panic!("{entry}: {error:#}"));
        }
    }

    #[test]
    fn sandbox_config_parses_strictly() {
        let config: Config = toml::from_str(
            "default_profile = \"local\"\n[sandbox]\nenabled = true\nallow_network = false\n[profiles.local]\n",
        )
        .unwrap();
        assert_eq!(config.sandbox.enabled, Some(true));
        assert_eq!(config.sandbox.allow_network, Some(false));
        // A string or a typo does not quietly mean "off".
        for bad in [
            "enabled = \"yes\"",
            "enabled = 1",
            "allow-network = true",
            "mode = \"bwrap\"",
        ] {
            let source =
                format!("default_profile = \"local\"\n[sandbox]\n{bad}\n[profiles.local]\n");
            assert!(toml::from_str::<Config>(&source).is_err(), "{bad}");
        }
        assert!(
            !toml::to_string_pretty(&Config::default())
                .unwrap()
                .contains("sandbox")
        );
    }

    #[test]
    fn role_targets_read_and_write_one_text_form() {
        for (text, profile, model) in [
            ("qwen", None, Some("qwen")),
            ("claude/sonnet", Some("claude"), Some("sonnet")),
            ("claude/", Some("claude"), None),
            (
                "openrouter/meta-llama/llama-3",
                Some("openrouter"),
                Some("meta-llama/llama-3"),
            ),
        ] {
            let target = RoleTarget::parse(text).unwrap();
            assert_eq!(target.profile.as_deref(), profile, "{text}");
            assert_eq!(target.model.as_deref(), model, "{text}");
            assert_eq!(target.to_string(), text);
        }
        for bad in ["", "  ", "/model"] {
            assert!(RoleTarget::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn small_is_a_utility_target_not_a_routing_phase() {
        let mut routing = RoleRouting {
            small: Some(RoleTarget::parse("local/tiny").unwrap()),
            ..RoleRouting::default()
        };
        assert!(!routing.is_empty());
        assert!(!routing.is_configured(), "small alone routes no phase");
        assert_eq!(
            routing.targets().map(|(role, _)| role).collect::<Vec<_>>(),
            ["small"]
        );
        routing.small = Some(RoleTarget::default());
        assert!(
            routing
                .validate()
                .unwrap_err()
                .to_string()
                .contains("routing.small")
        );
    }

    #[test]
    fn aliases_resolve_through_a_bounded_chain() {
        let alias = |pairs: &[(&str, &str)]| Config {
            aliases: pairs
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
            ..Config::default()
        };
        let config = alias(&[
            ("fast", "openai/mini"),
            ("quick", "fast"),
            ("bare", "gpt-x"),
        ]);
        let target = config.resolve_alias("quick").unwrap().unwrap();
        assert_eq!(target, RoleTarget::parse("openai/mini").unwrap());
        assert_eq!(
            config
                .resolve_alias(" bare ")
                .unwrap()
                .unwrap()
                .model
                .as_deref(),
            Some("gpt-x")
        );
        assert_eq!(config.resolve_alias("not-an-alias").unwrap(), None);

        // Four aliases in a row are allowed, five are not.
        let four = alias(&[("a", "b"), ("b", "c"), ("c", "d"), ("d", "p/m")]);
        assert_eq!(
            four.resolve_alias("a").unwrap().unwrap().model.as_deref(),
            Some("m")
        );
        let five = alias(&[("a", "b"), ("b", "c"), ("c", "d"), ("d", "e"), ("e", "p/m")]);
        assert!(format!("{:#}", five.resolve_alias("a").unwrap_err()).contains("more than 4"));

        let cycle = alias(&[("a", "b"), ("b", "a")]);
        assert!(format!("{:#}", cycle.resolve_alias("a").unwrap_err()).contains("cycle"));
        let selfish = alias(&[("a", "a")]);
        assert!(selfish.resolve_alias("a").is_err());
        let empty = alias(&[("a", " ")]);
        assert!(empty.resolve_alias("a").is_err());
    }

    #[test]
    fn a_cost_cap_needs_a_price_for_the_model_that_runs() {
        let mut profile = Profile {
            max_cost_usd: Some(5.0),
            ..Profile::default()
        };
        profile.validate().unwrap();
        let message = format!("{:#}", profile.check_cost_cap().unwrap_err());
        assert!(
            message.contains("max_cost_usd") && message.contains("pricing"),
            "{message}"
        );

        // Pricing on the profile covers every model it serves...
        profile.pricing = Some(ModelPricing {
            input_per_million: 1.0,
            output_per_million: 2.0,
            ..ModelPricing::default()
        });
        profile.check_cost_cap().unwrap();
        // ...and the per-model entry prices the model that is selected.
        profile.pricing = None;
        profile.models.insert(
            "priced".into(),
            ModelSettings {
                pricing: Some(ModelPricing::default()),
                ..ModelSettings::default()
            },
        );
        assert!(
            profile
                .effective_for_model("priced")
                .check_cost_cap()
                .is_ok()
        );
        assert!(
            profile
                .effective_for_model("other")
                .check_cost_cap()
                .is_err()
        );

        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            profile.max_cost_usd = Some(bad);
            assert!(profile.validate().is_err(), "{bad}");
        }
    }

    fn small_profiles() -> (Profile, BTreeMap<String, Profile>) {
        let mut local = Profile::default();
        local.routing.small = Some(RoleTarget {
            profile: Some("tiny".into()),
            model: Some("tiny-model".into()),
        });
        let tiny = Profile {
            model: "tiny-default".into(),
            ..Profile::default()
        };
        let profiles = BTreeMap::from([("local".into(), local.clone()), ("tiny".into(), tiny)]);
        (local, profiles)
    }

    #[test]
    fn the_small_target_resolves_like_any_other_with_its_model_laid_over_its_profile() {
        let (local, profiles) = small_profiles();
        let small = local.resolve_small("local", &profiles).unwrap().unwrap();
        assert_eq!(small.model, "tiny-model");
        assert!(
            Profile::default()
                .resolve_small("local", &profiles)
                .unwrap()
                .is_none()
        );
        // A target without a profile is the profile it is read from, as it runs.
        let mut same = Profile::default();
        same.routing.small = Some(RoleTarget {
            profile: None,
            model: Some("m".into()),
        });
        let small = same.resolve_small("local", &profiles).unwrap().unwrap();
        assert_eq!(small.model, "m");
    }

    #[test]
    fn an_unresolvable_small_target_is_an_error_and_never_the_active_profile() {
        let (mut local, mut profiles) = small_profiles();
        profiles.remove("tiny");
        let error = format!("{:#}", local.resolve_small("local", &profiles).unwrap_err());
        assert!(
            error.contains("routing.small") && error.contains("'tiny'"),
            "{error}"
        );
        // Nor does a profile that cannot chat stand in for it.
        profiles.insert(
            "tiny".into(),
            Profile {
                roles: vec![ModelRole::Embed],
                ..Profile::default()
            },
        );
        assert!(local.resolve_small("local", &profiles).is_err());
        // The check an agent makes where it starts refuses it too.
        let config = Config {
            profiles,
            ..Config::default()
        };
        local.routing.small = Some(RoleTarget {
            profile: Some("gone".into()),
            model: None,
        });
        assert!(config.check_profile_references("local", &local).is_err());
    }

    #[test]
    fn fallback_targets_are_validated_and_their_profiles_must_exist() {
        let config = config_from(
            "default_profile = \"local\"\n[profiles.local]\n[[profiles.local.fallback]]\nprofile = \"gone\"\nmodel = \"m\"\n[profiles.claude]\n",
        );
        let message = format!("{:#}", config.check_references("local").unwrap_err());
        assert!(
            message.contains("profiles.local.fallback[0].profile") && message.contains("'gone'"),
            "{message}"
        );
        config.check_references("claude").unwrap();

        let mut profile = Profile::default();
        profile.fallback.push(RoleTarget::default());
        assert!(
            profile
                .validate()
                .unwrap_err()
                .to_string()
                .contains("fallback[0]")
        );
    }

    #[test]
    fn a_default_config_writes_none_of_the_optional_tables() {
        let rendered = toml::to_string_pretty(&Config::default()).unwrap();
        for absent in [
            "aliases",
            "favorites",
            "fallback",
            "models",
            "pricing",
            "max_cost_usd",
            "permissions",
            "sandbox",
        ] {
            assert!(!rendered.contains(absent), "{absent} in:\n{rendered}");
        }
    }

    #[test]
    fn a_profile_is_added_once_and_never_replaced() {
        let mut config = Config::default();
        let hosted = Profile {
            base_url: "https://models.example.test/v1".into(),
            ..Profile::default()
        };
        assert_eq!(
            config
                .add_profile(" hosted ", hosted.clone(), false)
                .unwrap(),
            "hosted"
        );
        assert_eq!(config.default_profile, "local");
        // A second add keeps the first, with what it carries.
        config.profiles.get_mut("hosted").unwrap().api_key = Some(Secret::Literal("kept".into()));
        let error = config
            .add_profile("hosted", Profile::default(), true)
            .unwrap_err();
        assert!(format!("{error:#}").contains("already exists"), "{error:#}");
        assert_eq!(
            config.default_profile, "local",
            "a refused add selects nothing"
        );
        assert!(config.profiles["hosted"].api_key.is_some());

        assert!(config.add_profile("  ", hosted.clone(), false).is_err());
        assert!(config.add_profile("a/b", hosted.clone(), false).is_err());
        let mut invalid = hosted.clone();
        invalid.model.clear();
        assert!(config.add_profile("bad", invalid, false).is_err());
        assert!(!config.profiles.contains_key("bad"));
        config.add_profile("third", hosted, true).unwrap();
        assert_eq!(config.default_profile, "third");
    }

    #[test]
    fn references_to_a_profile_name_every_setting_that_would_dangle() {
        let mut config = config_from(
            "default_profile = \"local\"\n[profiles.local]\n[profiles.local.routing.reviewer]\nprofile = \"claude\"\n[[profiles.local.fallback]]\nprofile = \"claude\"\n[profiles.claude]\n[aliases]\nbig = \"claude/opus\"\nplain = \"opus\"\n",
        );
        config.favorites = vec!["claude/opus".into(), "local/small".into()];
        config.default_profile = "claude".into();
        assert_eq!(
            config.references_to("claude"),
            [
                "profiles.local.routing.reviewer.profile",
                "profiles.local.fallback[0].profile",
                "aliases.big",
                "favorites",
                "default_profile",
            ]
        );
        assert_eq!(config.references_to("local"), ["favorites"]);
        assert!(config.references_to("nobody").is_empty());
    }

    #[test]
    fn references_are_checked_on_the_profile_as_it_will_run() {
        let config = config_from("default_profile = \"local\"\n[profiles.local]\n");
        config.check_references("local").unwrap();
        let mut effective = config.profiles["local"].clone();
        effective.routing.small = Some(RoleTarget::parse("gone/tiny").unwrap());
        let message = format!(
            "{:#}",
            config
                .check_profile_references("local", &effective)
                .unwrap_err()
        );
        assert!(
            message.contains("profiles.local.routing.small.profile"),
            "{message}"
        );
    }

    #[test]
    fn a_redacted_profile_hides_its_key_and_header_values() {
        let mut profile = Profile {
            api_key: Some(Secret::Literal("sk-secret".into())),
            ..Profile::default()
        };
        profile
            .headers
            .insert("X-Org".into(), Secret::Literal("org-secret".into()));
        profile
            .headers
            .insert("X-Env".into(), Secret::Environment { env: "ORG".into() });
        let shown = toml::to_string_pretty(&profile.redacted()).unwrap();
        assert!(!shown.contains("secret"), "{shown}");
        assert!(
            shown.contains("ORG"),
            "a variable name is not a secret: {shown}"
        );
    }

    #[test]
    fn every_display_of_a_profile_hides_its_credentials() {
        use crate::config::overrides::{describe_override, describe_profile_setting};
        let mut profile = Profile {
            api_key: Some(Secret::Literal("sk-key-secret".into())),
            transport: TransportOptions {
                proxy_url: Some("http://proxyuser:proxy-secret@proxy.test:3128".into()),
                ca_cert_path: None,
            },
            ..Profile::default()
        };
        profile
            .headers
            .insert("x-org".into(), Secret::Literal("org-secret".into()));
        profile
            .env_headers
            .insert("x-team".into(), "TEAM_TOKEN_VAR".into());
        let mut config = Config::default();
        config.profiles.insert("p".into(), profile.clone());
        let mut overrides = ProfileOverrides::default();
        overrides
            .parse_and_apply("headers.x-org=env:ORG_SECRET_VAR")
            .unwrap();
        overrides
            .parse_and_apply("env_headers.x-team=TEAM_TOKEN_VAR")
            .unwrap();
        let effective = overrides.apply_to(&profile).unwrap();

        let shown = [
            // `config show`
            toml::to_string_pretty(&config.redacted()).unwrap(),
            // `config show --effective` and `doctor`
            toml::to_string_pretty(&effective.redacted()).unwrap(),
            // debug output
            format!("{profile:?} {config:?}"),
            // `/set` and `/status` listings, and the settings panel
            overrides
                .iter()
                .map(|(key, action)| describe_override(&key, &action))
                .collect::<Vec<_>>()
                .join(","),
            describe_profile_setting(&effective, "headers.x-org").unwrap(),
            describe_profile_setting(&effective, "env_headers.x-team").unwrap(),
            // errors
            format!(
                "{:#}",
                ProfileOverrides::default()
                    .parse_and_apply("env_headers.x-team=org-secret")
                    .unwrap_err()
            ),
            {
                let mut bad = profile.clone();
                bad.env_headers
                    .insert("x-bad".into(), "sk-key-secret".into());
                format!("{:#}", bad.validate().unwrap_err())
            },
        ]
        .join("\n");
        for secret in ["sk-key-secret", "org-secret", "proxy-secret", "proxyuser"] {
            assert!(!shown.contains(secret), "{secret} shown:\n{shown}");
        }
        // Variable names are not secrets and stay visible.
        assert!(shown.contains("TEAM_TOKEN_VAR"), "{shown}");
    }

    #[test]
    fn typed_model_text_follows_one_grammar() {
        let profile = |base_url: &str, model: &str| Profile {
            base_url: base_url.into(),
            model: model.into(),
            ..Profile::default()
        };
        let mut openrouter = profile("https://openrouter.ai/api/v1", "openai/gpt-4.1");
        openrouter
            .models
            .insert("tuned".into(), ModelSettings::default());
        let mut config = Config {
            default_profile: "openrouter".into(),
            profiles: BTreeMap::from([
                ("openrouter".into(), openrouter),
                (
                    "anthropic".into(),
                    profile("https://api.anthropic.com/v1", "claude-a"),
                ),
                ("local".into(), profile("http://127.0.0.1:8080/v1", "qwen")),
            ]),
            aliases: BTreeMap::from([
                ("fast".into(), "local/small".into()),
                ("tune".into(), "tuned".into()),
                // Even an alias named like a model id the profile serves is an alias first.
                ("openai/gpt-4.1".into(), "local/".into()),
            ]),
            ..Config::default()
        };
        let choose = |config: &Config, discovered: &[&str], text: &str| {
            let discovered: Vec<String> = discovered.iter().map(|m| (*m).to_owned()).collect();
            let choice = config
                .resolve_model("openrouter", &discovered, text, |_| false)
                .unwrap()
                .choice;
            (choice.profile, choice.model)
        };
        let pair = |profile: &str, model: &str| (profile.to_owned(), model.to_owned());

        // 1. alias, whose target is read like any text; the alias wins over a known id.
        assert_eq!(choose(&config, &[], "fast"), pair("local", "small"));
        assert_eq!(choose(&config, &[], "tune"), pair("openrouter", "tuned"));
        assert_eq!(
            choose(&config, &[], "openai/gpt-4.1"),
            pair("local", "qwen")
        );
        config.aliases.remove("openai/gpt-4.1");
        // 2. a known id, however a slash falls in it, in the case the server uses.
        assert_eq!(
            choose(&config, &[], "openai/gpt-4.1"),
            pair("openrouter", "openai/gpt-4.1")
        );
        assert_eq!(choose(&config, &[], "TUNED"), pair("openrouter", "tuned"));
        assert_eq!(
            choose(
                &config,
                &["anthropic/claude-sonnet-4"],
                "Anthropic/Claude-Sonnet-4"
            ),
            pair("openrouter", "anthropic/claude-sonnet-4"),
            "a discovered id beats a configured profile of the same first word"
        );
        // 3. `<profile>/<model>` and `<profile>/`.
        assert_eq!(choose(&config, &[], "local/other"), pair("local", "other"));
        assert_eq!(
            choose(&config, &[], "local/vendor/m"),
            pair("local", "vendor/m")
        );
        assert_eq!(choose(&config, &[], "local/"), pair("local", "qwen"));
        // 4. anything else is a model id on this profile.
        assert_eq!(
            choose(&config, &[], "anthropic-ish/claude"),
            pair("openrouter", "anthropic-ish/claude")
        );
        assert_eq!(
            choose(&config, &[], "mystery"),
            pair("openrouter", "mystery")
        );
        assert_eq!(
            choose(&config, &[], "meta-llama/llama-3"),
            pair("openrouter", "meta-llama/llama-3"),
            "a vendor prefix that is no profile is part of the id"
        );
        assert!(
            config
                .resolve_model("openrouter", &[], "  ", |_| false)
                .is_err()
        );
        assert!(config.resolve_model("gone", &[], "x", |_| false).is_err());
    }

    #[test]
    fn resolution_cases_that_misroute_are_pinned_and_say_where_text_went() {
        let preset = |name: &str| find_preset(name).unwrap().to_profile();
        let mut openrouter = preset("openrouter");
        openrouter.model = "openai/gpt-4.1".into();
        let config = Config {
            default_profile: "openrouter".into(),
            profiles: BTreeMap::from([
                ("openrouter".into(), openrouter),
                ("openai".into(), preset("openai")),
                ("anthropic".into(), preset("anthropic")),
            ]),
            aliases: BTreeMap::from([("gpt-4.1".into(), "anthropic/claude-sonnet-4-5".into())]),
            ..Config::default()
        };
        let by = |text: &str, project: bool| {
            config
                .resolve_model("openrouter", &[], text, |_| project)
                .unwrap()
        };
        let notice = |resolution: &ModelResolution| {
            resolution.notice("openrouter", |_| "your config".to_owned())
        };

        // A vendor prefix that is also a profile moves the session to that
        // vendor's own profile: the gateway's id for it is the preset's model
        // (known), the vendor's other ids are not. The notice says so.
        let moved = by("openai/gpt-4o", false);
        assert_eq!(
            (moved.choice.profile.as_str(), moved.choice.model.as_str()),
            ("openai", "gpt-4o")
        );
        assert_eq!(notice(&moved).unwrap(), "Using openai/gpt-4o");
        // The gateway's own known id stays on the gateway and needs no notice.
        let own = by("openai/gpt-4.1", false);
        assert_eq!(own.choice.profile, "openrouter");
        assert_eq!(notice(&own), None);
        // An alias named like an id the profile serves: the user's wins, a
        // project's yields.
        let user_alias = by("gpt-4.1", false);
        assert_eq!(user_alias.choice.profile, "anthropic");
        assert_eq!(
            notice(&user_alias).unwrap(),
            "Using anthropic/claude-sonnet-4-5 (alias 'gpt-4.1' from your config)"
        );
        // A plain id on the current profile has no notice.
        assert_eq!(notice(&by("mystery", false)), None);
    }

    #[test]
    fn profiles_named_like_aliases_or_model_words_are_fine_but_such_aliases_are_not() {
        // A profile is only read before a `/`, and an alias only as the whole
        // text, so neither shadows the other: `fast` names the profile for
        // `--profile fast` and `fast/m`, and the alias for `--model fast`.
        let mut config = Config::default();
        config.aliases.insert("fast".into(), "local/small".into());
        for name in ["fast", "reset", "save"] {
            config.add_profile(name, Profile::default(), false).unwrap();
        }
        let by = |text: &str| {
            config
                .resolve_model("local", &[], text, |_| false)
                .unwrap()
                .choice
        };
        assert_eq!(by("fast").model, "small");
        assert_eq!(by("save/x").profile, "save");
        // A config that already names such a profile loads and runs.
        let loaded = config_from("default_profile = \"save\"\n[profiles.save]\n[profiles.reset]\n");
        loaded.check_references("save").unwrap();
        assert_eq!(loaded.profile(Some("reset")).unwrap().0, "reset");
        // `/model reset` and `/model save` are commands, so an alias of that
        // name could never be used: `config validate` says so.
        config.aliases.insert("Reset".into(), "local/x".into());
        let issues = config.validate_all();
        assert!(
            issues
                .iter()
                .any(|issue| issue.scope == "aliases.Reset"
                    && issue.message.contains("`/model` takes")),
            "{issues:?}"
        );
    }

    #[test]
    fn known_models_are_the_configured_listed_and_preset_ones_without_repeats() {
        let preset = find_preset("openai").unwrap();
        let mut profile = preset.to_profile();
        profile.model = "gpt-4.1-mini".into();
        profile.models.insert("o3".into(), ModelSettings::default());
        profile
            .models
            .insert("gpt-4.1-mini".into(), ModelSettings::default());
        assert_eq!(profile.known_models(), ["gpt-4.1-mini", "o3", preset.model]);
        assert_eq!(
            Profile::default().known_models(),
            [Profile::default().model]
        );
    }

    #[test]
    fn connecting_a_preset_adds_it_by_id_or_alias_and_never_replaces_a_profile() {
        let mut config = Config::default();
        let (preset, name) = config.connect_preset(" Claude ", None, false).unwrap();
        assert_eq!((preset.id, name.as_str()), ("anthropic", "anthropic"));
        assert_eq!(config.profiles["anthropic"].api, Api::Anthropic);
        assert_eq!(config.default_profile, "local");

        let (_, name) = config.connect_preset("ollama", Some("home"), true).unwrap();
        assert_eq!(name, "home");
        assert_eq!(config.default_profile, "home");

        // A customised profile of that name is not overwritten by preset defaults.
        config.profiles.get_mut("anthropic").unwrap().model = "mine".into();
        let error = config.connect_preset("anthropic", None, false).unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        assert_eq!(config.profiles["anthropic"].model, "mine");

        let error = config.connect_preset("nonesuch", None, false).unwrap_err();
        assert!(error.to_string().contains("openai"), "{error}");
        assert!(config.connect_preset("openai", Some("a/b"), false).is_err());
    }
}
