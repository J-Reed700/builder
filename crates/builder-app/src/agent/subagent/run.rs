//! Direct synchronous subagent execution, child model switching, and tool-free
//! final report generation.

use super::{
    finalize::{
        FinalizePolicy, WorktreeFinalizeInput, finalize_readonly_outcome, finalize_worktree_outcome,
    },
    progress::Progress,
    report::final_answer,
    spec::{
        CONCLUDE, Delegated, ToolAllowlist, WorktreeSubagentRequest, WorktreeSubagentResult,
        effective_isolation, isolation_spec_with_custom, prepare_child_profile,
        validate_requested_model, validate_subagent_inputs,
    },
};
use crate::agent::{
    Agent, AgentEvent, Approval, ApprovalMode, CONTEXT_HEADROOM, Repositories,
    allowance::OutputAllowance, run::BudgetEnd, usage, worktree::IsolatedWorktree,
};
use anyhow::{Context, Result};
use builder_config::{Profile, SessionRuntimeConfig};
use builder_core::domain::{
    execution::{AttemptOutcome, ExecutionRepository, ToolOutcome},
    protocol::{Message, Role, ToolCall},
    session::{JournalRepository, TurnRepository},
    subagent::{
        SubagentFinishMeta, SubagentIsolation, SubagentMode, SubagentStartMeta, SubagentStatus,
    },
    usage::UsageRepository,
};
use builder_provider::Provider;
use std::{
    cell::{Cell, RefCell},
    future::Future,
    pin::Pin,
    time::Instant,
};

type Emit<'a, 'b> = RefCell<&'a mut (dyn FnMut(AgentEvent) + 'b)>;

/// What differs between the children `delegate` and `delegate_worktree` run.
struct ChildSetup<'a> {
    isolation: SubagentIsolation,
    title: String,
    system: std::borrow::Cow<'static, str>,
    /// What the parent's progress line calls the subagent.
    progress_label: String,
    prompt: &'a str,
    tools: ToolAllowlist,
    workspace: builder_tools::Workspace,
    approval: ApprovalMode,
}

/// What a finished child run leaves for the parent to report.
struct ChildRun<S> {
    /// The child's report, or why none could be written.
    written: Result<String>,
    /// Tool calls the child made.
    calls: usize,
    session: String,
    /// The connection the child ran on, for reading its history.
    store: S,
}

impl<P: Provider> Agent<P> {
    /// The workspace a worktree child's tools run in. Its shell is an ordinary
    /// process, so the only confinement it can have is the OS sandbox: the child
    /// uses exactly the parent's sandbox policy and hooks, rooted at its own
    /// worktree.
    pub(super) fn worktree_child_workspace(
        &self,
        worktree: &IsolatedWorktree,
    ) -> Result<builder_tools::Workspace> {
        self.workspace.child_at(&worktree.workspace_root())
    }

