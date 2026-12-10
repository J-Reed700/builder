//! Interactive session-control commands: `/profile`, `/plan`, `/escalate`, `/undo`,
//! `/rewind`, and `/status`.
//!
//! Extracted from `interactive::run` so session state transitions, profile
//! switching, macro-phase routing, and status rendering stay orthogonal and
//! easy to test independently of the terminal event loop.

use super::{
    maintenance::{MemoryTask, configured_index_update_mode},
    overrides::{await_gate_swap, effective_profile, split_args},
    permissions::PermissionPolicy,
};
use crate::{cli::Approval, commands};
use anyhow::{Context, Result, bail, ensure};
use builder::{
    agent::{
        Agent, ApprovalMode, MacroPhaseRouter, RouteProposal, RouteTransition,
        changes_trust_boundary, estimate_history_tokens, pending, switch_kind, undo::UndoManager,
    },
    ui,
};
use builder_core::{
    config::{
        Config, PipelineSettings, Profile, ProfileOverrides, SessionInputs, Stack, TypedFlags,
        dropped_flags_notice,
    },
    store::Store,
};
use builder_provider::Endpoint;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Mutable interactive session control state shared across commands and turns.
pub(super) struct SessionState {
    pub(super) profile_name: String,
    pub(super) home: PathBuf,
    pub(super) config_home: PathBuf,
    /// The user's config, as last read from disk.
    pub(super) config: Config,
    /// The config stack of the session's profile: the trusted project's
    /// settings over `config`. Every switch of profile opens it again on the
    /// new profile ([`Self::derive_switch`]), so the project's layer follows
    /// the profile it was worked out for.
    pub(super) stack: Stack,
    /// This invocation's command-line flags. A switch to another profile keeps
    /// only the portable ones ([`ProfileOverrides::retain_portable`]).
    pub(super) flags: ProfileOverrides,
    /// The flags as typed, with the endpoint they were typed for: every switch
    /// filters these, so they apply again on returning to that endpoint.
    typed: TypedFlags,
    /// The session's overrides with the project's values and the flags
    /// attached; only the session's own are ever saved.
    ///
    /// Read through [`Self::overrides`] and written through
    /// [`Self::overrides_mut`], which hands the new value to the shared
    /// `inputs` that router admission reads, so the two never differ.
    overrides: ProfileOverrides,
    pub(super) router: MacroPhaseRouter,
    pub(super) permissions: PermissionPolicy,
    /// The session started `--approval read-only`, which `/approval` may not
    /// lift.
    pub(super) approval_locked: bool,
    /// The session's overrides and flags as router admission reads them. Kept
    /// equal to `overrides` and `typed` by every write to them.
    inputs: Arc<Mutex<SessionInputs>>,
}

/// An edit of the session's overrides. Dropping it hands the result to the
/// inputs router admission reads, so a change is never visible to one and not
/// the other.
pub(super) struct OverridesMut<'a> {
    overrides: &'a mut ProfileOverrides,
    inputs: &'a Mutex<SessionInputs>,
}

impl std::ops::Deref for OverridesMut<'_> {
    type Target = ProfileOverrides;
    fn deref(&self) -> &ProfileOverrides {
        self.overrides
    }
}

impl std::ops::DerefMut for OverridesMut<'_> {
    fn deref_mut(&mut self) -> &mut ProfileOverrides {
        self.overrides
    }
}

impl Drop for OverridesMut<'_> {
    fn drop(&mut self) {
        self.inputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .overrides
            .clone_from(self.overrides);
    }
}

/// The session as it would be on another profile, worked out in one place
/// ([`SessionState::derive_switch`]) before anything is written or switched.
pub(super) struct Derived {
    name: String,
    stack: Stack,
    flags: ProfileOverrides,
    /// With the new profile's project values and the portable flags attached.
    overrides: ProfileOverrides,
    /// What the agent runs.
    profile: Profile,
    /// The flag keys that did not carry over to the new profile.
    dropped: Vec<String>,
    /// Session approvals end with the move. They stay only for a reload of the
    /// session's own profile on the server it was on.
    ends_grants: bool,
}

impl Derived {
    /// What a session may start on: references resolve and a cost cap has a
    /// price ([`Config::check_run`]).
    fn check_run(&self) -> Result<()> {
        self.stack.config().check_run(&self.name, &self.profile)
    }

    /// Utility calls follow the profile whose routing they are read from.
    fn utility(&self, config: &Config) -> Result<Option<Profile>> {
        self.stack.utility_target(
            config,
            &self.profile,
            &SessionInputs {
                overrides: self.overrides.clone(),
                flags: TypedFlags {
                    flags: self.flags.clone(),
                    on: String::new(),
                },
            },
        )
    }

    /// Tell the user which flags stopped applying, once the move has happened.
    fn say_dropped(&self) {
        if let Some(notice) = dropped_flags_notice(&self.name, &self.dropped) {
            eprintln!("  {}", ui::safe(&notice));
        }
    }
}

impl SessionState {
    /// `running` is the effective profile the session's agent starts on.
    pub(super) fn new(
        home: PathBuf,
        config_home: PathBuf,
        config: Config,
        stack: Stack,
        typed: TypedFlags,
        overrides: ProfileOverrides,
        running: &Profile,
    ) -> Self {
        let profile_name = stack.name().to_owned();
        // What applies on the endpoint the session starts on.
        let mut flags = typed.flags.clone();
        if typed.on != stack.endpoint_id() {
            let _ = flags.retain_portable();
        }
        let inputs = SessionInputs::shared(&overrides, typed.clone());
        // The router reads its roles from the profile the session runs (the
        // stack's project and flag values applied), so a trusted project's
        // `[routing]` reaches it.
        let router = MacroPhaseRouter::new(
            profile_name.clone(),
            running.clone(),
            config.profiles.clone(),
        )
        .starting_on_chosen_model(&overrides, &running.model)
        .with_admission(stack.admission(config.clone(), inputs.clone()));
        let permissions = PermissionPolicy::from_config(&stack.config().permissions);
        Self {
            profile_name,
            home,
            config_home,
            config,
            stack,
            flags,
            typed,
            overrides,
            router,
            permissions,
            approval_locked: false,
            inputs,
        }
    }

    #[cfg(test)]
    pub(super) fn for_tests(
        home: &std::path::Path,
        config: Config,
        profile: &str,
        overrides: ProfileOverrides,
    ) -> Self {
        let stack = Stack::open(&config, &[], Some(profile)).unwrap();
        let running = overrides.apply_to(stack.base()).unwrap();
        let typed = TypedFlags::for_stack(ProfileOverrides::default(), &stack);
        Self::new(
            home.into(),
            home.into(),
            config,
            stack,
            typed,
            overrides,
            &running,
        )
    }

    /// A session that started read-only stays read-only: `/approval` may not
    /// lift it.
    pub(super) fn locked_if_read_only(mut self, approval: ApprovalMode) -> Self {
        self.approval_locked = approval == ApprovalMode::ReadOnly;
        self
    }

    /// Read the user's config again, for the profiles, aliases and favorites
    /// added since. Everything is worked out first and assigned together, so
    /// a file that cannot be read, or that no longer fits the session's
    /// profile (it was removed, or a project alias now points nowhere), is an
    /// error and leaves the config, the stack and the router as they were.
    ///
    /// The session's own base profile is kept (it is what `/set save` checks
    /// the file against, and `/profile` reloads it), and so are its
    /// permissions (read once, at start); the stack that reads aliases and
    /// favorites follows the file.
    pub(super) fn reload_config(&mut self) -> Result<()> {
        let latest = Config::load(&self.config_home)?;
        let stack = self
            .stack
            .moved_to(&latest, &self.profile_name)
            .map(|stack| stack.with_base(self.stack.base().clone()))
            .with_context(|| {
                format!(
                    "The reloaded config no longer fits profile '{}'; the session keeps the config it had",
                    self.profile_name
                )
            })?;
        let admission = stack.admission(latest.clone(), self.inputs.clone());
        self.router.refresh_profiles(latest.profiles.clone());
        self.router.set_admission(admission);
        self.config = latest;
        self.stack = stack;
        Ok(())
    }

    /// [`Self::reload_config`] for a command about to read the config: a
    /// failure is shown, and the command goes on with the last good copy.
    pub(super) fn refresh_config_from_disk(&mut self) {
        if let Err(error) = self.reload_config() {
            super::report(&error.context("Config could not be reloaded"));
        }
    }

    /// What the session would be on profile `name`, and on `model` when given
    /// (else the profile's own), by [`Stack::switched_to`]: what every move to
    /// another profile derives from, whether the user asked (`/profile`,
    /// `/model p/m`) or routing did (a phase, an escalation, a fallback). The
    /// project's values are worked out for that profile. Unless `reload`, the
    /// move leaves the endpoint: only the portable flags carry over, and the
    /// session's own overrides end, apart from the chosen model. Nothing is
    /// changed, and nothing is checked against what a session may start on
    /// ([`Derived::check_run`]): a run's routing has already moved the agent.
    ///
    /// `reload` is `/profile` naming the profile the session is on, which is
    /// still on the same server ([`MacroPhaseRouter::on_active_endpoint`], asked
    /// of what the session would run): the profile is read from the config
    /// again, and the session's overrides, the flags and its approvals, which
    /// are for this endpoint, stay.
    pub(super) fn derive_switch(
        &self,
        name: &str,
        model: Option<&str>,
        reload: bool,
    ) -> Result<Derived> {
        let switched = self.stack.switched_to(
            &self.config,
            name,
            model,
            &self.typed,
            reload.then_some(&self.overrides),
        )?;
        Ok(Derived {
            name: name.to_owned(),
            stack: switched.stack,
            flags: switched.flags,
            overrides: switched.resolved.overrides,
            profile: switched.resolved.profile,
            dropped: switched.dropped,
            ends_grants: !reload,
        })
    }

    /// Record `derived` as the session's own, in memory: session approvals,
    /// which were granted for the previous profile, end with it (unless it is
    /// a reload), and so do the overrides that described it. Persisting is the
    /// caller's, and comes first (see [`Self::switch_profile_and_model`]).
    pub(super) fn adopt(&mut self, derived: Derived) {
        if derived.ends_grants {
            self.permissions.clear_session_grants();
        }
        self.install(derived);
    }

    fn install(&mut self, derived: Derived) {
        self.profile_name = derived.name;
        self.router.set_admission(
            derived
                .stack
                .admission(self.config.clone(), self.inputs.clone()),
        );
        self.stack = derived.stack;
        self.flags = derived.flags;
        *self.overrides_mut() = derived.overrides;
    }

    /// Make `settings` the pipeline of the session's profile after they were
    /// saved: the base profile takes them, a runtime override of the pipeline
    /// no longer applies, and the agent is rebuilt from the session's profile
    /// so its provider and its profile agree. The caller's config was
    /// refreshed by the save that preceded this.
    ///
    /// The agent is rebuilt first, from the state the session would then be
    /// in, so a profile that cannot be applied (a credential that no longer
    /// resolves) leaves the session and the agent as they were. Once the agent
    /// has moved, so does the session; failing to persist the override that
    /// ended is then reported without undoing either.
    pub(super) async fn apply_pipeline(
        &mut self,
        settings: PipelineSettings,
        agent: &mut Agent<Endpoint>,
        store: &mut Store,
    ) -> Result<()> {
        let mut base = self.stack.base().clone();
        base.pipeline = settings;
        let mut overrides = self.overrides.clone();
        overrides.reset_key("pipeline")?;
        let effective = effective_profile(&base, &overrides, self.router.active_model())?;
        self.switch_agent(agent, effective).await?;
        self.stack = self.stack.clone().with_base(base);
        *self.overrides_mut() = overrides;
        self.save_record(store, &agent.session)
            .context("Session overrides could not be saved")
    }

    /// The profile utility calls run on when the session runs `profile`
    /// ([`Stack::utility_target`]).
    pub(super) fn utility_for(&self, profile: &Profile) -> Result<Option<Profile>> {
        self.stack
            .utility_target(&self.config, profile, &SessionInputs::read(&self.inputs))
    }

    /// The profile `memory.extraction_profile` names, derived like a role
    /// target ([`Stack::extraction_target`]).
    pub(super) fn extraction_target(&self) -> Result<Option<Profile>> {
        self.stack
            .extraction_target(&self.config, &SessionInputs::read(&self.inputs))
    }

