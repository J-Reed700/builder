//! Worker-thread execution loops for spawned and follow-up subagents.

use super::{
    SubagentManager,
    approvals::ApprovalRequestMeta,
    endpoint::EndpointSlotPermit,
    format::{excerpt, format_activity},
    types::{ActiveWorkerGuard, WorkerEnd, WorkerMetrics},
};
use crate::agent::{
    Agent, AgentEvent, Approval, ApprovalMode, Repositories, SubagentActivity, ToolFilter,
    allowance::OutputAllowance,
    run::BudgetEnd,
    subagent::{
        Delegated, FinalizePolicy, INSPECTION_TOOLS, MAX_REPORT_BYTES, Progress, ToolAllowlist,
        WorktreeFinalizeInput, clip, conclude_child_run, final_answer, finalize_readonly_outcome,
        finalize_worktree_outcome,
    },
    worktree::IsolatedWorktree,
};
use anyhow::Result;
use builder_config::Profile;
use builder_core::domain::{
    execution::ToolOutcome,
    subagent::{SubagentIsolation, SubagentStatus},
};
use builder_provider::{DynProvider, Provider};
use builder_tools::Workspace;
use std::{any::Any, future::Future, pin::Pin, sync::Arc, time::Instant};
use tokio::sync::watch;

pub(super) struct SpawnWorkerContext<'a> {
    pub(super) session_id: &'a str,
    pub(super) call_id: &'a str,
    pub(super) parent_session: &'a str,
    pub(super) description: &'a str,
    pub(super) isolation: SubagentIsolation,
    pub(super) apply_patch: bool,
    pub(super) profile: &'a Profile,
    pub(super) workspace: &'a Workspace,
    pub(super) tools: ToolAllowlist,
    pub(super) approval_mode: ApprovalMode,
    pub(super) endpoint_key: &'a str,
    pub(super) slot_budget: usize,
    pub(super) cancel_rx: watch::Receiver<bool>,
}

