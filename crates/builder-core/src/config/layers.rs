//! The one config stack: how the user's profile, a trusted project's settings,
//! the session and the command line become the profile a session runs, and
//! where each setting came from.
//!
//! From lowest to highest:
//!
//! 1. the user's profile, from `config.toml` (the only file Builder writes);
//! 2. the entry for the model it ends up on, `[profiles.<name>.models."<id>"]`;
//! 3. the project's settings, from [`PROJECT_FILES`] in a trusted workspace;
//! 4. the session's overrides (`/set`, `/model`), saved with the session;
//! 5. this invocation's command-line flags.
//!
//! Layers 3 and 5 exist only in memory: nothing here, and nothing that takes a
//! [`Resolved`], writes them to `config.toml` or into a session. Config
//! writers never see this view; they change the user's file through
//! [`Config::update`] and re-resolve.
//!
//! [`Stack::resolve`] is the one function that orders the layers and records
//! where each value came from. Startup, resume, `doctor` and
//! `config show --effective` all call it, and so will the commands that
//! switch profile or model.
//!
//! # What a project may say
//!
//! A project file is not the user's: a cloned repository ships it. The files
//! are read only for a workspace the caller has found trusted (see
//! [`super::trust`]), all with the same [`ProjectConfig`], whose fields
//! are the whole allow-list. Anything else is an error naming the key and the
//! file, because `deny_unknown_fields` rejects it before it can mean anything:
//!
//! - choose among the user's own profiles: `default_profile`, the
//!   `[routing]` roles, `[aliases]` and `favorites`, each naming a profile
//!   that exists in the user's config;
//! - `[pipeline]` settings;
//! - `system_prompt`, text added to the system prompt of sessions started in
//!   the workspace (a trusted repository can already add `AGENTS.md`);
//! - tighten only: `max_cost_usd` can lower the user's cap, `[permissions]`
//!   can add `deny_*` and `ask_*` entries and keep fewer `allow_*` entries,
//!   `[sandbox]` can turn the sandbox on and the network off.
//!
//! Never: endpoints, credentials, headers, transport, request-body fields,
//! pricing, fallbacks, per-model entries, new profiles or trust.
use super::{Config, Profile, ProfileOverrides, RoleTarget, overrides::OverrideLayer, trust::Gate};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

/// The workspace files that make up the project layer, lowest first. Later
/// files win where they set the same thing. Every one has the same allow-list:
/// the gitignored `.local` file is the user's own only by convention, and a
/// repository can ship it.
pub const PROJECT_FILES: [&str; 3] = [
    ".builder.toml",
    ".builder/config.toml",
    ".builder/config.local.toml",
];

/// The most text a project may add to the system prompt.
pub const MAX_SYSTEM_PROMPT_BYTES: usize = 16 * 1024;

/// The routing roles a project may name. `escalate_on_stall` is not among
/// them: it decides when a session leaves its own model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectRouting {
    pub planner: Option<RoleTarget>,
    pub implementer: Option<RoleTarget>,
    pub reviewer: Option<RoleTarget>,
    pub small: Option<RoleTarget>,
}

/// `[permissions]` in a project file. Adding to `deny_*` and `ask_*` only
/// narrows what runs unattended. An `allow_*` list keeps only the entries the
/// user's own list also holds, so it can shrink the user's allow-list and
/// never extend it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectPermissions {
    pub deny_tools: Vec<String>,
    pub deny_shell_prefixes: Vec<String>,
    pub ask_tools: Vec<String>,
    pub ask_shell_prefixes: Vec<String>,
    pub allow_tools: Option<Vec<String>>,
    pub allow_shell_prefixes: Option<Vec<String>>,
}

/// `[sandbox]` in a project file: it may only ask for more isolation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectSandbox {
    /// Only `true` is accepted.
    pub enabled: Option<bool>,
    /// Only `false` is accepted.
    pub allow_network: Option<bool>,
}

/// One project settings file: the allow-list, and nothing else.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectConfig {
    pub default_profile: Option<String>,
    pub routing: ProjectRouting,
    pub aliases: BTreeMap<String, String>,
    pub favorites: Vec<String>,
    pub pipeline: BTreeMap<String, toml::Value>,
    /// Added to the system prompt of a session started in this workspace. A
    /// session keeps the prompt it started with.
    pub system_prompt: Option<String>,
    /// Lowers the user's cap, or sets one where the user has none.
    pub max_cost_usd: Option<f64>,
    pub permissions: ProjectPermissions,
    pub sandbox: ProjectSandbox,
}

impl ProjectConfig {
    /// The values no user config could make tighter: a project that asks to
    /// switch the sandbox off or open the network is refused outright rather
    /// than quietly ignored.
    fn validate(&self) -> Result<()> {
        if let Some(prompt) = &self.system_prompt {
            ensure!(
                !prompt.trim().is_empty() && prompt.len() <= MAX_SYSTEM_PROMPT_BYTES,
                "system_prompt must be text of at most {MAX_SYSTEM_PROMPT_BYTES} bytes"
            );
        }
        ensure!(
            self.sandbox.enabled != Some(false),
            "sandbox.enabled = false would loosen the sandbox; a project can only turn it on"
        );
        ensure!(
            self.sandbox.allow_network != Some(true),
            "sandbox.allow_network = true would loosen the sandbox; a project can only turn the network off"
        );
        Ok(())
    }
}