    /// Tell the router about a command that may have changed the model. Only
    /// a change of model is a choice of model, which then stands until the
    /// phase changes; any other setting leaves the phase's role to apply.
    pub(super) fn note_model_choice(&mut self, before: &str, now: &str) {
        if before != now {
            self.router.sync_external_model(now.to_owned());
        }
    }

    /// Start a new conversation in the same session: routing returns to its
    /// initial phase and approvals granted in the old conversation end.
    pub(super) fn reset_for_new_conversation(&mut self) {
        self.router.reset_for_new_conversation();
        self.permissions.clear_session_grants();
    }

    /// The session's overrides.
    pub(super) fn overrides(&self) -> &ProfileOverrides {
        &self.overrides
    }

    /// The session's overrides, to change; what admission reads is updated
    /// when the edit ends.
    pub(super) fn overrides_mut(&mut self) -> OverridesMut<'_> {
        OverridesMut {
            overrides: &mut self.overrides,
            inputs: &self.inputs,
        }
    }

    /// Replace the flags as typed (a test stands in for `main` here).
    #[cfg(test)]
    pub(super) fn set_typed(&mut self, typed: TypedFlags) {
        self.inputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flags
            .clone_from(&typed);
        self.typed = typed;
    }

    /// Write the session's profile, with the server it points at and the
    /// session's own overrides, as one record.
    pub(super) fn save_record(&self, store: &mut Store, session: &str) -> Result<()> {
        super::overrides::save_session_record(
            store,
            session,
            &self.profile_name,
            self.stack.base(),
            &self.overrides,
        )
    }

    /// Make `derived` the session's, in the one order every move to another
    /// profile follows: the record is saved, the agent moves, utility calls
    /// follow, the router is told, then the user is told which flags stopped
    /// applying and the session takes the new state. What differs is how the
    /// agent gets there ([`Moved`]). A move that fails leaves the agent, the
    /// router, the session and the record as they were.
    pub(super) async fn move_to(
        &mut self,
        derived: Derived,
        how: Moved,
        agent: &mut Agent<Endpoint>,
        store: &mut Store,
    ) -> Result<()> {
        // A target whose utility calls cannot be resolved is refused before
        // anything is written; for a move already made it is reported after.
        let switch_small = match how {
            Moved::Switch => Some(derived.utility(&self.config)?),
            _ => None,
        };
        let record = store.save_session_profile(
            &agent.session,
            &derived.name,
            &derived.stack.base().endpoint_key(),
            &derived.overrides,
        );
        if matches!(how, Moved::Followed) {
            // The agent is already there; a record that could not be written
            // is reported and the session follows anyway.
            if let Err(error) = record {
                super::report(&error.context("Session profile could not be saved"));
            }
        } else {
            record?;
        }
        let moved = match &how {
            Moved::Switch => {
                let previous = agent.profile.clone();
                match agent.switch_profile(derived.profile.clone()).await {
                    Err(error) => Err((error, None)),
                    Ok(()) => agent
                        .route_utility_to(switch_small.flatten())
                        .map_err(|error| (error, Some(previous))),
                }
            }
            Moved::Routed(proposal) => match proposal.transition() {
                Some(transition) => apply_with_progress(agent, transition)
                    .await
                    .map_err(|error| (error, None)),
                None => Ok(()),
            },
            Moved::Followed => Ok(()),
        };
        if let Err((error, previous)) = moved {
            if let Some(previous) = previous
                && let Err(back) = agent.switch_profile(previous).await
            {
                super::report(&back.context("The agent could not be moved back"));
            }
            if !matches!(how, Moved::Followed)
                && let Err(restore) = self.save_record(store, &agent.session)
            {
                super::report(&restore.context("The session's profile could not be restored"));
            }
            return Err(error);
        }
        match how {
            Moved::Switch => {
                derived.say_dropped();
                self.adopt(derived);
                self.router
                    .sync_external_profile_switch(self.profile_name.clone(), agent.profile.clone());
            }
            Moved::Routed(proposal) => {
                self.router.commit(*proposal)?;
                derived.say_dropped();
                self.adopt(derived);
                self.rebuild_agent(agent).await;
            }
            Moved::Followed => {
                // Approvals granted since the move, for the new profile, must
                // survive the run: only the record moves here.
                derived.say_dropped();
                self.install(derived);
                self.rebuild_agent(agent).await;
            }
        }
        Ok(())
    }

    /// Bring the session and the agent into line after a run whose routing
    /// may have moved the agent between profiles. A run that ended on another
    /// endpoint (another profile, or the session's profile moved to another
    /// server) makes it the session's, derived like any other switch
    /// ([`Self::move_to`]). If it cannot be derived, the agent and the router
    /// are put back on the session's own profile, so they never disagree. A
    /// run that left the session's endpoint and came back was put on the
    /// router's copy of it, which carries none of the session's `/set`
    /// overrides: the agent is rebuilt from them again.
    pub(super) async fn sync_after_run(
        &mut self,
        agent: &mut Agent<Endpoint>,
        store: &mut Store,
        switches_before: usize,
    ) {
        // What the session runs, flags included: that is the endpoint the
        // router was built on, not the config's copy of the profile.
        let running = self
            .overrides
            .apply_to(self.stack.base())
            .unwrap_or_else(|_| self.stack.base().clone());
        let on_session_endpoint = self.router.on_active_endpoint(&self.profile_name, &running);
        if changes_trust_boundary(on_session_endpoint) {
            // The agent is already where the run ended, so the session
            // follows without a check that could refuse (the router only
            // proposes targets a session may start on).
            let active_name = self.router.active_profile_name().to_owned();
            let followed = match self.derive_switch(&active_name, None, false) {
                Ok(derived) => self.move_to(derived, Moved::Followed, agent, store).await,
                Err(error) => Err(error),
            };
            if let Err(error) = followed {
                super::report(
                    &error.context(format!("Session could not adopt profile '{active_name}'")),
                );
                self.return_agent(agent).await;
            }
        } else if self.router.profile_switches() != switches_before {
            self.rebuild_agent(agent).await;
        }
    }

    /// Put the agent, and the router with it, back on the session's own
    /// profile, as it stands, after a run left them somewhere the session
    /// could not follow.
    async fn return_agent(&mut self, agent: &mut Agent<Endpoint>) {
        let profile =
            effective_profile(self.stack.base(), &self.overrides, &self.stack.base().model)
                .and_then(|profile| {
                    // The flags are part of what the session runs.
                    self.flags.apply_to(&profile)
                });
        match profile {
            Ok(profile) => {
                if let Err(error) = agent.switch_profile(profile).await {
                    super::report(&error.context("The agent could not be moved back"));
                    return;
                }
                self.router
                    .sync_external_profile_switch(self.profile_name.clone(), agent.profile.clone());
            }
            Err(error) => super::report(&error.context("The agent could not be moved back")),
        }
    }

    /// Rebuild the agent's profile from the session's own (base, overrides and
    /// the model routing has put it on), so the agent runs what the session
    /// shows.
    async fn rebuild_agent(&mut self, agent: &mut Agent<Endpoint>) {
        let restored = match effective_profile(
            self.stack.base(),
            &self.overrides,
            self.router.active_model(),
        ) {
            Ok(profile) => self.switch_agent(agent, profile).await,
            Err(error) => Err(error),
        };
        if let Err(error) = restored {
            super::report(&error.context("Session settings could not be restored"));
        }
    }
}

/// How the agent gets to the profile [`SessionState::move_to`] moves the
/// session to.
pub(super) enum Moved {
    /// The user's choice (`/profile`, `/model`): the agent is switched here,
    /// and the router treats it as a choice that stands.
    Switch,
    /// A router proposal for `/plan` or `/escalate`: its transition is applied
    /// with the progress a gate swap shows, and committed once it succeeded.
    Routed(Box<RouteProposal>),
    /// A run already moved the agent; the session catches up.
    Followed,
}

/// Handle `/profile [name]`: list profiles or switch active profile mid-session
/// without losing conversation history, session ID, or working reads. A switch
/// to another endpoint ends the session's overrides and approvals
/// ([`changes_trust_boundary`]); naming the profile the session is on reloads
/// it from `config.toml` and keeps them.
pub(super) async fn handle_profile_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
) -> Result<()> {
    let args = split_args(arg_str)?;
    state.refresh_config_from_disk();
    if args.is_empty() {
        print_profile_list(state, agent);
        return Ok(());
    }
    ensure!(args.len() == 1, "Usage: /profile [name]");
    state
        .switch_profile_and_model(agent, store, &args[0], None)
        .await
}

impl SessionState {
    /// Move the session to profile `name`, on `model` when given and else on
    /// the profile's own model: what `/profile` and a `/model` choice of
    /// another profile both do. Another profile, or one that now names another
    /// server, is taken whole: its own endpoint, the project's values worked
    /// out for it, only the portable flags, and no overrides of the old
    /// profile, so the session's overrides and approvals end with the old one
    /// and a chosen model is then the session's one override. `/profile`
    /// naming the current profile on the same server reloads it and keeps both
    /// ([`changes_trust_boundary`]). The router treats the move as the user's
    /// choice, which stands until the phase changes.
    ///
    /// The profile and its overrides are saved together before the agent
    /// moves, so a failed write changes nothing; if the agent then cannot
    /// move, the old record is written back.
    pub(super) async fn switch_profile_and_model(
        &mut self,
        agent: &mut Agent<Endpoint>,
        store: &mut Store,
        name: &str,
        model: Option<&str>,
    ) -> Result<()> {
        // `/profile` naming the profile the session runs reloads it from
        // config.toml and keeps the overrides, the flags and the approvals, but
        // only while it is still on the server it was on; if config.toml moved
        // it, or any other profile is named, the profile is taken whole.
        let reload = if model.is_none() && name == self.profile_name {
            // An error here is not reported: the same profile is derived again
            // below as a move to another endpoint, which fails with the same
            // error if the config really is unusable.
            self.derive_switch(name, None, true)
                .ok()
                .filter(|kept| self.router.on_active_endpoint(name, &kept.profile))
        } else {
            None
        };
        let derived = match reload {
            Some(kept) => kept,
            None => self.derive_switch(name, model, false)?,
        };
        derived.check_run()?;

        let previous_name = self.profile_name.clone();
        self.move_to(derived, Moved::Switch, agent, store).await?;
        let fit = agent.context_fit().await;

        let window = agent.effective_context().await;
        let output = agent.fitted_output(window);
        let api_label = agent.profile.api.as_str();
        let fitted_note = if fit.is_some() {
            " (server-fitted)"
        } else {
            ""
        };
        let summary = format!(
            "{api_label} · {} · {} ctx{fitted_note} · {} max output",
            ui::safe(&agent.profile.model),
            ui::panel::count(window),
            ui::panel::count(output),
        );
        if previous_name == self.profile_name {
            println!(
                "\n  Profile: {} ({summary}) · conversation preserved\n",
                ui::safe(&self.profile_name)
            );
        } else {
            println!(
                "\n  Switched profile: {} → {} ({summary}) · conversation preserved\n",
                ui::safe(&previous_name),
                ui::safe(&self.profile_name)
            );
        }
        Ok(())
    }
}

fn print_profile_list(state: &SessionState, agent: &Agent<Endpoint>) {
    println!();
    for (name, profile) in &state.config.profiles {
        let mut badges = Vec::new();
        if name == &state.profile_name {
            badges.push("active");
        }
        if name == &state.config.default_profile {
            badges.push("default");
        }
        if !profile.supports_chat() {
            badges.push("non-chat");
        }
        let marker = if name == &state.profile_name {
            "*"
        } else {
            " "
        };
        let badge_text = if badges.is_empty() {
            String::new()
        } else {
            format!(" [{}]", badges.join(", "))
        };
        let shown_model = if name == &state.profile_name {
            agent.profile.model.as_str()
        } else {
            profile.model.as_str()
        };
        println!(
            "  {marker} {:<16} {} · {}{badge_text}",
            ui::safe(name),
            profile.api.as_str(),
            ui::safe(shown_model),
        );
    }
    println!("\n  Usage: /profile <name>\n");
}

