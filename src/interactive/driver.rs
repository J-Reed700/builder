use super::{
    maintenance::{MemoryTask, reap_memory_task, start_memory_task, stop_memory_task},
    permissions::PermissionPolicy,
    session_commands::SessionState,
};
use anyhow::{Result, ensure};
use builder::{
    agent::{Agent, AgentEvent, MacroPhaseRouter, RunOptions, changes_trust_boundary, pending},
    ui,
};
use builder_core::{config::PermissionsConfig, store::Store};
use builder_provider::Endpoint;
use builder_tools::permission_rules::Verdict;

pub(super) async fn drive_foreground(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    interactive: bool,
    state: &mut SessionState,
    memory_task: &mut Option<MemoryTask>,
) -> Result<()> {
    stop_memory_task(memory_task).await;
    let switches_before = state.router.profile_switches();
    let (router, permissions) = (&mut state.router, &mut state.permissions);
    let result = drive_with_options(agent, store, interactive, permissions, Some(router)).await;
    state.sync_after_run(agent, store, switches_before).await;
    reap_memory_task(memory_task);
    if memory_task.is_none()
        && store
            .messages(&agent.session)
            .is_ok_and(|messages| !pending(&messages))
    {
        *memory_task = start_memory_task(agent, &state.home, &state.config);
    }
    result
}

pub(crate) async fn drive(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    interactive: bool,
    permissions_config: &PermissionsConfig,
    router: Option<&mut MacroPhaseRouter>,
) -> Result<()> {
    let mut permissions = PermissionPolicy::from_config(permissions_config);
    drive_with_options(agent, store, interactive, &mut permissions, router).await
}

async fn drive_with_options(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    interactive: bool,
    permissions: &mut PermissionPolicy,
    router: Option<&mut MacroPhaseRouter>,
) -> Result<()> {
    let renderer = std::cell::RefCell::new(ui::Renderer::new(interactive));
    // The approval callback and the event callback both need the policy; they
    // never run inside one another.
    let permissions = std::cell::RefCell::new(permissions);
    let approval_mode = agent.approval;
    let rules = agent.workspace.permissions().clone();
    let mut interrupted = false;
    let result = {
        let mut emit = |event: AgentEvent| {
            end_grants_on_profile_change(&event, &mut permissions.borrow_mut());
            renderer.borrow_mut().event(event)
        };
        let mut approve = |action: &builder_tools::Action| {
            let mut permissions = permissions.borrow_mut();
            // A configured ask is put to the user whatever the grants say; the
            // agent only calls this under trust for one.
            if rules.verdict(action) == Verdict::Ask {
                permissions.ask_interactive(action)
            } else {
                permissions.authorize_interactive(approval_mode, action)
            }
        };
        let task = agent.run_with_options(store, &mut emit, &mut approve, RunOptions { router });
        tokio::pin!(task);
        let mut frames = tokio::time::interval(std::time::Duration::from_millis(16));
        frames.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                result = &mut task => break result,
                _ = frames.tick(), if interactive => renderer.borrow_mut().flush(),
                signal = tokio::signal::ctrl_c() => {
                    signal?;
                    interrupted = true;
                    break Err(anyhow::anyhow!("Paused. Send a follow-up to change direction, /retry to continue, /cancel to end the response, or /rewind to edit your previous message."));
                }
            }
        }
    };
    renderer.borrow_mut().finish();
    if interrupted {
        store.interrupt_attempts(&agent.session)?;
    }
    result?;
    let outcome = builder::completion::assess(
        store,
        &agent.session,
        &agent.workspace,
        &agent.profile.pipeline,
    )?;
    ensure!(
        !outcome.requires_attention(),
        "Task {} ended with {:?}; review the result before treating it as complete",
        agent.session,
        outcome
    );
    Ok(())
}

/// Session approvals were granted for the profile that was running. When a
/// route transition moves the run to another endpoint it changes trust
/// boundary ([`changes_trust_boundary`]), so they end at that moment, not when
/// the run returns; a model swap on the same endpoint keeps them. Approvals
/// granted afterwards are for the new profile and stay.
fn end_grants_on_profile_change(event: &AgentEvent, permissions: &mut PermissionPolicy) {
    if let AgentEvent::PhaseRouted { same_endpoint, .. } = event
        && changes_trust_boundary(*same_endpoint)
    {
        permissions.clear_session_grants();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interactive::permissions::ApprovalChoice;
    use builder::agent::{ApprovalMode, MacroPhase, TransitionReason};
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

    #[test]
    fn grants_end_when_a_run_moves_to_another_profile_but_not_on_a_model_swap() {
        let mut policy = granted();
        end_grants_on_profile_change(&routed(true), &mut policy);
        assert!(
            policy.session_summary().is_some(),
            "same endpoint keeps them"
        );
        end_grants_on_profile_change(&AgentEvent::MemoryNotice("x".into()), &mut policy);
        assert!(policy.session_summary().is_some());
        end_grants_on_profile_change(&routed(false), &mut policy);
        assert_eq!(policy.session_summary(), None);
    }

    #[test]
    fn a_grant_made_after_the_transition_survives_the_end_of_the_run() {
        // The order a run produces: the profile changes, then the user grants
        // for the new one while the run goes on.
        let mut policy = granted();
        end_grants_on_profile_change(&routed(false), &mut policy);
        let edit = Action::EditFile {
            path: "b.rs".into(),
            old: "a".into(),
            new: "b".into(),
        };
        policy.authorize_with(ApprovalMode::Ask, &edit, |_, _| ApprovalChoice::Always);
        assert!(policy.session_summary().is_some());
    }
}