    /// The model a subagent request would switch the host to: set only when it
    /// names a model other than the parent's.
    pub(crate) fn child_model_switch<'a>(&self, requested: Option<&'a str>) -> Option<&'a str> {
        requested
            .map(str::trim)
            .filter(|model| !model.is_empty() && *model != self.profile.model)
    }

    /// Run `body` with the child's profile. When `requested_model` names a
    /// model other than the parent's, the host is switched to it first and the
    /// parent's model is switched back once `body` has finished or failed.
    ///
    /// Cancellation, which drops this future mid-run or mid-swap, cannot await
    /// the swap back. The provider does not depend on it: it keeps the host
    /// marked as possibly off the parent's model from the start of the child's
    /// swap until a swap back has finished, and makes the host serve the
    /// parent's model again before the parent's next request. A failed swap
    /// back is left to that same check, which retries it and reports the
    /// failure.
    async fn with_child_model<T>(
        &self,
        requested_model: Option<&str>,
        body: impl AsyncFnOnce(Profile) -> Result<T>,
    ) -> Result<T> {
        validate_requested_model(requested_model)?;
        let mut profile = self.profile.clone();
        let mut switched = false;
        if let Some(model) = self.child_model_switch(requested_model) {
            switched = self.provider.switch_model(model).await?;
            // The model's own window, output budget and sampling.
            profile = self.profile.effective_for_model(model);
        }
        let profile = prepare_child_profile(profile);
        let outcome = body(profile).await;
        if switched {
            let _ = self.provider.switch_model(&self.profile.model).await;
        }
        outcome
    }

    /// Run one child agent to its report under `setup`, on the model
    /// `requested_model` names ([`Self::with_child_model`]): its durable
    /// session, linked to `call`, its progress forwarded to the parent through
    /// `emit`, and, when its run stopped or ended without an answer, its
    /// report written from what it gathered.
    async fn run_child<S: Repositories>(
        &self,
        store: &S,
        call: &ToolCall,
        requested_model: Option<&str>,
        setup: ChildSetup<'_>,
        emit: &Emit<'_, '_>,
    ) -> Result<ChildRun<S>> {
        let ChildSetup {
            isolation,
            title,
            system,
            progress_label,
            prompt,
            tools,
            workspace,
            approval,
        } = setup;
        let tools = tools.narrowed(self.tool_filter.as_ref());
        let filter = tools.filter();
        self.with_child_model(requested_model, async |profile| {
            let mut child_store = store.reopen()?;
            let session =
                child_store.create_subagent(&self.session, &call.id, &title, system.as_ref())?;
            let _ = child_store.record_subagent_start(
                &session,
                &SubagentStartMeta {
                    description: progress_label.as_str(),
                    model: &profile.model,
                    isolation,
                    mode: SubagentMode::Foreground,
                    context_window: profile.context_tokens,
                },
            );
            self.seed_calibration(
                &mut child_store,
                &session,
                &profile,
                &mut *emit.borrow_mut(),
            );
            child_store.append(&session, &Message::text(Role::User, prompt))?;

            let child = Agent::new(
                Delegated::borrowed(
                    &self.provider,
                    &profile.model,
                    profile.max_output_tokens,
                    tools,
                ),
                profile.clone(),
                workspace,
                session.clone(),
                approval,
                // It investigates until it answers or its context is full; then it reports.
                None,
            )
            .with_tool_filter(Some(filter));

            let context_window = child.effective_context().await;
            let started_at = Instant::now();
            let mut allowance = OutputAllowance::new(child.profile.max_output_tokens);
            let mut progress = Progress::new();
            let reporting = Cell::new(false);
            let model_name = profile.model.clone();
            let mut last_activity: Option<crate::agent::SubagentActivity> = None;
            let mut forward = |event: AgentEvent| {
                let prev_tokens = progress.total_tokens;
                if let Some(activity) = progress.observe(event, Instant::now()) {
                    last_activity = Some(activity.clone());
                    (emit.borrow_mut())(AgentEvent::SubagentProgress {
                        call_id: call.id.clone(),
                        session_id: Some(session.clone()),
                        description: progress_label.clone(),
                        model: model_name.clone(),
                        actions: progress.actions,
                        round: progress.rounds,
                        reporting: reporting.get(),
                        context_used: progress.context_used,
                        context_window: Some(context_window),
                        total_tokens: progress.total_tokens,
                        elapsed_ms: started_at.elapsed().as_millis() as u64,
                        activity,
                    });
                } else if progress.total_tokens != prev_tokens
                    && let Some(activity) = last_activity.clone()
                {
                    (emit.borrow_mut())(AgentEvent::SubagentProgress {
                        call_id: call.id.clone(),
                        session_id: Some(session.clone()),
                        description: progress_label.clone(),
                        model: model_name.clone(),
                        actions: progress.actions,
                        round: progress.rounds,
                        reporting: reporting.get(),
                        context_used: progress.context_used,
                        context_window: Some(context_window),
                        total_tokens: progress.total_tokens,
                        elapsed_ms: started_at.elapsed().as_millis() as u64,
                        activity,
                    });
                }
            };
            // A child runs unattended: the only call it makes to `approve` is
            // for a configured `ask`, which has no one to answer it.
            let mut nobody_to_ask = |_: &Approval<'_>| false;
            // Parent and child share this future type; boxing breaks the cycle.
            let run: Pin<Box<dyn Future<Output = Result<()>> + '_>> = Box::pin(child.run_until(
                &mut child_store,
                &mut forward,
                &mut nobody_to_ask,
                BudgetEnd::Report,
                &mut allowance,
            ));
            let outcome = run.await;
            reporting.set(true);
            let ended = match outcome {
                Ok(()) => Ok(final_answer(&child_store.messages(&session)?)),
                Err(stopped) => Err(stopped),
            };
            let written = conclude_child_run(
                &child,
                &mut child_store,
                ended,
                &mut forward,
                &mut allowance,
            )
            .await;
            let (status, summary_str, error_str) = match &written {
                Ok(text) => (
                    SubagentStatus::Completed,
                    text.lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .map(str::to_owned),
                    None,
                ),
                Err(err) => (SubagentStatus::Failed, None, Some(format!("{err:#}"))),
            };
            let _ = child_store.finish_subagent(
                &session,
                &SubagentFinishMeta {
                    status,
                    actions: progress.actions,
                    context_used: progress.context_used,
                    context_window: Some(context_window),
                    total_tokens: progress.total_tokens,
                    elapsed_ms: started_at.elapsed().as_millis() as u64,
                    summary: summary_str.as_deref(),
                    error: error_str.as_deref(),
                    report: None,
                },
            );
            let _ = self
                .workspace
                .run_lifecycle_hook(
                    builder_tools::HookEvent::SubagentStop,
                    Some(progress_label.as_str()),
                    serde_json::json!({
                        "session_id": session,
                        "parent_session_id": self.session,
                        "description": progress_label,
                        "status": status.as_str(),
                        "actions": progress.actions,
                        "elapsed_ms": started_at.elapsed().as_millis() as u64,
                    }),
                )
                .await;
            Ok(ChildRun {
                written,
                calls: progress.actions,
                session,
                store: child_store,
            })
        })
        .await
    }

    /// Run one delegated read-only investigation to completion and return its report.
    /// The child session is durable and linked to `call`; the parent receives
    /// progress events while it runs and only the report afterwards.
    pub(crate) async fn delegate(
        &self,
        store: &impl Repositories,
        call: &ToolCall,
        description: &str,
        prompt: &str,
        model: Option<&str>,
        emit: &Emit<'_, '_>,
    ) -> Result<String> {
        validate_subagent_inputs(description, prompt)?;
        let custom = self
            .extensions
            .as_ref()
            .and_then(|ext| ext.resolve_custom_agent(description, prompt));
        let effective_model = model.or_else(|| custom.and_then(|c| c.model.as_deref()));
        let spec =
            isolation_spec_with_custom(SubagentIsolation::ReadOnly, false, description, custom);
        let ChildRun {
            written,
            calls,
            session,
            store: child_store,
        } = self
            .run_child(
                store,
                call,
                effective_model,
                ChildSetup {
                    isolation: spec.isolation,
                    title: spec.title,
                    system: spec.system,
                    progress_label: description.to_owned(),
                    prompt,
                    tools: spec.tools,
                    // A delegated report is not a current source read by the parent.
                    // Keep its observations separate so a child cannot silently bless
                    // the parent's stale write after another actor changes a file.
                    // The child runs under the parent's hooks and permission rules;
                    // reloading them here would drop a trusted workspace's hooks,
                    // which only the parent knows are trusted.
                    workspace: self.workspace.child_at(self.workspace.root())?,
                    approval: spec.approval_mode,
                },
                emit,
            )
            .await?;
        let finalized = finalize_readonly_outcome(
            FinalizePolicy::Strict,
            description,
            &session,
            calls,
            written,
            || child_store.history_messages(&session),
        )?;
        Ok(finalized.report)
    }

    /// Run a write-capable subagent inside an isolated detached git worktree.
    ///
    /// The child has write/edit/patch/shell tools whose working directory is
    /// its temporary worktree. Its file tools refuse paths outside it, but its
    /// shell is an ordinary process that can reach the parent tree; only the OS
    /// sandbox, which the child inherits from the parent workspace, confines it.
    /// Changes are applied back only when `req.apply_patch` is true and neither
    /// `ApprovalMode::ReadOnly` nor `/plan` mode is active; a refused or failed
    /// apply still returns the child's report and diff. Dropping the
    /// [`IsolatedWorktree`] guarantees zero leaked worktrees on any error,
    /// timeout, cancellation, or panic.
    ///
    /// A read-only persona can change nothing, so it gets no worktree: it runs
    /// through [`Self::delegate`] on the parent's tree, as a managed one does.
    pub(crate) async fn delegate_worktree(
        &self,
        store: &impl Repositories,
        call: &ToolCall,
        req: WorktreeSubagentRequest<'_>,
        emit: &Emit<'_, '_>,
    ) -> Result<WorktreeSubagentResult> {
        validate_subagent_inputs(req.description, req.prompt)?;

        let custom = self
            .extensions
            .as_ref()
            .and_then(|ext| ext.resolve_custom_agent(req.description, req.prompt));
        if effective_isolation(SubagentIsolation::Worktree, custom) == SubagentIsolation::ReadOnly {
            let report = self
                .delegate(store, call, req.description, req.prompt, req.model, emit)
                .await?;
            return Ok(WorktreeSubagentResult {
                report,
                outcome: ToolOutcome::Succeeded,
            });
        }
        let effective_model = req
            .model
            .or_else(|| custom.and_then(|c| c.model.as_deref()));
        let spec = isolation_spec_with_custom(
            SubagentIsolation::Worktree,
            req.apply_patch,
            req.description,
            custom,
        );
        if spec.isolation == SubagentIsolation::ReadOnly {
            let ChildRun {
                written,
                calls,
                session,
                store: child_store,
            } = self
                .run_child(
                    store,
                    call,
                    effective_model,
                    ChildSetup {
                        isolation: spec.isolation,
                        title: spec.title,
                        system: spec.system,
                        progress_label: req.description.trim().to_owned(),
                        prompt: req.prompt,
                        tools: spec.tools,
                        workspace: self.workspace.child_at(self.workspace.root())?,
                        approval: spec.approval_mode,
                    },
                    emit,
                )
                .await?;
            let finalized = finalize_readonly_outcome(
                FinalizePolicy::Strict,
                req.description,
                &session,
                calls,
                written,
                || child_store.history_messages(&session),
            )?;
            return Ok(WorktreeSubagentResult {
                report: finalized.report,
                outcome: finalized.outcome,
            });
        }

        let mut worktree = IsolatedWorktree::create(self.workspace.root())?;
        let ChildRun {
            written,
            calls,
            session,
            store: mut child_store,
        } = self
            .run_child(
                store,
                call,
                effective_model,
                ChildSetup {
                    isolation: spec.isolation,
                    title: spec.title,
                    system: spec.system,
                    progress_label: format!("{} [worktree]", req.description.trim()),
                    prompt: req.prompt,
                    tools: spec.tools,
                    workspace: self.worktree_child_workspace(&worktree)?,
                    approval: spec.approval_mode,
                },
                emit,
            )
            .await?;
        let finalized = finalize_worktree_outcome(
            WorktreeFinalizeInput {
                policy: FinalizePolicy::Strict,
                description: req.description,
                session: &session,
                parent_session: &self.session,
                calls,
                apply_patch: spec.apply_patch,
                parent_workspace: &self.workspace,
            },
            &mut child_store,
            &mut worktree,
            written,
        )
        .await?;
        Ok(WorktreeSubagentResult {
            report: finalized.report,
            outcome: finalized.outcome,
        })
    }

    /// The tool-free request for the child's report, after its tool rounds,
    /// a full context, or a failed run. Pending calls are closed first so the
    /// request is well formed. It starts from the allowance the run grew to
    /// (at most half the window, so the child's work is not trimmed to make
    /// room for it) and, like a normal round, retries a response cut off by
    /// the output limit with more room while there is any: a reasoning model
    /// can spend the whole allowance before it writes anything.
    pub(in crate::agent) async fn report(
        &self,
        store: &mut (impl JournalRepository + ExecutionRepository + TurnRepository + UsageRepository),
        emit: &mut dyn FnMut(AgentEvent),
        allowance: &mut OutputAllowance,
    ) -> Result<String> {
        store.interrupt_turn(&self.session, Some(CONCLUDE))?;
        let raw_messages = store.messages(&self.session)?;
        let runtime = SessionRuntimeConfig::from_profile(&self.profile);
        let context_tokens = self.effective_context().await;
        // The report is a new response, even after a run that stopped on a
        // retried one.
        allowance.next_response();
        allowance.fit_to(context_tokens);
        allowance.cap(context_tokens / 2);
        // Trim oversized middle tool rounds if the child's history grew right
        // up to the context ceiling so `report()` never deadlocks on overflow.
        let max_input = context_tokens
            .saturating_sub(allowance.tokens().saturating_add(CONTEXT_HEADROOM))
            .max(1024);
        let messages = trim_messages_for_report(&raw_messages, max_input, |slice| {
            self.tool_free_tokens(store, slice)
        });
        let (attempt, message) = loop {
            let attempt = store.begin_attempt(&self.session)?;
            let mut tally = usage::Tally::default();
            let response = self
                .provider
                .complete_with_runtime(&runtime, &messages, &[], allowance.tokens(), &mut |event| {
                    tally.observe(&event);
                    emit(AgentEvent::Model(event))
                })
                .await;
            usage::record_usage(store, &self.session, &self.profile, tally)?;
            match response {
                Ok(message) if message.tool_calls.is_empty() => break (attempt, message),
                Ok(_) => {
                    store.finish_attempt(
                        attempt,
                        AttemptOutcome::Failed,
                        "Tool request during a tool-free report",
                    )?;
                    anyhow::bail!("Subagent requested tools instead of reporting");
                }
                Err(error) => {
                    store.finish_attempt(attempt, AttemptOutcome::Failed, &error.to_string())?;
                    if error.is::<builder_provider::OutputLimit>()
                        && allowance
                            .grow(
                                context_tokens.saturating_sub(
                                    self.tool_free_tokens(store, &messages)
                                        .saturating_add(CONTEXT_HEADROOM),
                                ),
                            )
                            .is_some()
                    {
                        continue;
                    }
                    return Err(error);
                }
            }
        };
        store.append(&self.session, &message)?;
        store.finish_attempt(attempt, AttemptOutcome::Complete, "")?;
        message
            .content
            .filter(|text| !text.trim().is_empty())
            .context("Subagent returned an empty report")
    }
}

