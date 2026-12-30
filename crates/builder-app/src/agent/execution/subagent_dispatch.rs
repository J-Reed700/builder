//! Managed and worktree-isolated subagent dispatch during tool execution.

use crate::agent::{
    Agent, AgentEvent, Repositories, SubagentManager,
    subagent::WorktreeSubagentRequest,
    subagent_manager::{ForegroundWaitOutcome, SpawnSubagentRequest},
};
use anyhow::{Result, bail};
use builder_core::domain::{
    execution::ToolOutcome,
    protocol::ToolCall,
    subagent::{SubagentIsolation, SubagentMode},
};
use builder_provider::Provider;
use std::sync::Arc;

/// What the model is told about the report of a subagent in the background.
const REPORT_ARRIVES: &str = "Its report is delivered to you automatically when it finishes, also while you are working. Do not redo its work or look for the report; if nothing else is left to do, end your turn and it will arrive.";

/// Parameters for dispatching a worktree-isolated subagent action.
pub(super) struct WorktreeDispatch<'a> {
    pub(super) description: &'a str,
    pub(super) prompt: &'a str,
    pub(super) isolation: Option<&'a str>,
    pub(super) apply_patch: bool,
    pub(super) model: Option<&'a str>,
    pub(super) background: Option<bool>,
}

/// Parameters for spawning a subagent via [`SubagentManager`].
pub(super) struct ManagedSubagentCall<'a> {
    pub(super) call: &'a ToolCall,
    pub(super) description: &'a str,
    pub(super) prompt: &'a str,
    pub(super) isolation: SubagentIsolation,
    pub(super) apply_patch: bool,
    pub(super) model: Option<&'a str>,
    pub(super) background: Option<bool>,
    pub(super) capacity: Option<usize>,
}

impl<P: Provider> Agent<P> {
    /// Spawn a subagent through `SubagentManager` (either immediately in the
    /// background, or in the foreground with Ctrl+B detach support). Returns
    /// `Ok(None)` when the provider does not support background cloning (e.g.
    /// unit-test doubles), allowing the caller to fall back to in-turn execution.
    pub(super) async fn dispatch_managed_subagent(
        &self,
        store: &impl Repositories,
        manager: &Arc<SubagentManager>,
        req: ManagedSubagentCall<'_>,
    ) -> Result<Option<(String, ToolOutcome)>> {
        let ManagedSubagentCall {
            call,
            description,
            prompt,
            isolation,
            apply_patch,
            model,
            background,
            capacity,
        } = req;
        let mode = if background.unwrap_or_else(|| manager.background_by_default()) {
            SubagentMode::Background
        } else {
            SubagentMode::Foreground
        };
        let custom = self
            .extensions
            .as_ref()
            .and_then(|ext| ext.resolve_custom_agent(description, prompt))
            .cloned();
        let effective_model_opt =
            model.or_else(|| custom.as_ref().and_then(|c| c.model.as_deref()));
        let requested_model = match effective_model_opt.map(str::trim) {
            Some(m) if !m.is_empty() => m.to_owned(),
            _ => self.profile.model.clone(),
        };
        let endpoint_key = self.profile.endpoint_key();
        let gate = self.provider.gate_status().await;
        let gate_active = gate.is_some() || manager.is_endpoint_gate_managed(&endpoint_key);
        let gate_loaded = gate.as_ref().and_then(|g| g.active_model.as_deref());
        // Foreground subagents that explicitly request a different model on a
        // llama-gate endpoint with no other active subagents fall back to the
        // in-turn `with_child_model` path, which swaps and swaps back cleanly.
        if mode == SubagentMode::Foreground
            && gate_active
            && requested_model != self.profile.model
            && manager.active_on_endpoint(&endpoint_key) == 0
        {
            return Ok(None);
        }
        let resolved = manager.resolve_subagent_model(
            &endpoint_key,
            &requested_model,
            gate.is_some(),
            gate_loaded,
        );
        let child_profile = if resolved.model != self.profile.model {
            self.profile.effective_for_model(&resolved.model)
        } else {
            self.profile.clone()
        };
        let Some(provider) = self.provider.background_provider(&child_profile)? else {
            return Ok(None);
        };
        let child_store = store.reopen()?;
        let (session_id, fg_rx, detach_rx) = manager.spawn_custom_subagent(
            child_store,
            SpawnSubagentRequest {
                parent_session: self.session.clone(),
                call_id: call.id.clone(),
                description: description.to_owned(),
                prompt: prompt.to_owned(),
                isolation,
                apply_patch,
                mode,
                profile: self.profile.clone(),
                requested_model: Some(resolved.model.clone()),
                workspace: self.workspace.clone(),
                tool_filter: self.tool_filter.clone(),
                provider,
                parallel_capacity: capacity,
                gate_active,
            },
            custom,
        )?;
        let short_id = crate::short_id(&session_id);
        let pin_note = resolved
            .pinned_from
            .as_deref()
            .map(|orig| {
                format!(
                    " (running on loaded model {} instead of {orig} to avoid reloading llama-gate)",
                    resolved.model
                )
            })
            .unwrap_or_default();
        if mode == SubagentMode::Background {
            return Ok(Some((
                format!(
                    "Subagent started in background · {} · session {short_id}{pin_note}. {REPORT_ARRIVES}",
                    description.trim()
                ),
                ToolOutcome::Succeeded,
            )));
        }
        let Some(fg_rx) = fg_rx else {
            return Ok(Some((
                format!(
                    "Subagent started in background · {} · session {short_id}{pin_note}.",
                    description.trim()
                ),
                ToolOutcome::Succeeded,
            )));
        };
        Ok(Some(
            await_foreground_subagent(fg_rx, detach_rx, description, short_id).await,
        ))
    }

