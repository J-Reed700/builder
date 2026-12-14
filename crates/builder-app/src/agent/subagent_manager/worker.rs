//! Worker-thread execution loops for spawned and follow-up subagents.

use super::{
    SubagentManager,
    approvals::ApprovalRequestMeta,
    format::{excerpt, format_activity},
    types::{ActiveWorkerGuard, FinalizePayload, WorkerMetrics},
};
use crate::agent::{
    Agent, AgentEvent, Approval, ApprovalMode, Repositories,
    allowance::OutputAllowance,
    run::BudgetEnd,
    subagent::{
        INSPECTION_TOOLS, MAX_REPORT_BYTES, MAX_WORKTREE_REPORT_BYTES, Progress, WorktreeReport,
        apply_worktree_changes, clip, describe_apply, evidence, final_answer,
    },
    worktree::{ApplyOutcome, IsolatedWorktree},
};
use anyhow::{Context, Result};
use builder_config::{Profile, SessionRuntimeConfig};
use builder_core::domain::{
    execution::ToolOutcome,
    protocol::Message,
    subagent::{SubagentIsolation, SubagentStatus},
};
use builder_provider::{DynProvider, Event, Provider};
use builder_tools::Workspace;
use serde_json::Value;
use std::{any::Any, future::Future, pin::Pin, sync::Arc, time::Instant};
use tokio::sync::watch;

/// Owned, `'static` counterpart to `Delegated<'a>` for subagents running on
/// their own background thread.
struct OwnedDelegated {
    model: Box<dyn DynProvider + Send + Sync>,
    child_model: String,
    max_output_tokens: usize,
    allowed_tools: &'static [&'static str],
}

impl OwnedDelegated {
    fn filter_tools(&self, tools: &[Value]) -> Vec<Value> {
        tools
            .iter()
            .filter(|tool| {
                tool["function"]["name"]
                    .as_str()
                    .is_some_and(|name| self.allowed_tools.contains(&name))
            })
            .cloned()
            .collect()
    }
}

impl Provider for OwnedDelegated {
    async fn context_capacity(&self) -> Option<usize> {
        self.model
            .context_capacity_for_boxed(&self.child_model)
            .await
    }

    fn complete_with_runtime(
        &self,
        runtime: &SessionRuntimeConfig,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> impl Future<Output = Result<Message>> {
        let tools = self.filter_tools(tools);
        async move {
            self.model
                .complete_with_runtime_boxed(runtime, messages, &tools, max_output_tokens, emit)
                .await
        }
    }

    fn complete_with_budget(
        &self,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> impl Future<Output = Result<Message>> {
        let tools = self.filter_tools(tools);
        async move {
            self.model
                .complete_boxed(messages, &tools, max_output_tokens, emit)
                .await
        }
    }

    async fn complete_json(
        &self,
        messages: &[Message],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        self.model
            .complete_json_boxed(messages, max_output_tokens, emit)
            .await
    }

    fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
        emit: &mut dyn FnMut(Event),
    ) -> impl Future<Output = Result<Message>> {
        self.complete_with_budget(messages, tools, self.max_output_tokens, emit)
    }
}

pub(super) struct SpawnWorkerContext<'a> {
    pub(super) session_id: &'a str,
    pub(super) call_id: &'a str,
    pub(super) parent_session: &'a str,
    pub(super) description: &'a str,
    pub(super) isolation: SubagentIsolation,
    pub(super) apply_patch: bool,
    pub(super) profile: &'a Profile,
    pub(super) workspace: &'a Workspace,
    pub(super) tools: &'static [&'static str],
    pub(super) approval_mode: ApprovalMode,
    pub(super) endpoint_key: &'a str,
    pub(super) slot_budget: usize,
    pub(super) started_at: Instant,
    pub(super) cancel_rx: watch::Receiver<bool>,
    pub(super) detach_rx: &'a watch::Receiver<bool>,
}

