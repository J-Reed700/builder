//! Action authorization and tool dispatch (side-effect-free parallel batches
//! and stateful/mutating workspace, research, and review calls).

use super::{
    Admitted, Approval, ToolRunPolicy, WorkflowHandoffSignal,
    commit::{FileEdit, with_warnings},
    subagent_dispatch::{ManagedSubagentCall, WorktreeDispatch},
};
use crate::agent::{
    Agent, AgentEvent, ApprovalMode, Repositories, SubagentManager, subagent_slots,
    undo::git_shadow, usage,
};
use anyhow::{Result, bail};
use builder_core::domain::{
    execution::ToolOutcome, protocol::ToolCall, subagent::SubagentIsolation, usage::UsageRepository,
};
use builder_provider::Provider;
use builder_tools::{Action, FileMutationRecord, Risk, security::permission_rules::UserApproval};
use std::sync::Arc;

/// Parameters for dispatching a single authorized stateful action.
struct ActionDispatch<'a> {
    call: &'a ToolCall,
    action: &'a Action,
    user_approval: Option<UserApproval>,
    policy: ToolRunPolicy<'a>,
}

/// Outcome of dispatching a single authorized stateful action before final
/// outcome classification and checkpoint recording.
struct DispatchResult {
    execution: Result<String>,
    worktree_outcome: ToolOutcome,
    handoff_signal: Option<WorkflowHandoffSignal>,
}

impl<P: Provider> Agent<P> {
    /// Run an action that was allowed, giving the workspace the user's yes when
    /// an ask was put to them, so the check where it runs agrees.
    /// The file mutations the action made go into `mutations`, whether or not
    /// it succeeded.
    async fn run_allowed(
        &self,
        action: &Action,
        approval: Option<UserApproval>,
        mutations: &mut Vec<FileMutationRecord>,
    ) -> Result<String> {
        let recorded = self.workspace.execute_recorded(action, approval).await;
        mutations.extend(recorded.mutations);
        recorded.result
    }

    fn read_skill(&self, name: &str, file: Option<&str>) -> Result<String> {
        match &self.extensions {
            Some(extensions) => extensions.read_skill(name, file),
            None => Err(anyhow::anyhow!("No skills are configured")),
        }
    }

    fn execute_ask_user(&self, questions: &[builder_tools::UserQuestion]) -> Result<String> {
        builder_tools::validate_user_questions(questions)?;
        let Some(handler) = &self.question_handler else {
            bail!(
                "ask_user is unavailable in non-interactive, headless, or subagent runs; proceed with reasonable defaults or ask the user in your final response"
            );
        };
        let answers = handler.ask_user(questions)?;
        Ok(builder_tools::format_user_answers(&answers))
    }

    async fn execute_lsp(&self, query: builder_tools::LspQuery) -> Result<String> {
        let val = Box::pin(builder_tools::code::semantic::query_lsp(
            &self.workspace,
            &query,
            &self.profile.pipeline,
        ))
        .await?;
        Ok(serde_json::to_string_pretty(&val)?)
    }