    pub(super) async fn execute_worktree_subagent(
        &self,
        store: &mut impl Repositories,
        call: &ToolCall,
        subagents: Option<&Arc<SubagentManager>>,
        req: WorktreeDispatch<'_>,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<(String, ToolOutcome)> {
        if !self.profile.pipeline.subagents {
            bail!("Subagents are disabled by pipeline configuration");
        }
        if req.isolation != Some("worktree") {
            bail!("apply_patch is only supported when isolation is \"worktree\"");
        }
        if req.apply_patch
            && let Ok(referenced) = store.backups_to_keep(&self.session)
        {
            self.workspace.set_protected_backups(referenced);
        }
        if let Some(manager) = subagents {
            let capacity = self.provider.parallel_capacity().await;
            if let Some(managed) = Box::pin(self.dispatch_managed_subagent(
                store,
                manager,
                ManagedSubagentCall {
                    call,
                    description: req.description,
                    prompt: req.prompt,
                    isolation: SubagentIsolation::Worktree,
                    apply_patch: req.apply_patch,
                    model: req.model,
                    background: req.background,
                    capacity,
                },
            ))
            .await?
            {
                return Ok(managed);
            }
        }
        let emit_cell = std::cell::RefCell::new(emit);
        let outcome = Box::pin(self.delegate_worktree(
            store,
            call,
            WorktreeSubagentRequest {
                description: req.description,
                prompt: req.prompt,
                apply_patch: req.apply_patch,
                model: req.model,
            },
            &emit_cell,
        ))
        .await?;
        Ok((outcome.report, outcome.outcome))
    }
}

async fn await_foreground_subagent(
    fg_rx: tokio::sync::oneshot::Receiver<ForegroundWaitOutcome>,
    mut detach_rx: tokio::sync::watch::Receiver<bool>,
    description: &str,
    short_id: &str,
) -> (String, ToolOutcome) {
    let detached = async {
        if *detach_rx.borrow() {
            return;
        }
        while detach_rx.changed().await.is_ok() {
            if *detach_rx.borrow() {
                return;
            }
        }
        std::future::pending::<()>().await;
    };
    tokio::select! {
        res = fg_rx => match res {
            Ok(done) => (done.output, done.outcome),
            Err(_) if *detach_rx.borrow() => (
                format!(
                    "Subagent moved to background · {} · session {short_id}. {REPORT_ARRIVES}",
                    description.trim()
                ),
                ToolOutcome::Succeeded,
            ),
            Err(_) => (
                format!(
                    "ERROR: Subagent worker terminated unexpectedly without a report · {} · session {short_id}.",
                    description.trim()
                ),
                ToolOutcome::Failed,
            ),
        },
        _ = detached => (
            format!(
                "Subagent moved to background · {} · session {short_id}. {REPORT_ARRIVES}",
                description.trim()
            ),
            ToolOutcome::Succeeded,
        ),
    }
}