pub(super) fn run_spawned_worker<S: Repositories>(
    manager: &Arc<SubagentManager>,
    child_store: &mut S,
    guard: &mut ActiveWorkerGuard,
    provider: Box<dyn DynProvider + Send + Sync>,
    mut ctx: SpawnWorkerContext<'_>,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let msg = format!("Failed to start subagent runtime: {err:#}");
            let fg_tx = guard.take_fg_tx();
            guard.disarm();
            manager.finalize_entry(
                child_store,
                FinalizePayload {
                    session_id: ctx.session_id,
                    call_id: ctx.call_id,
                    parent_id: ctx.parent_session,
                    description: ctx.description,
                    model: &ctx.profile.model,
                    isolation: ctx.isolation,
                    status: SubagentStatus::Failed,
                    actions: 0,
                    context_used: 0,
                    context_window: Some(ctx.profile.context_tokens),
                    total_tokens: 0,
                    elapsed: ctx.started_at.elapsed(),
                    summary: None,
                    error: Some(&msg),
                    report: format!("ERROR: {msg}"),
                    tool_outcome: ToolOutcome::Failed,
                },
                fg_tx,
                ctx.detach_rx,
            );
            return;
        }
    };

    rt.block_on(async move {
        let Some(_slot) = manager
            .endpoints
            .acquire_slot(ctx.endpoint_key, ctx.slot_budget, &mut ctx.cancel_rx)
            .await
        else {
            finalize_stopped(
                manager,
                child_store,
                guard,
                &ctx,
                WorkerMetrics {
                    actions: 0,
                    context_used: 0,
                    context_window: ctx.profile.context_tokens,
                    total_tokens: 0,
                },
            );
            return;
        };
        if !manager
            .endpoints
            .wait_for_inflight_switch(ctx.endpoint_key, &mut ctx.cancel_rx)
            .await
        {
            finalize_stopped(
                manager,
                child_store,
                guard,
                &ctx,
                WorkerMetrics {
                    actions: 0,
                    context_used: 0,
                    context_window: ctx.profile.context_tokens,
                    total_tokens: 0,
                },
            );
            return;
        }

        let mut worktree = match ctx.isolation {
            SubagentIsolation::ReadOnly => None,
            SubagentIsolation::Worktree => match IsolatedWorktree::create(ctx.workspace.root()) {
                Ok(wt) => Some(wt),
                Err(err) => {
                    let msg = format!("{err:#}");
                    let fg_tx = guard.take_fg_tx();
                    guard.disarm();
                    manager.finalize_entry(
                        child_store,
                        FinalizePayload {
                            session_id: ctx.session_id,
                            call_id: ctx.call_id,
                            parent_id: ctx.parent_session,
                            description: ctx.description,
                            model: &ctx.profile.model,
                            isolation: ctx.isolation,
                            status: SubagentStatus::Failed,
                            actions: 0,
                            context_used: 0,
                            context_window: Some(ctx.profile.context_tokens),
                            total_tokens: 0,
                            elapsed: ctx.started_at.elapsed(),
                            summary: None,
                            error: Some(&msg),
                            report: format!("ERROR: {msg}"),
                            tool_outcome: ToolOutcome::Failed,
                        },
                        fg_tx,
                        ctx.detach_rx,
                    );
                    return;
                }
            },
        };

        let child_workspace = match &worktree {
            Some(wt) => ctx.workspace.child_at(&wt.workspace_root()),
            None => ctx.workspace.child_at(ctx.workspace.root()),
        };
        let child_workspace = match child_workspace {
            Ok(ws) => ws,
            Err(err) => {
                if let Some(wt) = worktree.as_mut() {
                    let _ = wt.cleanup();
                }
                let msg = format!("{err:#}");
                let fg_tx = guard.take_fg_tx();
                guard.disarm();
                manager.finalize_entry(
                    child_store,
                    FinalizePayload {
                        session_id: ctx.session_id,
                        call_id: ctx.call_id,
                        parent_id: ctx.parent_session,
                        description: ctx.description,
                        model: &ctx.profile.model,
                        isolation: ctx.isolation,
                        status: SubagentStatus::Failed,
                        actions: 0,
                        context_used: 0,
                        context_window: Some(ctx.profile.context_tokens),
                        total_tokens: 0,
                        elapsed: ctx.started_at.elapsed(),
                        summary: None,
                        error: Some(&msg),
                        report: format!("ERROR: {msg}"),
                        tool_outcome: ToolOutcome::Failed,
                    },
                    fg_tx,
                    ctx.detach_rx,
                );
                return;
            }
        };

        let child = Agent::new(
            OwnedDelegated {
                model: provider,
                child_model: ctx.profile.model.clone(),
                max_output_tokens: ctx.profile.max_output_tokens,
                allowed_tools: ctx.tools,
            },
            ctx.profile.clone(),
            child_workspace,
            ctx.session_id.to_owned(),
            ctx.approval_mode,
            None,
        );

        let context_window = child.effective_context().await;
        manager.update_entry(ctx.session_id, |entry| {
            entry.snapshot.context_window = Some(context_window);
        });

        let mut allowance = OutputAllowance::new(child.profile.max_output_tokens);
        let mut progress = Progress::new();
        let mgr_ref = Arc::clone(manager);
        let sid_ref = ctx.session_id.to_owned();
        let mut forward = |event: AgentEvent| {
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
            }
        };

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

        let mut cancel_watch = ctx.cancel_rx.clone();
        let run_outcome = {
            let run_fut: Pin<Box<dyn Future<Output = Result<()>> + '_>> = Box::pin(
                child.run_until(
                    child_store,
                    &mut forward,
                    &mut approve,
                    BudgetEnd::Report,
                    &mut allowance,
                ),
            );
            tokio::select! {
                res = run_fut => Some(res),
                _ = wait_cancelled(&mut cancel_watch) => None,
            }
        };

        let was_stopped = run_outcome.is_none() || *ctx.cancel_rx.borrow();
        if was_stopped {
            if let Some(wt) = worktree.as_mut() {
                let _ = wt.cleanup();
            }
            finalize_stopped(
                manager,
                child_store,
                guard,
                &ctx,
                WorkerMetrics {
                    actions: progress.actions,
                    context_used: progress.context_used,
                    context_window,
                    total_tokens: progress.total_tokens,
                },
            );
            return;
        }

        manager.update_entry(ctx.session_id, |entry| {
            entry.snapshot.reporting = true;
            entry.snapshot.activity = "writing report".to_owned();
        });

        let written = match run_outcome.unwrap() {
            Ok(()) => match final_answer(&child_store.messages(ctx.session_id).unwrap_or_default())
            {
                Some(answer) => Ok(answer),
                None => child.report(child_store, &mut forward, &mut allowance).await,
            },
            Err(stopped) => child
                .report(child_store, &mut forward, &mut allowance)
                .await
                .with_context(|| format!("its run had stopped: {stopped:#}")),
        };

        let calls = progress.actions;
        let ctx_used = progress.context_used;
        let total_tokens = progress.total_tokens;

        let (status, report_text, tool_outcome, summary, error_text) = match worktree.as_mut() {
            None => match written {
                Ok(report) => {
                    let trimmed = report.trim();
                    let full = format!(
                        "Subagent report · {} · {calls} tool calls · session {}\n\n{}",
                        ctx.description,
                        &ctx.session_id[..8.min(ctx.session_id.len())],
                        clip(trimmed, MAX_REPORT_BYTES)
                    );
                    (
                        SubagentStatus::Completed,
                        full,
                        ToolOutcome::Succeeded,
                        Some(excerpt(trimmed)),
                        None,
                    )
                }
                Err(err) if calls > 0 => {
                    let history = child_store
                        .history_messages(ctx.session_id)
                        .unwrap_or_default();
                    let body = clip(
                        &evidence(
                            ctx.description,
                            ctx.session_id,
                            calls,
                            &format!("{err:#}"),
                            &history,
                        ),
                        MAX_REPORT_BYTES,
                    );
                    (
                        SubagentStatus::Failed,
                        body,
                        ToolOutcome::Failed,
                        None,
                        Some(format!("{err:#}")),
                    )
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    (
                        SubagentStatus::Failed,
                        format!("ERROR: Subagent stopped before reporting: {msg}"),
                        ToolOutcome::Failed,
                        None,
                        Some(msg),
                    )
                }
            },
            Some(wt) => {
                let changed_files = wt.changed_files().unwrap_or_default();
                let raw_diff = wt.diff().unwrap_or_default();
                let redacted_diff = builder_tools::security::redact::redact_secrets(&raw_diff);
                let finished = written.is_ok();
                let (prefix, summary_body, err_msg) = match written {
                    Ok(report) => ("Subagent report", clip(report.trim(), MAX_REPORT_BYTES), None),
                    Err(err) if calls > 0 || !changed_files.is_empty() => {
                        let history = child_store
                            .history_messages(ctx.session_id)
                            .unwrap_or_default();
                        (
                            builder_tools::SUBAGENT_EVIDENCE,
                            evidence(
                                ctx.description,
                                ctx.session_id,
                                calls,
                                &format!("{err:#}"),
                                &history,
                            ),
                            Some(format!("{err:#}")),
                        )
                    }
                    Err(err) => {
                        let _ = wt.cleanup();
                        let msg = format!("{err:#}");
                        let fg_tx = guard.take_fg_tx();
                        guard.disarm();
                        manager.finalize_entry(
                            child_store,
                            FinalizePayload {
                                session_id: ctx.session_id,
                                call_id: ctx.call_id,
                                parent_id: ctx.parent_session,
                                description: ctx.description,
                                model: &ctx.profile.model,
                                isolation: ctx.isolation,
                                status: SubagentStatus::Failed,
                                actions: calls,
                                context_used: ctx_used,
                                context_window: Some(context_window),
                                total_tokens,
                                elapsed: ctx.started_at.elapsed(),
                                summary: None,
                                error: Some(&msg),
                                report: format!("ERROR: Worktree subagent stopped before reporting: {msg}"),
                                tool_outcome: ToolOutcome::Failed,
                            },
                            fg_tx,
                            ctx.detach_rx,
                        );
                        return;
                    }
                };
                let apply = if !ctx.apply_patch || changed_files.is_empty() {
                    ApplyOutcome::default()
                } else if finished {
                    apply_worktree_changes(ctx.workspace, ctx.parent_session, child_store, wt).await
                } else {
                    ApplyOutcome {
                        error: Some(anyhow::anyhow!(
                            "the subagent stopped before reporting, so its unfinished changes were not applied"
                        )),
                        ..ApplyOutcome::default()
                    }
                };
                let mut warnings = apply.warnings.clone();
                if let Err(error) = wt.cleanup() {
                    warnings.push(format!(
                        "Worktree cleanup failed ({error:#}); remove {} manually.",
                        wt.path().display()
                    ));
                }
                let outcome = match (&apply.error, apply.applied.is_empty()) {
                    (_, false) => ToolOutcome::Changed,
                    (Some(_), true) => ToolOutcome::Failed,
                    (None, true) => ToolOutcome::Succeeded,
                };
                let report = WorktreeReport {
                    header_prefix: prefix,
                    description: ctx.description,
                    calls,
                    session: ctx.session_id,
                    summary: &summary_body,
                    changed_files: &changed_files,
                    diff: &redacted_diff,
                    apply: describe_apply(ctx.apply_patch, &changed_files, &apply),
                    warnings: &warnings,
                };
                let rendered = clip(&report.render(), MAX_WORKTREE_REPORT_BYTES);
                let st = if finished && apply.error.is_none() {
                    SubagentStatus::Completed
                } else {
                    SubagentStatus::Failed
                };
                let err_out = err_msg.or_else(|| apply.error.as_ref().map(|e| format!("{e:#}")));
                (st, rendered, outcome, Some(excerpt(&summary_body)), err_out)
            }
        };

        let fg_tx = guard.take_fg_tx();
        guard.disarm();
        manager.finalize_entry(
            child_store,
            FinalizePayload {
                session_id: ctx.session_id,
                call_id: ctx.call_id,
                parent_id: ctx.parent_session,
                description: ctx.description,
                model: &ctx.profile.model,
                isolation: ctx.isolation,
                status,
                actions: calls,
                context_used: ctx_used,
                context_window: Some(context_window),
                total_tokens,
                elapsed: ctx.started_at.elapsed(),
                summary: summary.as_deref(),
                error: error_text.as_deref(),
                report: report_text,
                tool_outcome,
            },
            fg_tx,
            ctx.detach_rx,
        );
    });
}

