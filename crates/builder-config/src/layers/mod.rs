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
//! What a project file may set is in [`project`].
mod project;
mod session;

pub use project::{
    MAX_SYSTEM_PROMPT_BYTES, PROJECT_FILES, ProjectConfig, ProjectFile, ProjectPermissions,
    ProjectRouting, ProjectSandbox, load_project,
};
pub use session::{
    Admission, SessionInputs, Switched, TypedFlags, dropped_flags_notice, endpoint_id,
};

use super::{
    Config, ModelResolution, Profile, ProfileOverrides, RoleTarget, overrides::OverrideLayer,
};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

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
                if let Some(reason) = crate::PipelineSettings::retired_reason(key) {
                    skipped.push(format!(
                        "Ignoring retired pipeline.{key} in {}: {reason}",
                        path.display()
                    ));
                    continue;
                }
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
    /// pipeline and routing are worked out against the new profile's own
    /// base, and nothing of the old profile's resolution survives. `user` is
    /// the user's config as it is now, so a profile added since is known.
    pub fn moved_to(&self, user: &Config, name: &str) -> Result<Self> {
        Self::open(user, &self.project, Some(name))
    }

    /// The session on profile `name`, derived from this stack: the one
    /// derivation every move to another profile uses (`/profile`, `/model
    /// p/m`, routing and fallback moves, a cross-profile `--pick-model`).
    /// The stack is opened again on `name`, so the project's pipeline and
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
        let (mut flags, dropped) = typed.applied_on(&stack.endpoint_id(), &self.endpoint_id())?;
        let mut session = keep_session.cloned().unwrap_or_default();
        if let Some(model) = model {
            // An explicit model selection supersedes any same-endpoint CLI
            // `--model` flag as well as any earlier session model override.
            let _ = flags.reset_key("model");
            if model == stack.base().model {
                let _ = session.reset_key("model");
            } else {
                session.set_model(model)?;
            }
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
    /// references resolve)? A target that fails is never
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
    /// `name` on `model`. On the endpoint the agent is on, the session's overrides and all its flags
    /// stay; anywhere else the move is derived like any switch to another
    /// endpoint ([`Self::switched_to`]). A target a session would refuse to
    /// start on ([`Config::check_run`]) is an error. The router's admission
    /// goes through here, and so do the utility and extraction targets.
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
        let kept = same_endpoint.then_some(&inputs.overrides);
        let switched = self.switched_to(user, name, Some(model), &inputs.flags, kept)?;
        let profile = switched.resolved.profile;
        switched.stack.config().check_run(name, &profile)?;
        Ok(profile)
    }

    /// The profile utility calls (compaction, the user-memory handoff) run on
    /// for a session whose profile is this stack's and runs as `running`: what
    /// `running.routing.small` resolves to, or `None` when it is unset. A
    /// target on the session's own profile is the running profile with
    /// another model, which keeps the limits its own `models` entry sets: the
    /// session's were chosen for the model it runs. Any other target is derived
    /// by [`Self::target_profile`], as a role switch to it would be.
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
                // Resolve through this stack so `base` -> `models."<model>"` ->
                // `project` -> `session` -> `cli` preserves layer precedence
                // without CLI `--model` overriding the utility model, and check
                // against `self.config` (including project rules).
                let (mut flags, _) = inputs
                    .flags
                    .applied_on(&self.endpoint_id(), &self.endpoint_id())?;
                let _ = flags.reset_key("model");
                let mut session = inputs.overrides.clone();
                if profile.model == self.base.model {
                    let _ = session.reset_key("model");
                } else {
                    session.set_model(&profile.model)?;
                }
                if profile.model != running.model
                    && let Some(entry) = self.base.models.get(&profile.model)
                {
                    flags.set_model_limits(entry);
                }
                let derived = self.resolve(session, &flags)?.profile;
                self.config.check_run(&name, &derived)?;
                Ok(derived)
            } else {
                self.target_profile(user, &name, &profile.model, false, inputs)
            }
        };
        derive().map(Some).context("routing.small")
    }

    /// The profile `memory.extraction_profile` names, derived by
    /// [`Self::target_profile`], or `None` when the setting is unset.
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
        self.target_profile(user, name, &stored.model, name == self.name, inputs)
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

    /// What identifies the endpoint this stack selects ([`endpoint_id`]).
    #[must_use]
    pub fn endpoint_id(&self) -> String {
        endpoint_id(&self.name, &self.base)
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
mod tests;
