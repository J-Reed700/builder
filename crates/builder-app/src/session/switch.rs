//! Moves between profiles: what every move derives from, the one order every
//! move follows, and how the session catches up with a run that moved the
//! agent.

use super::{Notice, Session, effective_profile};
use crate::agent::{Agent, RouteProposal, RouteTransition, changes_trust_boundary};
use anyhow::Result;
use builder_config::{
    Config, Profile, ProfileOverrides, SessionInputs, SessionProfileRepository, Stack, TypedFlags,
};
use builder_core::domain::routing::RoutingRepository;
use builder_provider::Endpoint;
use std::pin::Pin;

/// How a frontend applies a router transition to the agent
/// ([`Agent::apply_transition`]). The terminal shows a `llama-gate`'s model
/// load and lets the user skip the wait; an error it returns leaves the
/// session as it was.
pub trait ApplyTransition {
    fn apply<'a>(
        &'a self,
        agent: &'a mut Agent<Endpoint>,
        transition: &'a RouteTransition,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>>;
}

/// The session as it would be on another profile, worked out in one place
/// ([`Session::derive_switch`]) before anything is written or switched.
pub struct Switch {
    name: String,
    stack: Stack,
    flags: ProfileOverrides,
    /// With the new profile's project values and the portable flags attached.
    pub overrides: ProfileOverrides,
    /// What the agent runs.
    pub profile: Profile,
    /// The flag keys that did not carry over to the new profile.
    pub dropped: Vec<String>,
    /// Session approvals end with the move. They stay only for a reload of the
    /// session's own profile on the server it was on.
    ends_grants: bool,
}

impl Switch {
    /// What a session may start on: references resolve ([`Config::check_run`]).
    pub(super) fn check_run(&self) -> Result<()> {
        self.stack.config().check_run(&self.name, &self.profile)
    }

    /// Utility calls follow the profile whose routing they are read from.
    /// `typed` are the session's flags as typed, so a target on the endpoint
    /// they were typed for gets them all, as the session's own utility calls
    /// do.
    fn utility(
        &self,
        config: &Config,
        typed: &TypedFlags,
        fixed: Option<&str>,
    ) -> Result<Option<Profile>> {
        super::targets::utility_target(
            &self.stack,
            config,
            &self.profile,
            &SessionInputs {
                overrides: self.overrides.clone(),
                flags: typed.clone(),
            },
            fixed,
        )
    }

    /// Write the session's record as it is on this profile
    /// ([`super::save_record`]).
    pub(super) fn save(
        &self,
        store: &mut dyn SessionProfileRepository,
        session: &str,
    ) -> Result<()> {
        super::save_record(
            store,
            session,
            &self.name,
            self.stack.base(),
            &self.overrides,
        )
    }

    /// The flags that stopped applying, said once the move has happened.
    pub(super) fn dropped_notice(&self) -> Option<Notice> {
        builder_config::dropped_flags_notice(&self.name, &self.dropped).map(Notice::Note)
    }
}

/// How the agent gets to the profile [`Session::move_to`] moves the session
/// to.
pub enum Moved<'a> {
    /// The user's choice (`/profile`, `/model`): the agent is switched here,
    /// and the router treats it as a choice that stands.
    Switch,
    /// A router proposal for `/plan` or `/escalate`: its transition is applied
    /// the frontend's way, and committed once it succeeded.
    Routed(Box<RouteProposal>, &'a dyn ApplyTransition),
    /// A run already moved the agent; the session catches up.
    Followed,
}