pub(super) fn run_spawned_worker<S: Repositories>(
    manager: &Arc<SubagentManager>,
    child_store: &mut S,
    guard: &mut ActiveWorkerGuard,
    provider: Box<dyn DynProvider + Send + Sync>,
    mut ctx: SpawnWorkerContext<'_>,
) {
    let Some(rt) = build_worker_runtime("subagent", child_store, guard) else {
        return;
    };

    rt.block_on(async move {
        let Some(_slot) = acquire_endpoint_gate(
            manager,
            ctx.session_id,
            ctx.endpoint_key,
            ctx.slot_budget,
            &mut ctx.cancel_rx,
        )
        .await
        else {
            guard.stop(child_store, None);
            return;
        };
        let active_now = Instant::now();
        guard.active_started_at = Some(active_now);
        manager.update_entry(ctx.session_id, |entry| {
            entry.active_started_at = Some(active_now);
            entry.snapshot.status = SubagentStatus::Running;
            entry.snapshot.slot_in_use = None;
            entry.snapshot.slot_limit = None;
            entry.snapshot.queue_position = None;
            entry.snapshot.wait_elapsed_ms = entry.queued_at.elapsed().as_millis() as u64;
            entry.snapshot.activity = "starting".to_owned();
        });

        let Some((mut worktree, child_workspace)) =
            prepare_spawned_workspace(ctx.isolation, ctx.workspace, child_store, guard)
        else {
            return;
        };
        manager.update_entry(ctx.session_id, |entry| {
            entry.checkout = worktree.as_ref().map(IsolatedWorktree::workspace_root);
        });

        let child = Agent::new(
            Delegated::owned(
                provider,
                ctx.profile.model.clone(),
                ctx.profile.max_output_tokens,
                ctx.tools.clone(),
            ),
            ctx.profile.clone(),
            child_workspace,
            ctx.session_id.to_owned(),
            ctx.approval_mode,
            None,
        )
        .with_tool_filter(Some(ctx.tools.filter()));

        let context_window = tokio::select! {
            window = child.effective_context() => (!*ctx.cancel_rx.borrow()).then_some(window),
            () = wait_cancelled(&mut ctx.cancel_rx) => None,
        };
        let Some(context_window) = context_window else {
            if let Some(wt) = worktree.as_mut() {
                let _ = wt.cleanup();
            }
            guard.stop(child_store, None);
            return;
        };
        manager.update_entry(ctx.session_id, |entry| {
            entry.snapshot.context_window = Some(context_window);
        });

        let mut allowance = OutputAllowance::new(child.profile.max_output_tokens);
        let mut progress = Progress::new();
        let mut forward = make_progress_forwarder(manager, ctx.session_id, &mut progress);

        let mgr_approve = Arc::clone(manager);
        let call_id_app = ctx.call_id.to_owned();
        let sid_app = ctx.session_id.to_owned();
        let parent_app = ctx.parent_session.to_owned();
        let desc_app = ctx.description.to_owned();
        let cancel_app = ctx.cancel_rx.clone();
        let mut approve = |approval: &Approval<'_>| {
            mgr_approve.request_approval(
                ApprovalRequestMeta {
                    call_id: &call_id_app,
                    session_id: &sid_app,
                    parent_id: &parent_app,
                    subagent_description: &desc_app,
                },
                approval,
                &cancel_app,
            )
        };

        let run_outcome = run_child_cancellable(
            &child,
            child_store,
            &mut forward,
            &mut approve,
            &mut allowance,
            ctx.cancel_rx.clone(),
        )
        .await;

        let outcome = match run_outcome {
            Some(outcome) if !*ctx.cancel_rx.borrow() => outcome,
            _ => {
                if let Some(wt) = worktree.as_mut() {
                    let _ = wt.cleanup();
                }
                drop(forward);
                guard.stop(child_store, Some(metrics_of(&progress, context_window)));
                return;
            }
        };

        manager.update_entry(ctx.session_id, |entry| {
            entry.snapshot.reporting = true;
            entry.snapshot.activity = "writing report".to_owned();
        });

        // A failed read of the committed answer is no answer: the child is
        // asked for its report instead.
        let ended = outcome
            .map(|()| final_answer(&child_store.messages(ctx.session_id).unwrap_or_default()));
        let written = {
            let mut cancel_watch = ctx.cancel_rx.clone();
            tokio::select! {
                res = conclude_child_run(&child, child_store, ended, &mut forward, &mut allowance) => Some(res),
                () = wait_cancelled(&mut cancel_watch) => None,
            }
        };
        drop(forward);

        let metrics = metrics_of(&progress, context_window);
        let Some(written) = written.filter(|_| !*ctx.cancel_rx.borrow()) else {
            if let Some(wt) = worktree.as_mut() {
                let _ = wt.cleanup();
            }
            guard.stop(child_store, Some(metrics));
            return;
        };
        finish_spawned_run(
            child_store,
            guard,
            &ctx,
            worktree.as_mut(),
            written,
            metrics,
        )
        .await;
    });
}

fn prepare_spawned_workspace<S: Repositories>(
    isolation: SubagentIsolation,
    parent_workspace: &Workspace,
    child_store: &mut S,
    guard: &mut ActiveWorkerGuard,
) -> Option<(Option<IsolatedWorktree>, Workspace)> {
    let mut worktree = match isolation {
        SubagentIsolation::ReadOnly => None,
        SubagentIsolation::Worktree => match IsolatedWorktree::create(parent_workspace.root()) {
            Ok(wt) => Some(wt),
            Err(err) => {
                guard.fail(child_store, &format!("{err:#}"));
                return None;
            }
        },
    };
    let child_root = match &worktree {
        Some(wt) => wt.workspace_root(),
        None => parent_workspace.root().to_path_buf(),
    };
    match parent_workspace.child_at(&child_root) {
        Ok(ws) => Some((worktree, ws)),
        Err(err) => {
            if let Some(wt) = worktree.as_mut() {
                let _ = wt.cleanup();
            }
            guard.fail(child_store, &format!("{err:#}"));
            None
        }
    }
}

