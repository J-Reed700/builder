//! Configuration: the user's and the project's settings, their layers and
//! trust, profiles and their overrides, and the file helpers (`files`) that
//! the configuration and the store share.
mod completion;
pub mod files;
pub mod host;
pub mod import;
pub mod layers;
mod local_server;
pub mod location;
pub mod migrate;
mod model_settings;
pub mod overrides;
mod permissions;
mod persistence;
pub mod pipeline;
pub mod presets;
mod profile;
mod routing;
mod session_record;
mod transport;
pub mod trust;
mod validate;
pub use completion::{
    CompletionOptions, ReasoningEffort, ReasoningHistory, SessionRuntimeConfig, ToolChoice,
};
pub use layers::{
    Admission, PROJECT_FILES, ProjectConfig, ProjectFile, Resolved, SessionInputs, SettingSources,
    Source, Stack, Switched, TypedFlags, dropped_flags_notice, endpoint_id, load_project,
};
pub use local_server::{
    DEFAULT_LOCAL_CTX_SIZE, DEFAULT_LOCAL_GPU_LAYERS, DEFAULT_STARTUP_TIMEOUT_SECS, LocalLaunch,
    LocalServerConfig, MAX_STARTUP_TIMEOUT_SECS,
};
pub use model_settings::ModelSettings;
pub use overrides::{
    DisplayedKeys, OverrideAction, ProfileOverrides, ROUTING_KEYS, ROUTING_ROLES,
    describe_override, describe_profile_setting, displayed_keys, supported_keys,
};
pub use permissions::{PermissionsConfig, SandboxConfig};
pub use persistence::ensure_home;
pub use pipeline::PipelineSettings;
pub use presets::{ProviderPreset, all_presets, default_api_key_envs_for_profile, find_preset};
pub(crate) use profile::validate_header_name;
pub use profile::{
    DEFAULT_CONTEXT_TOKENS, EndpointIdentity, MAX_ALIAS_DEPTH, ModelChoice, ModelResolution,
    Profile, RESERVED_MODEL_WORDS,
};
pub use routing::{
    DEFAULT_MAX_REVIEW_CYCLES, MAX_REVIEW_CYCLES_LIMIT, ModelRole, RoleRouting, RoleTarget,
};
pub use transport::TransportOptions;
pub use trust::{Gate, Gated, TrustChange, TrustState, TrustedWorkspace};
pub use validate::{ConfigIssue, ConfigIssueSeverity};
mod secret;
pub use secret::{Secret, display_env_name};
pub use session_record::SessionProfileRepository;

pub use builder_core::domain::protocol::{ANTHROPIC_BASE_URL, Api};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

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
    /// The terminal's color theme, as `/theme` last set it. `BUILDOG_THEME`
    /// goes before it; without either the terminal's background decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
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
    /// Default models pre-selected for multi-model `/review --panel`, as `profile/model`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub review_panel: Vec<String>,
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
            theme: None,
            image_retention_days: default_image_retention_days(),
            profiles: BTreeMap::from([("local".into(), Profile::default())]),
            aliases: BTreeMap::new(),
            favorites: Vec::new(),
            review_panel: Vec::new(),
        }
    }
}
/// Where byte `at` of `source` is, for an error that must not quote it.
fn line_and_column(source: &str, at: usize) -> String {
    let before = &source[..source.floor_char_boundary(at)];
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    format!(", line {line}, column {column}")
}

/// The exact bytes of `config.toml` a [`Config`] was parsed from, as a digest
/// (`None` when there was no file). [`Config::update`] refuses to write over a
/// file whose bytes differ, whatever the difference: a comment edit counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigBaseline(Option<String>);

impl ConfigBaseline {
    fn of(source: Option<&str>) -> Self {
        Self(source.map(|source| builder_core::domain::memory::digest(source.as_bytes())))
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
            Some(source) => toml::from_str(source).map_err(|error| {
                anyhow::anyhow!(
                    "Invalid config: {}{} (TOML syntax or unsupported field/type; source hidden to protect credentials)",
                    path.display(),
                    error
                        .span()
                        .map(|span| line_and_column(source, span.start))
                        .unwrap_or_default()
                )
            })?,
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

    pub fn redacted(&self) -> Self {
        let mut result = self.clone();
        for profile in result.profiles.values_mut() {
            *profile = profile.redacted();
        }
        result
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
            "Profile '{name}' already exists. Change it with `buildog config set -p {name} KEY=VALUE`, or remove it first with `buildog config remove {name}`"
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
                    "Unknown profile '{name}'. Available profiles: {known}. Use buildog config add."
                )
            }
        }
    }
}
pub fn home(override_path: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = override_path {
        return Ok(path);
    }
    let dirs = directories::ProjectDirs::from("dev", "buildog", "buildog")
        .context("Cannot find data directory; set BUILDOG_HOME")?;
    Ok(dirs.data_local_dir().to_path_buf())
}

/// The home `BUILDER_HOME` names. Buildog no longer reads that variable for
/// itself, but the directory may still hold Builder's config and chats.
pub fn legacy_home_override() -> Option<PathBuf> {
    std::env::var_os("BUILDER_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// Legacy pre-rename Builder data directory (`dev.builder.builder` on macOS,
/// `~/.local/share/builder` on Linux, `%LOCALAPPDATA%\builder\builder\data` on
/// Windows, or what `BUILDER_HOME` still names), for `buildog migrate` and the
/// notice that points to it.
pub fn legacy_home() -> Result<PathBuf> {
    if let Some(path) = legacy_home_override() {
        return Ok(path);
    }
    let dirs = directories::ProjectDirs::from("dev", "builder", "builder")
        .context("Cannot find legacy data directory")?;
    Ok(dirs.data_local_dir().to_path_buf())
}

#[cfg(test)]
mod tests;