impl Session {
    /// What the session would be on profile `name`, and on `model` when given
    /// (else the profile's own), by [`Stack::switched_to`]: what every move to
    /// another profile derives from, whether the user asked (`/profile`,
    /// `/model p/m`) or routing did (a phase, an escalation, a fallback). The
    /// project's values are worked out for that profile. Unless `reload`, the
    /// move leaves the endpoint: only the portable flags carry over, and the
    /// session's own overrides end, apart from the chosen model. Nothing is
    /// changed, and nothing is checked against what a session may start on
    /// ([`Switch::check_run`]): a run's routing has already moved the agent.
    ///
    /// `reload` is `/profile` naming the profile the session is on, which is
    /// still on the same server
    /// ([`crate::agent::MacroPhaseRouter::on_active_endpoint`], asked of what
    /// the session would run): the profile is read from the config again, and
    /// the session's overrides, the flags and its approvals, which are for
    /// this endpoint, stay.
    pub fn derive_switch(&self, name: &str, model: Option<&str>, reload: bool) -> Result<Switch> {
        let switched = self.stack.switched_to(
            &self.config,
            name,
            model,
            &self.typed,
            reload.then_some(&self.overrides),
        )?;
        Ok(Switch {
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
    pub fn adopt(&mut self, derived: Switch) {
        if derived.ends_grants {
            self.permissions.clear_session_grants();
        }
        self.install(derived);
    }

    fn install(&mut self, derived: Switch) {
        self.profile_name = derived.name;
        self.router.set_admission(self.admission_on(&derived.stack));
        self.permissions
            .reload_config(&derived.stack.config().permissions);
        self.stack = derived.stack;
        self.flags = derived.flags;
        *self.overrides_mut() = derived.overrides;
    }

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
    pub async fn switch_profile_and_model(
        &mut self,
        agent: &mut Agent<Endpoint>,
        store: &mut dyn SessionProfileRepository,
        name: &str,
        model: Option<&str>,
    ) -> Result<()> {
        let derived = self.plan_switch(name, model)?;
        self.move_to(derived, Moved::Switch, agent, store).await
    }

    /// The move a user's choice of profile `name` (and `model`) makes, by the
    /// rules both frontends follow: a reload of the session's own profile on
    /// the server it was on keeps its overrides, flags and approvals; any
    /// other choice takes the profile whole. What the session would run must
    /// be one a session may start on.
    fn plan_switch(&self, name: &str, model: Option<&str>) -> Result<Switch> {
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
        Ok(derived)
    }

    /// [`Self::switch_profile_and_model`] for a chat kept in the store, which
    /// has no agent to move: the same choice of move, refused for the same
    /// reasons (a utility target that cannot be resolved among them), then
    /// the record saved and the routing told the user chose a profile, as the
    /// terminal's router is. The value is whether the chat's approvals end,
    /// which only a reload keeps.
    pub fn switch_stored(
        &mut self,
        store: &mut (impl SessionProfileRepository + RoutingRepository),
        session: &str,
        name: &str,
        model: Option<&str>,
    ) -> Result<bool, NotSwitched> {
        let derived = self
            .plan_switch(name, model)
            .map_err(NotSwitched::Refused)?;
        derived
            .utility(&self.config, &self.typed, self.fixed.as_deref())
            .map_err(NotSwitched::Refused)?;
        derived.save(store, session).map_err(NotSwitched::Store)?;
        let ends_grants = derived.ends_grants;
        let profile = derived.profile.clone();
        self.notices.extend(derived.dropped_notice());
        self.adopt(derived);
        self.router
            .sync_external_profile_switch(self.profile_name.clone(), profile);
        self.saved
            .save_routing(store, session, &self.router)
            .map_err(NotSwitched::Store)?;
        Ok(ends_grants)
    }

    /// Make `derived` the session's, in the one order every move to another
    /// profile follows: the record is saved, the agent moves, utility calls
    /// follow, the router is told, then the session says which flags stopped
    /// applying and takes the new state. What differs is how the agent gets
    /// there ([`Moved`]). A move that fails leaves the agent, the router, the
    /// session and the record as they were.
    pub async fn move_to(
        &mut self,
        derived: Switch,
        how: Moved<'_>,
        agent: &mut Agent<Endpoint>,
        store: &mut dyn SessionProfileRepository,
    ) -> Result<()> {
        // A target whose utility calls cannot be resolved is refused before
        // anything is written; for a move already made it is reported after.
        let switch_small = match how {
            Moved::Switch => {
                Some(derived.utility(&self.config, &self.typed, self.fixed.as_deref())?)
            }
            _ => None,
        };
        let record = derived.save(store, &agent.session);
        if matches!(how, Moved::Followed) {
            // The agent is already there; a record that could not be written
            // is reported and the session follows anyway.
            if let Err(error) = record {
                self.notices.push(Notice::Problem(
                    error.context("Session profile could not be saved"),
                ));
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
            Moved::Routed(proposal, apply) => match proposal.transition() {
                Some(transition) => apply
                    .apply(agent, transition)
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
                self.notices.push(Notice::Problem(
                    back.context("The agent could not be moved back"),
                ));
            }
            if !matches!(how, Moved::Followed)
                && let Err(restore) = self.save_record(store, &agent.session)
            {
                self.notices.push(Notice::Problem(
                    restore.context("The session's profile could not be restored"),
                ));
            }
            return Err(error);
        }
        let dropped = derived.dropped_notice();
        match how {
            Moved::Switch => {
                self.notices.extend(dropped);
                self.adopt(derived);
                self.router
                    .sync_external_profile_switch(self.profile_name.clone(), agent.profile.clone());
            }
            Moved::Routed(proposal, _) => {
                self.router.commit(*proposal)?;
                self.notices.extend(dropped);
                self.adopt(derived);
                self.rebuild_agent(agent).await;
            }
            Moved::Followed => {
                // Approvals granted since the move, for the new profile, must
                // survive the run: only the record moves here.
                self.notices.extend(dropped);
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
    pub async fn sync_after_run(
        &mut self,
        agent: &mut Agent<Endpoint>,
        store: &mut dyn SessionProfileRepository,
        switches_before: usize,
    ) {
        // An interrupted run leaves its last shell command without the snapshot
        // `/undo` compares with; take it before the user changes anything.
        let (root, session) = (agent.workspace.root().to_owned(), agent.session.clone());
        let _ = tokio::task::spawn_blocking(move || {
            crate::agent::undo::git_shadow::record_after(&root, &session)
        })
        .await;
        // What the session runs, flags included: that is the endpoint the
        // router was built on, not the config's copy of the profile.
        let running = self.running();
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
                self.notices.push(Notice::Problem(
                    error.context(format!("Session could not adopt profile '{active_name}'")),
                ));
                self.return_agent(agent).await;
            }
        } else if self.router.profile_switches() != switches_before {
            self.rebuild_agent(agent).await;
        }
    }

    /// Put the agent, and the router with it, back on the session's own
    /// profile, as it stands, after a run left them somewhere the session
    /// could not follow.
    pub(super) async fn return_agent(&mut self, agent: &mut Agent<Endpoint>) {
        // `self.overrides` already incorporates `self.flags` (and any `/set`
        // edits made over them), consistent with `running()` and `home_profile()`.
        let profile =
            effective_profile(self.stack.base(), &self.overrides, &self.stack.base().model);
        match profile {
            Ok(profile) => {
                if let Err(error) = agent.switch_profile(profile).await {
                    self.notices.push(Notice::Problem(
                        error.context("The agent could not be moved back"),
                    ));
                    return;
                }
                self.router
                    .sync_external_profile_switch(self.profile_name.clone(), agent.profile.clone());
            }
            Err(error) => self.notices.push(Notice::Problem(
                error.context("The agent could not be moved back"),
            )),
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
            self.notices.push(Notice::Problem(
                error.context("Session settings could not be restored"),
            ));
        }
    }
}

/// Why [`Session::switch_stored`] did not move the chat.
pub enum NotSwitched {
    /// The profile cannot run as chosen; the error says why.
    Refused(anyhow::Error),
    /// The chat's record or routing could not be written.
    Store(anyhow::Error),
}