async fn finish_spawned_run<S: Repositories>(
    child_store: &mut S,
    guard: &mut ActiveWorkerGuard,
    ctx: &SpawnWorkerContext<'_>,
    worktree: Option<&mut IsolatedWorktree>,
    written: Result<String>,
    metrics: WorkerMetrics,
) {
    if *ctx.cancel_rx.borrow() {
        if let Some(wt) = worktree {
            let _ = wt.cleanup();
        }
        guard.stop(child_store, Some(metrics));
        return;
    }
    let calls = metrics.actions;
    let finalized = match worktree {
        None => finalize_readonly_outcome(
            FinalizePolicy::Lenient,
            ctx.description,
            ctx.session_id,
            calls,
            written,
            || child_store.history_messages(ctx.session_id),
        ),
        Some(wt) => {
            finalize_worktree_outcome(
                WorktreeFinalizeInput {
                    policy: FinalizePolicy::Lenient,
                    description: ctx.description,
                    session: ctx.session_id,
                    parent_session: ctx.parent_session,
                    calls,
                    apply_patch: ctx.apply_patch,
                    parent_workspace: ctx.workspace,
                },
                child_store,
                wt,
                written,
            )
            .await
        }
    };
    // Under FinalizePolicy::Lenient, post-run reads do not fail the run; this
    // only keeps an unforeseen error from losing the completion.
    let (status, report_text, tool_outcome, summary, error_text) = match finalized {
        Ok(done) => (
            done.status,
            done.report,
            done.outcome,
            done.summary_source.as_deref().map(excerpt),
            done.error,
        ),
        Err(err) => {
            let msg = format!("{err:#}");
            (
                SubagentStatus::Failed,
                format!("ERROR: {msg}"),
                ToolOutcome::Failed,
                None,
                Some(msg),
            )
        }
    };

    let _ = ctx
        .workspace
        .run_lifecycle_hook(
            builder_tools::HookEvent::SubagentStop,
            Some(ctx.description),
            serde_json::json!({
                "session_id": ctx.session_id,
                "parent_session_id": ctx.parent_session,
                "description": ctx.description,
                "status": status.as_str(),
                "actions": metrics.actions,
            }),
        )
        .await;

    guard.finish(
        child_store,
        WorkerEnd {
            status,
            metrics: Some(metrics),
            summary: summary.as_deref(),
            error: error_text.as_deref(),
            report: report_text,
            tool_outcome,
        },
    );
}

pub(super) struct FollowupWorkerContext<'a> {
    pub(super) child_session: &'a str,
    pub(super) description: &'a str,
    pub(super) child_profile: &'a Profile,
    pub(super) workspace: &'a Workspace,
    pub(super) tool_filter: Option<ToolFilter>,
    pub(super) provider: Box<dyn DynProvider + Send + Sync>,
    pub(super) endpoint_key: &'a str,
    pub(super) cancel_rx: watch::Receiver<bool>,
}