/// Drop the oldest middle rounds (preserving leading system messages, the
/// initial delegated user prompt, and the trailing conclusion request plus as
/// many recent rounds as fit) when a subagent's report request would otherwise
/// exceed `max_input_tokens`.
///
/// The omission notice is placed strictly in the leading `Role::System` prefix
/// (never after `Role::User`), keeping strict-alternation Jinja templates on
/// `llama.cpp`/vLLM valid.
pub(super) fn trim_messages_for_report(
    messages: &[Message],
    max_input_tokens: usize,
    measure: impl Fn(&[Message]) -> usize,
) -> Vec<Message> {
    if measure(messages) <= max_input_tokens || messages.len() <= 3 {
        return messages.to_vec();
    }
    let system_end = messages
        .iter()
        .take_while(|m| m.role == Role::System)
        .count();
    let head_end = (system_end + 1).min(messages.len().saturating_sub(1));
    let tail_start = messages.len() - 1;
    if head_end >= tail_start {
        return messages.to_vec();
    }
    let middle = &messages[head_end..tail_start];
    let mut keep_from = 0usize;
    while keep_from < middle.len() {
        keep_from += 1;
        // Advance past orphan tool results so the retained tail starts cleanly
        // on an assistant/user boundary.
        while keep_from < middle.len() && middle[keep_from].role == Role::Tool {
            keep_from += 1;
        }
        let mut candidate = Vec::with_capacity(head_end + 1 + (middle.len() - keep_from) + 1);
        candidate.extend_from_slice(&messages[..system_end]);
        candidate.push(Message::text(
            Role::System,
            format!(
                "[Buildog runtime: omitted {keep_from} earlier tool/assistant message(s) so this final report fits the context window.]"
            ),
        ));
        candidate.extend_from_slice(&messages[system_end..head_end]);
        candidate.extend_from_slice(&middle[keep_from..]);
        candidate.push(messages[tail_start].clone());
        if measure(&candidate) <= max_input_tokens {
            return candidate;
        }
    }
    let mut minimal = Vec::with_capacity(head_end + 2);
    minimal.extend_from_slice(&messages[..system_end]);
    minimal.push(Message::text(
        Role::System,
        format!(
            "[Buildog runtime: omitted {} earlier tool/assistant message(s) so this final report fits the context window.]",
            middle.len()
        ),
    ));
    minimal.extend_from_slice(&messages[system_end..head_end]);
    minimal.push(messages[tail_start].clone());
    minimal
}

/// Produce a child agent's final report text after `run_until` finishes.
/// `ended` holds the final assistant answer the run committed, `None` when it
/// committed none, or the error that stopped the run; without an answer the
/// child is asked for a tool-free report from what it gathered.
pub(in crate::agent) async fn conclude_child_run<P: Provider>(
    child: &Agent<P>,
    store: &mut (impl JournalRepository + ExecutionRepository + TurnRepository + UsageRepository),
    ended: Result<Option<String>>,
    emit: &mut dyn FnMut(AgentEvent),
    allowance: &mut OutputAllowance,
) -> Result<String> {
    match ended {
        Ok(Some(answer)) => Ok(answer),
        Ok(None) => child.report(store, emit, allowance).await,
        Err(stopped) => child
            .report(store, emit, allowance)
            .await
            .with_context(|| format!("its run had stopped: {stopped:#}")),
    }
}
