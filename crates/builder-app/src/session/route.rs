//! The router's moves for a session: building a run's router, carrying out a
//! proposal (`/plan`, `/escalate`), and what a move to another endpoint ends.
//! A proposal is committed only after its transition applied, so a refused
//! one leaves router, session and store as they were.

use super::{ApplyTransition, Moved, NotSwitched, Notice, Session, targets::HostFixesProfile};
use crate::agent::{
    Agent, MacroPhaseRouter, RouteProposal, RouteTransition, changes_trust_boundary,
};
use anyhow::Result;
use builder_config::{Admission, Config, Profile, ProfileOverrides, SessionProfileRepository};
use builder_core::domain::routing::RoutingRepository;
use builder_provider::Endpoint;
use std::pin::Pin;

/// The router for a session on profile `name`, running `running`, whose
/// overrides are `overrides`. A model the session chose (an override) stands
/// until the phase changes, so the first round does not route away from it.
pub fn router_for(
    name: &str,
    running: &Profile,
    config: &Config,
    overrides: &ProfileOverrides,
    admission: Admission,
) -> MacroPhaseRouter {
    MacroPhaseRouter::new(name.to_owned(), running.clone(), config.profiles.clone())
        .starting_on_chosen_model(overrides, &running.model)
        .with_admission(admission)
}

impl Session {
    /// Carry out a router proposal for `/plan` or `/escalate`: apply its
    /// transition the frontend's way (`apply`, over
    /// [`Agent::apply_transition`], the applier a run uses), commit it, and,
    /// when the session moved to another endpoint, make that profile the
    /// session's the way every switch does ([`Self::derive_switch`]: its
    /// approvals and overrides end with the old one, and its record is saved
    /// before the agent moves). A model swap on the same endpoint keeps both.
    /// The proposal's notice, if any, is the session's to tell.
    pub async fn carry_out(
        &mut self,
        agent: &mut Agent<Endpoint>,
        store: &mut dyn SessionProfileRepository,
        proposal: RouteProposal,
        apply: &dyn ApplyTransition,
    ) -> Result<Option<RouteTransition>> {
        let transition = proposal.transition().cloned();
        if let Some(notice) = proposal.notice() {
            self.notices.push(Notice::Note(notice.to_owned()));
        }
        match &transition {
            Some(transition) if changes_trust_boundary(transition.same_endpoint) => {
                let derived = self.derive_switch(&transition.to_profile, None, false)?;
                derived.check_run()?;
                self.move_to(
                    derived,
                    Moved::Routed(Box::new(proposal), apply),
                    agent,
                    store,
                )
                .await?;
            }
            Some(transition) => {
                apply.apply(agent, transition).await?;
                self.router.commit(proposal)?;
            }
            None => self.router.commit(proposal)?,
        }
        Ok(transition)
    }
}

impl Session {
    /// Plan mode as a run asks for it, `/plan on` or `/plan off`: the router's
    /// proposal, carried out on the agent as [`Self::carry_out`] carries out
    /// the terminal's `/plan`, so a move to another endpoint moves the
    /// session's record with it. A run that does not ask leaves the plan mode
    /// its restored routing holds. The value is whether the session's
    /// approvals ended with a move to another endpoint.
    pub async fn plan_mode_for_run(
        &mut self,
        agent: &mut Agent<Endpoint>,
        store: &mut dyn SessionProfileRepository,
        on: bool,
    ) -> Result<bool> {
        if self.router.plan_mode() == on {
            return Ok(false);
        }
        let proposal = self.router.propose_plan_mode(on)?;
        let transition = self.carry_out(agent, store, proposal, &Directly).await?;
        Ok(transition.is_some_and(|transition| changes_trust_boundary(transition.same_endpoint)))
    }

    /// Move to the implementer for `/plan execute` / web `auto_execute`, even
    /// when plan mode is already off or another model was chosen in the
    /// implement phase. Returns whether the session's approvals ended with a
    /// move to another endpoint.
    pub async fn execute_for_run(
        &mut self,
        agent: &mut Agent<Endpoint>,
        store: &mut dyn SessionProfileRepository,
    ) -> Result<bool> {
        let proposal = self.router.propose_execution()?;
        let transition = self.carry_out(agent, store, proposal, &Directly).await?;
        Ok(transition.is_some_and(|transition| changes_trust_boundary(transition.same_endpoint)))
    }