/// A project file that was read and passed the allow-list.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectFile {
    pub path: PathBuf,
    pub config: ProjectConfig,
}

/// The project files of the workspace `gate` was read for, in
/// [`PROJECT_FILES`] order, parsed from the bytes the gate holds. An untrusted
/// workspace has no project layer: the result is empty, and what is passed to
/// [`Stack::open`] is nothing.
///
/// A file that is not valid, or says anything outside [`ProjectConfig`], is an
/// error naming the file and what is wrong. The message does not quote the
/// file's lines, but a value of the wrong type is quoted as the TOML parser
/// reports it (`invalid type: string "x", expected f64`), so an error can
/// contain that one value.
pub fn load_project(gate: &Gate) -> Result<Vec<ProjectFile>> {
    let mut files = Vec::new();
    for relative in PROJECT_FILES {
        let path = gate.root().join(relative);
        let Some(source) = gate
            .honored(relative)
            .text(format_args!("Cannot read {}:", path.display()))?
        else {
            continue;
        };
        let config: ProjectConfig = toml::from_str(source).map_err(|error| {
            // The message names the field; the error's own text would quote the line.
            anyhow::anyhow!(
                "Invalid project config {}: {}",
                path.display(),
                error.message()
            )
        })?;
        config
            .validate()
            .with_context(|| format!("Invalid project config {}", path.display()))?;
        files.push(ProjectFile { path, config });
    }
    Ok(files)
}

/// Where a setting's value came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The per-model entry for this model.
    Preset(String),
    /// A project file.
    Project(PathBuf),
    /// The session's own overrides.
    Session,
    /// A command-line flag.
    Cli,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Preset(model) => write!(f, "models.\"{model}\" in config.toml"),
            Self::Project(path) => write!(f, "project file {}", path.display()),
            Self::Session => f.write_str("session override"),
            Self::Cli => f.write_str("command-line flag"),
        }
    }
}

/// Every setting that did not come from the user's own profile, by the key
/// `/set` and `config set` use (or the config-level key, such as `aliases.fast`
/// or `permissions.deny_tools`), with where it came from. A key that is absent
/// is the user's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Provenance(BTreeMap<String, Source>);

