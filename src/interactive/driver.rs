use super::{
    maintenance::{MemoryTask, reap_memory_task, start_memory_task, stop_memory_task},
    permissions::PermissionPolicy,
    session_commands::SessionState,
};
use anyhow::{Result, ensure};
use builder::{
    agent::{Agent, MacroPhaseRouter, RunOptions, pending},
    ui,
};
use builder_core::{config::PermissionsConfig, store::Store};
use builder_provider::Endpoint;

pub(super) async fn drive_foreground(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    interactive: bool,
    state: &mut SessionState,
    memory_task: &mut Option<MemoryTask>,
) -> Result<()> {
    stop_memory_task(memory_task).await;
    let plan_mode = state.plan_mode;
    let result = drive_with_options(
        agent,
        store,
        interactive,
        &mut state.permissions,
        plan_mode,
        Some(&mut state.router),
    )
    .await;
    state.sync_after_run(agent, store);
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
    drive_with_options(agent, store, interactive, &mut permissions, false, router).await
}

async fn drive_with_options(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    interactive: bool,
    permissions: &mut PermissionPolicy,
    plan_mode: bool,
    router: Option<&mut MacroPhaseRouter>,
) -> Result<()> {
    let renderer = std::cell::RefCell::new(ui::Renderer::new(interactive));
    let approval_mode = agent.approval;
    let mut interrupted = false;
    let result = {
        let mut emit = |event| renderer.borrow_mut().event(event);
        let mut approve = |action: &builder_tools::Action| {
            permissions.authorize_interactive(approval_mode, action)
        };
        let task = agent.run_with_options(
            store,
            &mut emit,
            &mut approve,
            RunOptions { plan_mode, router },
        );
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
