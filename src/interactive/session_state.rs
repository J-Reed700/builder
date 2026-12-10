//! The interactive session's control state: the profile it runs, its
//! overrides and grants, and the moves between profiles that keep them
//! consistent with the agent and the router.

use super::{
    overrides::{await_gate_swap, effective_profile},
    permissions::PermissionPolicy,
};
use anyhow::{Context, Result, bail};
use builder::{
    agent::{
        Agent, ApprovalMode, MacroPhaseRouter, RouteProposal, RouteTransition,
        changes_trust_boundary,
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
    pub(super) inputs: Arc<Mutex<SessionInputs>>,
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
    pub(super) overrides: ProfileOverrides,
    /// What the agent runs.
    pub(super) profile: Profile,
    /// The flag keys that did not carry over to the new profile.
    pub(super) dropped: Vec<String>,
    /// Session approvals end with the move. They stay only for a reload of the
    /// session's own profile on the server it was on.
    ends_grants: bool,
}

impl Derived {
    /// What a session may start on: references resolve and a cost cap has a
    /// price ([`Config::check_run`]).
    pub(super) fn check_run(&self) -> Result<()> {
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

/// [`Agent::apply_transition`], with a gate's model load shown and skippable.
pub(super) async fn apply_with_progress(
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
