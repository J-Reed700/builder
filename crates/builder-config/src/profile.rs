//! A profile: its settings and its own rules: validation, endpoint identity,
//! redaction, per-model settings, and how typed model text and aliases resolve
//! to a profile and model.

use super::{
    Api, CompletionOptions, Config, LocalLaunch, LocalServerConfig, ModelRole, ModelSettings,
    PipelineSettings, ReasoningEffort, ReasoningHistory, RoleRouting, RoleTarget, Secret,
    TransportOptions, all_presets, host, secret,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The window a profile assumes when it sets no `context_tokens` and its
/// server reports none.
pub const DEFAULT_CONTEXT_TOKENS: usize = 65_536;

/// The smallest window a server's report may set. Anything below this is a
/// misreport, not a usable context.
const MIN_REPORTED_CONTEXT: usize = 4096;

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
    /// How much hidden reasoning the model may spend. `None` leaves the
    /// model's own default; each API translates a level its own way. See
    /// [`ReasoningEffort`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional per-turn cap on hidden thinking tokens (`reasoning_budget_tokens`
    /// on llama.cpp/Strata, `budget_tokens` on Anthropic manual thinking, and
    /// `thinkingBudget` on Gemini 2.5). `None` leaves reasoning unrestricted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_budget_tokens: Option<usize>,
    /// HTTP proxy and extra CA certificate for this profile's requests.
    #[serde(skip_serializing_if = "TransportOptions::is_empty")]
    pub transport: TransportOptions,
    /// Optional Builder-managed local `llama-server` daemon backing this
    /// profile. Configured only in user-global `config.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_server: Option<LocalServerConfig>,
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
    /// The most context a request may fill, when you want a ceiling. Left
    /// out, the window is what the server reports for the model it has
    /// loaded, or [`DEFAULT_CONTEXT_TOKENS`] when it reports none. Set, the
    /// server's report can lower it but never raise it. See
    /// [`Profile::context_window`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<usize>,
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
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            transport: TransportOptions::default(),
            local_server: None,
            stream: true,
            stream_usage: true,
            tools: true,
            context_tokens: None,
            max_output_tokens: 16384,
            auto_compact: true,
            compact_at_percent: 75,
            max_attempts: 5,
            connect_timeout_secs: 10,
            idle_timeout_secs: 300,
            request_timeout_secs: 900,
            reasoning_history: ReasoningHistory::CurrentTurn,
        }
    }
}

impl Profile {
    /// Whether the endpoint is on this machine or its own network.
    pub fn is_local(&self) -> bool {
        self.local_server.is_some() || host::is_local_url(&self.base_url)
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
        self.validate_effective()?;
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
        Ok(())
    }

    /// Validate this profile's effective runtime settings without re-validating
    /// unrelated sibling entries in [`Profile::models`]. Stored profiles in
    /// `config.toml` still go through [`Profile::validate`].
    pub fn validate_effective(&self) -> Result<()> {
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
        if let Some(local) = &self.local_server {
            ensure!(
                self.api == Api::OpenAi,
                "local_server requires api = \"openai\" (llama-server speaks OpenAI Chat Completions)"
            );
            local.validate()?;
            self.check_served(&self.model)?;
        }
        for (index, target) in self.fallback.iter().enumerate() {
            target.validate(&format!("fallback[{index}]"))?;
        }
        Ok(())
    }

    /// Canonical identity of this profile's target endpoint and wire protocol.
    #[must_use]
    pub fn endpoint_identity(&self) -> EndpointIdentity {
        EndpointIdentity::from_profile(self)
    }

    /// A stable identity of the server this profile talks to: the scheme and
    /// host (lowercased, with `localhost`, `127.0.0.1` and `::1` unified),
    /// non-default port and path of `base_url`, without a trailing slash, query
    /// or credentials. Two profiles with the same key reach the same server,
    /// whatever they are named. The protocol leads, so a profile pointed at
    /// the same URL over another API is a different endpoint: a session saves
    /// the key with its profile, and a resume can tell that the profile has
    /// been pointed somewhere else since.
    #[must_use]
    pub fn endpoint_key(&self) -> String {
        self.endpoint_identity().endpoint_key()
    }