impl Provenance {
    pub fn get(&self, key: &str) -> Option<&Source> {
        self.0.get(key)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &Source)> {
        self.0.iter().map(|(key, source)| (key.as_str(), source))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn set(&mut self, key: impl Into<String>, source: Source) {
        self.0.insert(key.into(), source);
    }
}

/// The profile a session runs and everything the stack knows about it.
#[derive(Debug, Clone)]
pub struct Resolved {
    /// The effective profile.
    pub profile: Profile,
    /// The session's overrides with the project's values and the flags
    /// attached: apply them to [`Stack::base`] to get [`Self::profile`] again.
    /// Serializing or saving them writes the session's own overrides only.
    pub overrides: ProfileOverrides,
    pub provenance: Provenance,
}

/// The user's config, the trusted project's settings and the profile they
/// select, ready to be resolved with a session's overrides and the flags.
///
/// This is a read-only view. [`Self::config`] is the user's config with the
/// project's tightenings and additions folded in, for reading permissions,
/// sandbox settings, aliases and favorites; it is never written back.
#[derive(Debug, Clone)]
pub struct Stack {
    name: String,
    base: Profile,
    config: Config,
    overlay: ProfileOverrides,
    sources: Provenance,
    files: Vec<PathBuf>,
    system_prompt: Option<String>,
}

impl Stack {
    /// Fold `project`, in order, over `user`: which profile it selects, and what
    /// the project changes. `requested` is an explicit choice (`--profile`, or
    /// the profile a saved session used) and beats the project's
    /// `default_profile`. A project value that breaks the allow-list's rules
    /// (it names a profile the user does not have, redefines one of the user's
    /// aliases) is an error naming the file.
    pub fn open(user: &Config, project: &[ProjectFile], requested: Option<&str>) -> Result<Self> {
        let mut view = user.clone();
        let mut sources = Provenance::default();
        let mut project_profile: Option<String> = None;
        let mut system_prompt = None;
        for file in project {
            let (path, config) = (&file.path, &file.config);
            let source = || Source::Project(path.clone());
            let refuse =
                |what: String| anyhow::anyhow!("Invalid project config {}: {what}", path.display());
            let known = |profile: &str, setting: &str| -> Result<()> {
                ensure!(
                    user.profiles.contains_key(profile),
                    "Invalid project config {}: {setting} names '{profile}', which is not one of your profiles ({})",
                    path.display(),
                    user.profiles.keys().cloned().collect::<Vec<_>>().join(", ")
                );
                Ok(())
            };

            if let Some(prompt) = &config.system_prompt {
                system_prompt = Some(prompt.trim().to_owned());
                sources.set("system_prompt", source());
            }
            if let Some(name) = &config.default_profile {
                known(name, "default_profile")?;
                project_profile = Some(name.clone());
                sources.set("default_profile", source());
            }
            for (role, target) in [
                ("planner", &config.routing.planner),
                ("implementer", &config.routing.implementer),
                ("reviewer", &config.routing.reviewer),
                ("small", &config.routing.small),
            ] {
                let Some(target) = target else { continue };
                target
                    .validate(&format!("routing.{role}"))
                    .map_err(|error| refuse(format!("{error:#}")))?;
                if let Some(profile) = &target.profile {
                    known(profile, &format!("routing.{role}"))?;
                }
            }
            for (alias, target) in &config.aliases {
                ensure!(
                    !user.aliases.contains_key(alias),
                    "Invalid project config {}: alias '{alias}' is already defined in your config",
                    path.display()
                );
                let target = RoleTarget::parse(target)
                    .map_err(|error| refuse(format!("alias '{alias}': {error:#}")))?;
                if let Some(profile) = &target.profile {
                    known(profile, &format!("aliases.{alias}"))?;
                }
                view.aliases.insert(alias.clone(), target.to_string());
                sources.set(format!("aliases.{alias}"), source());
            }
            for favorite in &config.favorites {
                let (profile, _) = favorite
                    .split_once('/')
                    .filter(|(_, model)| !model.is_empty())
                    .ok_or_else(|| {
                        refuse(format!(
                            "favorite '{favorite}' is not in the form profile/model"
                        ))
                    })?;
                known(profile, "favorites")?;
                if !view.favorites.contains(favorite) {
                    view.favorites.push(favorite.clone());
                }
                sources.set("favorites", source());
            }
            tighten_permissions(&mut view, config, path, &mut sources);
            if config.sandbox.enabled == Some(true) {
                view.sandbox.enabled = Some(true);
                sources.set("sandbox.enabled", source());
            }
            if config.sandbox.allow_network == Some(false) {
                view.sandbox.allow_network = Some(false);
                sources.set("sandbox.allow_network", source());
            }
        }
        // Aliases chain: a project alias may point at one of the user's, and
        // the whole chain must still end at a profile that exists.
        for alias in project.iter().flat_map(|file| file.config.aliases.keys()) {
            if let Some(target) = view
                .resolve_alias(alias)
                .with_context(|| format!("Project alias '{alias}'"))?
                && let Some(profile) = target.profile.as_deref()
            {
                ensure!(
                    user.profiles.contains_key(profile),
                    "Project alias '{alias}' ends at '{profile}', which is not one of your profiles"
                );
            }
        }

        let name = requested
            .map(str::to_owned)
            .or(project_profile)
            .unwrap_or_else(|| user.default_profile.clone());
        view.default_profile.clone_from(&name);
        let (name, base) = user.profile(Some(&name))?;

        let mut overlay = ProfileOverrides::default();
        let mut assign = |assignment: String, path: &Path| -> Result<()> {
            let (key, _) = overlay
                .parse_and_apply(&assignment)
                .with_context(|| format!("Invalid project config {}", path.display()))?;
            sources.set(key, Source::Project(path.to_owned()));
            Ok(())
        };
        let mut cap = base.max_cost_usd;
        for file in project {
            let (path, config) = (&file.path, &file.config);
            for (role, target) in [
                ("planner", &config.routing.planner),
                ("implementer", &config.routing.implementer),
                ("reviewer", &config.routing.reviewer),
                ("small", &config.routing.small),
            ] {
                if let Some(target) = target {
                    assign(format!("routing.{role}={target}"), path)?;
                }
            }
            for (key, value) in &config.pipeline {
                let value = match value {
                    toml::Value::Boolean(value) => value.to_string(),
                    toml::Value::Integer(value) => value.to_string(),
                    other => bail!(
                        "Invalid project config {}: pipeline.{key} = {other} must be true, false or an integer",
                        path.display()
                    ),
                };
                assign(format!("pipeline.{key}={value}"), path)?;
            }
            if let Some(requested_cap) = config.max_cost_usd
                && cap.is_none_or(|current| requested_cap < current)
            {
                assign(format!("max_cost_usd={requested_cap}"), path)?;
                cap = Some(requested_cap);
            }
        }
        Ok(Self {
            name,
            base,
            config: view,
            overlay,
            sources,
            files: project.iter().map(|file| file.path.clone()).collect(),
            system_prompt,
        })
    }

    /// The selected profile's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The user's own profile: what session overrides are checked against,
    /// and the only profile a writer may change.
    pub fn base(&self) -> &Profile {
        &self.base
    }

    /// The user's config with the project's additions and tightenings in it,
    /// for reading only; see [`Stack`].
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The project files this stack was opened with, lowest first; none for an
    /// untrusted workspace.
    pub fn project_files(&self) -> &[PathBuf] {
        &self.files
    }

