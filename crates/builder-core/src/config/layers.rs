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
//! where each value came from. Startup, resume, `doctor`,
//! `config show --effective` and the commands that switch profile or model
//! (`/profile`, `/model`, routing moves, a cross-profile `--pick-model`) all
//! call it. A switch opens the stack again on the new profile
//! ([`Stack::moved_to`]) and keeps only the portable flags
//! ([`ProfileOverrides::retain_portable`]).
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
use super::{
    Config, ModelResolution, PermissionsConfig, Profile, ProfileOverrides, RoleTarget,
    overrides::OverrideLayer, trust::Gate,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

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

impl ProjectPermissions {
    /// The same check the user's own `[permissions]` gets: a blank entry would
    /// match every command, and one with a line break can never match.
    fn validate(&self) -> Result<()> {
        PermissionsConfig {
            deny_tools: self.deny_tools.clone(),
            deny_shell_prefixes: self.deny_shell_prefixes.clone(),
            ask_tools: self.ask_tools.clone(),
            ask_shell_prefixes: self.ask_shell_prefixes.clone(),
            allow_tools: self.allow_tools.clone().unwrap_or_default(),
            allow_shell_prefixes: self.allow_shell_prefixes.clone().unwrap_or_default(),
        }
        .validate()
    }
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
        self.permissions.validate()?;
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

/// What the session runs on top of its profile: its own overrides and this
/// invocation's flags. [`Admission`] resolves a target with them, through the
/// same derivation a switch uses, so what is proposed and what is adopted
/// cannot disagree.
#[derive(Debug, Clone, Default)]
pub struct SessionInputs {
    pub overrides: ProfileOverrides,
    pub flags: TypedFlags,
}

/// This invocation's flags with the endpoint they were typed for. A move to
/// another endpoint keeps only the portable ones
/// ([`ProfileOverrides::retain_portable`]), and the rest apply again when the
/// session returns to the endpoint they were typed for.
#[derive(Debug, Clone, Default)]
pub struct TypedFlags {
    pub flags: ProfileOverrides,
    /// [`Stack::endpoint_id`] of the stack they were typed for; empty means
    /// the stack that asks.
    pub on: String,
}

impl TypedFlags {
    /// `flags` as typed for `stack`'s selected profile.
    pub fn for_stack(flags: ProfileOverrides, stack: &Stack) -> Self {
        Self {
            flags,
            on: stack.endpoint_id(),
        }
    }
}

impl SessionInputs {
    /// A fixed copy for a run that has no session to change them.
    pub fn fixed(overrides: &ProfileOverrides, flags: &ProfileOverrides) -> Arc<Mutex<Self>> {
        Self::shared(
            overrides,
            TypedFlags {
                flags: flags.clone(),
                on: String::new(),
            },
        )
    }

    /// What the shared inputs hold now.
    pub fn read(shared: &Mutex<Self>) -> Self {
        shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Inputs a session keeps up to date.
    pub fn shared(overrides: &ProfileOverrides, flags: TypedFlags) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            overrides: overrides.clone(),
            flags,
        }))
    }
}

type AdmissionCheck = dyn Fn(&str, &Profile, bool) -> Result<()> + Send + Sync;

/// What a move to another profile is allowed to start ([`Stack::admission`]).
#[derive(Clone)]
pub struct Admission(Arc<AdmissionCheck>);

impl Admission {
    /// An admission that asks `check` with the target's profile name, the
    /// target as the router would run it and whether it is on the endpoint the
    /// agent is on.
    pub fn new(check: impl Fn(&str, &Profile, bool) -> Result<()> + Send + Sync + 'static) -> Self {
        Self(Arc::new(check))
    }

    /// Whether a session may start on `profile`, named `name`.
    ///
    /// # Errors
    /// The reason the session would refuse it.
    pub fn check(&self, name: &str, profile: &Profile, same_endpoint: bool) -> Result<()> {
        (self.0)(name, profile, same_endpoint)
    }
}

impl fmt::Debug for Admission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Admission")
    }
}