pub(super) fn run_followup_worker<S: Repositories>(
    manager: &Arc<SubagentManager>,
    child_store: &mut S,
    guard: &mut ActiveWorkerGuard,
    mut ctx: FollowupWorkerContext<'_>,
) {
    let Some(rt) = build_worker_runtime("follow-up", child_store, guard) else {
        return;
    };

    rt.block_on(async move {
        let capacity = ctx.provider.parallel_capacity_boxed().await;
        let Some(_slot) = acquire_endpoint_gate(
            manager,
            ctx.child_session,
            ctx.endpoint_key,
            SubagentManager::background_slot_budget(ctx.child_profile, capacity),
            &mut ctx.cancel_rx,
        )
        .await
        else {
            guard.stop(child_store, None);
            return;
        };
        let active_now = Instant::now();
        guard.active_started_at = Some(active_now);
        manager.update_entry(ctx.child_session, |entry| {
            entry.active_started_at = Some(active_now);
            entry.snapshot.status = SubagentStatus::Running;
            entry.snapshot.slot_in_use = None;
            entry.snapshot.slot_limit = None;
            entry.snapshot.queue_position = None;
            entry.snapshot.wait_elapsed_ms = entry.queued_at.elapsed().as_millis() as u64;
            entry.snapshot.activity = "answering follow-up".to_owned();
        });

        let child_ws = match ctx.workspace.child_at(ctx.workspace.root()) {
            Ok(ws) => ws,
            Err(err) => {
                guard.fail(child_store, &format!("{err:#}"));
                return;
            }
        };

        let tools = ToolAllowlist::Static(&INSPECTION_TOOLS[..]).narrowed(ctx.tool_filter.as_ref());
        let filter = tools.filter();
        let child = Agent::new(
            Delegated::owned(
                ctx.provider,
                ctx.child_profile.model.clone(),
                ctx.child_profile.max_output_tokens,
                tools,
            ),
            ctx.child_profile.clone(),
            child_ws,
            ctx.child_session.to_owned(),
            ApprovalMode::ReadOnly,
            None,
        )
        .with_tool_filter(Some(filter));
        let context_window = tokio::select! {
            window = child.effective_context() => (!*ctx.cancel_rx.borrow()).then_some(window),
            () = wait_cancelled(&mut ctx.cancel_rx) => None,
        };
        let Some(context_window) = context_window else {
            guard.stop(child_store, None);
            return;
        };
        manager.update_entry(ctx.child_session, |entry| {
            entry.snapshot.context_window = Some(context_window);
        });
        let mut allowance = OutputAllowance::new(child.profile.max_output_tokens);
        let mut progress = Progress::new();
        let mut forward = make_progress_forwarder(manager, ctx.child_session, &mut progress);
        let mut nobody = |_: &Approval<'_>| false;

        let outcome = run_child_cancellable(
            &child,
            child_store,
            &mut forward,
            &mut nobody,
            &mut allowance,
            ctx.cancel_rx.clone(),
        )
        .await;

        let (status, summary, error, report) = match outcome {
            None => (
                SubagentStatus::Stopped,
                None,
                Some("Stopped by user".to_owned()),
                format!("Subagent stopped by user · {}", ctx.description),
            ),
            Some(_) if *ctx.cancel_rx.borrow() => (
                SubagentStatus::Stopped,
                None,
                Some("Stopped by user".to_owned()),
                format!("Subagent stopped by user · {}", ctx.description),
            ),
            Some(Ok(())) => {
                let answer = match final_answer(
                    &child_store.messages(ctx.child_session).unwrap_or_default(),
                ) {
                    Some(text) => (!*ctx.cancel_rx.borrow()).then_some(Ok(text)),
                    None => {
                        let mut cancel_watch = ctx.cancel_rx.clone();
                        tokio::select! {
                            res = child.report(child_store, &mut forward, &mut allowance) => {
                                (!*ctx.cancel_rx.borrow()).then_some(res)
                            }
                            () = wait_cancelled(&mut cancel_watch) => None,
                        }
                    }
                };
                match answer {
                    None => (
                        SubagentStatus::Stopped,
                        None,
                        Some("Stopped by user".to_owned()),
                        format!("Subagent stopped by user · {}", ctx.description),
                    ),
                    Some(Ok(answer)) => (
                        SubagentStatus::Completed,
                        Some(excerpt(&answer)),
                        None,
                        format!(
                            "Subagent follow-up · {} · session {}\n\n{}",
                            ctx.description,
                            crate::short_id(ctx.child_session),
                            clip(answer.trim(), MAX_REPORT_BYTES)
                        ),
                    ),
                    Some(Err(err)) => followup_failure(err),
                }
            }
            Some(Err(err)) => followup_failure(err),
        };
        drop(forward);

        let _ = ctx
            .workspace
            .run_lifecycle_hook(
                builder_tools::HookEvent::SubagentStop,
                Some(ctx.description),
                serde_json::json!({
                    "session_id": ctx.child_session,
                    "parent_session_id": guard.parent_id,
                    "description": ctx.description,
                    "status": status.as_str(),
                    "actions": progress.actions,
                }),
            )
            .await;

        guard.finish(
            child_store,
            WorkerEnd {
                status,
                metrics: Some(metrics_of(&progress, context_window)),
                summary: summary.as_deref(),
                error: error.as_deref(),
                report,
                tool_outcome: if status == SubagentStatus::Completed {
                    ToolOutcome::Succeeded
                } else {
                    ToolOutcome::Failed
                },
            },
        );
    });
}