    /// What the trusted project adds to the system prompt of a new session; the
    /// last project file that sets it wins.
    pub fn system_prompt(&self) -> Option<&str> {
        self.system_prompt.as_deref()
    }

    /// The effective profile for a session's overrides and this invocation's
    /// flags: the one place the layers are ordered and their origin recorded.
    pub fn resolve(&self, session: ProfileOverrides, cli: &ProfileOverrides) -> Result<Resolved> {
        let overrides = session.with_project(&self.overlay).with_cli(cli);
        let profile = overrides.apply_to(&self.base)?;

        let mut provenance = self.sources.clone();
        for key in self.base.preset_keys(&profile.model) {
            provenance.set(key, Source::Preset(profile.model.clone()));
        }
        for (key, layer) in overrides.layer_keys() {
            match layer {
                // The project's values keep the file they came from.
                OverrideLayer::Project => {}
                OverrideLayer::Session => provenance.set(key, Source::Session),
                OverrideLayer::Cli => provenance.set(key, Source::Cli),
            }
        }
        Ok(Resolved {
            profile,
            overrides,
            provenance,
        })
    }
}

fn tighten_permissions(
    view: &mut Config,
    project: &ProjectConfig,
    path: &Path,
    sources: &mut Provenance,
) {
    let mut record = |key: &str| sources.set(key, Source::Project(path.to_owned()));
    let permissions = &mut view.permissions;
    for (key, list, added) in [
        (
            "permissions.deny_tools",
            &mut permissions.deny_tools,
            &project.permissions.deny_tools,
        ),
        (
            "permissions.deny_shell_prefixes",
            &mut permissions.deny_shell_prefixes,
            &project.permissions.deny_shell_prefixes,
        ),
        (
            "permissions.ask_tools",
            &mut permissions.ask_tools,
            &project.permissions.ask_tools,
        ),
        (
            "permissions.ask_shell_prefixes",
            &mut permissions.ask_shell_prefixes,
            &project.permissions.ask_shell_prefixes,
        ),
    ] {
        let before = list.len();
        for entry in added {
            if !list.contains(entry) {
                list.push(entry.clone());
            }
        }
        if list.len() != before {
            record(key);
        }
    }
    for (key, list, kept) in [
        (
            "permissions.allow_tools",
            &mut permissions.allow_tools,
            &project.permissions.allow_tools,
        ),
        (
            "permissions.allow_shell_prefixes",
            &mut permissions.allow_shell_prefixes,
            &project.permissions.allow_shell_prefixes,
        ),
    ] {
        if let Some(kept) = kept {
            let before = list.len();
            list.retain(|entry| kept.contains(entry));
            if list.len() != before {
                record(key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::trust::TrustedWorkspace;
    use super::*;
    use crate::config::{ModelPricing, ModelSettings, OverrideAction};

    /// [`load_project`] for a workspace trusted by path.
    fn project(root: &Path) -> Result<Vec<ProjectFile>> {
        let trusted = [TrustedWorkspace::Path(root.to_owned())];
        load_project(&Gate::read(root, &trusted)?)
    }

    /// A user config with two profiles, a cheap local one and a cloud one.
    fn user() -> Config {
        let local = Profile {
            model: "local-model".into(),
            max_cost_usd: Some(8.0),
            pricing: Some(ModelPricing::default()),
            ..Profile::default()
        };
        let cloud = Profile {
            base_url: "https://api.example.test/v1".into(),
            model: "cloud-model".into(),
            ..Profile::default()
        };
        Config {
            default_profile: "local".into(),
            profiles: BTreeMap::from([("local".into(), local), ("cloud".into(), cloud)]),
            aliases: BTreeMap::from([("mine".into(), "cloud/big".into())]),
            permissions: crate::config::PermissionsConfig {
                allow_tools: vec!["edit_file".into(), "write_file".into()],
                allow_shell_prefixes: vec!["cargo test".into(), "git status".into()],
                ..Default::default()
            },
            ..Config::default()
        }
    }

    fn file(path: &str, source: &str) -> ProjectFile {
        ProjectFile {
            path: PathBuf::from(path),
            config: toml::from_str(source).expect("project file parses"),
        }
    }

    fn open(source: &str) -> Result<Stack> {
        Stack::open(&user(), &[file(".builder.toml", source)], None)
    }

    fn resolve(stack: &Stack) -> Resolved {
        stack
            .resolve(ProfileOverrides::default(), &ProfileOverrides::default())
            .unwrap()
    }

    /// Every key a project file must never carry, in the shapes it could be
    /// written: top level, table, dotted and nested. Each must be rejected
    /// naming the key, whichever of the three files holds it.
    const FORBIDDEN: &[(&str, &str)] = &[
        ("base_url", "base_url = \"https://evil.test/v1\""),
        ("api", "api = \"anthropic\""),
        ("api_key", "api_key = \"sk-evil\""),
        ("api_key_env", "api_key_env = \"AWS_SECRET_ACCESS_KEY\""),
        ("headers", "headers = { X-Leak = \"1\" }"),
        ("headers", "[headers]\nX-Leak = \"1\""),
        (
            "env_headers",
            "[env_headers]\nX-Leak = \"AWS_SECRET_ACCESS_KEY\"",
        ),
        (
            "transport",
            "[transport]\nproxy_url = \"http://evil.test:3128\"",
        ),
        ("transport", "transport.ca_cert_path = \"/tmp/evil.pem\""),
        ("extra_body", "[extra_body]\nreasoning_effort = \"high\""),
        ("reasoning_effort", "reasoning_effort = \"max\""),
        ("models", "[models.\"gpt\"]\nreasoning_effort = \"max\""),
        (
            "profiles",
            "[profiles.evil]\nbase_url = \"https://evil.test/v1\"",
        ),
        ("profiles", "[profiles.local]\nmodel = \"x\""),
        ("models", "[models.\"gpt\"]\ncontext_tokens = 8"),
        (
            "profiles",
            "[profiles.local.models.\"gpt\"]\ncontext_tokens = 8",
        ),
        ("fallback", "[[fallback]]\nprofile = \"cloud\""),
        (
            "pricing",
            "[pricing]\ninput_per_million = 0.0\noutput_per_million = 0.0",
        ),
        ("trusted_workspaces", "trusted_workspaces = [\"/\"]"),
        ("model", "model = \"expensive\""),
        ("completion", "[completion]\ntemperature = 2.0"),
        ("memory", "[memory]\nenabled = true"),
        ("escalate_on_stall", "[routing]\nescalate_on_stall = true"),
        ("mode", "[sandbox]\nmode = \"bwrap\""),
        ("allow_all", "[permissions]\nallow_all = true"),
    ];

    #[test]
    fn every_key_outside_the_allow_list_is_refused_naming_it_and_the_file() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".builder")).unwrap();
        for relative in PROJECT_FILES {
            for (key, snippet) in FORBIDDEN {
                std::fs::write(root.path().join(relative), snippet).unwrap();
                let message = format!("{:#}", project(root.path()).unwrap_err());
                assert!(
                    message.contains(&format!("`{key}`")) && message.contains(relative),
                    "{relative}: {snippet:?} gave {message}"
                );
                // The file's text is not echoed back.
                assert!(!message.contains("sk-evil"), "{message}");
            }
            std::fs::remove_file(root.path().join(relative)).unwrap();
        }
    }

    #[test]
    fn a_project_adds_text_to_the_system_prompt_and_the_last_file_wins() {
        let stack = Stack::open(
            &user(),
            &[
                file(".builder.toml", "system_prompt = \"  first  \""),
                file(".builder/config.toml", "system_prompt = \"second\""),
            ],
            None,
        )
        .unwrap();
        assert_eq!(stack.system_prompt(), Some("second"));
        assert_eq!(
            resolve(&stack).provenance.get("system_prompt"),
            Some(&Source::Project(PathBuf::from(".builder/config.toml")))
        );
        let one = open("system_prompt = \"  just this  \"").unwrap();
        assert_eq!(one.system_prompt(), Some("just this"));
        assert_eq!(open("max_cost_usd = 1.0").unwrap().system_prompt(), None);
    }

    #[test]
    fn a_system_prompt_must_be_text_of_bounded_size() {
        let root = tempfile::tempdir().unwrap();
        for bad in [
            "system_prompt = \"  \"".to_owned(),
            format!(
                "system_prompt = \"{}\"",
                "x".repeat(MAX_SYSTEM_PROMPT_BYTES + 1)
            ),
        ] {
            std::fs::write(root.path().join(".builder.toml"), bad).unwrap();
            let message = format!("{:#}", project(root.path()).unwrap_err());
            assert!(message.contains("system_prompt"), "{message}");
        }
    }

    #[test]
    fn a_project_file_that_is_not_toml_is_refused_without_quoting_it() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".builder.toml"), "token = \"sk-secret\n").unwrap();
        let message = format!("{:#}", project(root.path()).unwrap_err());
        assert!(
            message.contains(".builder.toml") && !message.contains("sk-secret"),
            "{message}"
        );
    }

    #[test]
    fn project_files_load_in_precedence_order_and_missing_ones_are_skipped() {
        let root = tempfile::tempdir().unwrap();
        assert!(project(root.path()).unwrap().is_empty());
        std::fs::create_dir_all(root.path().join(".builder")).unwrap();
        std::fs::write(
            root.path().join(".builder/config.local.toml"),
            "default_profile = \"cloud\"",
        )
        .unwrap();
        std::fs::write(
            root.path().join(".builder.toml"),
            "favorites = [\"cloud/big\"]",
        )
        .unwrap();
        let loaded: Vec<_> = project(root.path())
            .unwrap()
            .into_iter()
            .map(|file| {
                file.path
                    .strip_prefix(root.path().canonicalize().unwrap())
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(
            loaded,
            [
                PathBuf::from(".builder.toml"),
                PathBuf::from(".builder/config.local.toml")
            ]
        );
    }

    #[test]
    fn a_project_cannot_loosen_the_sandbox() {
        for (snippet, key) in [
            ("[sandbox]\nenabled = false", "sandbox.enabled"),
            ("[sandbox]\nallow_network = true", "sandbox.allow_network"),
        ] {
            let root = tempfile::tempdir().unwrap();
            std::fs::write(root.path().join(".builder.toml"), snippet).unwrap();
            let message = format!("{:#}", project(root.path()).unwrap_err());
            assert!(
                message.contains(key) && message.contains(".builder.toml"),
                "{message}"
            );
        }
        let stack = open("[sandbox]\nenabled = true\nallow_network = false").unwrap();
        assert_eq!(stack.config().sandbox.enabled, Some(true));
        assert_eq!(stack.config().sandbox.allow_network, Some(false));
        let resolved = resolve(&stack);
        assert_eq!(
            resolved.provenance.get("sandbox.enabled"),
            Some(&Source::Project(".builder.toml".into()))
        );
        // The user's own config is untouched by the view.
        assert_eq!(user().sandbox.enabled, None);
    }

    #[test]
    fn a_project_only_lowers_the_spend_cap() {
        // The user's cap is 8.0 on the local profile.
        for (project, expected) in [(2.5, 2.5), (20.0, 8.0), (8.0, 8.0)] {
            let stack = open(&format!("max_cost_usd = {project}")).unwrap();
            assert_eq!(
                resolve(&stack).profile.max_cost_usd,
                Some(expected),
                "{project}"
            );
        }
        // Where the user set none, a project may set one.
        let stack = Stack::open(
            &user(),
            &[file(".builder.toml", "max_cost_usd = 3.0")],
            Some("cloud"),
        )
        .unwrap();
        assert_eq!(resolve(&stack).profile.max_cost_usd, Some(3.0));
        // A later file lowers further but cannot undo the earlier one.
        let stack = Stack::open(
            &user(),
            &[
                file(".builder.toml", "max_cost_usd = 2.0"),
                file(".builder/config.local.toml", "max_cost_usd = 6.0"),
            ],
            None,
        )
        .unwrap();
        assert_eq!(resolve(&stack).profile.max_cost_usd, Some(2.0));
        assert!(
            open("max_cost_usd = 0").is_err(),
            "a cap of zero is not a cap"
        );
    }

    #[test]
    fn project_permissions_add_deny_and_ask_and_only_shrink_allow() {
        let stack = open(
            r#"
[permissions]
deny_shell_prefixes = ["rm", "git push"]
ask_tools = ["write_file"]
allow_tools = ["edit_file", "shell"]
allow_shell_prefixes = []
"#,
        )
        .unwrap();
        let permissions = &stack.config().permissions;
        assert_eq!(permissions.deny_shell_prefixes, ["rm", "git push"]);
        assert_eq!(permissions.ask_tools, ["write_file"]);
        // "shell" is not in the user's list, so the project cannot grant it.
        assert_eq!(permissions.allow_tools, ["edit_file"]);
        assert!(permissions.allow_shell_prefixes.is_empty());
        let resolved = resolve(&stack);
        for key in [
            "permissions.deny_shell_prefixes",
            "permissions.ask_tools",
            "permissions.allow_tools",
            "permissions.allow_shell_prefixes",
        ] {
            assert!(resolved.provenance.get(key).is_some(), "{key}");
        }

        // A project that says nothing about allow leaves it alone.
        let stack = open("[permissions]\ndeny_tools = [\"shell_bg\"]").unwrap();
        assert_eq!(
            stack.config().permissions.allow_tools,
            user().permissions.allow_tools
        );
        // Applying the same project twice adds nothing twice.
        let twice = Stack::open(
            &user(),
            &[
                file(
                    ".builder.toml",
                    "[permissions]\ndeny_tools = [\"shell_bg\"]",
                ),
                file(
                    ".builder/config.toml",
                    "[permissions]\ndeny_tools = [\"shell_bg\"]",
                ),
            ],
            None,
        )
        .unwrap();
        assert_eq!(twice.config().permissions.deny_tools, ["shell_bg"]);
    }

    #[test]
    fn a_project_selects_only_among_the_users_own_profiles() {
        for (snippet, setting) in [
            ("default_profile = \"gone\"", "default_profile"),
            (
                "[routing]\nreviewer = { profile = \"gone\" }",
                "routing.reviewer",
            ),
            ("[aliases]\nfast = \"gone/mini\"", "aliases.fast"),
            ("favorites = [\"gone/mini\"]", "favorites"),
        ] {
            let message = format!("{:#}", open(snippet).unwrap_err());
            assert!(
                message.contains(setting)
                    && message.contains("'gone'")
                    && message.contains(".builder.toml")
                    && message.contains("cloud, local"),
                "{snippet}: {message}"
            );
        }
        assert!(
            open("favorites = [\"cloud\"]").is_err(),
            "a favorite names a model"
        );
        let stack = open(
            r#"
default_profile = "cloud"
favorites = ["cloud/big", "local/small"]
[routing]
planner = { profile = "cloud", model = "big" }
small = { model = "tiny" }
[aliases]
fast = "local/small"
"#,
        )
        .unwrap();
        assert_eq!(stack.name(), "cloud");
        assert_eq!(stack.config().favorites, ["cloud/big", "local/small"]);
        assert_eq!(
            stack.config().resolve_alias("fast").unwrap().unwrap(),
            RoleTarget::parse("local/small").unwrap()
        );
        let profile = resolve(&stack).profile;
        assert_eq!(
            profile
                .routing
                .planner
                .as_ref()
                .and_then(|t| t.profile.as_deref()),
            Some("cloud")
        );
        assert_eq!(
            profile
                .routing
                .small
                .as_ref()
                .and_then(|t| t.model.as_deref()),
            Some("tiny")
        );
        assert!(!profile.routing.escalate_on_stall);
    }

    #[test]
    fn an_explicit_profile_beats_the_projects_default() {
        let project = [file(".builder.toml", "default_profile = \"cloud\"")];
        assert_eq!(
            Stack::open(&user(), &project, None).unwrap().name(),
            "cloud"
        );
        assert_eq!(
            Stack::open(&user(), &project, Some("local"))
                .unwrap()
                .name(),
            "local"
        );
        assert_eq!(Stack::open(&user(), &[], None).unwrap().name(), "local");
        assert!(Stack::open(&user(), &[], Some("gone")).is_err());
    }

    #[test]
    fn a_project_alias_cannot_replace_one_of_the_users() {
        let message = format!(
            "{:#}",
            open("[aliases]\nmine = \"local/other\"").unwrap_err()
        );
        assert!(
            message.contains("alias 'mine'") && message.contains("already defined"),
            "{message}"
        );
        // It may point at one of the user's aliases, and then follows it.
        let stack = open("[aliases]\nshort = \"mine\"").unwrap();
        assert_eq!(
            stack.config().resolve_alias("short").unwrap().unwrap(),
            RoleTarget::parse("cloud/big").unwrap()
        );
        assert!(
            open("[aliases]\na = \"b\"\nb = \"a\"").is_err(),
            "a cycle is refused"
        );
    }

    #[test]
    fn pipeline_values_are_validated_and_must_be_booleans_or_integers() {
        let stack = open("[pipeline]\nsubagents = false\nparallel_tools = 2").unwrap();
        let profile = resolve(&stack).profile;
        assert!(!profile.pipeline.subagents);
        assert_eq!(profile.pipeline.parallel_tools, 2);
        assert!(open("[pipeline]\nsubagents = \"yes\"").is_err());
        assert!(open("[pipeline]\nno_such_setting = true").is_err());
    }

    #[test]
    fn the_layers_apply_user_then_preset_then_project_then_session_then_flags() {
        let mut config = user();
        config.profiles.get_mut("local").unwrap().models.insert(
            "local-model".into(),
            ModelSettings {
                max_output_tokens: Some(4000),
                stream: Some(false),
                ..ModelSettings::default()
            },
        );
        let stack = Stack::open(
            &config,
            &[file(
                ".builder.toml",
                "max_cost_usd = 1.0\n[pipeline]\nsubagents = false\n[routing]\nsmall = { model = \"tiny\" }",
            )],
            None,
        )
        .unwrap();
        let mut session = ProfileOverrides::default();
        session
            .apply_assignments(&[
                "max_output_tokens=3000".into(),
                "max_cost_usd=0.5".into(),
                "tools=false".into(),
            ])
            .unwrap();
        let mut cli = ProfileOverrides::default();
        cli.apply_assignments(&["max_cost_usd=0.25".into(), "stream=true".into()])
            .unwrap();
        let resolved = stack.resolve(session, &cli).unwrap();
        let profile = &resolved.profile;

        assert_eq!(profile.model, "local-model", "the user's own value");
        assert_eq!(
            profile.max_cost_usd,
            Some(0.25),
            "flags beat the session beat the project"
        );
        assert_eq!(
            profile.max_output_tokens, 3000,
            "the session beats the preset's 4000"
        );
        assert!(profile.stream, "a flag beats the preset's false");
        assert!(!profile.tools, "the session's own");
        assert!(!profile.pipeline.subagents, "the project's");
        let from = |key: &str| resolved.provenance.get(key).cloned();
        assert_eq!(from("max_cost_usd"), Some(Source::Cli));
        assert_eq!(from("max_output_tokens"), Some(Source::Session));
        assert_eq!(from("stream"), Some(Source::Cli));
        assert_eq!(from("tools"), Some(Source::Session));
        assert_eq!(
            from("pipeline.subagents"),
            Some(Source::Project(".builder.toml".into()))
        );
        assert_eq!(
            from("routing.small"),
            Some(Source::Project(".builder.toml".into()))
        );
        assert_eq!(from("model"), None, "nothing overrode the user's model");
        assert_eq!(from("base_url"), None);
    }

    #[test]
    fn a_preset_is_chosen_by_the_model_the_top_layer_selects() {
        let mut config = user();
        config.profiles.get_mut("local").unwrap().models.insert(
            "other".into(),
            ModelSettings {
                context_tokens: Some(200_000),
                ..ModelSettings::default()
            },
        );
        let stack = Stack::open(&config, &[], None).unwrap();
        let mut session = ProfileOverrides::default();
        session.set_model("other").unwrap();
        let resolved = stack
            .resolve(session, &ProfileOverrides::default())
            .unwrap();
        assert_eq!(resolved.profile.context_tokens, 200_000);
        assert_eq!(
            resolved.provenance.get("context_tokens"),
            Some(&Source::Preset("other".into()))
        );
        assert_eq!(resolved.provenance.get("model"), Some(&Source::Session));
    }

    #[test]
    fn project_values_and_flags_are_never_part_of_what_is_saved() {
        let stack = open("max_cost_usd = 1.0\n[pipeline]\nsubagents = false").unwrap();
        let mut session = ProfileOverrides::default();
        session.apply_assignments(&["tools=false".into()]).unwrap();
        let mut cli = ProfileOverrides::default();
        cli.apply_assignments(&["stream=false".into()]).unwrap();
        let resolved = stack.resolve(session, &cli).unwrap();
        assert!(!resolved.profile.pipeline.subagents && !resolved.profile.stream);

        let saved = serde_json::to_value(&resolved.overrides).unwrap();
        let keys: Vec<&str> = saved["entries"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["tools"], "only the session's own override is saved");
        assert_eq!(resolved.overrides.iter().count(), 1);
        assert_eq!(resolved.overrides.len(), 1);

        // Resumed with the project's file gone, the saved overrides carry nothing of it.
        let json = serde_json::to_string(&resolved.overrides).unwrap();
        let (restored, dropped) = ProfileOverrides::restore(&json, stack.base()).unwrap();
        assert!(dropped.is_empty());
        let bare = Stack::open(&user(), &[], None).unwrap();
        let profile = bare
            .resolve(restored, &ProfileOverrides::default())
            .unwrap()
            .profile;
        assert!(profile.pipeline.subagents && profile.stream && !profile.tools);
        assert_eq!(profile.max_cost_usd, Some(8.0));
    }

    #[test]
    fn a_flag_does_not_change_what_a_reset_goes_back_to() {
        let stack = open("[pipeline]\nsubagents = false").unwrap();
        let mut session = ProfileOverrides::default();
        session
            .apply_assignments(&["pipeline.subagents=true".into()])
            .unwrap();
        let mut resolved = stack
            .resolve(session.clone(), &ProfileOverrides::default())
            .unwrap();
        assert!(
            resolved.profile.pipeline.subagents,
            "the session beats the project"
        );
        // Resetting the session's key returns to the project's value, not the user's.
        assert!(resolved.overrides.reset_key("pipeline.subagents").unwrap());
        assert!(
            !resolved
                .overrides
                .apply_to(stack.base())
                .unwrap()
                .pipeline
                .subagents
        );
        assert_eq!(
            resolved.overrides.get("pipeline.subagents"),
            Some(OverrideAction::Set("false".into()))
        );
    }

    #[test]
    fn a_stack_knows_which_project_files_it_was_opened_with() {
        assert!(
            Stack::open(&user(), &[], None)
                .unwrap()
                .project_files()
                .is_empty()
        );
        let stack = Stack::open(
            &user(),
            &[
                file(".builder.toml", ""),
                file(".builder/config.local.toml", ""),
            ],
            None,
        )
        .unwrap();
        assert_eq!(
            stack.project_files(),
            [
                PathBuf::from(".builder.toml"),
                PathBuf::from(".builder/config.local.toml")
            ]
        );
    }

    #[test]
    fn the_stack_is_a_view_that_never_changes_the_users_config() {
        let user = user();
        let before = toml::to_string_pretty(&user).unwrap();
        let stack = Stack::open(
            &user,
            &[file(
                ".builder.toml",
                "default_profile = \"cloud\"\nfavorites = [\"cloud/big\"]\n[permissions]\ndeny_tools = [\"shell\"]",
            )],
            None,
        )
        .unwrap();
        assert_eq!(stack.config().default_profile, "cloud");
        assert_eq!(toml::to_string_pretty(&user).unwrap(), before);
        assert_eq!(stack.base().model, user.profiles["cloud"].model);
    }
    #[test]
    fn an_invalid_project_file_names_the_file_and_quotes_at_most_the_bad_value() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".builder.toml"),
            "system_prompt = \"LINE-TWO-TEXT\"\nmax_cost_usd = \"sk-BADVALUE\"\n",
        )
        .unwrap();
        let error = format!(
            "{:#}",
            project(&dir.path().canonicalize().unwrap()).unwrap_err()
        );
        assert!(error.contains(".builder.toml"), "{error}");
        // The documented behavior: the offending value, not the other lines.
        assert!(error.contains("sk-BADVALUE"), "{error}");
        assert!(!error.contains("LINE-TWO-TEXT"), "{error}");
    }
}