fn finalize_stopped<S: Repositories>(
    manager: &SubagentManager,
    child_store: &mut S,
    guard: &mut ActiveWorkerGuard,
    ctx: &SpawnWorkerContext<'_>,
    metrics: WorkerMetrics,
) {
    let msg = "Stopped by user";
    let fg_tx = guard.take_fg_tx();
    guard.disarm();
    manager.finalize_entry(
        child_store,
        FinalizePayload {
            session_id: ctx.session_id,
            call_id: ctx.call_id,
            parent_id: ctx.parent_session,
            description: ctx.description,
            model: &ctx.profile.model,
            isolation: ctx.isolation,
            status: SubagentStatus::Stopped,
            actions: metrics.actions,
            context_used: metrics.context_used,
            context_window: Some(metrics.context_window),
            total_tokens: metrics.total_tokens,
            elapsed: ctx.started_at.elapsed(),
            summary: None,
            error: Some(msg),
            report: format!("Subagent stopped by user · {}", ctx.description),
            tool_outcome: ToolOutcome::Failed,
        },
        fg_tx,
        ctx.detach_rx,
    );
}

pub(super) struct FollowupWorkerContext<'a> {
    pub(super) child_session: &'a str,
    pub(super) call_id: &'a str,
    pub(super) parent_session: &'a str,
    pub(super) description: &'a str,
    pub(super) child_profile: &'a Profile,
    pub(super) workspace: &'a Workspace,
    pub(super) provider: Box<dyn DynProvider + Send + Sync>,
    pub(super) endpoint_key: &'a str,
    pub(super) slot_budget: usize,
    pub(super) started_at: Instant,
    pub(super) cancel_rx: watch::Receiver<bool>,
    pub(super) detach_rx: &'a watch::Receiver<bool>,
}