    /// Whether `saved`, an endpoint key a chat was stored with, names this
    /// profile's server. Keys saved before loopback spellings were unified
    /// hold `127.0.0.1` where [`Self::endpoint_key`] now says `localhost`.
    #[must_use]
    pub fn is_saved_endpoint(&self, saved: &str) -> bool {
        let current = self.endpoint_key();
        if saved == current {
            return true;
        }
        self.local_server.is_none()
            && saved.split_once(' ').is_some_and(|(api, server)| {
                format!("{api} {}", EndpointIdentity::normalize_url(server)) == current
            })
    }

    /// Canonical host/server identity (independent of wire protocol when
    /// comparing raw servers, or `local-server <model-path>` for managed
    /// daemons). Two profiles with the same `server_key` share the same
    /// backend server (e.g. for KV-cache / slot-sharing checks).
    #[must_use]
    pub fn server_key(&self) -> String {
        self.endpoint_identity().server_key().to_owned()
    }

    /// The managed server this profile runs on, with what it is launched for
    /// filled in: the same for the profile in `config.toml` and for a session
    /// that changed its window. `None` when the profile manages no server.
    #[must_use]
    pub fn launched_local_server(&self) -> Option<LocalServerConfig> {
        let mut local = self.local_server.clone()?;
        local.launch.get_or_insert_with(|| LocalLaunch {
            model: self.model.clone(),
            context_tokens: self
                .models
                .get(&self.model)
                .and_then(|settings| settings.context_tokens)
                .or(self.context_tokens),
        });
        Some(local)
    }

    /// Refuse `model` when this profile's managed server runs another one. Such
    /// a server loads one model file and answers for it whatever name a request
    /// gives, so asking it for another model would silently get this one.
    ///
    /// # Errors
    /// The profile manages a server and `model` is not the one it runs.
    pub fn check_served(&self, model: &str) -> Result<()> {
        let Some(launch) = self.launched_local_server().and_then(|local| local.launch) else {
            return Ok(());
        };
        ensure!(
            launch.model.eq_ignore_ascii_case(model),
            "This profile runs one local model, '{}', so it cannot run '{model}'. Use a profile that has '{model}', or set one up from its .gguf file with `buildog --profile NAME local setup /path/to/model.gguf`",
            launch.model
        );
        Ok(())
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
            self.max_output_tokens > 0,
            "The output budget must be positive"
        );
        ensure!(
            self.reasoning_budget_tokens != Some(0),
            "Reasoning budget must be positive"
        );
        // A window only the server knows is fitted when it is known (see
        // `fit_output`); one set here must leave the prompt room.
        if let Some(context) = self.context_tokens {
            ensure!(
                context.saturating_sub(self.max_output_tokens) > 1024,
                "Context budget must exceed output budget by more than 1024 tokens"
            );
        }
        Ok(())
    }

    /// The window a request of this profile may fill, given what its server
    /// reports for the loaded model (`None` when it reports nothing): the
    /// report, within `context_tokens` when that is set. Without a usable
    /// report it is `context_tokens`, or [`DEFAULT_CONTEXT_TOKENS`].
    pub fn context_window(&self, reported: Option<usize>) -> usize {
        self.known_window(reported)
            .unwrap_or(DEFAULT_CONTEXT_TOKENS)
    }

    /// [`Self::context_window`] when something gives it, for showing: `None`
    /// when the profile sets no window and the server reports none.
    pub fn known_window(&self, reported: Option<usize>) -> Option<usize> {
        let reported = reported.filter(|tokens| *tokens >= MIN_REPORTED_CONTEXT);
        match (self.context_tokens, reported) {
            (Some(ceiling), Some(reported)) => Some(ceiling.min(reported)),
            (ceiling, reported) => ceiling.or(reported),
        }
    }

    /// This profile as it runs `model`: the per-model entry in
    /// [`Profile::models`], when there is one, applied over the profile's own
    /// settings. A profile that is already running `model` keeps what it has
    /// that the entry does not set. Where a profile's window or
    /// sampling for a model is wanted, ask the profile returned here.
    pub fn effective_for_model(&self, model: &str) -> Self {
        let mut effective = self.clone();
        effective.local_server = self.launched_local_server();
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
        // A managed server runs its one model and no other.
        if self.local_server.is_some() {
            return vec![self.model.clone()];
        }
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

    pub fn endpoint(&self, suffix: &str) -> String {
        format!("{}/{}", self.base_url.trim_end_matches('/'), suffix)
    }
}