fn followup_failure(
    err: anyhow::Error,
) -> (SubagentStatus, Option<String>, Option<String>, String) {
    let msg = format!("{err:#}");
    (
        SubagentStatus::Failed,
        None,
        Some(msg.clone()),
        format!("ERROR: Subagent follow-up failed: {msg}"),
    )
}

fn build_worker_runtime<S: Repositories>(
    label: &str,
    child_store: &mut S,
    guard: &mut ActiveWorkerGuard,
) -> Option<tokio::runtime::Runtime> {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => Some(rt),
        Err(err) => {
            guard.fail(
                child_store,
                &format!("Failed to start {label} runtime: {err:#}"),
            );
            None
        }
    }
}

async fn acquire_endpoint_gate(
    manager: &SubagentManager,
    session_id: &str,
    endpoint_key: &str,
    slot_budget: usize,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Option<EndpointSlotPermit> {
    let slot = manager
        .endpoints
        .acquire_slot(endpoint_key, slot_budget, cancel_rx, |info| {
            manager.update_entry(session_id, |entry| {
                entry.snapshot.status = SubagentStatus::WaitingForSlot;
                entry.snapshot.slot_in_use = Some(info.in_use);
                entry.snapshot.slot_limit = Some(info.limit);
                entry.snapshot.queue_position = Some(info.queue_position);
                entry.snapshot.wait_elapsed_ms = entry.queued_at.elapsed().as_millis() as u64;
                entry.snapshot.activity = format_activity(&SubagentActivity::WaitingForSlot {
                    in_use: info.in_use,
                    limit: info.limit,
                    queue_position: info.queue_position,
                });
            });
        })
        .await?;
    if !manager
        .endpoints
        .wait_for_inflight_switch(endpoint_key, cancel_rx)
        .await
    {
        return None;
    }
    Some(slot)
}

fn make_progress_forwarder<'a>(
    manager: &Arc<SubagentManager>,
    session_id: &str,
    progress: &'a mut Progress,
) -> impl FnMut(AgentEvent) + 'a {
    let mgr_ref = Arc::clone(manager);
    let sid_ref = session_id.to_owned();
    move |event: AgentEvent| {
        let prev_tokens = progress.total_tokens;
        let prev_ctx = progress.context_used;
        if let Some(activity) = progress.observe(event, Instant::now()) {
            let act_text = format_activity(&activity);
            let actions = progress.actions;
            let rounds = progress.rounds;
            let ctx_used = progress.context_used;
            let tokens = progress.total_tokens;
            mgr_ref.update_entry(&sid_ref, |entry| {
                entry.snapshot.actions = actions;
                entry.snapshot.round = rounds;
                entry.snapshot.context_used = ctx_used;
                entry.snapshot.total_tokens = tokens;
                entry.snapshot.activity = act_text;
            });
        } else if progress.total_tokens != prev_tokens || progress.context_used != prev_ctx {
            let ctx_used = progress.context_used;
            let tokens = progress.total_tokens;
            mgr_ref.update_entry(&sid_ref, |entry| {
                entry.snapshot.context_used = ctx_used;
                entry.snapshot.total_tokens = tokens;
            });
        }
    }
}

async fn run_child_cancellable<P: Provider, S: Repositories>(
    child: &Agent<P>,
    child_store: &mut S,
    forward: &mut dyn FnMut(AgentEvent),
    approve: &mut dyn FnMut(&Approval<'_>) -> bool,
    allowance: &mut OutputAllowance,
    mut cancel_watch: watch::Receiver<bool>,
) -> Option<Result<()>> {
    let run_fut: Pin<Box<dyn Future<Output = Result<()>> + '_>> =
        Box::pin(child.run_until(child_store, forward, approve, BudgetEnd::Report, allowance));
    tokio::select! {
        res = run_fut => Some(res),
        _ = wait_cancelled(&mut cancel_watch) => None,
    }
}

fn metrics_of(progress: &Progress, context_window: usize) -> WorkerMetrics {
    WorkerMetrics {
        actions: progress.actions,
        context_used: progress.context_used,
        context_window,
        total_tokens: progress.total_tokens,
    }
}

pub(super) fn panic_message(payload: &Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_owned()
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}