    /// Run claimed side-effect-free calls together. Inspections use blocking
    /// threads; subagents share the model through a bounded number of slots.
    pub(super) async fn execute_side_effect_free(
        &self,
        store: &impl Repositories,
        admitted: &[Admitted<'_>],
        emit: &mut dyn FnMut(AgentEvent),
        subagents: Option<&Arc<SubagentManager>>,
    ) -> Vec<(String, ToolOutcome)> {
        let emit = std::cell::RefCell::new(emit);
        let capacity = if admitted
            .iter()
            .any(|entry| matches!(&entry.action, Ok(Action::Subagent { .. })))
        {
            self.provider.parallel_capacity().await
        } else {
            None
        };
        let slots = tokio::sync::Semaphore::new(subagent_slots(&self.profile, capacity));
        let runs = admitted.iter().map(|entry| {
            Box::pin(
                self.execute_one_side_effect_free(store, entry, &emit, subagents, capacity, &slots),
            )
        });
        futures_util::future::join_all(runs).await
    }

    async fn execute_one_side_effect_free(
        &self,
        store: &impl Repositories,
        entry: &Admitted<'_>,
        emit: &std::cell::RefCell<&mut dyn FnMut(AgentEvent)>,
        subagents: Option<&Arc<SubagentManager>>,
        capacity: Option<usize>,
        slots: &tokio::sync::Semaphore,
    ) -> (String, ToolOutcome) {
        if let Some(refusal) = &entry.refusal {
            return (refusal.message.clone(), refusal.outcome);
        }
        if let Ok(Action::Subagent {
            description,
            prompt,
            model,
            background,
            ..
        }) = &entry.action
            && let Some(manager) = subagents
        {
            match Box::pin(self.dispatch_managed_subagent(
                store,
                manager,
                ManagedSubagentCall {
                    call: entry.call,
                    description,
                    prompt,
                    isolation: SubagentIsolation::ReadOnly,
                    apply_patch: false,
                    model: model.as_deref(),
                    background: *background,
                    capacity,
                },
            ))
            .await
            {
                Ok(Some(res)) => return res,
                Ok(None) => {}
                Err(error) => return (format!("ERROR: {error:#}"), ToolOutcome::Failed),
            }
        }
        let result = match &entry.action {
            Ok(Action::Subagent {
                description,
                prompt,
                model,
                ..
            }) => match slots.acquire().await {
                Ok(_slot) => {
                    Box::pin(self.delegate(
                        store,
                        entry.call,
                        description,
                        prompt,
                        model.as_deref(),
                        emit,
                    ))
                    .await
                }
                Err(error) => Err(error.into()),
            },
            Ok(Action::ReadSkill { name, file }) => self.read_skill(name, file.as_deref()),
            Ok(Action::ShellLogs {
                id,
                tail_lines,
                wait_secs,
            }) => {
                self.workspace
                    .bg_shells()
                    .logs(id, *tail_lines, *wait_secs)
                    .await
            }
            Ok(Action::WebSearch {
                query,
                max_results,
                domains,
            }) => {
                Box::pin(builder_tools::web::web_search(
                    &builder_tools::web::WebSearchRequest {
                        query: query.clone(),
                        max_results: *max_results,
                        domains: domains.clone(),
                    },
                ))
                .await
            }
            Ok(Action::CodeSearch { query, limit }) => match store.reopen() {
                Ok(mut reopened) => {
                    Box::pin(crate::code_index::search(
                        &mut reopened,
                        &self.session,
                        &self.workspace,
                        self.memory.as_ref().map(|memory| memory.embeddings()),
                        &self.profile.pipeline,
                        query,
                        *limit,
                    ))
                    .await
                }
                Err(error) => Err(error),
            },
            Ok(action @ (Action::MemorySearch { .. } | Action::MemoryGet { .. })) => {
                match (&self.memory, store.reopen()) {
                    (Some(memory), Ok(mut reopened)) => {
                        Box::pin(memory.execute_with_settings(
                            &mut reopened,
                            &self.session,
                            &self.workspace,
                            action,
                            Some(&self.profile.pipeline),
                        ))
                        .await
                    }
                    (None, _) => Err(anyhow::anyhow!("Memory is disabled")),
                    (_, Err(error)) => Err(error),
                }
            }
            Ok(Action::Research { request }) => {
                if self.memory.is_none()
                    && matches!(
                        request,
                        builder_core::domain::research::Request::Recall { .. }
                    )
                {
                    Err(anyhow::anyhow!(
                        "Memory is disabled; procedural learning/recall is unavailable"
                    ))
                } else {
                    let context_tokens = self.effective_context().await;
                    Box::pin(crate::research::execute_with_settings(
                        &self.provider,
                        store,
                        &self.session,
                        &self.workspace,
                        request,
                        context_tokens,
                        &self.profile.pipeline,
                    ))
                    .await
                }
            }
            Ok(action) => {
                let workspace = self.workspace.clone();
                let cloned = action.clone();
                tokio::task::spawn_blocking(move || workspace.inspect(&cloned))
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result)
            }
            Err(error) => Err(anyhow::anyhow!("Invalid tool request: {error}")),
        };
        match result {
            Ok(text) => (text, ToolOutcome::Succeeded),
            Err(error) => (format!("ERROR: {error:#}"), ToolOutcome::Failed),
        }
    }

