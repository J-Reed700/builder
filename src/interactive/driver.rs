use super::{
    maintenance::{MemoryTask, reap_memory_task, start_memory_task, stop_memory_task},
    permissions::{PermissionPolicy, TerminalPolicy},
    session_state::SessionState,
};
use anyhow::{Result, ensure};
use builder::{
    agent::{
        Agent, AgentEvent, Approval, MacroPhaseRouter, RunOptions, changes_trust_boundary, pending,
    },
    ui,
};
use builder_core::domain::session::SessionRepository;
use builder_core::{config::PermissionsConfig, store::Store};
use builder_provider::Endpoint;
use builder_tools::Action;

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
        *memory_task =
            start_memory_task(agent, &state.home, &state.config, state.extraction_target());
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
    let mut interrupted = false;
    let result = {
        let mut emit = |event: AgentEvent| {
            end_grants_on_profile_change(&event, &mut permissions.borrow_mut());
            renderer.borrow_mut().event(event)
        };
        let mut approve = |approval: &Approval<'_>| {
            dispatch_approval(
                &mut permissions.borrow_mut(),
                approval,
                |permissions, action, reason| {
                    // The prompt that follows shows the call; this says why it
                    // is being asked about.
                    eprintln!("{}", ui::safe(&format!("Asking because {reason}.")));
                    permissions.ask_interactive(action)
                },
                |permissions, action| permissions.authorize_interactive(approval_mode, action),
            )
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
    let outcome = builder::agent::completion::assess(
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

/// Answer one call the agent put to the user. The agent decided at admission
/// whether a `[permissions]` ask applies ([`Approval::ask_reason`]), and that is not
/// judged again here: a configured ask is put to the user whatever the grants
/// say, and any other call is authorized by the policy: grants, allow entries
/// and the approval mode. `ask` and `authorize` are the terminal prompts, so a
/// test can stand in for them.
fn dispatch_approval(
    permissions: &mut PermissionPolicy,
    approval: &Approval<'_>,
    ask: impl FnOnce(&mut PermissionPolicy, &Action, &str) -> bool,
    authorize: impl FnOnce(&mut PermissionPolicy, &Action) -> bool,
) -> bool {
    if let Some(reason) = approval.ask_reason {
        ask(permissions, approval.action, reason)
    } else {
        authorize(permissions, approval.action)
    }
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
    use builder::agent::permissions::ApprovalChoice;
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

    /// The agent says whether a `[permissions]` ask applies; the driver sends an
    /// asked call to the unconditional prompt and anything else to the policy,
    /// without consulting the rules itself.
    #[test]
    fn an_asked_call_goes_to_the_ask_prompt_and_any_other_to_the_policy() {
        let shell = Action::Shell {
            command: "git push".into(),
            timeout_secs: None,
        };
        for (asked, expect) in [(true, "ask"), (false, "authorize")] {
            let mut policy = PermissionPolicy::from_config(&PermissionsConfig::default());
            let called = std::cell::RefCell::new(Vec::new());
            let approval = Approval {
                action: &shell,
                ask_reason: asked.then_some("a rule"),
            };
            let answer = dispatch_approval(
                &mut policy,
                &approval,
                |_, _, _| {
                    called.borrow_mut().push("ask");
                    true
                },
                |_, _| {
                    called.borrow_mut().push("authorize");
                    false
                },
            );
            assert_eq!(*called.borrow(), [expect], "asked = {asked}");
            assert_eq!(answer, asked, "the answer is the one prompt's");
        }
    }

    /// A grant never answers an ask: the asked path does not consult grants.
    #[test]
    fn the_prompt_is_given_the_reason_the_agent_computed() {
        let shell = Action::Shell {
            command: "git push".into(),
            timeout_secs: None,
        };
        let mut policy = PermissionPolicy::from_config(&PermissionsConfig::default());
        let approval = Approval {
            action: &shell,
            ask_reason: Some("it matches ask_shell_prefixes entry `git push`"),
        };
        let mut seen = String::new();
        dispatch_approval(
            &mut policy,
            &approval,
            |_, _, reason| {
                seen = reason.to_owned();
                true
            },
            |_, _| false,
        );
        assert_eq!(seen, "it matches ask_shell_prefixes entry `git push`");
    }

    #[test]
    fn a_session_grant_does_not_answer_a_configured_ask() {
        let shell = Action::Shell {
            command: "git push".into(),
            timeout_secs: None,
        };
        let mut policy = PermissionPolicy::from_config(&PermissionsConfig::default());
        policy.authorize_with(ApprovalMode::Ask, &shell, |_, _| ApprovalChoice::Prefix);
        assert!(
            policy.authorize_with(ApprovalMode::Ask, &shell, |_, _| {
                panic!("a grant covers it")
            }),
            "granted"
        );
        let mut prompted = false;
        let approval = Approval {
            action: &shell,
            ask_reason: Some("a rule"),
        };
        dispatch_approval(
            &mut policy,
            &approval,
            |policy, action, _| {
                policy.ask_with(action, |_, _| {
                    prompted = true;
                    ApprovalChoice::No
                })
            },
            |_, _| panic!("an asked call reached the grants"),
        );
        assert!(prompted, "the user was not asked");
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