/// Canonical identity of a profile's target server and wire protocol.
///
/// Normalizes scheme/host case, loopback spellings (`localhost`, `127.0.0.1`,
/// `::1`), default HTTP/HTTPS ports and trailing slashes so every subsystem shares one identity
/// model:
/// - [`Self::server_key`]: host/server identity (for KV-cache / slot sharing).
/// - [`Self::endpoint_key`]: trust boundary identity (API protocol + server).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EndpointIdentity {
    api: Api,
    server: String,
    is_local_server: bool,
}

impl EndpointIdentity {
    #[must_use]
    pub fn from_profile(profile: &Profile) -> Self {
        if let Some(local) = &profile.local_server {
            return Self {
                api: profile.api,
                server: format!("local-server {}", local.endpoint_identity()),
                is_local_server: true,
            };
        }
        Self::from_api_and_url(profile.api, &profile.base_url)
    }

    #[must_use]
    pub fn from_api_and_url(api: Api, base_url: &str) -> Self {
        Self {
            api,
            server: Self::normalize_url(base_url),
            is_local_server: false,
        }
    }

    /// Normalize a raw server URL to its canonical server key:
    /// lowercased scheme/host, `localhost`/`127.0.0.1`/`::1` unified to
    /// `localhost`, default port omitted, trailing slashes stripped, path
    /// case-sensitive. Non-URL strings are trimmed of whitespace and trailing
    /// slashes as-is.
    #[must_use]
    pub fn normalize_url(raw: &str) -> String {
        match url::Url::parse(raw.trim()) {
            Ok(url) => {
                let host = match url.host() {
                    Some(url::Host::Domain("localhost")) => "localhost".to_owned(),
                    Some(url::Host::Ipv4(ip)) if ip == std::net::Ipv4Addr::LOCALHOST => {
                        "localhost".to_owned()
                    }
                    Some(url::Host::Ipv6(ip)) if ip == std::net::Ipv6Addr::LOCALHOST => {
                        "localhost".to_owned()
                    }
                    Some(other) => other.to_string(),
                    None => String::new(),
                };
                let mut key = format!("{}://{host}", url.scheme());
                if let Some(port) = url.port() {
                    key.push_str(&format!(":{port}"));
                }
                key.push_str(url.path().trim_end_matches('/'));
                key
            }
            Err(_) => raw.trim().trim_end_matches('/').to_owned(),
        }
    }

    /// Host/server identity (independent of wire protocol for HTTP URLs, or
    /// `local-server <model-path>` for managed daemons).
    #[must_use]
    pub fn server_key(&self) -> &str {
        &self.server
    }

    /// Trust-boundary identity: wire protocol + server (or
    /// `local-server <model-path>` for managed daemons).
    #[must_use]
    pub fn endpoint_key(&self) -> String {
        if self.is_local_server {
            self.server.clone()
        } else {
            format!("{} {}", self.api.as_str(), self.server)
        }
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

fn validate_base_url(base_url: &str) -> Result<()> {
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

impl Config {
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
}