pub(super) fn run_followup_worker<S: Repositories>(
    manager: &Arc<SubagentManager>,
    child_store: &mut S,
    guard: &mut ActiveWorkerGuard,
    mut ctx: FollowupWorkerContext<'_>,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let msg = format!("Failed to start follow-up runtime: {err:#}");
            guard.disarm();
            manager.finalize_entry(
                child_store,
                FinalizePayload {
                    session_id: ctx.child_session,
                    call_id: ctx.call_id,
                    parent_id: ctx.parent_session,
                    description: ctx.description,
                    model: &ctx.child_profile.model,
                    isolation: SubagentIsolation::ReadOnly,
                    status: SubagentStatus::Failed,
                    actions: 0,
                    context_used: 0,
                    context_window: Some(ctx.child_profile.context_tokens),
                    total_tokens: 0,
                    elapsed: ctx.started_at.elapsed(),
                    summary: None,
                    error: Some(&msg),
                    report: format!("ERROR: {msg}"),
                    tool_outcome: ToolOutcome::Failed,
                },
                None,
                ctx.detach_rx,
            );
            return;
        }
    };

    rt.block_on(async move {
        let Some(_slot) = manager
            .endpoints
            .acquire_slot(ctx.endpoint_key, ctx.slot_budget, &mut ctx.cancel_rx)
            .await
        else {
            guard.disarm();
            manager.finalize_entry(
                child_store,
                FinalizePayload {
                    session_id: ctx.child_session,
                    call_id: ctx.call_id,
                    parent_id: ctx.parent_session,
                    description: ctx.description,
                    model: &ctx.child_profile.model,
                    isolation: SubagentIsolation::ReadOnly,
                    status: SubagentStatus::Stopped,
                    actions: 0,
                    context_used: 0,
                    context_window: Some(ctx.child_profile.context_tokens),
                    total_tokens: 0,
                    elapsed: ctx.started_at.elapsed(),
                    summary: None,
                    error: Some("Stopped by user"),
                    report: format!("Subagent stopped by user · {}", ctx.description),
                    tool_outcome: ToolOutcome::Failed,
                },
                None,
                ctx.detach_rx,
            );
            return;
        };
        if !manager
            .endpoints
            .wait_for_inflight_switch(ctx.endpoint_key, &mut ctx.cancel_rx)
            .await
        {
            guard.disarm();
            manager.finalize_entry(
                child_store,
                FinalizePayload {
                    session_id: ctx.child_session,
                    call_id: ctx.call_id,
                    parent_id: ctx.parent_session,
                    description: ctx.description,
                    model: &ctx.child_profile.model,
                    isolation: SubagentIsolation::ReadOnly,
                    status: SubagentStatus::Stopped,
                    actions: 0,
                    context_used: 0,
                    context_window: Some(ctx.child_profile.context_tokens),
                    total_tokens: 0,
                    elapsed: ctx.started_at.elapsed(),
                    summary: None,
                    error: Some("Stopped by user"),
                    report: format!("Subagent stopped by user · {}", ctx.description),
                    tool_outcome: ToolOutcome::Failed,
                },
                None,
                ctx.detach_rx,
            );
            return;
        }

        let child_ws = match ctx.workspace.child_at(ctx.workspace.root()) {
            Ok(ws) => ws,
            Err(err) => {
                let msg = format!("{err:#}");
                guard.disarm();
                manager.finalize_entry(
                    child_store,
                    FinalizePayload {
                        session_id: ctx.child_session,
                        call_id: ctx.call_id,
                        parent_id: ctx.parent_session,
                        description: ctx.description,
                        model: &ctx.child_profile.model,
                        isolation: SubagentIsolation::ReadOnly,
                        status: SubagentStatus::Failed,
                        actions: 0,
                        context_used: 0,
                        context_window: Some(ctx.child_profile.context_tokens),
                        total_tokens: 0,
                        elapsed: ctx.started_at.elapsed(),
                        summary: None,
                        error: Some(&msg),
                        report: format!("ERROR: {msg}"),
                        tool_outcome: ToolOutcome::Failed,
                    },
                    None,
                    ctx.detach_rx,
                );
                return;
            }
        };

        let child = Agent::new(
            OwnedDelegated {
                model: ctx.provider,
                child_model: ctx.child_profile.model.clone(),
                max_output_tokens: ctx.child_profile.max_output_tokens,
                allowed_tools: &INSPECTION_TOOLS[..],
            },
            ctx.child_profile.clone(),
            child_ws,
            ctx.child_session.to_owned(),
            ApprovalMode::ReadOnly,
            None,
        );
        let context_window = child.effective_context().await;
        let mut allowance = OutputAllowance::new(child.profile.max_output_tokens);
        let mut progress = Progress::new();
        let mgr_ref = Arc::clone(manager);
        let sid_ref = ctx.child_session.to_owned();
        let mut forward = |event: AgentEvent| {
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
            }
        };
        let mut nobody = |_: &Approval<'_>| false;
        let mut cancel_watch = ctx.cancel_rx.clone();
        let outcome = {
            let run_fut: Pin<Box<dyn Future<Output = Result<()>> + '_>> =
                Box::pin(child.run_until(
                    child_store,
                    &mut forward,
                    &mut nobody,
                    BudgetEnd::Report,
                    &mut allowance,
                ));
            tokio::select! {
                res = run_fut => Some(res),
                _ = wait_cancelled(&mut cancel_watch) => None,
            }
        };
        let (status, summary, error, report) = match outcome {
            None => (
                SubagentStatus::Stopped,
                None,
                Some("Stopped by user".to_owned()),
                format!("Subagent stopped by user · {}", ctx.description),
            ),
            Some(Ok(())) => {
                let answer = match final_answer(
                    &child_store.messages(ctx.child_session).unwrap_or_default(),
                ) {
                    Some(text) => Ok(text),
                    None => {
                        child
                            .report(child_store, &mut forward, &mut allowance)
                            .await
                    }
                };
                match answer {
                    Ok(answer) => (
                        SubagentStatus::Completed,
                        Some(excerpt(&answer)),
                        None,
                        format!(
                            "Subagent follow-up · {} · session {}\n\n{}",
                            ctx.description,
                            &ctx.child_session[..8.min(ctx.child_session.len())],
                            clip(answer.trim(), MAX_REPORT_BYTES)
                        ),
                    ),
                    Err(err) => {
                        let msg = format!("{err:#}");
                        (
                            SubagentStatus::Failed,
                            None,
                            Some(msg.clone()),
                            format!("ERROR: Subagent follow-up failed: {msg}"),
                        )
                    }
                }
            }
            Some(Err(err)) => {
                let msg = format!("{err:#}");
                (
                    SubagentStatus::Failed,
                    None,
                    Some(msg.clone()),
                    format!("ERROR: Subagent follow-up failed: {msg}"),
                )
            }
        };
        guard.disarm();
        manager.finalize_entry(
            child_store,
            FinalizePayload {
                session_id: ctx.child_session,
                call_id: ctx.call_id,
                parent_id: ctx.parent_session,
                description: ctx.description,
                model: &ctx.child_profile.model,
                isolation: SubagentIsolation::ReadOnly,
                status,
                actions: progress.actions,
                context_used: progress.context_used,
                context_window: Some(context_window),
                total_tokens: progress.total_tokens,
                elapsed: ctx.started_at.elapsed(),
                summary: summary.as_deref(),
                error: error.as_deref(),
                report,
                tool_outcome: if status == SubagentStatus::Completed {
                    ToolOutcome::Succeeded
                } else {
                    ToolOutcome::Failed
                },
            },
            None,
            ctx.detach_rx,
        );
    });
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