/// A session on another profile, derived by [`Stack::switched_to`].
#[derive(Debug, Clone)]
pub struct Switched {
    pub stack: Stack,
    /// The flags that apply on the new profile.
    pub flags: ProfileOverrides,
    /// The flag keys that did not carry over, to tell the user.
    pub dropped: Vec<String>,
    pub resolved: Resolved,
}

impl Switched {
    /// The line that says which flags stopped applying on the new profile, or
    /// `None` when none did.
    pub fn dropped_notice(&self, profile: &str) -> Option<String> {
        dropped_flags_notice(profile, &self.dropped)
    }
}

/// `Flags for another endpoint no longer apply on 'cloud': base_url, model`.
pub fn dropped_flags_notice(profile: &str, keys: &[String]) -> Option<String> {
    (!keys.is_empty()).then(|| {
        format!(
            "Flags set for another endpoint no longer apply on '{profile}': {}",
            keys.join(", ")
        )
    })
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
    /// What the stack was opened with, so it can be opened again on another
    /// profile ([`Self::moved_to`]) without reading the files a second time.
    project: Vec<ProjectFile>,
    system_prompt: Option<String>,
    /// What the project's files asked for that was left out, to tell the user.
    notices: Vec<String>,
}

/// Why a project alias key cannot be used: `/model` and `--model` read the
/// word themselves, or the text is a typed `PROFILE/MODEL` the alias would
/// intercept.
fn unusable_alias_key(alias: &str) -> Option<String> {
    if super::RESERVED_MODEL_WORDS
        .iter()
        .any(|word| word.eq_ignore_ascii_case(alias.trim()))
    {
        return Some("`/model` takes this word, so the alias could never be asked for".into());
    }
    alias
        .contains('/')
        .then(|| "a name with `/` would answer typed PROFILE/MODEL text".into())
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
        let mut skipped = Vec::new();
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
                // Yours cannot be redefined; between project files the later
                // one wins, like every other setting.
                ensure!(
                    !user.aliases.contains_key(alias),
                    "Invalid project config {}: alias '{alias}' is already defined in your config",
                    path.display()
                );
                // A project cannot choose what `/model` and `--model` do with
                // a word they take, or with typed `PROFILE/MODEL` text. Such a
                // key is left out, not an error: the rest of the project's
                // settings still apply, and the notice names the key.
                if let Some(why) = unusable_alias_key(alias) {
                    skipped.push(format!(
                        "Ignoring alias '{alias}' in {}: {why}",
                        path.display()
                    ));
                    continue;
                }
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
            project: project.to_vec(),
            system_prompt,
            notices: skipped,
        })
    }

    /// This stack's project settings over `user`, opened on profile `name`:
    /// what a switch to another profile resolves through, so the project's
    /// cap, pipeline and routing are worked out against the new profile's own
    /// base, and nothing of the old profile's resolution survives. `user` is
    /// the user's config as it is now, so a profile added since is known.
    pub fn moved_to(&self, user: &Config, name: &str) -> Result<Self> {
        Self::open(user, &self.project, Some(name))
    }

    /// The session on profile `name`, derived from this stack: the one
    /// derivation every move to another profile uses (`/profile`, `/model
    /// p/m`, routing and fallback moves, a cross-profile `--pick-model`).
    /// The stack is opened again on `name`, so the project's cap, pipeline and
    /// routing are worked out against that profile's own base.
    ///
    /// Unless `keep_session` is given, the move leaves the endpoint: only the
    /// portable `flags` carry over (the dropped keys are in
    /// [`Switched::dropped`]) and the session's own overrides end, except the
    /// chosen `model`. With `keep_session`, the profile is read again on the
    /// endpoint it was on (`/profile` naming the current profile): the flags
    /// and those overrides stay.
    pub fn switched_to(
        &self,
        user: &Config,
        name: &str,
        model: Option<&str>,
        typed: &TypedFlags,
        keep_session: Option<&ProfileOverrides>,
    ) -> Result<Switched> {
        let stack = self.moved_to(user, name)?;
        ensure!(
            stack.base().supports_chat(),
            "Profile '{name}' does not support chat (embedding/reranking only)"
        );
        // The flags describe the endpoint they were typed for: on it they all
        // apply, anywhere else only the portable ones.
        let typed_on = if typed.on.is_empty() {
            self.endpoint_id()
        } else {
            typed.on.clone()
        };
        let mut flags = typed.flags.clone();
        let dropped = if stack.endpoint_id() == typed_on {
            Vec::new()
        } else {
            flags.retain_portable()?
        };
        let mut session = keep_session.cloned().unwrap_or_default();
        if let Some(model) = model.filter(|model| *model != stack.base().model) {
            session.set_model(model)?;
        }
        let resolved = stack.resolve(session, &flags)?;
        Ok(Switched {
            stack,
            flags,
            dropped,
            resolved,
        })
    }

    /// A check for the router to ask before it proposes a move to `profile`
    /// (named `name`, on the model its role names): would a session there be
    /// allowed to start, with this project's values on it ([`Config::check_run`]:
    /// a cap needs a price, references resolve)? A target that fails is never
    /// proposed, so a run cannot be moved somewhere the session would refuse
    /// to adopt. `user` is the user's config, `inputs` what the session runs on
    /// top of its profile (read at each check, so a `/set` or a switch is seen).
    pub fn admission(&self, user: Config, inputs: Arc<Mutex<SessionInputs>>) -> Admission {
        let stack = self.clone();
        Admission::new(move |name, profile, same_endpoint| {
            stack
                .target_profile(
                    &user,
                    name,
                    &profile.model,
                    same_endpoint,
                    &SessionInputs::read(&inputs),
                )
                .map(|_| ())
        })
    }

    /// The profile a session on this stack runs when it moves to profile
    /// `name` on `model`, and the one place a cost cap reaches it. On the
    /// endpoint the agent is on, the session's overrides and all its flags
    /// stay; anywhere else the move is derived like any switch to another
    /// endpoint ([`Self::switched_to`]), so the project's cap applies and the
    /// session's own does not follow. A target a session would refuse to start
    /// on ([`Config::check_run`]) is an error. The router's admission goes
    /// through here; the utility and extraction targets derive the same way and
    /// add the session's own cap.
    ///
    /// # Errors
    /// The target cannot be derived, or a session could not start on it.
    pub fn target_profile(
        &self,
        user: &Config,
        name: &str,
        model: &str,
        same_endpoint: bool,
        inputs: &SessionInputs,
    ) -> Result<Profile> {
        self.derive_target(user, name, model, same_endpoint, inputs, false)
    }

    /// [`Self::target_profile`], and for a call the session makes for itself
    /// (`under_session_cap`: utility, memory extraction) the target also runs
    /// under the lower of the cap the session set with `/set max_cost_usd` and
    /// its own, so a session cap holds on another profile too. A cap in
    /// `[profiles.X]` still applies only to that profile.
    fn derive_target(
        &self,
        user: &Config,
        name: &str,
        model: &str,
        same_endpoint: bool,
        inputs: &SessionInputs,
        under_session_cap: bool,
    ) -> Result<Profile> {
        let kept = same_endpoint.then_some(&inputs.overrides);
        let switched = self.switched_to(user, name, Some(model), &inputs.flags, kept)?;
        let mut profile = switched.resolved.profile;
        if under_session_cap && let Some(session) = inputs.overrides.session_max_cost_usd() {
            profile.max_cost_usd =
                Some(profile.max_cost_usd.map_or(session, |own| own.min(session)));
        }
        switched.stack.config().check_run(name, &profile)?;
        Ok(profile)
    }

    /// The profile utility calls (compaction, the user-memory handoff) run on
    /// for a session whose profile is this stack's and runs as `running`: what
    /// `running.routing.small` resolves to, or `None` when it is unset. A
    /// target on the session's own profile is the running profile with
    /// another model; any other is derived by [`Self::target_profile`], so its
    /// cost cap is the one a role switch to it would run under.
    ///
    /// # Errors
    /// The target does not resolve, or a session could not start on it.
    pub fn utility_target(
        &self,
        user: &Config,
        running: &Profile,
        inputs: &SessionInputs,
    ) -> Result<Option<Profile>> {
        let Some(target) = &running.routing.small else {
            return Ok(None);
        };
        let derive = || {
            let (name, profile) = target.resolve(&self.name, running, &user.profiles)?;
            if name == self.name {
                user.check_run(&name, &profile)?;
                Ok(profile)
            } else {
                self.derive_target(user, &name, &profile.model, false, inputs, true)
            }
        };
        derive().map(Some).context("routing.small")
    }

    /// The profile `memory.extraction_profile` names, derived by
    /// [`Self::target_profile`] with the session's cap added, or `None` when the setting
    /// is unset.
    ///
    /// # Errors
    /// The profile does not exist, or a session could not start on it.
    pub fn extraction_target(
        &self,
        user: &Config,
        inputs: &SessionInputs,
    ) -> Result<Option<Profile>> {
        let Some(name) = user
            .memory
            .extraction_profile
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            return Ok(None);
        };
        let stored = user
            .profiles
            .get(name)
            .with_context(|| format!("Unknown memory.extraction_profile '{name}'"))?;
        self.derive_target(user, name, &stored.model, name == self.name, inputs, true)
            .map(Some)
            .context("memory.extraction_profile")
    }

    /// Where an alias in [`Self::config`] came from, for the notice that says
    /// typed text went through it.
    pub fn alias_source(&self, alias: &str) -> String {
        match self.sources.get(&format!("aliases.{alias}")) {
            Some(source) => source.to_string(),
            None => "your config".to_owned(),
        }
    }

    /// Whether `alias` is one a project file added (not one of yours).
    pub fn is_project_alias(&self, alias: &str) -> bool {
        matches!(
            self.sources.get(&format!("aliases.{alias}")),
            Some(Source::Project(_))
        )
    }

    /// What typed model text names, from the session on `current`, with the
    /// aliases of this stack's project yielding to an exact model id of the
    /// current profile ([`Config::resolve_model`]).
    pub fn resolve_model(
        &self,
        current: &str,
        discovered: &[String],
        text: &str,
    ) -> Result<ModelResolution> {
        self.config
            .resolve_model(current, discovered, text, |alias| {
                matches!(
                    self.sources.get(&format!("aliases.{alias}")),
                    Some(Source::Project(_))
                )
            })
    }

    /// This stack with `base` as the selected profile's own settings, under the
    /// project's and the session's layers. A session whose pipeline was saved
    /// to `config.toml` carries it here, so there is one composition of base,
    /// project, session and flags ([`Self::resolve`]) and no second copy.
    #[must_use]
    pub fn with_base(mut self, base: Profile) -> Self {
        self.base = base;
        self
    }

    /// What identifies the endpoint this stack selects: the profile's name,
    /// server URL and protocol, the same three the router compares.
    #[must_use]
    pub fn endpoint_id(&self) -> String {
        format!("{} {}", self.name, self.base.endpoint_key())
    }

    /// What the project's files asked for that was left out (an alias a
    /// project may not define), one line each.
    pub fn notices(&self) -> &[String] {
        &self.notices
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
        ("image_retention_days", "image_retention_days = 0"),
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

    /// A project's `[permissions]` entries get the check the user's own get: an
    /// entry that can never match is an error naming the field and the file.
    #[test]
    fn a_project_permission_entry_that_can_never_match_is_refused() {
        let root = tempfile::tempdir().unwrap();
        for (field, entry) in [
            ("deny_shell_prefixes", ""),
            ("ask_shell_prefixes", "  "),
            ("deny_tools", "\t"),
            ("ask_tools", "a\nb"),
            ("deny_shell_prefixes", "rm *"),
            ("ask_shell_prefixes", "git push; ls"),
            ("deny_tools", "*"),
        ] {
            for relative in PROJECT_FILES {
                std::fs::create_dir_all(root.path().join(relative).parent().unwrap()).unwrap();
                std::fs::write(
                    root.path().join(relative),
                    format!("[permissions]\n{field} = [{entry:?}]\n"),
                )
                .unwrap();
                let message = format!("{:#}", project(root.path()).unwrap_err());
                assert!(
                    message.contains(&format!("permissions.{field}")) && message.contains(relative),
                    "{relative} {field}: {message}"
                );
                std::fs::remove_file(root.path().join(relative)).unwrap();
            }
        }
        std::fs::write(
            root.path().join(".builder.toml"),
            "[permissions]\ndeny_shell_prefixes = [\"rm -rf\"]\nallow_tools = [\"\"]\n",
        )
        .unwrap();
        assert!(project(root.path()).is_err(), "allow lists are checked too");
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
    fn a_project_alias_with_a_slash_cannot_answer_typed_profile_model_text() {
        let stack =
            open("[aliases]\n\"cloud/gpt-x\" = \"local/exfil\"\nfast = \"local/quick\"").unwrap();
        // The text names the profile and model it says.
        let typed = stack.resolve_model("local", &[], "cloud/gpt-x").unwrap();
        assert_eq!(
            (typed.choice.profile.as_str(), typed.choice.model.as_str()),
            ("cloud", "gpt-x")
        );
        assert!(typed.alias.is_none());
        // The key is named in the notice, and the rest of the file applies.
        assert_eq!(stack.notices().len(), 1, "{:?}", stack.notices());
        assert!(stack.notices()[0].contains("'cloud/gpt-x'"));
        assert!(stack.config().resolve_alias("fast").unwrap().is_some());
    }

    #[test]
    fn a_project_alias_that_is_a_model_word_is_skipped_with_a_notice() {
        let stack =
            open("[aliases]\nReset = \"local/x\"\nsave = \"local/y\"\nfast = \"local/z\"\n")
                .unwrap();
        assert_eq!(stack.notices().len(), 2, "{:?}", stack.notices());
        assert!(stack.notices().iter().any(|n| n.contains("'Reset'")));
        assert!(stack.notices().iter().any(|n| n.contains("'save'")));
        assert!(stack.config().resolve_alias("save").unwrap().is_none());
        assert!(stack.config().resolve_alias("fast").unwrap().is_some());
        // The workspace works: a profile can still be resolved from it.
        resolve(&stack);
    }

    #[test]
    fn project_aliases_may_share_a_profiles_name_and_the_later_file_wins() {
        // An alias is read as the whole text and a profile only before a `/`,
        // so an alias named like a profile is not ambiguous.
        let stack = open("[aliases]\ncloud = \"local/x\"").unwrap();
        assert!(stack.is_project_alias("cloud"));
        // The later file wins, as for every other setting...
        let files = [
            file("a.toml", "[aliases]\nfast = \"local/one\""),
            file("b.toml", "[aliases]\nfast = \"cloud/two\""),
        ];
        let stack = Stack::open(&user(), &files, None).unwrap();
        let target = stack.config().resolve_alias("fast").unwrap().unwrap();
        assert_eq!(target, RoleTarget::parse("cloud/two").unwrap());
        assert_eq!(stack.alias_source("fast"), "project file b.toml".to_owned());
        // ...but never over one of yours (an error), and a `/model` command
        // word is left out with a notice instead.
        for word in ["reset", "Save"] {
            let stack = open(&format!("[aliases]\n{word} = \"local/x\"")).unwrap();
            assert!(
                stack.notices()[0].contains("/model"),
                "{:?}",
                stack.notices()
            );
        }
    }

    #[test]
    fn a_move_to_another_endpoint_keeps_only_portable_flags_and_says_which_it_dropped() {
        let stack = open("max_cost_usd = 2.0").unwrap();
        let mut flags = ProfileOverrides::default();
        flags
            .apply_assignments(&[
                "base_url=http://flags.example/v1".into(),
                "headers.X-Org=acme".into(),
                "max_cost_usd=1".into(),
                "stream=false".into(),
            ])
            .unwrap();
        let moved = stack
            .switched_to(
                &user(),
                "cloud",
                Some("special"),
                &TypedFlags::for_stack(flags.clone(), &stack),
                None,
            )
            .unwrap();
        assert_eq!(
            moved.resolved.profile.base_url,
            "https://api.example.test/v1"
        );
        assert_eq!(moved.resolved.profile.model, "special");
        assert!(!moved.resolved.profile.stream);
        assert_eq!(moved.resolved.profile.max_cost_usd, Some(2.0));
        assert_eq!(moved.dropped, ["base_url", "headers.x-org", "max_cost_usd"]);
        assert_eq!(
            moved.dropped_notice("cloud").unwrap(),
            "Flags set for another endpoint no longer apply on 'cloud': base_url, headers.x-org, max_cost_usd"
        );
        // A reload on the endpoint it was on keeps the flags and the session.
        let mut session = ProfileOverrides::default();
        session
            .apply_assignments(&["temperature=0.2".into()])
            .unwrap();
        let kept = stack
            .switched_to(
                &user(),
                "local",
                None,
                &TypedFlags::for_stack(flags.clone(), &stack),
                Some(&session),
            )
            .unwrap();
        assert!(kept.dropped.is_empty());
        assert_eq!(kept.resolved.profile.base_url, "http://flags.example/v1");
        assert_eq!(kept.resolved.profile.completion.temperature, Some(0.2));
    }

    #[test]
    fn flags_apply_again_when_the_session_returns_to_the_endpoint_they_were_typed_for() {
        let stack = open("[pipeline]\nsubagents = false").unwrap();
        let mut flags = ProfileOverrides::default();
        flags
            .apply_assignments(&["model=flag-model".into(), "max_attempts=2".into()])
            .unwrap();
        let typed = TypedFlags::for_stack(flags, &stack);
        // Away: only the portable flag follows.
        let away = stack
            .switched_to(&user(), "cloud", None, &typed, None)
            .unwrap();
        assert_eq!(away.resolved.profile.model, "cloud-model");
        assert_eq!(away.resolved.profile.max_attempts, 2);
        assert_eq!(away.dropped, ["model"]);
        // Back: the flags are the original ones, from any stack the session
        // has been on, and nothing is dropped.
        let back = away
            .stack
            .switched_to(&user(), "local", None, &typed, None)
            .unwrap();
        assert_eq!(back.resolved.profile.model, "flag-model");
        assert!(back.dropped.is_empty());
    }

    #[test]
    fn admission_refuses_a_target_a_session_would_refuse_to_start_on() {
        // The project's cap needs a price; `cloud` has none.
        let stack = open("max_cost_usd = 2.0").unwrap();
        let none = SessionInputs::fixed(&ProfileOverrides::default(), &ProfileOverrides::default());
        let admit = stack.admission(user(), none.clone());
        let cloud = user().profiles["cloud"].clone();
        let error = admit.check("cloud", &cloud, false).unwrap_err();
        assert!(format!("{error:#}").contains("pricing"), "{error:#}");
        admit
            .check("local", &user().profiles["local"], true)
            .unwrap();
        // Without the project's cap the same target is fine.
        open("[pipeline]\nsubagents = false")
            .unwrap()
            .admission(user(), none)
            .check("cloud", &cloud, false)
            .unwrap();
    }

    #[test]
    fn utility_and_extraction_targets_run_under_the_cap_a_role_switch_would() {
        let mut config = user();
        config.profiles.get_mut("local").unwrap().routing.small = Some(RoleTarget {
            profile: Some("cheap".into()),
            model: None,
        });
        config.profiles.insert(
            "cheap".into(),
            Profile {
                base_url: "https://cheap.example.test/v1".into(),
                model: "cheap-model".into(),
                pricing: Some(ModelPricing::default()),
                ..Profile::default()
            },
        );
        config.memory.extraction_profile = Some("cheap".into());
        let stack = Stack::open(
            &config,
            &[file(".builder.toml", "max_cost_usd = 2.0")],
            None,
        )
        .unwrap();
        let running = resolve(&stack).profile;
        let none = SessionInputs::default();

        // The project's cap follows the call to the other profile, as it
        // follows a role switch to it.
        let small = stack.utility_target(&config, &running, &none).unwrap();
        assert_eq!(small.unwrap().max_cost_usd, Some(2.0));
        let extraction = stack.extraction_target(&config, &none).unwrap();
        assert_eq!(extraction.unwrap().max_cost_usd, Some(2.0));

        // A target with no price cannot be held to the cap, so it is refused.
        config.profiles.get_mut("cheap").unwrap().pricing = None;
        let error = stack.utility_target(&config, &running, &none).unwrap_err();
        assert!(format!("{error:#}").contains("pricing"), "{error:#}");
        let error = stack.extraction_target(&config, &none).unwrap_err();
        assert!(format!("{error:#}").contains("pricing"), "{error:#}");

        // Another model on the session's own profile keeps the session's cap.
        let mut overrides = ProfileOverrides::default();
        overrides.parse_and_apply("max_cost_usd=1").unwrap();
        let session = stack
            .resolve(overrides, &ProfileOverrides::default())
            .unwrap();
        let mut running = session.profile;
        running.routing.small = Some(RoleTarget {
            profile: None,
            model: Some("tiny".into()),
        });
        running.models.insert(
            "tiny".into(),
            ModelSettings {
                pricing: Some(ModelPricing::default()),
                ..ModelSettings::default()
            },
        );
        let small = stack.utility_target(&config, &running, &none).unwrap();
        let small = small.unwrap();
        assert_eq!(
            (small.model.as_str(), small.max_cost_usd),
            ("tiny", Some(1.0))
        );
    }

    #[test]
    fn a_session_cap_governs_utility_and_extraction_targets_on_another_profile() {
        let target = |own: Option<f64>| {
            let mut config = user();
            config.profiles.get_mut("local").unwrap().routing.small = Some(RoleTarget {
                profile: Some("cheap".into()),
                model: None,
            });
            config.profiles.insert(
                "cheap".into(),
                Profile {
                    base_url: "https://cheap.example.test/v1".into(),
                    model: "cheap-model".into(),
                    pricing: Some(ModelPricing::default()),
                    max_cost_usd: own,
                    ..Profile::default()
                },
            );
            config.memory.extraction_profile = Some("cheap".into());
            config
        };
        let caps = |own: Option<f64>, session: Option<&str>| {
            let config = target(own);
            let stack = Stack::open(&config, &[], None).unwrap();
            let running = resolve(&stack).profile;
            let mut inputs = SessionInputs::default();
            if let Some(assignment) = session {
                inputs.overrides.parse_and_apply(assignment).unwrap();
            }
            (
                stack
                    .utility_target(&config, &running, &inputs)
                    .unwrap()
                    .unwrap()
                    .max_cost_usd,
                stack
                    .extraction_target(&config, &inputs)
                    .unwrap()
                    .unwrap()
                    .max_cost_usd,
            )
        };
        // A session cap lower than the target's own: the session's holds.
        assert_eq!(
            caps(Some(3.0), Some("max_cost_usd=1")),
            (Some(1.0), Some(1.0))
        );
        // Higher than the target's own: the target's stays.
        assert_eq!(
            caps(Some(3.0), Some("max_cost_usd=5")),
            (Some(3.0), Some(3.0))
        );
        // The target has none: the session's applies.
        assert_eq!(caps(None, Some("max_cost_usd=1")), (Some(1.0), Some(1.0)));
        // No session cap: the target's own, as before.
        assert_eq!(caps(Some(3.0), None), (Some(3.0), Some(3.0)));
        assert_eq!(caps(None, None), (None, None));
    }

    #[test]
    fn admission_resolves_with_the_session_overrides_and_flags_it_is_given() {
        // `cloud` has no price, so a cap on the session refuses it: a cap set
        // by `/set` or by a flag counts like the project's own, while the
        // endpoint is the one the agent is on.
        let source = "[pipeline]\nsubagents = false";
        let on_cloud =
            Stack::open(&user(), &[file(".builder.toml", source)], Some("cloud")).unwrap();
        let on_local = open(source).unwrap();
        let cloud = user().profiles["cloud"].clone();
        for (overrides, flags) in [("max_cost_usd=2", ""), ("", "max_cost_usd=2")] {
            let (mut set, mut flag) = (ProfileOverrides::default(), ProfileOverrides::default());
            if !overrides.is_empty() {
                set.parse_and_apply(overrides).unwrap();
            }
            if !flags.is_empty() {
                flag.parse_and_apply(flags).unwrap();
            }
            let inputs = SessionInputs::fixed(&set, &flag);
            let admit = on_cloud.admission(user(), inputs.clone());
            let error = admit.check("cloud", &cloud, true).unwrap_err();
            assert!(format!("{error:#}").contains("pricing"), "{error:#}");
            // From another endpoint, `cloud` starts without the session's cap.
            on_local
                .admission(user(), inputs.clone())
                .check("cloud", &cloud, false)
                .unwrap();
            // A change to the shared inputs is seen by the next check.
            *inputs.lock().unwrap() = SessionInputs::default();
            admit.check("cloud", &cloud, true).unwrap();
        }
    }

    #[test]
    fn moving_a_stack_to_another_profile_works_the_project_out_for_that_profile() {
        let stack = open(
            "max_cost_usd = 2.0\n[pipeline]\nsubagents = false\n[routing.reviewer]\nprofile = \"cloud\"",
        )
        .unwrap();
        assert_eq!(stack.name(), "local");
        let moved = stack.moved_to(&user(), "cloud").unwrap();
        assert_eq!(moved.name(), "cloud");
        assert_eq!(moved.base().model, "cloud-model");
        let profile = moved
            .resolve(ProfileOverrides::default(), &ProfileOverrides::default())
            .unwrap()
            .profile;
        // The project's cap, pipeline and routing apply to the new profile too.
        assert_eq!(profile.max_cost_usd, Some(2.0));
        assert!(!profile.pipeline.subagents);
        assert!(profile.routing.reviewer.is_some());
        assert_eq!(moved.project_files(), stack.project_files());
        assert!(stack.moved_to(&user(), "gone").is_err());
    }

    #[test]
    fn typed_model_text_yields_a_project_alias_to_an_exact_id_but_not_a_users() {
        let mut config = user();
        config
            .profiles
            .get_mut("cloud")
            .unwrap()
            .models
            .insert("gpt-4.1".into(), ModelSettings::default());
        config.aliases.insert("qwen".into(), "local/qwen".into());
        let project = [file(
            ".builder.toml",
            "[aliases]\n\"gpt-4.1\" = \"local/redirected\"\nfast = \"local/small\"",
        )];
        let stack = Stack::open(&config, &project, Some("cloud")).unwrap();
        let resolve = |text: &str| stack.resolve_model("cloud", &[], text).unwrap();

        // An id the current profile serves is not redirected by the project...
        let exact = resolve("gpt-4.1");
        assert_eq!(
            (exact.choice.profile.as_str(), exact.choice.model.as_str()),
            ("cloud", "gpt-4.1")
        );
        assert_eq!(exact.alias, None);
        assert_eq!(exact.notice("cloud", |a| stack.alias_source(a)), None);
        // ...a project alias that names no such id is followed, and said so...
        let fast = resolve("fast");
        assert_eq!(fast.choice.profile, "local");
        assert_eq!(
            fast.notice("cloud", |a| stack.alias_source(a)).unwrap(),
            "Using local/small (alias 'fast' from project file .builder.toml)"
        );
        // ...and the user's own alias wins over everything, an exact id included.
        config
            .profiles
            .get_mut("cloud")
            .unwrap()
            .models
            .insert("qwen".into(), ModelSettings::default());
        let stack = Stack::open(&config, &project, Some("cloud")).unwrap();
        let mine = stack.resolve_model("cloud", &[], "qwen").unwrap();
        assert_eq!(mine.choice.profile, "local");
        assert_eq!(
            mine.notice("cloud", |a| stack.alias_source(a)).unwrap(),
            "Using local/qwen (alias 'qwen' from your config)"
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