/// Handle `/connect [preset [name]]`: list the built-in presets, or add one
/// as a profile through the same function `builder config connect` uses. It
/// does not switch to the new profile; `/profile` does.
pub(super) fn handle_connect_command(arg_str: &str, state: &mut SessionState) -> Result<()> {
    let args = split_args(arg_str)?;
    ensure!(args.len() <= 2, "Usage: /connect [preset [name]]");
    let Some(preset) = args.first() else {
        commands::config::print_presets("/connect");
        return Ok(());
    };
    let ((preset, name), warning) = state.config.update(&state.config_home, None, |latest| {
        latest.connect_preset(preset, args.get(1).map(String::as_str), false)
    })?;
    commands::config::report_unflushed(warning);
    state.refresh_config_from_disk();
    println!(
        "\n  {}\n  Switch to it with /profile {}\n",
        commands::config::connect_report(preset, &name),
        ui::safe(&name)
    );
    Ok(())
}

/// Handle `/approval [ask|read-only|trust]`: show or change how this session
/// treats actions that need approval. A session started with `--approval
/// read-only` stays read-only.
pub(super) fn handle_approval_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    state: &SessionState,
) -> Result<()> {
    use clap::ValueEnum;
    let modes: Vec<String> = Approval::value_variants()
        .iter()
        .filter_map(|mode| mode.to_possible_value())
        .map(|value| value.get_name().to_owned())
        .collect();
    let usage = format!("Usage: /approval [{}]", modes.join("|"));
    let args = split_args(arg_str)?;
    ensure!(args.len() <= 1, "{usage}");
    let Some(arg) = args.first() else {
        println!(
            "\n  Approval mode: {}{}\n  {usage}\n",
            super::approval_label(agent.approval),
            if state.approval_locked {
                " (locked: this session started read-only)"
            } else {
                ""
            }
        );
        return Ok(());
    };
    let mode: ApprovalMode = Approval::from_str(arg, true)
        .map_err(|_| anyhow::anyhow!("Unknown approval mode '{arg}'. {usage}"))?
        .into();
    ensure!(
        !state.approval_locked || mode == ApprovalMode::ReadOnly,
        "This session started with --approval read-only, which /approval cannot lift. Restart without it to change the mode."
    );
    agent.approval = mode;
    println!(
        "\n  Approval mode: {}\n",
        super::approval_label(agent.approval)
    );
    Ok(())
}

/// Handle `/plan [on|off|execute|status]`: interactive planning mode with
/// mechanical write/execute blocking and seamless macro-phase handoff.
pub(super) async fn handle_plan_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
) -> Result<()> {
    let args = split_args(arg_str)?;
    ensure!(args.len() <= 1, "Usage: /plan [on|off|execute|status]");
    let next_enabled = match args.first().map(|s| s.to_ascii_lowercase()).as_deref() {
        None => !state.router.plan_mode(),
        Some("on") => true,
        Some("off" | "execute") => false,
        Some("status") => {
            println!(
                "Plan mode is {} (active: {} · {}).",
                if state.router.plan_mode() {
                    "ON"
                } else {
                    "OFF"
                },
                ui::safe(&state.profile_name),
                ui::safe(&agent.profile.model),
            );
            return Ok(());
        }
        Some(other) => {
            bail!("Unknown /plan argument '{other}'. Usage: /plan [on|off|execute|status]")
        }
    };

    state.refresh_config_from_disk();
    let proposal = state.router.propose_plan_mode(next_enabled)?;
    carry_out(agent, store, state, proposal).await?;

    if state.router.plan_mode() {
        println!(
            "\n  Plan mode ON — writes and shell execution are blocked until /plan off ({} · {}).\n",
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
        );
    } else {
        println!(
            "\n  Plan mode OFF — implementation mode active; edits and commands enabled ({} · {}).\n",
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
        );
    }
    Ok(())
}

/// Handle `/escalate [profile]`: explicitly switch to `routing.reviewer` (or a
/// named profile) without touching the local model when it is another profile.
pub(super) async fn handle_escalate_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
) -> Result<()> {
    let args = split_args(arg_str)?;
    ensure!(args.len() <= 1, "Usage: /escalate [profile]");
    state.refresh_config_from_disk();
    let explicit_profile = args.first().map(String::as_str);
    let proposal = state.router.propose_escalation(explicit_profile)?;
    let Some(transition) = carry_out(agent, store, state, proposal).await? else {
        println!(
            "\n  Already on the reviewer: {} · {}\n",
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
        );
        return Ok(());
    };
    println!(
        "\n  Escalated to reviewer: {} · {} ({}) · conversation preserved\n",
        ui::safe(&state.profile_name),
        ui::safe(&agent.profile.model),
        switch_kind(transition.same_endpoint),
    );
    Ok(())
}

/// Carry out a router proposal for `/plan` or `/escalate`: apply its
/// transition through [`Agent::apply_transition`], the same applier a run
/// uses, commit it, and, when the session moved to another endpoint, make that
/// profile the session's the way every switch does ([`SessionState::derive_switch`]:
/// its approvals and overrides end with the old one, and its record is saved
/// before the agent moves). A model swap on the same endpoint keeps both. The
/// proposal is committed only after the switch succeeded, so a refused one
/// leaves router, session and store as they were.
///
/// When the switch asks a `llama-gate` to load another model, the user is told
/// and may skip the wait with Ctrl+C ([`await_gate_swap`]): the command is then
/// cancelled, and the session stays as it was.
async fn carry_out(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut SessionState,
    proposal: RouteProposal,
) -> Result<Option<RouteTransition>> {
    let transition = proposal.transition().cloned();
    if let Some(notice) = proposal.notice() {
        eprintln!("  {}", ui::safe(notice));
    }
    match &transition {
        Some(transition) if changes_trust_boundary(transition.same_endpoint) => {
            let derived = state.derive_switch(&transition.to_profile, None, false)?;
            derived.check_run()?;
            state
                .move_to(derived, Moved::Routed(Box::new(proposal)), agent, store)
                .await?;
        }
        Some(transition) => {
            apply_with_progress(agent, transition).await?;
            state.router.commit(proposal)?;
        }
        None => state.router.commit(proposal)?,
    }
    Ok(transition)
}

/// [`Agent::apply_transition`], with a gate's model load shown and skippable.
async fn apply_with_progress(
    agent: &mut Agent<Endpoint>,
    transition: &RouteTransition,
) -> Result<()> {
    let loads = transition.same_endpoint
        && agent
            .provider
            .gate_status()
            .await
            .is_some_and(|gate| gate.would_load(&transition.to_model));
    if !loads {
        return agent.apply_transition(transition).await;
    }
    match await_gate_swap(&transition.to_model, agent.apply_transition(transition)).await? {
        Some(applied) => applied,
        None => bail!(
            "Cancelled; staying on {}. llama-gate will load that model again before the next request",
            transition.from_model
        ),
    }
}

/// Parse `/rewind [--keep-files]`. Returns `keep_files`.
pub(super) fn parse_rewind_args(command: &str) -> Result<bool> {
    let rest = command.strip_prefix("/rewind").unwrap_or("").trim();
    match rest {
        "" => Ok(false),
        "--keep-files" => Ok(true),
        other => bail!("Unknown /rewind option {other:?}. Usage: /rewind [--keep-files]"),
    }
}

/// Parse `/undo [n]`. Defaults to 1 turn.
pub(super) fn parse_undo_args(command: &str) -> Result<usize> {
    let rest = command.strip_prefix("/undo").unwrap_or("").trim();
    if rest.is_empty() {
        return Ok(1);
    }
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 1 {
        bail!("Usage: /undo [n] (where n is a positive integer number of turns)");
    }
    let turns: usize = parts[0]
        .parse()
        .ok()
        .filter(|&n| n >= 1)
        .context("Usage: /undo [n] (where n is a positive integer number of turns)")?;
    Ok(turns)
}

/// A rewound message comes back as text, and a picture is only a reference
/// with no path to put back: name the pictures of every message that went.
fn name_pictures(pictures: &[String]) {
    if !pictures.is_empty() {
        eprintln!(
            "  The rewound {} had {} attached ({}); {} not restored. Attach again with /image PATH or by naming the path.",
            if pictures.len() == 1 {
                "message"
            } else {
                "messages"
            },
            if pictures.len() == 1 {
                "a picture"
            } else {
                "pictures"
            },
            ui::safe(&pictures.join(", ")),
            if pictures.len() == 1 {
                "it is"
            } else {
                "they are"
            },
        );
    }
}

/// Handle `/rewind [--keep-files]`: restores tracked workspace files by default
/// (opt out with `--keep-files`) and restores the previous prompt into the composer.
pub(super) fn handle_rewind_command(
    command: &str,
    agent: &Agent<Endpoint>,
    store: &mut Store,
    editor: &mut builder::input::Composer,
) -> Result<()> {
    let keep_files = parse_rewind_args(command)?;
    let outcome = UndoManager::new(&agent.workspace).undo_turns(
        store,
        &agent.session,
        1,
        !keep_files,
        true,
    )?;
    editor.set_draft(&outcome.prompt)?;
    if keep_files {
        println!(
            "Last turn archived; previous message restored for editing. Enter sends it. Workspace changes were kept (--keep-files). View originals with /history archived."
        );
    } else if outcome.files.is_empty() {
        println!(
            "Last turn archived; previous message restored for editing. Enter sends it. View originals with /history archived."
        );
    } else {
        println!(
            "Last turn archived; previous message restored for editing. Enter sends it. {} View originals with /history archived.",
            outcome.files.format_summary()
        );
    }
    name_pictures(&outcome.pictures);
    for warning in &outcome.files.warnings {
        eprintln!("  Warning: {}", ui::safe(warning));
    }
    if outcome.uncertain > 0 {
        eprintln!(
            "An interrupted tool has an uncertain outcome. Inspect the workspace before sending the revised message."
        );
    }
    Ok(())
}

/// Handle `/undo [n]`: restores tracked workspace files from the last `n` turns
/// (default 1) and archives those conversation turns cleanly.
pub(super) fn handle_undo_command(
    command: &str,
    agent: &Agent<Endpoint>,
    store: &mut Store,
) -> Result<()> {
    let turns = parse_undo_args(command)?;
    let outcome =
        UndoManager::new(&agent.workspace).undo_turns(store, &agent.session, turns, true, false)?;
    let label = if outcome.turns_undone == 1 {
        "last turn".to_owned()
    } else {
        format!("last {} turns", outcome.turns_undone)
    };
    println!(
        "Undid {label}. {} View originals with /history archived.",
        outcome.files.format_summary()
    );
    name_pictures(&outcome.pictures);
    for warning in &outcome.files.warnings {
        eprintln!("  Warning: {}", ui::safe(warning));
    }
    if outcome.uncertain > 0 {
        eprintln!(
            "An interrupted tool has an uncertain outcome. Inspect the workspace before continuing."
        );
    }
    Ok(())
}

