//! The router's moves for a session: building a run's router, carrying out a
//! proposal (`/plan`, `/escalate`), and what a move to another endpoint ends.
//! A proposal is committed only after its transition applied, so a refused
//! one leaves router, session and store as they were.

use super::{ApplyTransition, Moved, Notice, Session, save_record, targets::HostFixesProfile};
use crate::agent::{
    Agent, AgentEvent, MacroPhaseRouter, RouteProposal, RouteTransition, changes_trust_boundary,
};
use anyhow::Result;
use builder_config::{
    Admission, Config, Profile, ProfileOverrides, SessionProfileRepository, Stack,
};
use builder_core::domain::routing::RoutingRepository;
use builder_provider::Endpoint;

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

/// Plan mode as a remote run asks for it, `/plan on` or `/plan off`: a chat
/// is in plan mode for the runs that ask, so a run that does not ask leaves
/// the plan mode its restored routing still holds. The router's proposal is
/// applied to the agent and committed; the run saves the routing. The value
/// is whether the move went to another endpoint, which ends the session's
/// grants.
pub async fn plan_mode_for_run(
    router: &mut MacroPhaseRouter,
    agent: &mut Agent<Endpoint>,
    on: bool,
) -> Result<bool> {
    if router.plan_mode() == on {
        return Ok(false);
    }
    let proposal = router.propose_plan_mode(on)?;
    let transition = proposal.transition().cloned();
    if let Some(transition) = &transition {
        agent.apply_transition(transition).await?;
    }
    router.commit(proposal)?;
    Ok(transition
        .as_ref()
        .is_some_and(|transition| changes_trust_boundary(transition.same_endpoint)))
}

/// A chat kept in the store, as an escalation reads it: the stack of its
/// profile, its stored overrides, and the profile it runs with the host's
/// flags.
pub struct StoredChat<'a> {
    pub session: &'a str,
    pub config: &'a Config,
    pub stack: &'a Stack,
    pub overrides: &'a ProfileOverrides,
    pub running: &'a Profile,
}

/// Where [`escalate_stored`] put the chat.
pub struct Escalated {
    pub profile: String,
    pub model: String,
    /// The chat moved to another endpoint: its overrides and grants ended.
    pub crossed: bool,
}

/// Why [`escalate_stored`] did not escalate.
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

/// `/escalate` for a chat kept in the store: the router's decision as for a
/// terminal session, with the chat's stored profile standing in for the
/// session it keeps in memory. The router proposes, the target is validated
/// as [`Agent::apply_transition`] would, and only then is the proposal
/// committed and the move saved.
///
/// The router starts from where the chat's routing was saved, and its
/// standing after the move is saved with the record, so the chat's next run
/// resumes in review. A model the reviewer role chose is stored as the chat's
/// model override, so that run starts on it. A move to another endpoint takes the target profile whole, so the
/// old overrides end (and the caller ends the grants); a model swap on the
/// same endpoint keeps them. A host that fixes its profile says so in
/// `admission` ([`super::targets::admission`]), whose refusal of the reviewer
/// is [`NotEscalated::Pinned`].
pub fn escalate_stored(
    store: &mut (impl SessionProfileRepository + RoutingRepository),
    chat: &StoredChat<'_>,
    admission: Admission,
) -> Result<Escalated, NotEscalated> {
    let name = chat.stack.name();
    let mut router = router_for(name, chat.running, chat.config, chat.overrides, admission);
    if let Some(saved) = store.routing(chat.session).map_err(NotEscalated::Store)? {
        router.restore(&saved);
    }
    let proposal = router.propose_escalation(None).map_err(|error| {
        if error.downcast_ref::<HostFixesProfile>().is_some() {
            NotEscalated::Pinned
        } else {
            NotEscalated::Refused(error)
        }
    })?;
    let Some(transition) = proposal.transition().cloned() else {
        return Err(NotEscalated::AlreadyThere {
            profile: name.to_owned(),
            model: chat.running.model.clone(),
        });
    };
    let crossed = changes_trust_boundary(transition.same_endpoint);
    transition
        .resulting_profile(chat.running)
        .validate()
        .map_err(NotEscalated::Refused)?;
    router.commit(proposal).map_err(NotEscalated::Refused)?;
    let escalated = if crossed {
        // Another endpoint: the target profile whole. A model the reviewer
        // role chose stays chosen.
        let mut overrides = ProfileOverrides::default();
        let configured = chat
            .config
            .profiles
            .get(&transition.to_profile)
            .map_or(transition.to_model.as_str(), |profile| {
                profile.model.as_str()
            });
        if transition.to_model != configured {
            overrides
                .set_model(transition.to_model.clone())
                .map_err(NotEscalated::Refused)?;
        }
        save_record(
            store,
            chat.session,
            &transition.to_profile,
            &transition.target_profile,
            &overrides,
        )
        .map_err(NotEscalated::Store)?;
        Escalated {
            profile: transition.to_profile,
            model: transition.to_model,
            crossed,
        }
    } else {
        // A model swap on the endpoint in use keeps the chat's profile,
        // overrides and approvals; it changes only the model.
        let mut overrides = chat.overrides.clone();
        overrides
            .set_model(transition.to_model.clone())
            .map_err(NotEscalated::Refused)?;
        save_record(store, chat.session, name, chat.stack.base(), &overrides)
            .map_err(NotEscalated::Store)?;
        Escalated {
            profile: name.to_owned(),
            model: transition.to_model,
            crossed,
        }
    };
    // Saved after the record, so the routing never says review while the
    // chat's record still names the model it left.
    store
        .save_routing(chat.session, &router.record())
        .map_err(NotEscalated::Store)?;
    Ok(escalated)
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