    /// Execute one claimed call that may change the workspace or needs the
    /// session store, after the approval policy allows it.
    pub(super) async fn execute(
        &self,
        store: &mut impl Repositories,
        entry: &Admitted<'_>,
        emit: &mut dyn FnMut(AgentEvent),
        approve: &mut dyn FnMut(&Approval<'_>) -> bool,
        policy: ToolRunPolicy<'_>,
    ) -> (String, ToolOutcome, Option<WorkflowHandoffSignal>) {
        if let Some(refusal) = &entry.refusal {
            return (refusal.message.clone(), refusal.outcome, None);
        }
        let action = match &entry.action {
            Ok(action) => action,
            Err(error) => {
                return (
                    format!("ERROR: Invalid tool request: {error}"),
                    ToolOutcome::Failed,
                    None,
                );
            }
        };
        let user_approval = match self.authorize_action(action, entry.asked.as_deref(), approve) {
            Ok(approval) => approval,
            Err(denial) => return (denial, ToolOutcome::Denied, None),
        };

        let mutation_path = action.target_path().filter(|_| action.is_file_mutation());
        let before = mutation_path.and_then(|path| self.workspace.source_hash(path).ok());
        let mut mutations = Vec::new();
        if mutation_path.is_some()
            && let Ok(referenced) = store.backups_to_keep(&self.session)
        {
            self.workspace.set_protected_backups(referenced);
        }

        let dispatched = Box::pin(self.dispatch_action(
            store,
            ActionDispatch {
                call: entry.call,
                action,
                user_approval,
                policy,
            },
            &mut mutations,
            emit,
        ))
        .await;

        // Record undo checkpoints before reporting, on success and failure
        // alike: a tool that errors after writing still changed the file.
        let mut warnings = Vec::new();
        if mutation_path.is_some() {
            warnings.extend(self.record_checkpoints(store, mutations.iter().map(FileEdit::from)));
        }
        self.classify_execution_outcome(action, mutation_path, before, dispatched, &warnings)
    }

    /// Apply approval policy to `action`, returning the [`UserApproval`] to
    /// forward to the workspace or a denial message if the user refused.
    fn authorize_action(
        &self,
        action: &Action,
        ask_reason: Option<&str>,
        approve: &mut dyn FnMut(&Approval<'_>) -> bool,
    ) -> std::result::Result<Option<UserApproval>, String> {
        let approval = Approval::new(action, ask_reason);
        let allowed = match (action.risk(), self.approval) {
            (Risk::Read, _) => true,
            (_, ApprovalMode::ReadOnly) => false,
            (_, ApprovalMode::Ask) => approve(&approval),
            // Only a configured ask is put to `approve` under trust, so a
            // caller with nobody to ask answers no.
            (_, ApprovalMode::Trust) => ask_reason.is_none() || approve(&approval),
        };
        if !allowed {
            let why = ask_reason
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default();
            let said = approval
                .feedback
                .get()
                .map(|feedback| format!(" The user said: {feedback}"))
                .unwrap_or_default();
            return Err(format!(
                "DENIED: The user did not authorize this tool{why}. Do not repeat it.{said}"
            ));
        }
        // A configured ask that was answered yes is what the workspace checks
        // for where the call runs. A read is never put to the user.
        Ok(ask_reason
            .filter(|_| action.risk() != Risk::Read)
            .and_then(|_| UserApproval::from_answer(allowed)))
    }

    async fn dispatch_action(
        &self,
        store: &mut impl Repositories,
        dispatch: ActionDispatch<'_>,
        mutations: &mut Vec<FileMutationRecord>,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> DispatchResult {
        let ActionDispatch {
            call,
            action,
            user_approval,
            policy,
        } = dispatch;
        let mut worktree_outcome = ToolOutcome::Succeeded;
        let mut handoff_signal: Option<WorkflowHandoffSignal> = None;
        let execution = match action {
            Action::Research { request } => Box::pin(self.execute_research(store, request)).await,
            Action::CodeSearch { query, limit } => {
                Box::pin(crate::code_index::search(
                    store,
                    &self.session,
                    &self.workspace,
                    self.memory.as_ref().map(|memory| memory.embeddings()),
                    &self.profile.pipeline,
                    query,
                    *limit,
                ))
                .await
            }
            Action::ReviewReport {
                summary,
                items,
                findings,
            } => {
                Box::pin(self.execute_review_report(
                    store,
                    crate::review::report::Report {
                        summary,
                        items,
                        findings,
                    },
                ))
                .await
            }
            Action::TodoWrite { .. } if !self.profile.pipeline.todos => Err(anyhow::anyhow!(
                "The todo list is disabled by pipeline configuration"
            )),
            Action::Subagent {
                description,
                prompt,
                isolation,
                apply_patch,
                model,
                background,
            } => {
                match Box::pin(self.execute_worktree_subagent(
                    store,
                    call,
                    policy.subagents,
                    WorktreeDispatch {
                        description,
                        prompt,
                        isolation: isolation.as_deref(),
                        apply_patch: *apply_patch,
                        model: model.as_deref(),
                        background: *background,
                    },
                    emit,
                ))
                .await
                {
                    Ok((report, outcome)) => {
                        worktree_outcome = outcome;
                        Ok(report)
                    }
                    Err(error) => Err(error),
                }
            }
            action if crate::memory::is_memory(action) => match &self.memory {
                Some(memory) => {
                    Box::pin(memory.execute_with_settings(
                        store,
                        &self.session,
                        &self.workspace,
                        action,
                        Some(&self.profile.pipeline),
                    ))
                    .await
                }
                None => Err(anyhow::anyhow!("Memory is disabled")),
            },
            Action::Shell {
                command,
                timeout_secs,
            } => {
                let shell = Action::Shell {
                    command: command.clone(),
                    timeout_secs: self.profile.pipeline.command_timeout(*timeout_secs),
                };
                let turn_id = store.latest_user_seq(&self.session).unwrap_or(0);
                self.snapshot_before_shell(store, turn_id).await;
                let res = Box::pin(self.run_allowed(&shell, user_approval, mutations)).await;
                self.snapshot_after_shell().await;
                res
            }
            Action::ReadSkill { name, file } => self.read_skill(name, file.as_deref()),
            Action::PhaseHandoff { outcome, summary } => match policy.workflow {
                Some(workflow) => match workflow.validate_handoff(*outcome, summary) {
                    Ok(()) => {
                        handoff_signal = Some(WorkflowHandoffSignal {
                            outcome: *outcome,
                            summary: summary.clone(),
                        });
                        Ok(format!(
                            "Recorded phase_handoff ({}). Processing stage transition…",
                            outcome.as_str()
                        ))
                    }
                    Err(reason) => Err(anyhow::anyhow!("{reason}")),
                },
                None => Err(anyhow::anyhow!(
                    "phase_handoff is only available during an automated /plan execute --auto run."
                )),
            },
            Action::AskUser { questions } => self.execute_ask_user(questions),
            Action::Lsp {
                operation,
                path,
                line,
                character,
                query,
            } => {
                Box::pin(self.execute_lsp(builder_tools::LspQuery {
                    operation: *operation,
                    path: path.clone(),
                    line: *line,
                    character: *character,
                    query: query.clone(),
                }))
                .await
            }
            Action::McpTool { name, arguments } => match &self.extensions {
                Some(extensions) => {
                    Box::pin(extensions.dispatch_mcp_tool(name, arguments.clone())).await
                }
                None => Err(anyhow::anyhow!("No MCP servers are configured")),
            },
            action => Box::pin(self.run_allowed(action, user_approval, mutations)).await,
        };
        DispatchResult {
            execution,
            worktree_outcome,
            handoff_signal,
        }
    }

    /// Snapshot the workspace for `/undo`, off the async thread: the first one
    /// reads every file. A failure is kept with the records, so undo reports it.
    async fn snapshot_before_shell(&self, store: &impl Repositories, turn_id: i64) {
        let edited_first = store
            .turn_file_checkpoints_from(&self.session, turn_id)
            .map(|edits| edits.into_iter().map(|edit| edit.path).collect())
            .unwrap_or_default();
        let (root, session) = (self.workspace.root().to_owned(), self.session.clone());
        let _ = tokio::task::spawn_blocking(move || {
            git_shadow::record_before(&root, &session, turn_id, edited_first)
        })
        .await;
    }

    async fn snapshot_after_shell(&self) {
        let (root, session) = (self.workspace.root().to_owned(), self.session.clone());
        let _ =
            tokio::task::spawn_blocking(move || git_shadow::record_after(&root, &session)).await;
    }

    fn classify_execution_outcome(
        &self,
        action: &Action,
        mutation_path: Option<&str>,
        before: Option<String>,
        dispatched: DispatchResult,
        warnings: &[String],
    ) -> (String, ToolOutcome, Option<WorkflowHandoffSignal>) {
        match dispatched.execution {
            Ok(result) => {
                let mut outcome = dispatched.worktree_outcome;
                if matches!(
                    action,
                    Action::Research {
                        request: builder_core::domain::research::Request::CandidateApply { .. }
                    }
                ) {
                    // Candidate application validates nonempty, changing patches.
                    outcome = ToolOutcome::Changed;
                }
                if let Some(path) = mutation_path {
                    let after = self.workspace.source_hash(path).ok();
                    if after.is_some() && after != before {
                        outcome = ToolOutcome::Changed;
                    }
                }
                (
                    with_warnings(result, warnings),
                    outcome,
                    dispatched.handoff_signal,
                )
            }
            Err(error) => {
                let outcome = match error.downcast_ref::<builder_tools::ShellFailure>() {
                    Some(failure)
                        if failure.kind != builder_tools::ShellFailureKind::NonZeroExit =>
                    {
                        ToolOutcome::Uncertain
                    }
                    _ => ToolOutcome::Failed,
                };
                (
                    with_warnings(format!("ERROR: {error:#}"), warnings),
                    outcome,
                    None,
                )
            }
        }
    }

    /// Record usage tallied during a metered helper operation, preserving any
    /// primary error from the operation itself.
    fn finish_metered<T>(
        &self,
        store: &mut impl UsageRepository,
        metered: usage::Metered<'_, P>,
        result: Result<T>,
    ) -> Result<T> {
        match usage::record_usage(store, &self.session, &self.profile, metered.into_tally()) {
            Ok(()) => result,
            Err(error) => result.and(Err(error)),
        }
    }

    async fn execute_research(
        &self,
        store: &mut impl Repositories,
        request: &builder_core::domain::research::Request,
    ) -> Result<String> {
        if self.memory.is_none()
            && matches!(
                request,
                builder_core::domain::research::Request::Learn { .. }
                    | builder_core::domain::research::Request::Recall { .. }
            )
        {
            bail!("Memory is disabled; procedural learning/recall is unavailable");
        }
        let metered = usage::Metered::new(&self.provider);
        let context_tokens = self.effective_context().await;
        let result = Box::pin(crate::research::execute_with_settings(
            &metered,
            store,
            &self.session,
            &self.workspace,
            request,
            context_tokens,
            &self.profile.pipeline,
        ))
        .await;
        // Recorded even when the analysis was then rejected.
        self.finish_metered(store, metered, result)
    }

    async fn execute_review_report(
        &self,
        store: &mut impl Repositories,
        report: crate::review::report::Report<'_>,
    ) -> Result<String> {
        let Some(brief) = &self.review else {
            bail!("review_report is only available while /review runs");
        };
        let metered = usage::Metered::new(&self.provider);
        let result = async {
            let history = store.history_messages(&self.session)?;
            let outcomes = store.tool_outcomes(&self.session)?;
            let context_tokens = self.effective_context().await;
            let accepted = Box::pin(crate::review::report::submit_detailed(
                &metered,
                crate::review::report::Room {
                    context_tokens,
                    settings: &self.profile.pipeline,
                },
                brief,
                &history,
                &outcomes,
                report,
            ))
            .await?;
            let rendered = accepted.rendered.clone();
            *self
                .review_report
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(accepted);
            Ok(rendered)
        }
        .await;
        self.finish_metered(store, metered, result)
    }
}