pub(super) async fn print_status_panel(
    agent: &Agent<Endpoint>,
    store: &Store,
    state: &SessionState,
    memory_task: Option<&MemoryTask>,
) -> Result<()> {
    let messages = store.messages(&agent.session)?;
    let gate_status = agent.provider.gate_status().await;
    let index_status = builder::code_index::status(store, &agent.workspace)?;
    let coverage = builder::code_index::coverage(
        store,
        &agent.workspace,
        agent.memory.as_ref().map(|memory| memory.embeddings()),
    )?;
    let query_summary = builder::code_index::query_summary(store, &agent.workspace)?;
    let update_mode = memory_task.map_or_else(
        || configured_index_update_mode(&agent.profile),
        MemoryTask::index_update_description,
    );
    let memory_status = memory_task
        .and_then(MemoryTask::memory_status)
        .unwrap_or_else(|| {
            if agent.memory.is_some() {
                "enabled; worker idle or paused".into()
            } else {
                "disabled".into()
            }
        });
    let used = estimate_history_tokens(&messages, &agent.profile);
    let limit = agent.effective_context().await;
    let percent = used.saturating_mul(100) / limit.max(1);
    let pipeline = &agent.profile.pipeline;
    let mut rows = vec![
        ui::panel::section("Context"),
        ui::panel::field("Messages", ui::panel::count(messages.len())),
        ui::panel::field(
            "History",
            format!(
                "{} of {} tokens  {}  {percent}%",
                ui::panel::count(used),
                ui::panel::count(limit),
                ui::panel::meter(percent, 12)
            ),
        ),
        ui::panel::field(
            "Reserved",
            format!(
                "{} output tokens; tool schemas are counted separately",
                ui::panel::count(agent.fitted_output(limit))
            ),
        ),
        ui::panel::field(
            "Compaction",
            if agent.profile.auto_compact {
                format!(
                    "automatic at {}% · originals retained",
                    agent.profile.compact_at_percent
                )
            } else {
                "off · /compact summarizes on request".into()
            },
        ),
        ui::panel::field(
            "State",
            if pending(&messages) {
                "paused; send a follow-up, /retry, /cancel, or /rewind"
            } else {
                "ready"
            },
        ),
        ui::panel::section("Session"),
        ui::panel::field(
            "Profile",
            if state.overrides.get("model").is_some() {
                format!(
                    "{} · {} (override; config: {})",
                    ui::safe(&state.profile_name),
                    ui::safe(&agent.profile.model),
                    ui::safe(&state.stack.base().model),
                )
            } else {
                format!(
                    "{} · {}",
                    ui::safe(&state.profile_name),
                    ui::safe(&agent.profile.model)
                )
            },
        ),
        ui::panel::field(
            "Approval",
            match agent.approval {
                ApprovalMode::Ask => "approve changes",
                ApprovalMode::ReadOnly => "read only",
                ApprovalMode::Trust => "auto · all tools approved",
            },
        ),
        ui::panel::field(
            "Rounds per run",
            agent
                .max_rounds
                .map_or("until done".to_owned(), |rounds| rounds.to_string()),
        ),
        ui::panel::field("Workspace", ui::short_path(agent.workspace.root())),
        ui::panel::field("Storage", ui::short_path(&state.home)),
    ];
    if state.router.plan_mode() {
        rows.push(ui::panel::field(
            "Mode",
            "plan (writes & shell blocked; /plan off to execute)",
        ));
    }
    if state.router.is_configured() {
        rows.push(ui::panel::field(
            "Routing",
            format!(
                "phase: {} · {} model swap{} · {} profile switch{}",
                state.router.phase(),
                state.router.model_swaps(),
                if state.router.model_swaps() == 1 {
                    ""
                } else {
                    "s"
                },
                state.router.profile_switches(),
                if state.router.profile_switches() == 1 {
                    ""
                } else {
                    "es"
                },
            ),
        ));
    }
    if let Some(session_allows) = state.permissions.session_summary() {
        rows.push(ui::panel::field(
            "Session allows",
            ui::safe(&session_allows),
        ));
    }
    if !state.overrides.is_empty() {
        let list: Vec<String> = state
            .overrides
            .iter()
            .map(|(key, action)| builder_core::config::describe_override(&key, &action))
            .collect();
        rows.push(ui::panel::field("Overrides", ui::safe(&list.join(", "))));
    }
    // What the profile asks of a request that will not reach the model.
    for note in agent.request_notes(limit) {
        rows.push(ui::panel::field("Not sent", ui::safe(&note)));
    }
    if let Some(gate) = &gate_status
        && let Some(row) = builder::presentation::format_gate_status_row(gate)
    {
        rows.push(ui::panel::field("llama-gate", ui::safe(&row)));
        if !gate.switcher_models.is_empty() && agent.profile.idle_timeout_secs < 240 {
            rows.push(ui::panel::field(
                "Timeout tip",
                format!(
                    "idle_timeout_secs={}s (< 240s); /set idle_timeout_secs=300 avoids cold-swap timeouts",
                    agent.profile.idle_timeout_secs
                ),
            ));
        }
    }
    rows.push(ui::panel::section("Code index"));
    match index_status {
        None => rows.push(ui::panel::field("Build", "not built yet")),
        Some(status) => {
            rows.push(ui::panel::field(
                "Build",
                format!(
                    "generation {} · {} files · {} chunks{}",
                    status.generation,
                    ui::panel::count(status.files),
                    ui::panel::count(status.chunks),
                    coverage
                        .map(|(indexed, total)| format!(" · semantic {indexed}/{total}"))
                        .unwrap_or_default()
                ),
            ));
            rows.push(ui::panel::field(
                "State",
                format!(
                    "{} · {} skipped · refreshed {}",
                    ui::safe(&status.status),
                    status.skipped,
                    ui::safe(&status.completed_at)
                ),
            ));
            rows.push(ui::panel::field("Updates", ui::safe(&update_mode)));
            rows.push(ui::panel::field(
                "Queries",
                format!(
                    "{} · {} abstained · {} stale suppressed · {}ms average",
                    query_summary.queries,
                    query_summary.abstentions,
                    query_summary.stale_suppressions,
                    query_summary.average_elapsed_ms
                ),
            ));
        }
    }
    rows.extend([
        ui::panel::section("Memory"),
        ui::panel::field("Status", ui::safe(&memory_status)),
        ui::panel::section("Guards"),
        ui::panel::field(
            "Progress",
            format!(
                "focus after {} tool calls; tool-free conclusion at {}; full context preserved",
                pipeline.progress_check_calls,
                pipeline.max_no_progress_calls()
            ),
        ),
        ui::panel::field(
            "Failures",
            format!(
                "recovery guidance after {} consecutive failures",
                pipeline.failure_check_calls
            ),
        ),
        ui::panel::field(
            "Tool limits",
            format!(
                "{} per response; {} completed identical shell calls",
                pipeline.tool_calls_per_response, pipeline.identical_shell_calls
            ),
        ),
    ]);
    println!(
        "\n{}",
        ui::panel::render(
            "Status",
            &format!(
                "session {}",
                agent.session.chars().take(8).collect::<String>()
            ),
            &rows,
            ui::panel::width()
        )
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::overrides::handle_model_command;
    use super::*;
    use builder::agent::ApprovalMode;
    use builder::agent::permissions::ApprovalChoice;
    use builder_core::{
        config::{RoleRouting, RoleTarget},
        protocol::{Message, Role},
    };
    use builder_tools::Workspace;

    struct Session {
        agent: Agent<Endpoint>,
        store: Store,
        state: SessionState,
        _home: tempfile::TempDir,
    }

    /// A session on profile `local` whose planner is another model.
    fn session_with_planner() -> Session {
        let mut session = session_with_reviewer();
        let mut local = session.state.config.profiles["local"].clone();
        local.routing.planner = Some(RoleTarget {
            profile: None,
            model: Some("planner-model".into()),
        });
        session
            .state
            .config
            .profiles
            .insert("local".into(), local.clone());
        session
            .state
            .router
            .sync_external_profile_switch("local".into(), local.clone());
        session.state.router.reset_for_new_conversation();
        // The agent and the stack run the same roles, as a configured planner
        // would give them: a rebuild of the agent hands them to the router.
        session.agent.profile.routing = local.routing.clone();
        session.state.stack = session.state.stack.clone().with_base(local);
        session
    }

    /// A session on profile `local` whose reviewer is the profile `cloud`.
    fn session_with_reviewer() -> Session {
        let home = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(home.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("s", "local", home.path(), "system").unwrap();
        store
            .append(&session, &Message::text(Role::User, "hello"))
            .unwrap();
        let cloud = Profile {
            model: "cloud-model".into(),
            ..Profile::default()
        };
        let local = Profile {
            model: "local-model".into(),
            routing: RoleRouting {
                reviewer: Some(RoleTarget {
                    profile: Some("cloud".into()),
                    model: None,
                }),
                ..RoleRouting::default()
            },
            ..Profile::default()
        };
        let mut config = Config::default();
        config.profiles.insert("local".into(), local.clone());
        config.profiles.insert("cloud".into(), cloud);
        let state =
            SessionState::for_tests(home.path(), config, "local", ProfileOverrides::default());
        let agent = Agent::new(
            Endpoint::new(local.clone()).unwrap(),
            local,
            workspace,
            session,
            ApprovalMode::Ask,
            None,
        );
        Session {
            agent,
            store,
            state,
            _home: home,
        }
    }

    fn grant_edits(state: &mut SessionState) {
        let edit = builder_tools::Action::EditFile {
            path: "a.rs".into(),
            old: "a".into(),
            new: "b".into(),
        };
        state
            .permissions
            .authorize_with(ApprovalMode::Ask, &edit, |_, _| ApprovalChoice::Always);
        assert!(state.permissions.session_summary().is_some());
    }

    #[test]
    fn the_router_reads_its_roles_from_the_profile_the_stack_resolved() {
        let home = tempfile::tempdir().unwrap();
        let stored = Profile::default();
        // What a trusted project's `[routing]` becomes in the resolved stack.
        let mut overrides = ProfileOverrides::default();
        overrides
            .parse_and_apply("routing.reviewer=project-reviewer")
            .unwrap();
        let mut config = Config::default();
        config.profiles.insert("local".into(), stored.clone());
        let state = SessionState::for_tests(home.path(), config, "local", overrides);
        assert_eq!(
            state
                .router
                .routing()
                .reviewer
                .as_ref()
                .and_then(|t| t.model.as_deref()),
            Some("project-reviewer")
        );
    }

    /// A session on `local`, whose planner is another model, served by a
    /// scripted `llama-gate` that starts on `parent`.
    #[cfg(unix)]
    async fn session_on_gate(gate: &super::super::gate_support::ServedGate) -> Session {
        let mut session = session_with_planner();
        let mut local = session.state.config.profiles["local"].clone();
        local.base_url = gate.url.clone();
        local.model = "parent".into();
        local.stream = false;
        local.routing.planner = Some(RoleTarget {
            profile: None,
            model: Some("child".into()),
        });
        session
            .state
            .config
            .profiles
            .insert("local".into(), local.clone());
        session
            .state
            .router
            .sync_external_profile_switch("local".into(), local.clone());
        session.state.router.reset_for_new_conversation();
        session.state.stack = session.state.stack.clone().with_base(local.clone());
        session.agent.switch_profile(local).await.unwrap();
        session
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_swap_through_a_gate_loads_the_model_before_it_commits() {
        let gate = super::super::gate_support::ServedGate::start(std::time::Duration::ZERO).await;
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_on_gate(&gate).await;

        let proposal = state.router.propose_plan_mode(true).unwrap();
        carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap()
            .expect("a model swap");

        assert_eq!(agent.profile.model, "child");
        assert_eq!(state.router.active_model(), "child");
        assert!(
            gate.log().contains(&"switch:child".to_owned()),
            "{:?}",
            gate.log()
        );
    }

    /// Ctrl+C is process-wide, so a test that sends it makes sure a handler
    /// exists first: a signal nobody listens for would end the test binary.
    #[cfg(unix)]
    async fn ctrl_c_once_the_swap_has_reached_the_gate(
        gate: &super::super::gate_support::ServedGate,
    ) {
        tokio::spawn(tokio::signal::ctrl_c());
        tokio::task::yield_now().await;
        let gate = gate.gate.clone();
        tokio::spawn(async move {
            while !gate
                .log
                .lock()
                .unwrap()
                .contains(&"switch:child".to_owned())
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            // The wait for the swap is polling by now.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let pid = std::process::id().to_string();
            std::process::Command::new("kill")
                .args(["-INT", &pid])
                .status()
                .unwrap();
        });
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ctrl_c_during_a_command_swap_cancels_the_command_and_leaves_the_session_as_it_was() {
        let gate =
            super::super::gate_support::ServedGate::start(std::time::Duration::from_secs(5)).await;
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_on_gate(&gate).await;
        ctrl_c_once_the_swap_has_reached_the_gate(&gate).await;

        let proposal = state.router.propose_plan_mode(true).unwrap();
        let error = carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap_err();

        assert!(format!("{error:#}").contains("Cancelled"), "{error:#}");
        assert_eq!(agent.profile.model, "parent");
        assert_eq!(state.router.active_model(), "parent");
        assert!(!state.router.plan_mode());
    }

    #[tokio::test]
    async fn the_recovery_a_refused_save_names_reloads_the_profile_and_keeps_the_overrides() {
        use super::super::overrides::handle_set_command;
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        state.config.save(&state.config_home).unwrap();
        handle_set_command("temperature=0.2", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        grant_edits(&mut state);
        // Another process edits the profile the session is based on.
        let config_home = state.config_home.clone();
        Config::default()
            .update(&config_home, None, |latest| {
                *latest = state.config.clone();
                latest.profiles.get_mut("local").unwrap().model = "edited-model".into();
                Ok(())
            })
            .unwrap();

        let error = handle_set_command("save", &mut agent, &mut store, &mut state)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("/profile local"), "{error:#}");
        assert!(!state.overrides.is_empty());

        // The command the message names: a reload, not a switch.
        handle_profile_command("local", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(state.stack.base().model, "edited-model");
        assert_eq!(agent.profile.model, "edited-model");
        assert_eq!(agent.profile.completion.temperature, Some(0.2));
        assert!(!state.overrides.is_empty());
        assert!(state.permissions.session_summary().is_some());

        handle_set_command("save", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        let saved = Config::load(&config_home).unwrap();
        assert_eq!(saved.profiles["local"].completion.temperature, Some(0.2));
        assert!(state.overrides.is_empty());
    }

    #[tokio::test]
    async fn switching_to_another_profile_with_the_profile_command_ends_overrides_and_approvals() {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        state.config.save(&state.config_home).unwrap();
        state
            .overrides
            .apply_assignments(&["temperature=0.2".to_owned()])
            .unwrap();
        grant_edits(&mut state);

        handle_profile_command("cloud", &mut agent, &mut store, &mut state)
            .await
            .unwrap();

        assert_eq!(state.profile_name, "cloud");
        assert!(state.overrides.is_empty());
        assert_eq!(state.permissions.session_summary(), None);
        assert_eq!(agent.profile.completion.temperature, None);
    }

    #[tokio::test]
    async fn a_run_that_crosses_to_the_session_profile_moved_to_another_server_ends_the_overrides()
    {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        let proposal = state.router.propose_escalation(None).unwrap();
        carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap();
        assert_eq!(state.profile_name, "cloud");
        state
            .overrides
            .apply_assignments(&["temperature=0.2".to_owned()])
            .unwrap();
        let switches = state.router.profile_switches();
        // The profile the session is on moves to another server on disk.
        let mut profiles = state.config.profiles.clone();
        profiles.get_mut("cloud").unwrap().base_url = "http://127.0.0.1:9/v1".into();
        state.router.refresh_profiles(profiles.clone());
        state.config.profiles = profiles;

        // Inside a run: to that endpoint, under the same name.
        let proposal = state.router.propose_escalation(Some("cloud")).unwrap();
        route_like_a_run(&mut agent, &mut state, proposal).await;
        state.sync_after_run(&mut agent, &mut store, switches).await;

        assert_eq!(state.profile_name, "cloud");
        assert_eq!(state.stack.base().base_url, "http://127.0.0.1:9/v1");
        assert_eq!(agent.profile.base_url, "http://127.0.0.1:9/v1");
        assert!(state.overrides.is_empty());
    }

    #[tokio::test]
    async fn pipeline_settings_that_cannot_be_applied_change_neither_the_session_nor_the_store() {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        state
            .overrides
            .apply_pipeline_assignments(&["subagents=false".into()])
            .unwrap();
        state.save_record(&mut store, &agent.session).unwrap();
        // A credential that no longer resolves: the profile cannot be applied.
        let mut broken = state.stack.base().clone();
        broken.api_key_env = Some("BUILDER_TEST_UNSET_PIPELINE_KEY_55120".into());
        state.stack = state.stack.clone().with_base(broken);
        let before = (state.stack.base().clone(), state.overrides.clone());
        let agent_before = agent.profile.clone();
        let mut settings = before.0.pipeline.clone();
        settings.planning = !settings.planning;

        let error = state
            .apply_pipeline(settings, &mut agent, &mut store)
            .await
            .unwrap_err();

        assert!(
            format!("{error:#}").contains("BUILDER_TEST_UNSET_PIPELINE_KEY_55120"),
            "{error:#}"
        );
        assert_eq!(
            serde_json::to_value(state.stack.base()).unwrap(),
            serde_json::to_value(&before.0).unwrap()
        );
        assert_eq!(state.overrides, before.1);
        assert_eq!(
            serde_json::to_value(&agent.profile).unwrap(),
            serde_json::to_value(&agent_before).unwrap()
        );
        let stored = store
            .session_overrides(&agent.session, state.stack.base())
            .unwrap()
            .0;
        assert_eq!(stored, before.1);
    }

    #[tokio::test]
    async fn a_proposal_that_cannot_be_resolved_leaves_router_and_state_untouched() {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        // The reviewer's profile was edited out of the config.
        state.config.profiles.remove("cloud");
        state.router.refresh_profiles(state.config.profiles.clone());
        let error = state.router.propose_escalation(None).unwrap_err();
        assert!(
            format!("{error:#}").contains("'cloud' does not exist"),
            "{error:#}"
        );
        assert_eq!(state.router.active_profile_name(), "local");
        assert_eq!(state.profile_name, "local");
        assert_eq!(agent.profile.model, "local-model");
        let _ = (&mut store, &mut agent);
    }

    #[tokio::test]
    async fn a_command_swap_on_the_same_endpoint_keeps_overrides_and_approvals() {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        // The reviewer role is another model on the same endpoint.
        let mut local = state.config.profiles["local"].clone();
        local.routing.reviewer = Some(RoleTarget {
            profile: None,
            model: Some("reviewer-model".into()),
        });
        state.config.profiles.insert("local".into(), local.clone());
        state
            .router
            .sync_external_profile_switch("local".into(), local);
        state
            .overrides
            .apply_assignments(&["temperature=0.2".to_owned()])
            .unwrap();
        let effective = state.overrides.apply_to(state.stack.base()).unwrap();
        agent.switch_profile(effective).await.unwrap();
        grant_edits(&mut state);

        let proposal = state.router.propose_escalation(None).unwrap();
        let transition = carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap()
            .expect("a model swap");
        assert!(transition.same_endpoint);
        assert_eq!(agent.profile.model, "reviewer-model");
        // The session's own settings and approvals are for this endpoint and
        // stay with it.
        assert_eq!(agent.profile.completion.temperature, Some(0.2));
        assert!(!state.overrides.is_empty());
        assert!(state.permissions.session_summary().is_some());
        assert_eq!(state.profile_name, "local");
        assert_eq!(state.router.active_model(), "reviewer-model");
    }

    #[tokio::test]
    async fn switching_to_a_profile_whose_references_are_dangling_changes_nothing() {
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = session_with_reviewer();
        let mut broken = state.config.profiles["cloud"].clone();
        broken.routing.reviewer = Some(RoleTarget {
            profile: Some("gone".into()),
            model: None,
        });
        // On disk, where `/profile` reads it from.
        state.config.profiles.insert("broken".into(), broken);
        let config_home = state.config_home.clone();
        let staged = state.config.clone();
        state
            .config
            .update(&config_home, None, |latest| {
                *latest = staged;
                Ok(())
            })
            .unwrap();

        let error = handle_profile_command("broken", &mut agent, &mut store, &mut state)
            .await
            .unwrap_err();

        assert!(format!("{error:#}").contains("'gone'"), "{error:#}");
        assert_eq!(state.profile_name, "local");
        assert_eq!(agent.profile.model, "local-model");
    }

    #[test]
    fn a_session_that_starts_on_a_chosen_model_is_not_routed_away_from_it() {
        let Session {
            state: planned,
            _home,
            ..
        } = session_with_planner();
        let mut overrides = ProfileOverrides::default();
        overrides.set_model("my-own-model").unwrap();
        let state =
            SessionState::for_tests(&planned.home, planned.config.clone(), "local", overrides);

        assert_eq!(state.router.active_model(), "my-own-model");
        let proposal = state
            .router
            .propose_round(builder::agent::RoundSignal::default())
            .unwrap();
        assert!(proposal.transition().is_none());
        // Without the choice, the planner takes the first round.
        let proposal = planned
            .router
            .propose_round(builder::agent::RoundSignal::default())
            .unwrap();
        assert_eq!(proposal.transition().unwrap().to_model, "planner-model");
    }

    /// What a run does at a phase boundary: apply the proposal's switch to the
    /// agent, then commit it.
    async fn route_like_a_run(
        agent: &mut Agent<Endpoint>,
        state: &mut SessionState,
        proposal: RouteProposal,
    ) {
        if let Some(transition) = proposal.transition() {
            agent.apply_transition(transition).await.unwrap();
        }
        state.router.commit(proposal).unwrap();
    }

    #[tokio::test]
    async fn pipeline_settings_that_cannot_be_applied_are_an_error_and_leave_the_agent_as_it_was() {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        let before = agent.profile.pipeline.clone();
        let mut broken = before.clone();
        broken.progress_check_calls = 0;

        let error = state
            .apply_pipeline(broken, &mut agent, &mut store)
            .await
            .unwrap_err();

        assert!(!format!("{error:#}").is_empty());
        assert_eq!(agent.profile.pipeline, before, "profile and provider agree");
    }

    #[tokio::test]
    async fn a_run_that_leaves_the_session_profile_and_returns_keeps_the_session_overrides() {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        state
            .overrides
            .apply_assignments(&["temperature=0.2".to_owned()])
            .unwrap();
        let effective = state.overrides.apply_to(state.stack.base()).unwrap();
        agent.switch_profile(effective).await.unwrap();
        let switches = state.router.profile_switches();

        // Inside one run: to the reviewer's profile and back to the home one.
        let proposal = state.router.propose_escalation(None).unwrap();
        route_like_a_run(&mut agent, &mut state, proposal).await;
        let proposal = state.router.propose_plan_mode(true).unwrap();
        route_like_a_run(&mut agent, &mut state, proposal).await;
        let proposal = state.router.propose_plan_mode(false).unwrap();
        route_like_a_run(&mut agent, &mut state, proposal).await;
        assert_eq!(state.router.active_profile_name(), "local");

        state.sync_after_run(&mut agent, &mut store, switches).await;

        // The agent and the session agree: the session's own settings apply.
        assert_eq!(state.profile_name, "local");
        assert!(!state.overrides.is_empty());
        assert_eq!(agent.profile.completion.temperature, Some(0.2));
    }

    #[tokio::test]
    async fn a_command_switch_to_another_profile_takes_it_whole_and_ends_overrides_and_approvals() {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        state
            .overrides
            .apply_assignments(&["temperature=0.2".to_owned()])
            .unwrap();
        grant_edits(&mut state);

        let proposal = state.router.propose_escalation(None).unwrap();
        let transition = carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap()
            .expect("a profile switch");
        assert!(!transition.same_endpoint);
        assert_eq!(agent.profile.model, "cloud-model");
        assert_eq!(agent.profile.completion.temperature, None);
        assert_eq!(state.profile_name, "cloud");
        assert_eq!(state.stack.base().model, "cloud-model");
        assert!(state.overrides.is_empty());
        assert_eq!(state.permissions.session_summary(), None);
    }

    #[tokio::test]
    async fn a_command_that_moves_a_same_named_profile_to_another_endpoint_ends_overrides_and_approvals()
     {
        let Session {
            mut agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        let proposal = state.router.propose_escalation(None).unwrap();
        carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap();
        assert_eq!(state.profile_name, "cloud");
        state
            .overrides
            .apply_assignments(&["temperature=0.2".to_owned()])
            .unwrap();
        grant_edits(&mut state);

        // The profile the session is on was edited on disk to another server.
        let mut profiles = state.config.profiles.clone();
        profiles.get_mut("cloud").unwrap().base_url = "http://127.0.0.1:9/v1".into();
        state.router.refresh_profiles(profiles.clone());
        state.config.profiles = profiles;
        let proposal = state.router.propose_escalation(Some("cloud")).unwrap();
        let transition = carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap()
            .expect("another endpoint is a switch");

        // Same name, other endpoint: the trust boundary changed all the same.
        assert!(!transition.same_endpoint);
        assert_eq!(transition.to_profile, state.profile_name);
        assert_eq!(state.stack.base().base_url, "http://127.0.0.1:9/v1");
        assert!(state.overrides.is_empty());
        assert_eq!(state.permissions.session_summary(), None);
    }

    #[test]
    fn only_a_changed_model_is_a_model_choice_so_other_settings_leave_routing_alone() {
        use builder::agent::MacroPhase;
        let Session { mut state, .. } = session_with_planner();
        // `/set temperature 0.2` in a fresh conversation: the model is the
        // same, so the planner role still applies on the first round.
        state.note_model_choice("local-model", "local-model");
        let proposal = state
            .router
            .propose_round(builder::agent::RoundSignal::default())
            .unwrap();
        assert_eq!(proposal.transition().unwrap().to_model, "planner-model");
        // `/model other` is a choice, and the router leaves it alone.
        state.note_model_choice("local-model", "other");
        let proposal = state
            .router
            .propose_round(builder::agent::RoundSignal::default())
            .unwrap();
        assert!(proposal.transition().is_none());
        assert_eq!(state.router.phase(), MacroPhase::Plan);
        assert_eq!(state.router.active_model(), "other");
    }

    #[tokio::test]
    async fn typed_model_text_moves_to_a_named_profile_or_stays_on_this_one() {
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = session_with_reviewer();
        state.config.save(&state.config_home).unwrap();
        let edit = builder_tools::Action::EditFile {
            path: "a.rs".into(),
            old: "a".into(),
            new: "b".into(),
        };
        state
            .permissions
            .authorize_with(ApprovalMode::Ask, &edit, |_, _| ApprovalChoice::Always);

        // A prefix that is no profile belongs to the id: still local, one override.
        handle_model_command(
            "meta-llama/llama-3",
            true,
            &mut agent,
            &mut store,
            &mut state,
        )
        .await
        .unwrap();
        assert_eq!(state.profile_name, "local");
        assert_eq!(agent.profile.model, "meta-llama/llama-3");
        assert!(state.overrides.get("model").is_some());
        assert!(state.permissions.session_summary().is_some());

        // `<profile>/<model>` moves the session whole to that profile.
        handle_model_command("cloud/special", true, &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(state.profile_name, "cloud");
        assert_eq!(state.stack.base().model, "cloud-model");
        assert_eq!(agent.profile.model, "special");
        assert_eq!(state.overrides.len(), 1, "only the chosen model");
        assert_eq!(state.permissions.session_summary(), None);
        assert_eq!(state.router.active_profile_name(), "cloud");
        let (saved, _) = store
            .session_overrides(&agent.session, state.stack.base())
            .unwrap();
        assert_eq!(saved, state.overrides);

        // `<profile>/` is that profile's own model, with no override.
        handle_model_command("local/", true, &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(state.profile_name, "local");
        assert_eq!(agent.profile.model, "local-model");
        assert!(state.overrides.is_empty());

        // Saving is for the current profile, so it cannot ride on another's model.
        let error =
            handle_model_command("cloud/x --save", true, &mut agent, &mut store, &mut state)
                .await
                .unwrap_err();
        assert!(error.to_string().contains("--save"), "{error}");
        assert_eq!(state.profile_name, "local");
    }

    #[test]
    fn connect_adds_a_preset_as_a_profile_and_never_replaces_one() {
        let Session {
            mut state, _home, ..
        } = session_with_reviewer();
        state.config.save(&state.config_home).unwrap();
        handle_connect_command("", &mut state).unwrap();
        handle_connect_command("ollama home", &mut state).unwrap();
        assert!(state.config.profiles.contains_key("home"));
        // On disk, not only in memory.
        assert!(
            Config::load(&state.config_home)
                .unwrap()
                .profiles
                .contains_key("home")
        );
        assert_eq!(state.profile_name, "local", "connecting does not switch");

        let error = handle_connect_command("lmstudio home", &mut state).unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        assert_eq!(
            state.config.profiles["home"].base_url,
            "http://localhost:11434/v1"
        );
        assert!(handle_connect_command("nonesuch", &mut state).is_err());
        assert!(handle_connect_command("a b c", &mut state).is_err());
    }

    #[test]
    fn approval_changes_the_mode_unless_the_session_started_read_only() {
        let Session {
            mut agent,
            mut state,
            _home,
            ..
        } = session_with_reviewer();
        handle_approval_command("", &mut agent, &state).unwrap();
        for (text, mode) in [
            ("trust", ApprovalMode::Trust),
            ("READ-ONLY", ApprovalMode::ReadOnly),
            ("ask", ApprovalMode::Ask),
        ] {
            handle_approval_command(text, &mut agent, &state).unwrap();
            assert_eq!(agent.approval, mode);
        }
        let error = handle_approval_command("auto", &mut agent, &state).unwrap_err();
        assert!(
            format!("{error}").contains("ask|read-only|trust"),
            "{error}"
        );
        assert!(handle_approval_command("trust ask", &mut agent, &state).is_err());

        state.approval_locked = true;
        agent.approval = ApprovalMode::ReadOnly;
        for text in ["ask", "trust"] {
            let error = handle_approval_command(text, &mut agent, &state).unwrap_err();
            assert!(error.to_string().contains("cannot lift"), "{error}");
            assert_eq!(agent.approval, ApprovalMode::ReadOnly);
        }
        handle_approval_command("read-only", &mut agent, &state).unwrap();
    }

    #[test]
    fn a_change_to_the_overrides_reaches_what_admission_reads_without_a_publish_step() {
        let mut session = session_with_reviewer();
        let state = &mut session.state;
        state.overrides_mut().set_model("edited-model").unwrap();
        let shared = state.inputs.lock().unwrap();
        assert_eq!(shared.overrides, *state.overrides());
        assert!(shared.overrides.get("model").is_some());
    }

    #[test]
    fn adopting_a_profile_replaces_base_overrides_and_session_grants() {
        let Session {
            agent,
            mut store,
            mut state,
            ..
        } = session_with_reviewer();
        state.overrides_mut().set_model("override-model").unwrap();
        state.save_record(&mut store, &agent.session).unwrap();
        grant_edits(&mut state);

        let derived = state.derive_switch("cloud", None, false).unwrap();
        store
            .save_session_profile(&agent.session, "cloud", "", &derived.overrides)
            .unwrap();
        state.adopt(derived);

        assert_eq!(state.profile_name, "cloud");
        assert_eq!(state.stack.base().model, "cloud-model");
        assert!(state.overrides.is_empty());
        assert!(
            store
                .session_overrides(&agent.session, state.stack.base())
                .unwrap()
                .0
                .is_empty()
        );
        assert_eq!(state.permissions.session_summary(), None);
    }

    #[test]
    fn parse_rewind_and_undo_args_validate_flags_and_counts() {
        assert!(!parse_rewind_args("/rewind").unwrap());
        assert!(parse_rewind_args("/rewind --keep-files").unwrap());
        assert!(parse_rewind_args("/rewind --unknown").is_err());

        assert_eq!(parse_undo_args("/undo").unwrap(), 1);
        assert_eq!(parse_undo_args("/undo 3").unwrap(), 3);
        assert!(parse_undo_args("/undo 0").is_err());
        assert!(parse_undo_args("/undo -1").is_err());
        assert!(parse_undo_args("/undo abc").is_err());
        assert!(parse_undo_args("/undo 1 2").is_err());
    }

    #[tokio::test]
    async fn rewind_restores_files_by_default_and_keep_files_preserves_disk() {
        use builder_core::store::TurnFileCheckpointInput;
        use builder_tools::Action;

        let home = tempfile::tempdir().unwrap();
        let workspace_dir = tempfile::tempdir().unwrap();
        std::fs::write(workspace_dir.path().join("note.txt"), "original\n").unwrap();

        let workspace = Workspace::unenforced(workspace_dir.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("rewind-cmd", "local", workspace_dir.path(), "system")
            .unwrap();
        let profile = Profile {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "test".into(),
            ..Profile::default()
        };
        let agent = Agent::new(
            Endpoint::new(profile.clone()).unwrap(),
            profile,
            workspace.clone(),
            session.clone(),
            ApprovalMode::Trust,
            None,
        );

        // Turn 1: edit note.txt
        store
            .append(&session, &Message::text(Role::User, "first edit"))
            .unwrap();
        let t1 = store.latest_user_seq(&session).unwrap();
        workspace
            .inspect(&Action::ReadFile {
                path: "note.txt".into(),
                start_line: None,
                end_line: None,
            })
            .unwrap();
        workspace
            .execute(&Action::EditFile {
                path: "note.txt".into(),
                old: "original".into(),
                new: "turn1".into(),
            })
            .await
            .unwrap();
        for rec in workspace.take_mutations() {
            store
                .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                    session_id: &session,
                    turn_id: t1,
                    path: &rec.relative_path,
                    existed: rec.existed,
                    backup_path: rec.backup_path.as_deref(),
                    before_sha256: rec.before_sha256.as_deref(),
                    after_sha256: Some(&rec.after_sha256),
                })
                .unwrap();
        }
        store
            .append(&session, &Message::text(Role::Assistant, "ok 1"))
            .unwrap();

        // Turn 2: edit note.txt again
        store
            .append(&session, &Message::text(Role::User, "second edit"))
            .unwrap();
        let t2 = store.latest_user_seq(&session).unwrap();
        workspace
            .execute(&Action::EditFile {
                path: "note.txt".into(),
                old: "turn1".into(),
                new: "turn2".into(),
            })
            .await
            .unwrap();
        for rec in workspace.take_mutations() {
            store
                .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                    session_id: &session,
                    turn_id: t2,
                    path: &rec.relative_path,
                    existed: rec.existed,
                    backup_path: rec.backup_path.as_deref(),
                    before_sha256: rec.before_sha256.as_deref(),
                    after_sha256: Some(&rec.after_sha256),
                })
                .unwrap();
        }
        store
            .append(&session, &Message::text(Role::Assistant, "ok 2"))
            .unwrap();

        // `/rewind --keep-files` archives turn 2, restores draft, leaves disk at "turn2\n".
        let mut editor = builder::input::Composer::default();
        handle_rewind_command("/rewind --keep-files", &agent, &mut store, &mut editor).unwrap();
        assert_eq!(
            store.composer_draft(&session).unwrap().as_deref(),
            Some("second edit")
        );
        assert_eq!(
            std::fs::read_to_string(workspace_dir.path().join("note.txt")).unwrap(),
            "turn2\n"
        );

        // Default `/rewind` archives turn 1 and restores note.txt back to "original\n".
        handle_rewind_command("/rewind", &agent, &mut store, &mut editor).unwrap();
        assert_eq!(
            store.composer_draft(&session).unwrap().as_deref(),
            Some("first edit")
        );
        assert_eq!(
            std::fs::read_to_string(workspace_dir.path().join("note.txt")).unwrap(),
            "original\n"
        );
    }

    const CLOUD_URL: &str = "http://127.0.0.1:9/v1";

    /// A session on `local` with a trusted project's settings in the stack and
    /// `flags` as this invocation's command line; `cloud` is another endpoint
    /// with pricing, so a project's cost cap applies to it.
    fn project_session(project: &str, flags: ProfileOverrides) -> Session {
        project_session_with(project, flags, |_| {})
    }

    fn project_session_with(
        project: &str,
        flags: ProfileOverrides,
        tweak: impl FnOnce(&mut Config),
    ) -> Session {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("s", "local", home.path(), "system").unwrap();
        let mut config = Config::default();
        config.profiles.insert(
            "local".into(),
            Profile {
                model: "local-model".into(),
                pricing: Some(Default::default()),
                ..Profile::default()
            },
        );
        config.profiles.insert(
            "cloud".into(),
            Profile {
                base_url: CLOUD_URL.into(),
                model: "cloud-model".into(),
                pricing: Some(Default::default()),
                ..Profile::default()
            },
        );
        tweak(&mut config);
        config.save(home.path()).unwrap();
        let files = [builder_core::config::ProjectFile {
            path: ".builder.toml".into(),
            config: toml::from_str(project).unwrap(),
        }];
        let stack = Stack::open(&config, &files, Some("local")).unwrap();
        let resolved = stack.resolve(ProfileOverrides::default(), &flags).unwrap();
        let typed = TypedFlags::for_stack(flags.clone(), &stack);
        let state = SessionState::new(
            home.path().into(),
            home.path().into(),
            config,
            stack,
            typed,
            resolved.overrides,
            &resolved.profile,
        );
        let agent = Agent::new(
            Endpoint::new(resolved.profile.clone()).unwrap(),
            resolved.profile,
            Workspace::unenforced(home.path()).unwrap(),
            session,
            ApprovalMode::Ask,
            None,
        );
        Session {
            agent,
            store,
            state,
            _home: home,
        }
    }

    const PROJECT: &str = "max_cost_usd = 2.0\n[pipeline]\nsubagents = false";

    #[tokio::test]
    async fn flags_do_not_follow_a_profile_switch_but_the_projects_values_do() {
        use super::super::overrides::handle_set_command;
        let mut flags = ProfileOverrides::default();
        flags.set_base_url("http://127.0.0.1:7/v1").unwrap();
        flags.apply_assignments(&["stream=false".into()]).unwrap();
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = project_session(PROJECT, flags);
        assert_eq!(agent.profile.base_url, "http://127.0.0.1:7/v1");

        handle_profile_command("cloud", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        // The cloud profile keeps its own endpoint; the project's cap and
        // pipeline, and the flag that is not about an endpoint, come along.
        assert_eq!(agent.profile.base_url, CLOUD_URL);
        assert_eq!(agent.profile.max_cost_usd, Some(2.0));
        assert!(!agent.profile.pipeline.subagents);
        assert!(!agent.profile.stream);

        // The first /set afterwards re-derives from the state, which must agree.
        handle_set_command("temperature=0.2", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(agent.profile.base_url, CLOUD_URL);
        assert_eq!(agent.profile.completion.temperature, Some(0.2));
        assert_eq!(agent.profile.max_cost_usd, Some(2.0));
        assert!(!agent.profile.pipeline.subagents);
        let rederived = state.overrides.apply_to(state.stack.base()).unwrap();
        assert_eq!(rederived.base_url, CLOUD_URL);
        assert_eq!(rederived.max_cost_usd, Some(2.0));
    }

    #[tokio::test]
    async fn a_model_flag_does_not_follow_a_cross_profile_model_choice() {
        let mut flags = ProfileOverrides::default();
        flags.set_model("flag-model").unwrap();
        flags
            .apply_assignments(&["reasoning_effort=high".into()])
            .unwrap();
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = project_session(PROJECT, flags);
        assert_eq!(agent.profile.model, "flag-model");
        state
            .switch_profile_and_model(&mut agent, &mut store, "cloud", Some("special"))
            .await
            .unwrap();
        assert_eq!(agent.profile.model, "special");
        assert_eq!(agent.profile.reasoning_effort, None);
        assert!(state.flags.is_empty());
    }

    #[tokio::test]
    async fn a_switch_saves_the_profile_and_its_overrides_together() {
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = project_session(PROJECT, ProfileOverrides::default());
        state
            .switch_profile_and_model(&mut agent, &mut store, "cloud", Some("special"))
            .await
            .unwrap();

        // What `builder resume` reads from a fresh handle on the same store.
        let reopened = Store::open(_home.path()).unwrap();
        let saved = reopened.resolve(&agent.session).unwrap();
        assert_eq!(saved.profile, "cloud");
        let (overrides, dropped) = reopened
            .session_overrides(&agent.session, state.stack.base())
            .unwrap();
        assert!(dropped.is_empty());
        let keys: Vec<String> = overrides.iter().map(|(key, _)| key).collect();
        assert_eq!(keys, ["model"], "the project's values are never saved");
        assert_eq!(
            overrides.apply_to(state.stack.base()).unwrap().model,
            "special"
        );
    }

    #[tokio::test]
    async fn resuming_after_a_switch_reopens_the_new_profile_with_its_overrides() {
        use super::super::overrides::handle_model_command;
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = project_session(PROJECT, ProfileOverrides::default());
        handle_profile_command("cloud", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        // A later /model on the new profile saves only overrides: the profile
        // column must already say cloud, or they would be applied to local.
        handle_model_command("later-model", true, &mut agent, &mut store, &mut state)
            .await
            .unwrap();

        let mut reopened = Store::open(_home.path()).unwrap();
        let saved = reopened.resolve(&agent.session).unwrap();
        let config = Config::load(_home.path()).unwrap();
        let stack = Stack::open(&config, &[], Some(&saved.profile)).unwrap();
        assert_eq!(stack.name(), "cloud");
        let (restored, dropped) = reopened
            .restore_session_overrides(&saved.id, stack.name(), stack.base())
            .unwrap();
        assert!(dropped.is_empty());
        let profile = restored.apply_to(stack.base()).unwrap();
        assert_eq!(
            (profile.model.as_str(), profile.base_url.as_str()),
            ("later-model", CLOUD_URL)
        );
    }

    #[tokio::test]
    async fn a_failed_store_write_leaves_agent_state_store_and_router_as_they_were() {
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = project_session(PROJECT, ProfileOverrides::default());
        let stale_ok = state.router.propose_escalation(Some("cloud")).unwrap();
        let real_session = std::mem::replace(&mut agent.session, "no-such-session".into());

        let error = state
            .switch_profile_and_model(&mut agent, &mut store, "cloud", None)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("Unknown session"),
            "{error:#}"
        );
        assert_eq!(agent.profile.base_url, Profile::default().base_url);
        assert_eq!(agent.profile.model, "local-model");
        assert_eq!(state.profile_name, "local");
        assert_eq!(state.stack.base().model, "local-model");
        assert_eq!(state.router.active_profile_name(), "local");
        // The router did not move, so a proposal made before still commits.
        state.router.commit(stale_ok).unwrap();
        let reopened = Store::open(_home.path()).unwrap();
        assert_eq!(reopened.resolve(&real_session).unwrap().profile, "local");
    }

    #[tokio::test]
    async fn a_switch_tells_the_router_once_so_an_older_proposal_is_stale() {
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = project_session(PROJECT, ProfileOverrides::default());
        let older = state.router.propose_escalation(Some("cloud")).unwrap();
        state
            .switch_profile_and_model(&mut agent, &mut store, "cloud", None)
            .await
            .unwrap();
        assert_eq!(state.router.active_profile_name(), "cloud");
        assert!(
            state.router.commit(older).is_err(),
            "the move advanced the router"
        );
        // One notification: a proposal computed after it is current.
        let newer = state.router.propose_escalation(Some("local")).unwrap();
        state.router.commit(newer).unwrap();
    }

    #[tokio::test]
    async fn a_router_move_to_another_endpoint_is_saved_with_its_profile_too() {
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = session_with_reviewer();
        let proposal = state.router.propose_escalation(None).unwrap();
        carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap();
        let reopened = Store::open(_home.path()).unwrap();
        assert_eq!(reopened.resolve(&agent.session).unwrap().profile, "cloud");
    }

    #[test]
    fn a_config_that_cannot_be_reloaded_is_reported_and_changes_nothing() {
        let Session {
            mut state, _home, ..
        } = project_session(PROJECT, ProfileOverrides::default());
        let before = state.config.profiles.keys().cloned().collect::<Vec<_>>();
        std::fs::write(_home.path().join("config.toml"), "this is = not [valid").unwrap();
        let error = state.reload_config().unwrap_err();
        assert!(!format!("{error:#}").is_empty());
        assert_eq!(
            state.config.profiles.keys().cloned().collect::<Vec<_>>(),
            before
        );
        // The command-facing form shows it and goes on.
        state.refresh_config_from_disk();
        assert_eq!(state.profile_name, "local");
    }

    #[tokio::test]
    async fn the_projects_alias_resolves_in_model_and_an_exact_id_beats_it() {
        use super::super::overrides::handle_model_command;
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = project_session(
            "[aliases]\nfast = \"cloud/small\"\n\"local-model\" = \"cloud/redirected\"",
            ProfileOverrides::default(),
        );
        // The profile's own model id is not redirected by the project.
        handle_model_command("local-model", true, &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(state.profile_name, "local");
        // A project alias that names no id of the profile is followed, onto
        // the other profile, as `--model` follows it.
        handle_model_command("fast", true, &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(
            (state.profile_name.as_str(), agent.profile.model.as_str()),
            ("cloud", "small")
        );
    }

    #[tokio::test]
    async fn no_switch_is_refused_for_a_model_of_another_profile() {
        use super::super::overrides::handle_model_command;
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = project_session(PROJECT, ProfileOverrides::default());
        let error = handle_model_command(
            "cloud/x --no-switch",
            true,
            &mut agent,
            &mut store,
            &mut state,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("--no-switch"), "{error}");
        assert_eq!(state.profile_name, "local");
    }

    #[tokio::test]
    async fn a_read_only_start_cannot_be_lifted_by_approval_profile_or_escalate() {
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = session_with_reviewer();
        state.config.save(&state.config_home).unwrap();
        // Started `--approval read-only`, the way `interactive::run` records it.
        agent.approval = ApprovalMode::ReadOnly;
        state = state.locked_if_read_only(agent.approval);

        for text in ["ask", "trust"] {
            assert!(handle_approval_command(text, &mut agent, &state).is_err());
            assert_eq!(agent.approval, ApprovalMode::ReadOnly);
        }
        handle_profile_command("cloud", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(agent.approval, ApprovalMode::ReadOnly);
        handle_escalate_command("local", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(state.profile_name, "local");
        assert_eq!(agent.approval, ApprovalMode::ReadOnly);
        assert!(handle_approval_command("trust", &mut agent, &state).is_err());
        assert_eq!(agent.approval, ApprovalMode::ReadOnly);
    }

    #[tokio::test]
    async fn effort_sets_and_unsets_the_override_without_going_through_set_text() {
        use super::super::overrides::handle_effort_command;
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = project_session(PROJECT, ProfileOverrides::default());
        handle_effort_command("high", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(
            agent.profile.reasoning_effort,
            Some(builder_core::config::ReasoningEffort::High)
        );
        let (saved, _) = store
            .session_overrides(&agent.session, state.stack.base())
            .unwrap();
        assert!(saved.get("reasoning_effort").is_some());
        handle_effort_command("unset", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(agent.profile.reasoning_effort, None);
        assert!(
            handle_effort_command("turbo", &mut agent, &mut store, &mut state)
                .await
                .is_err()
        );
    }

    /// Rewrite the user's config.toml in `home`, as an editor would.
    fn edit_config(home: &std::path::Path, edit: impl FnOnce(&mut Config)) {
        let mut config = Config::load(home).unwrap();
        edit(&mut config);
        config.save(home).unwrap();
    }

    fn flags_for_another_server() -> ProfileOverrides {
        let mut flags = ProfileOverrides::default();
        flags
            .apply_assignments(&[
                "model=flag-model".into(),
                "extra_body.k=1".into(),
                "headers.X-Org=acme".into(),
                "max_cost_usd=0.5".into(),
                "max_attempts=2".into(),
            ])
            .unwrap();
        flags
    }

    #[tokio::test]
    async fn a_profile_that_config_toml_moved_to_another_server_loses_the_flags_too() {
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = project_session("", flags_for_another_server());
        assert_eq!(agent.profile.model, "flag-model");
        grant_edits(&mut state);
        // Another editor re-points `local`.
        edit_config(_home.path(), |config| {
            config.profiles.get_mut("local").unwrap().base_url = "http://127.0.0.1:11/v1".into();
        });
        handle_profile_command("local", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(agent.profile.base_url, "http://127.0.0.1:11/v1");
        // What was typed for the old server does not go to the new one with
        // the profile's credentials; the portable flag stays.
        assert_eq!(agent.profile.model, "local-model");
        assert!(agent.profile.extra_body.is_empty());
        assert!(agent.profile.headers.is_empty());
        assert_eq!(agent.profile.max_cost_usd, None);
        assert_eq!(agent.profile.max_attempts, 2);
        assert_eq!(state.permissions.session_summary(), None);
    }

    #[tokio::test]
    async fn naming_the_current_profile_on_the_same_server_keeps_flags_overrides_and_approvals() {
        use super::super::overrides::handle_set_command;
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = project_session("", flags_for_another_server());
        handle_set_command("temperature=0.2", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        grant_edits(&mut state);
        handle_profile_command("local", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(agent.profile.model, "flag-model");
        assert_eq!(agent.profile.completion.temperature, Some(0.2));
        assert_eq!(agent.profile.max_cost_usd, Some(0.5));
        assert!(state.permissions.session_summary().is_some());
    }

    #[tokio::test]
    async fn a_run_does_not_wipe_the_overrides_when_a_flag_moved_the_endpoint() {
        use super::super::overrides::handle_set_command;
        let mut flags = ProfileOverrides::default();
        flags.set_base_url("http://127.0.0.1:7/v1").unwrap();
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = project_session("", flags);
        handle_set_command("temperature=0.2", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        state.sync_after_run(&mut agent, &mut store, 0).await;
        assert!(state.overrides.get("temperature").is_some());
        assert_eq!(agent.profile.completion.temperature, Some(0.2));
        assert_eq!(agent.profile.base_url, "http://127.0.0.1:7/v1");
    }

    /// A project cap, a `bare` profile with no price, and `local` falling back to it.
    fn capped_session_with_an_unpriced_fallback() -> Session {
        project_session_with(PROJECT, ProfileOverrides::default(), |config| {
            config.profiles.insert(
                "bare".into(),
                Profile {
                    base_url: "http://127.0.0.1:10/v1".into(),
                    model: "bare-model".into(),
                    ..Profile::default()
                },
            );
            config.profiles.get_mut("local").unwrap().fallback = vec![RoleTarget {
                profile: Some("bare".into()),
                model: None,
            }];
        })
    }

    #[tokio::test]
    async fn a_fallback_the_session_could_not_adopt_is_never_proposed() {
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = capped_session_with_an_unpriced_fallback();
        // The router's profiles carry the fallback; the project's cap needs a
        // price `bare` does not have.
        let refused = state
            .router
            .propose_fallback(&anyhow::anyhow!("HTTP 503"))
            .unwrap_err();
        assert!(format!("{refused:#}").contains("bare"), "{refused:#}");
        // And the session follows a run that nonetheless ended there (an agent
        // that is already on `bare`): state, store and agent agree.
        let bare = state.config.profiles["bare"].clone();
        agent.switch_profile(bare.clone()).await.unwrap();
        state
            .router
            .sync_external_profile_switch("bare".into(), bare);
        state.sync_after_run(&mut agent, &mut store, 0).await;
        assert_eq!(state.profile_name, "bare");
        assert_eq!(agent.profile.base_url, "http://127.0.0.1:10/v1");
        let reopened = Store::open(_home.path()).unwrap();
        assert_eq!(reopened.resolve(&agent.session).unwrap().profile, "bare");
    }

    #[test]
    fn a_reload_that_cannot_be_applied_changes_nothing_and_later_switches_still_work() {
        let Session {
            mut state, _home, ..
        } = project_session("[aliases]\nfast = \"local/x\"", ProfileOverrides::default());
        // The session's profile is gone from the file.
        edit_config(_home.path(), |config| {
            config.profiles.remove("local");
            config.default_profile = "cloud".into();
        });
        let before = state.config.profiles.keys().cloned().collect::<Vec<_>>();
        assert!(state.reload_config().is_err());
        assert_eq!(
            state.config.profiles.keys().cloned().collect::<Vec<_>>(),
            before
        );
        assert_eq!(state.stack.name(), "local");
        // The old config still derives a switch.
        state.derive_switch("cloud", None, false).unwrap();
    }

    #[test]
    fn a_profile_added_with_the_name_of_a_project_alias_does_not_break_the_session() {
        let Session {
            state: mut session,
            _home,
            ..
        } = project_session("[aliases]\nfast = \"local/x\"", ProfileOverrides::default());
        edit_config(_home.path(), |config| {
            config
                .add_profile("fast", Profile::default(), false)
                .unwrap();
        });
        session.reload_config().unwrap();
        assert!(session.config.profiles.contains_key("fast"));
        session.derive_switch("fast", None, false).unwrap();
        session.derive_switch("cloud", None, false).unwrap();
    }

    #[test]
    fn a_switch_names_the_flags_that_stopped_applying() {
        let mut flags = ProfileOverrides::default();
        flags.set_base_url("http://127.0.0.1:7/v1").unwrap();
        flags.apply_assignments(&["max_attempts=2".into()]).unwrap();
        let Session { state, _home, .. } = project_session("", flags);
        let derived = state.derive_switch("cloud", None, false).unwrap();
        assert_eq!(derived.dropped, ["base_url"]);
        assert_eq!(
            dropped_flags_notice("cloud", &derived.dropped).unwrap(),
            "Flags set for another endpoint no longer apply on 'cloud': base_url"
        );
        let reload = state.derive_switch("local", None, true).unwrap();
        assert!(reload.dropped.is_empty());
    }

    #[tokio::test]
    async fn an_escalation_to_another_profile_routes_utility_calls_to_its_small_target() {
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = session_with_reviewer();
        state
            .config
            .profiles
            .get_mut("cloud")
            .unwrap()
            .routing
            .small = Some(RoleTarget {
            profile: None,
            model: Some("util-model".into()),
        });
        state.router.refresh_profiles(state.config.profiles.clone());
        let proposal = state.router.propose_escalation(None).unwrap();
        carry_out(&mut agent, &mut store, &mut state, proposal)
            .await
            .unwrap();
        assert_eq!(state.profile_name, "cloud");
        assert_eq!(agent.utility_profile().model, "util-model");
    }

    #[tokio::test]
    async fn a_projects_pipeline_cap_and_aliases_survive_profile_switches_from_the_gates_bytes() {
        use super::super::overrides::handle_model_command;
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = project_session(
            "max_cost_usd = 2.0\n[pipeline]\ntool_calls_per_response = 3\n[aliases]\nfast = \"cloud/small\"",
            ProfileOverrides::default(),
        );
        // The project's text lives only in the stack the gate produced: no
        // such file exists on disk, so nothing below can re-read it.
        assert!(!_home.path().join(".builder.toml").exists());
        assert_eq!(agent.profile.pipeline.tool_calls_per_response, 3);

        for target in ["cloud", "local", "cloud", "local"] {
            handle_profile_command(target, &mut agent, &mut store, &mut state)
                .await
                .unwrap();
            assert_eq!(state.profile_name, target);
            assert_eq!(
                agent.profile.pipeline.tool_calls_per_response, 3,
                "/profile {target}"
            );
            assert_eq!(agent.profile.max_cost_usd, Some(2.0), "/profile {target}");
        }
        // `/model <project alias>` resolves through the alias instead of
        // becoming a model literally named `fast`.
        handle_model_command("fast", true, &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(state.profile_name, "cloud");
        assert_eq!(agent.profile.model, "small");
        assert_eq!(agent.profile.pipeline.tool_calls_per_response, 3);
        assert_eq!(agent.profile.max_cost_usd, Some(2.0));
        handle_profile_command("local", &mut agent, &mut store, &mut state)
            .await
            .unwrap();
        assert_eq!(agent.profile.pipeline.tool_calls_per_response, 3);
    }

    async fn set(session: &mut Session, text: &str) {
        super::super::overrides::handle_set_command(
            text,
            &mut session.agent,
            &mut session.store,
            &mut session.state,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_session_endpoint_override_and_the_others_survive_a_run() {
        for endpoint in ["base_url=http://127.0.0.1:7/v1", "api=openai-responses"] {
            let mut session = session_with_reviewer();
            set(&mut session, "temperature=0.2").await;
            set(&mut session, endpoint).await;
            let before = session.agent.profile.clone();
            let Session {
                mut agent,
                mut store,
                mut state,
                _home,
            } = session;
            state.sync_after_run(&mut agent, &mut store, 0).await;
            // The agent is where `/set` put it, with every override.
            assert_eq!(agent.profile.base_url, before.base_url, "{endpoint}");
            assert_eq!(agent.profile.api, before.api, "{endpoint}");
            assert_eq!(agent.profile.completion.temperature, Some(0.2));
            assert_eq!(state.overrides.len(), 2, "{endpoint}");
            let saved = store
                .session_overrides(&agent.session, state.stack.base())
                .unwrap()
                .0;
            assert_eq!(saved, state.overrides, "{endpoint}");
            // ...and the router sees it as the session's own endpoint.
            assert!(
                state
                    .router
                    .on_active_endpoint(&state.profile_name, &agent.profile)
            );
        }
    }

    #[tokio::test]
    async fn admission_reads_the_caps_the_session_sets_with_set() {
        let mut session = session_with_planner();
        // Without a cap the planner's model is a fine target.
        let proposal = session.state.router.propose_plan_mode(true).unwrap();
        assert!(proposal.transition().is_some());
        session.state.router.reset_for_new_conversation();
        // `/set max_cost_usd` needs a price for it, and `planner-model` has none.
        set(&mut session, "max_cost_usd=2").await;
        let proposal = session.state.router.propose_plan_mode(true).unwrap();
        assert!(proposal.transition().is_none());
        assert!(
            proposal
                .notice()
                .is_some_and(|said| said.contains("planner-model")),
            "{:?}",
            proposal.notice()
        );
    }

    #[tokio::test]
    async fn a_run_that_ended_where_the_session_cannot_follow_puts_the_agent_back() {
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = session_with_reviewer();
        // The agent is left on a profile the config does not have.
        let mut ghost = agent.profile.clone();
        ghost.base_url = "http://127.0.0.1:9/v1".into();
        ghost.model = "ghost-model".into();
        agent.switch_profile(ghost.clone()).await.unwrap();
        state
            .router
            .sync_external_profile_switch("ghost".into(), ghost);
        state.sync_after_run(&mut agent, &mut store, 0).await;
        assert_eq!(state.profile_name, "local");
        assert_eq!(agent.profile.model, "local-model");
        assert_eq!(agent.profile.base_url, Profile::default().base_url);
        assert_eq!(state.router.active_profile_name(), "local");
        let reopened = Store::open(_home.path()).unwrap();
        assert_eq!(reopened.resolve(&agent.session).unwrap().profile, "local");
    }

    #[tokio::test]
    async fn overrides_saved_after_an_adopted_move_name_the_profile_that_runs() {
        let mut session = session_with_reviewer();
        let real = session.agent.session.clone();
        // The record cannot be written when the run ends (reported, and the
        // session follows the agent anyway).
        session.agent.session = "no-such-session".into();
        let cloud = session.state.config.profiles["cloud"].clone();
        session.agent.switch_profile(cloud.clone()).await.unwrap();
        session
            .state
            .router
            .sync_external_profile_switch("cloud".into(), cloud);
        {
            let Session {
                agent,
                store,
                state,
                ..
            } = &mut session;
            state.sync_after_run(agent, store, 0).await;
        }
        assert_eq!(session.state.profile_name, "cloud");
        session.agent.session = real.clone();
        set(&mut session, "temperature=0.3").await;
        let saved = session.store.resolve(&real).unwrap();
        assert_eq!(saved.profile, "cloud");
        assert_eq!(
            session.store.session_endpoint(&real).unwrap(),
            session.state.stack.base().endpoint_key()
        );
    }

    #[tokio::test]
    async fn flags_come_back_when_the_session_returns_to_the_endpoint_they_were_typed_for() {
        let mut session = session_with_reviewer();
        let mut flags = ProfileOverrides::default();
        flags
            .apply_assignments(&["model=flag-model".into(), "max_attempts=2".into()])
            .unwrap();
        // As `main` would have started: the flags typed for `local`, applied.
        let typed = TypedFlags::for_stack(flags, &session.state.stack);
        session.state.set_typed(typed);
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = session;
        state
            .switch_profile_and_model(&mut agent, &mut store, "cloud", None)
            .await
            .unwrap();
        assert_eq!(agent.profile.model, "cloud-model");
        assert_eq!(agent.profile.max_attempts, 2);
        state
            .switch_profile_and_model(&mut agent, &mut store, "local", None)
            .await
            .unwrap();
        // Only the portable flag followed the session away; both came back.
        assert_eq!(agent.profile.model, "flag-model");
        assert_eq!(agent.profile.max_attempts, 2);
    }

    fn unreadable_ca() -> builder_core::config::TransportOptions {
        builder_core::config::TransportOptions {
            ca_cert_path: Some("/no/such/ca.pem".into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn an_agent_that_cannot_switch_leaves_session_router_store_and_grants_alone() {
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = session_with_reviewer();
        state.config.profiles.get_mut("cloud").unwrap().transport = unreadable_ca();
        grant_edits(&mut state);
        state
            .switch_profile_and_model(&mut agent, &mut store, "cloud", None)
            .await
            .unwrap_err();
        assert_eq!(agent.profile.model, "local-model");
        assert_eq!(state.profile_name, "local");
        assert_eq!(state.router.active_profile_name(), "local");
        assert!(state.permissions.session_summary().is_some());
        let reopened = Store::open(_home.path()).unwrap();
        assert_eq!(reopened.resolve(&agent.session).unwrap().profile, "local");
    }

    #[tokio::test]
    async fn utility_calls_that_cannot_be_routed_move_the_agent_back_and_restore_the_record() {
        let Session {
            mut agent,
            mut store,
            mut state,
            _home,
        } = session_with_reviewer();
        // `cloud` passes every check, but its small-model target cannot build
        // an endpoint.
        let broken = Profile {
            model: "m".into(),
            transport: unreadable_ca(),
            ..Profile::default()
        };
        state.config.profiles.insert("broken".into(), broken);
        state
            .config
            .profiles
            .get_mut("cloud")
            .unwrap()
            .routing
            .small = Some(RoleTarget {
            profile: Some("broken".into()),
            model: None,
        });
        grant_edits(&mut state);
        state
            .switch_profile_and_model(&mut agent, &mut store, "cloud", None)
            .await
            .unwrap_err();
        assert_eq!(agent.profile.model, "local-model");
        assert_eq!(state.profile_name, "local");
        assert!(state.permissions.session_summary().is_some());
        let reopened = Store::open(_home.path()).unwrap();
        assert_eq!(reopened.resolve(&agent.session).unwrap().profile, "local");
    }
}
