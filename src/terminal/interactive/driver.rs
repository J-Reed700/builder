use super::{
    TerminalSession,
    maintenance::{MemoryTask, reap_memory_task, start_memory_task, stop_memory_task},
    permissions::{PermissionPolicy, TerminalPolicy, prompt_subagent_approval},
};
use anyhow::{Result, ensure};
use builder::terminal::ui;
use builder_app::{
    agent::{
        Agent, AgentEvent, Approval, AutomatedPlanWorkflow, MacroPhaseRouter, RunOptions,
        SubagentManager, pending,
    },
    session,
};
use builder_config::PermissionsConfig;
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::session::JournalRepository;
use builder_provider::Endpoint;
use builder_store::Store;
use builder_tools::Action;
use std::sync::Arc;

/// How a foreground run interacts with [`session::Session::pending_workflow`].
pub(super) enum WorkflowRun {
    /// Normal run: clear any abandoned pending workflow.
    None,
    /// Arm a fresh automated plan workflow (and keep it on pause for `/retry`).
    Start(AutomatedPlanWorkflow),
    /// Resume any interrupted automated workflow preserved from a paused turn.
    Resume,
}

pub(super) async fn drive_foreground(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    interactive: bool,
    state: &mut session::Session,
    memory_task: &mut Option<MemoryTask>,
    subagents: Option<Arc<SubagentManager>>,
) -> Result<()> {
    drive_foreground_with_workflow(
        agent,
        store,
        interactive,
        state,
        memory_task,
        subagents,
        WorkflowRun::None,
    )
    .await
}

pub(super) async fn drive_foreground_with_workflow(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    interactive: bool,
    state: &mut session::Session,
    memory_task: &mut Option<MemoryTask>,
    subagents: Option<Arc<SubagentManager>>,
    workflow_run: WorkflowRun,
) -> Result<()> {
    stop_memory_task(memory_task).await;
    match workflow_run {
        WorkflowRun::None => state.pending_workflow = None,
        WorkflowRun::Start(workflow) => state.pending_workflow = Some(workflow),
        WorkflowRun::Resume => {}
    }
    let switches_before = state.router.profile_switches();
    let (router, permissions, pending_workflow) = (
        &mut state.router,
        &mut state.permissions,
        &mut state.pending_workflow,
    );
    let result = drive_with_options(
        agent,
        store,
        interactive,
        permissions,
        Some(router),
        subagents,
        pending_workflow.as_mut(),
    )
    .await;
    let still_pending = store
        .messages(&agent.session)
        .is_ok_and(|messages| pending(&messages));
    if !still_pending
        || state
            .pending_workflow
            .as_ref()
            .is_some_and(AutomatedPlanWorkflow::is_finished)
    {
        state.pending_workflow = None;
    }
    state.sync_after_run(agent, store, switches_before).await;
    state.tell();
    reap_memory_task(memory_task);
    // A `/review` runs in a checkout it removes when it ends: background
    // upkeep starts again once the session is back in the user's checkout.
    if memory_task.is_none() && agent.review.is_none() && !still_pending {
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
    drive_with_options(
        agent,
        store,
        interactive,
        &mut permissions,
        router,
        None,
        None,
    )
    .await
}

async fn drive_with_options(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    interactive: bool,
    permissions: &mut PermissionPolicy,
    router: Option<&mut MacroPhaseRouter>,
    subagents: Option<Arc<SubagentManager>>,
    workflow: Option<&mut AutomatedPlanWorkflow>,
) -> Result<()> {
    let renderer = std::cell::RefCell::new(ui::Renderer::new(interactive));
    // The approval callback and the event callback both need the policy; they
    // never run inside one another.
    let permissions = std::cell::RefCell::new(permissions);
    let approval_mode = agent.approval;
    let mut interrupted = false;
    let result = {
        let mut emit = |event: AgentEvent| {
            if session::ends_grants(&event) {
                permissions.borrow_mut().clear_session_grants();
            }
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
        let subagents_for_poll = subagents.clone();
        let parent_session = agent.session.clone();
        let task = agent.run_with_options(
            store,
            &mut emit,
            &mut approve,
            RunOptions {
                router,
                subagents,
                workflow,
            },
        );
        tokio::pin!(task);
        let mut frames = tokio::time::interval(std::time::Duration::from_millis(16));
        frames.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                result = &mut task => break result,
                _ = frames.tick(), if interactive => {
                    renderer.borrow_mut().flush();
                    if let Some(manager) = &subagents_for_poll
                        && let Some(req) = manager.take_approval(Some(&parent_session))
                        && !req.is_cancelled()
                    {
                        renderer.borrow_mut().finish();
                        let allowed = prompt_subagent_approval(&req);
                        let _ = req.respond(allowed);
                    }
                }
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
    let assessment = builder_app::agent::completion::assess_in_detail(
        store,
        &agent.session,
        &agent.workspace,
        &agent.profile.pipeline,
    )?;
    let note = assessment.note();
    ensure!(
        !assessment.requires_attention(interactive),
        "Task {} ended with {:?}{}; review the result before treating it as complete",
        agent.session,
        assessment.outcome,
        note.as_deref()
            .map(|note| format!(": {note}"))
            .unwrap_or_default()
    );
    if let Some(note) = note {
        eprintln!("\n  {}", ui::theme::warning(&ui::safe(&note)));
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use builder_app::agent::ApprovalMode;
    use builder_app::agent::permissions::ApprovalChoice;
    use builder_tools::Action;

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
}
