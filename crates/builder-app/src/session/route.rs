//! The router's moves for a session: building a run's router, carrying out a
//! proposal (`/plan`, `/escalate`), and what a move to another endpoint ends.
//! A proposal is committed only after its transition applied, so a refused
//! one leaves router, session and store as they were.

use super::{ApplyTransition, Moved, Notice, Session, targets::HostFixesProfile};
use crate::agent::{
    Agent, AgentEvent, MacroPhaseRouter, RouteProposal, RouteTransition, changes_trust_boundary,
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

/// Whether `event` ends the session's grants. They were granted for the
/// profile that was running; a route to another endpoint changes the trust
/// boundary ([`changes_trust_boundary`]), so they end at that moment, not when
/// the run returns. A model swap on the same endpoint keeps them, and grants
/// made afterwards are for the new profile and stay.
pub fn ends_grants(event: &AgentEvent) -> bool {
    matches!(event, AgentEvent::PhaseRouted { same_endpoint, .. } if changes_trust_boundary(*same_endpoint))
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
            .validate()
            .map_err(NotEscalated::Refused)?;
        let crossed = changes_trust_boundary(transition.same_endpoint);
        if crossed {
            let derived = self
                .derive_switch(&transition.to_profile, None, false)
                .map_err(NotEscalated::Refused)?;
            derived.check_run().map_err(NotEscalated::Refused)?;
            derived.save(store, session).map_err(NotEscalated::Store)?;
            self.router
                .commit(proposal)
                .map_err(NotEscalated::Refused)?;
            if let Some(notice) = derived.dropped_notice() {
                self.notices.push(notice);
            }
            self.adopt(derived);
        } else {
            // The record is what the chat runs here: one saved on another
            // profile than the host fixes moves to it, as its runs move it.
            self.save_record(store, session)
                .map_err(NotEscalated::Store)?;
            self.router
                .commit(proposal)
                .map_err(NotEscalated::Refused)?;
        }
        // Saved after the record, so the routing never says review while the
        // chat's record still names the profile it left.
        self.saved
            .save_routing(store, session, &self.router)
            .map_err(NotEscalated::Store)?;
        Ok(Escalated {
            profile: transition.to_profile,
            model: transition.to_model,
            crossed,
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::permissions::{ApprovalChoice, PermissionPolicy};
    use crate::agent::{ApprovalMode, MacroPhase, TransitionReason};
    use builder_config::PermissionsConfig;
    use builder_tools::Action;

    fn routed(same_endpoint: bool) -> AgentEvent {
        AgentEvent::PhaseRouted {
            phase: MacroPhase::Review,
            profile: "cloud".into(),
            model: "cloud-model".into(),
            same_endpoint,
            reason: TransitionReason::StallEscalation,
        }
    }

    fn granted() -> PermissionPolicy {
        let mut policy = PermissionPolicy::from_config(&PermissionsConfig::default());
        let edit = Action::EditFile {
            path: "a.rs".into(),
            old: "a".into(),
            new: "b".into(),
        };
        policy.authorize_with(ApprovalMode::Ask, &edit, |_, _| ApprovalChoice::Always);
        assert!(policy.session_summary().is_some());
        policy
    }

    /// What both frontends do with an event: end the grants it ends.
    fn settle(event: &AgentEvent, policy: &mut PermissionPolicy) {
        if ends_grants(event) {
            policy.clear_session_grants();
        }
    }

    #[test]
    fn grants_end_when_a_run_moves_to_another_profile_but_not_on_a_model_swap() {
        let mut policy = granted();
        settle(&routed(true), &mut policy);
        assert!(
            policy.session_summary().is_some(),
            "same endpoint keeps them"
        );
        settle(&AgentEvent::MemoryNotice("x".into()), &mut policy);
        assert!(policy.session_summary().is_some());
        settle(&routed(false), &mut policy);
        assert_eq!(policy.session_summary(), None);
    }

    #[test]
    fn a_grant_made_after_the_transition_survives_the_end_of_the_run() {
        // The order a run produces: the profile changes, then the user grants
        // for the new one while the run goes on.
        let mut policy = granted();
        settle(&routed(false), &mut policy);
        let edit = Action::EditFile {
            path: "b.rs".into(),
            old: "a".into(),
            new: "b".into(),
        };
        policy.authorize_with(ApprovalMode::Ask, &edit, |_, _| ApprovalChoice::Always);
        assert!(policy.session_summary().is_some());
    }
}