    /// `/escalate` for a chat kept in the store, which has no agent to move:
    /// the router's decision from where the chat's routing was left
    /// ([`Self::load_routing`]), with the shape [`Self::carry_out`] gives the
    /// terminal's. A move to another endpoint takes the reviewer's profile
    /// whole, so the chat's overrides and approvals end and its record names
    /// that profile; a model swap on the endpoint in use leaves the record as
    /// it was. Either way the reviewer's model is the routing's, never one of
    /// the chat's overrides: the chat's next run takes the review up on it.
    /// The target is validated as [`Agent::apply_transition`] would, and only
    /// then is anything saved. A chat already escalated is
    /// [`NotEscalated::AlreadyThere`].
    pub fn escalate_stored(
        &mut self,
        store: &mut (impl SessionProfileRepository + RoutingRepository),
        session: &str,
    ) -> Result<Escalated, NotEscalated> {
        let proposal = self.router.propose_escalation(None).map_err(|error| {
            if error.downcast_ref::<HostFixesProfile>().is_some() {
                NotEscalated::Pinned
            } else {
                NotEscalated::Refused(error)
            }
        })?;
        let running = self.running();
        let Some(transition) = proposal.transition().cloned() else {
            return Err(NotEscalated::AlreadyThere {
                profile: self.profile_name.clone(),
                model: running.model,
            });
        };
        // Escalated already: the chat's next run takes the review up on the
        // reviewer, as a resumed review does.
        if self.router.reviewing() {
            return Err(NotEscalated::AlreadyThere {
                profile: transition.to_profile,
                model: transition.to_model,
            });
        }
        transition
            .resulting_profile(&running)
            .validate_effective()
            .map_err(NotEscalated::Refused)?;
        let crossed = self.commit_stored(store, session, proposal)?;
        self.save_stored_routing(store, session)?;
        Ok(Escalated {
            profile: transition.to_profile,
            model: transition.to_model,
            crossed,
        })
    }

    /// `/plan on` or `/plan off` for a chat kept in the store, which has no
    /// agent to move, as [`Self::escalate_stored`] is `/escalate` for one: a
    /// phase whose role is on another endpoint moves the chat's record there,
    /// and the chat's next run takes the role's model up. Returns whether the
    /// chat's approvals ended with a move to another endpoint.
    pub fn plan_mode_stored(
        &mut self,
        store: &mut (impl SessionProfileRepository + RoutingRepository),
        session: &str,
        on: bool,
    ) -> Result<bool, NotSwitched> {
        if self.router.plan_mode() == on {
            return Ok(false);
        }
        let proposal = self
            .router
            .propose_plan_mode(on)
            .map_err(NotSwitched::Refused)?;
        if let Some(transition) = proposal.transition() {
            transition
                .resulting_profile(&self.running())
                .validate_effective()
                .map_err(NotSwitched::Refused)?;
        }
        let crossed = self.commit_stored(store, session, proposal)?;
        self.router.leave_role_to_next_run();
        self.save_stored_routing(store, session)?;
        Ok(crossed)
    }

    /// Commit `proposal` on a chat kept in the store, its record moved with
    /// it. Returns whether it moved to another endpoint. The routing is the
    /// caller's to save, after the record, so that it never names a phase
    /// while the chat's record still names the profile it left.
    fn commit_stored(
        &mut self,
        store: &mut impl SessionProfileRepository,
        session: &str,
        proposal: RouteProposal,
    ) -> Result<bool, NotSwitched> {
        let moved_to = proposal
            .transition()
            .filter(|transition| changes_trust_boundary(transition.same_endpoint))
            .map(|transition| transition.to_profile.clone());
        let Some(profile) = moved_to else {
            // The record is what the chat runs here: one saved on another
            // profile than the host fixes moves to it, as its runs move it.
            self.save_record(store, session)
                .map_err(NotSwitched::Store)?;
            self.router.commit(proposal).map_err(NotSwitched::Refused)?;
            return Ok(false);
        };
        let derived = self
            .derive_switch(&profile, None, false)
            .map_err(NotSwitched::Refused)?;
        derived.check_run().map_err(NotSwitched::Refused)?;
        derived.save(store, session).map_err(NotSwitched::Store)?;
        self.router.commit(proposal).map_err(NotSwitched::Refused)?;
        if let Some(notice) = derived.dropped_notice() {
            self.notices.push(notice);
        }
        self.adopt(derived);
        Ok(true)
    }

    fn save_stored_routing(
        &mut self,
        store: &mut impl RoutingRepository,
        session: &str,
    ) -> Result<(), NotSwitched> {
        self.saved
            .save_routing(store, session, &self.router)
            .map_err(NotSwitched::Store)
    }
}

impl From<NotSwitched> for NotEscalated {
    fn from(refusal: NotSwitched) -> Self {
        match refusal {
            NotSwitched::Refused(error) => Self::Refused(error),
            NotSwitched::Store(error) => Self::Store(error),
        }
    }
}

/// [`Agent::apply_transition`] as it is, for a move nobody watches.
struct Directly;

impl ApplyTransition for Directly {
    fn apply<'a>(
        &'a self,
        agent: &'a mut Agent<Endpoint>,
        transition: &'a RouteTransition,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        Box::pin(agent.apply_transition(transition))
    }
}

/// Where [`Session::escalate_stored`] put the chat.
pub struct Escalated {
    pub profile: String,
    pub model: String,
    /// The chat moved to another endpoint: its overrides and grants ended.
    pub crossed: bool,
}

/// Why [`Session::escalate_stored`] did not escalate.
pub enum NotEscalated {
    /// The router would not, or its target cannot run; the error says why.
    Refused(anyhow::Error),
    /// The chat already runs the reviewer, on `profile` with `model`.
    AlreadyThere { profile: String, model: String },
    /// The host fixes the profile, and the reviewer is on another one: the
    /// admission refused it with [`HostFixesProfile`].
    Pinned,
    /// The chat's record could not be written.
    Store(anyhow::Error),
}
