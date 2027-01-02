//! The explicit syncs: the router follows a change made outside it (the
//! session's endpoint, routing, home profile, a profile switch or a model
//! choice, a new conversation). Each advances the generation, so a proposal
//! computed before it is stale.

use super::propose::phase_target;
use super::{MacroPhase, MacroPhaseRouter, Standing};
use crate::agent::AutomatedPlanWorkflow;
use builder_config::{Profile, ROUTING_ROLES, RoleRouting, RoleTarget};
use std::collections::BTreeMap;

impl MacroPhaseRouter {
    pub fn refresh_profiles(&mut self, profiles: BTreeMap<String, Profile>) {
        self.available_profiles = profiles;
    }

    /// Tell the router which server the agent is on now, after the session
    /// rebuilt the agent from its own overrides (`/set base_url=`, `/set api=`).
    /// The router's transitions compare targets with this endpoint, so a copy
    /// that lags would see the session as having left it.
    pub fn sync_external_endpoint(&mut self, profile: &Profile) {
        let next_key = profile.endpoint_key();
        if self.active_endpoint_key != next_key {
            self.generation += 1;
            self.active_endpoint_key = next_key;
        }
    }

    /// Tell the router the roles the session runs now, after a setting changed
    /// them (`/set routing.planner=`, `/routing`).
    ///
    /// The phase in progress takes its role again on the next round only when
    /// the target of the role active now changed: a user's model choice
    /// stands through any other routing change (`/routing stall on`, a role
    /// that is not the current phase's). A role whose target was set again is
    /// forgiven an earlier failure, as choosing a profile explicitly forgets
    /// them.
    pub fn sync_external_routing(&mut self, routing: &RoleRouting) {
        if self.home_profile.routing == *routing {
            return;
        }
        self.generation += 1;
        let phase = self.standing.phase;
        let active_changed =
            phase_target(&self.home_profile.routing, phase) != phase_target(routing, phase);
        let changed: Vec<RoleTarget> = ROUTING_ROLES
            .into_iter()
            .filter(|role| self.home_profile.routing.target(role) != routing.target(role))
            .filter_map(|role| routing.target(role).cloned())
            .collect();
        let reviewer_changed = self.home_profile.routing.reviewer != routing.reviewer;
        self.home_profile.routing.clone_from(routing);
        for target in changed {
            if let Ok(resolved) = self.resolve_target(&target) {
                self.unavailable
                    .remove(&(resolved.profile_name, resolved.profile.model));
            }
        }
        // A session on the reviewer stays there whatever the phase's entry
        // says ([`Self::propose_round`]), so only another phase is entered again.
        if active_changed && phase != MacroPhase::Review {
            self.standing.entered = false;
        }
        // What was said or latched about the old reviewer does not hold for a
        // new one: its refusal is told afresh, and a latch from a reviewer
        // that could not be used (the phase is not the reviewer's) ends.
        if reviewer_changed {
            self.standing.refusal_told = false;
            if phase != MacroPhase::Review {
                self.standing.escalated = false;
            }
        }
        // An automated workflow whose reviewer is gone goes on implementing;
        // the next round moves a session in its review back to the implementer
        // ([`Self::propose_round`]).
        if routing.reviewer.is_none()
            && let Some(record) = self
                .workflow
                .as_ref()
                .and_then(AutomatedPlanWorkflow::record)
                .filter(|record| record.has_reviewer)
        {
            self.workflow = Some(AutomatedPlanWorkflow::resume(
                AutomatedPlanWorkflow::without_reviewer(record),
            ));
        }
    }

    /// Tell the router the session's own profile as it is now, after a setting
    /// changed it while the agent is on another profile: the roles as
    /// [`Self::sync_external_routing`] takes them, and every other setting,
    /// which the agent takes up again where it returns to this profile.
    pub fn sync_external_home(&mut self, profile: &Profile) {
        self.sync_external_routing(&profile.routing);
        self.generation += 1;
        self.home_profile.clone_from(profile);
    }

    /// Synchronize router state after an explicit user `/profile <name>`
    /// switch. The new profile starts a fresh phase, and the choice stands in
    /// it (see the module policy).
    pub fn sync_external_profile_switch(&mut self, profile_name: String, profile: Profile) {
        self.generation += 1;
        self.resumed = false;
        self.unavailable.clear();
        self.stall_handoff = 0;
        self.workflow = None;
        self.home_profile_name = profile_name.clone();
        self.home_profile = profile.clone();
        self.active_profile_name = profile_name;
        self.active_endpoint_key = profile.endpoint_key();
        self.active_model = profile.model;
        self.chosen_model = None;
        self.superseded_model = None;
        self.standing = Standing {
            phase: Self::starting_phase(&self.home_profile, self.standing.plan_mode),
            escalated: false,
            reviewing: false,
            entered: true,
            ..self.standing
        };
        self.review_profile = None;
    }

    /// Synchronize router state after the user changed the effective model
    /// (`/model <id>`, `/set model`). The choice stands until the phase
    /// changes, so it also counts as the current phase's entry. Call it only
    /// when the model actually changed: any other setting leaves the phase's
    /// role to apply.
    pub fn sync_external_model(&mut self, model: String) {
        self.generation += 1;
        self.resumed = false;
        self.active_model = model.clone();
        self.chosen_model = Some(model.clone());
        self.superseded_model = None;
        if self.active_profile_name == self.home_profile_name {
            self.home_profile.model = model;
        }
        self.standing.entered = true;
    }

    /// Reset macro-phase state when starting a fresh conversation (`/clear`).
    pub fn reset_for_new_conversation(&mut self) {
        self.generation += 1;
        self.resumed = false;
        self.stall_handoff = 0;
        self.workflow = None;
        self.superseded_model.clone_from(&self.chosen_model);
        self.standing = Standing {
            phase: Self::starting_phase(&self.home_profile, self.standing.plan_mode),
            escalated: false,
            reviewing: false,
            entered: false,
            ..self.standing
        };
        self.review_profile = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resumed_router() -> MacroPhaseRouter {
        let home = Profile {
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "home-model".into(),
            ..Profile::default()
        };
        let mut profiles = BTreeMap::new();
        profiles.insert("local".into(), home.clone());
        let mut router = MacroPhaseRouter::new("local".into(), home, profiles);
        let saved = router.record();
        router.restore(&saved);
        assert!(router.resumed);
        router
    }

    #[test]
    fn external_syncs_and_clear_reset_the_resumed_flag() {
        let mut r1 = resumed_router();
        r1.sync_external_profile_switch("other".into(), Profile::default());
        assert!(!r1.resumed);

        let mut r2 = resumed_router();
        r2.sync_external_model("new-model".into());
        assert!(!r2.resumed);

        let mut r3 = resumed_router();
        r3.reset_for_new_conversation();
        assert!(!r3.resumed);
    }
}
