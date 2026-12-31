//! Interactive `/tasks`, subagent panel polling, transcript inspection, and
//! follow-up messaging for the terminal frontend.
use super::compaction::CompactionTask;
use anyhow::Result;
use builder::terminal::input::{
    ComposerPoll,
    subagents::{AgentRow, AgentRowStatus, SlotSummaryRow},
    tasks::{
        TaskEntry, TasksOutcome, TranscriptOutcome, TranscriptView, browse_tasks, view_transcript,
    },
};
use builder_app::agent::{Agent, FollowupSubagentRequest, SubagentManager, SubagentSnapshot};
use builder_core::domain::{
    protocol::Role,
    session::{JournalRepository, Reopen},
    subagent::{SubagentRepository, SubagentStatus},
};
use builder_provider::{Endpoint, Provider};
use builder_store::Store;
use std::{collections::HashMap, sync::Arc};

/// Live polling adapter connecting [`SubagentManager`] and [`CompactionTask`]
/// to [`builder::terminal::input::Composer::read_interactive`].
pub(super) struct InteractivePoll<'a> {
    pub parent_session: String,
    pub main_context_used: usize,
    pub main_context_window: usize,
    pub compaction: Option<&'a mut CompactionTask>,
    pub subagents: Arc<SubagentManager>,
    /// Whether a finished subagent's report may be delivered now: not while
    /// a paused turn waits for the person, nor after a delivery failed.
    pub deliver: bool,
}

impl ComposerPoll for InteractivePoll<'_> {
    fn notices(&mut self) -> Vec<String> {
        self.compaction
            .as_deref()
            .map(CompactionTask::take_notices)
            .unwrap_or_default()
    }

    fn status_update(&mut self) -> Option<String> {
        self.compaction.as_deref().map(CompactionTask::status)
    }

    fn agent_rows(&mut self) -> Option<(u64, Vec<AgentRow>)> {
        let snaps = self.subagents.panel_snapshots(Some(&self.parent_session));
        let version = self.subagents.version();
        if snaps.is_empty() {
            return Some((version, Vec::new()));
        }
        let mut rows = Vec::with_capacity(snaps.len() + 1);
        rows.push(AgentRow {
            id: "main".into(),
            session_id: self.parent_session.clone(),
            description: "Main session".into(),
            model: String::new(),
            activity: "ready".into(),
            actions: 0,
            context_used: self.main_context_used,
            context_window: Some(self.main_context_window),
            total_tokens: 0,
            elapsed_ms: 0,
            wait_elapsed_ms: 0,
            slot_in_use: None,
            slot_limit: None,
            queue_position: None,
            status: AgentRowStatus::Idle,
            is_main: true,
        });
        for snap in snaps {
            rows.push(snapshot_to_row(snap));
        }
        Some((version, rows))
    }

    fn slot_summary(&mut self) -> Vec<SlotSummaryRow> {
        slot_summary_rows(&self.subagents)
    }

    fn has_pending_approval(&mut self) -> bool {
        self.subagents
            .has_pending_approval(Some(&self.parent_session))
    }

    fn has_pending_completion(&mut self) -> bool {
        self.deliver
            && self
                .subagents
                .has_pending_completions(Some(&self.parent_session))
    }

    fn background_foreground(&mut self) -> usize {
        self.subagents.background_all_foreground()
    }

    fn cancel_background(&mut self) -> bool {
        let Some(task) = self.compaction.as_deref_mut() else {
            return false;
        };
        if task.finished() {
            return false;
        }
        task.cancel();
        true
    }
}

pub(super) fn slot_summary_rows(subagents: &SubagentManager) -> Vec<SlotSummaryRow> {
    subagents
        .slot_summary()
        .into_iter()
        .map(|s| SlotSummaryRow {
            endpoint_key: s.endpoint_key,
            in_use: s.in_use,
            limit: s.limit,
            queued: s.queued,
        })
        .collect()
}

pub(super) fn snapshot_to_row(snap: SubagentSnapshot) -> AgentRow {
    let status = match snap.status {
        SubagentStatus::WaitingForSlot => AgentRowStatus::WaitingForSlot,
        SubagentStatus::Running => AgentRowStatus::Running,
        SubagentStatus::WaitingApproval => AgentRowStatus::WaitingApproval,
        SubagentStatus::Failed => AgentRowStatus::Failed,
        SubagentStatus::Stopped => AgentRowStatus::Stopped,
        SubagentStatus::Completed => AgentRowStatus::Idle,
    };
    AgentRow {
        id: snap.call_id,
        session_id: snap.session_id,
        description: snap.description,
        model: snap.model,
        activity: snap.activity,
        actions: snap.actions,
        context_used: snap.context_used,
        context_window: snap.context_window,
        total_tokens: snap.total_tokens,
        elapsed_ms: snap.elapsed_ms,
        wait_elapsed_ms: snap.wait_elapsed_ms,
        slot_in_use: snap.slot_in_use,
        slot_limit: snap.slot_limit,
        queue_position: snap.queue_position,
        status,
        is_main: false,
    }
}

/// Merge live subagent state with durable `subagent_sessions` rows for `/tasks`.
pub(super) fn build_task_entries(
    store: &Store,
    subagents: &SubagentManager,
    parent_session: &str,
) -> Result<Vec<TaskEntry>> {
    let live = subagents.snapshots_for_parent(parent_session);
    let mut by_session: HashMap<String, SubagentSnapshot> = live
        .into_iter()
        .map(|s| (s.session_id.clone(), s))
        .collect();

    let records = store.list_subagents(parent_session)?;
    let mut entries = Vec::with_capacity(records.len().max(by_session.len()));
    for rec in records {
        if let Some(snap) = by_session.remove(&rec.session_id) {
            entries.push(entry_from_snapshot(snap));
        } else {
            entries.push(TaskEntry {
                call_id: rec.call_id,
                session_id: rec.session_id,
                description: rec.description,
                model: rec.model,
                status_label: rec.status.as_str().replace('_', " "),
                is_active: rec.status.is_active(),
                actions: rec.actions,
                context_used: rec.context_used,
                context_window: rec.context_window,
                total_tokens: rec.total_tokens,
                elapsed_ms: rec.elapsed_ms,
                summary: rec.summary,
                error: rec.error,
            });
        }
    }
    for (_, snap) in by_session {
        entries.push(entry_from_snapshot(snap));
    }
    Ok(entries)
}

fn entry_from_snapshot(snap: SubagentSnapshot) -> TaskEntry {
    TaskEntry {
        call_id: snap.call_id,
        session_id: snap.session_id,
        description: snap.description,
        model: snap.model,
        status_label: snap.status.as_str().replace('_', " "),
        is_active: snap.status.is_active(),
        actions: snap.actions,
        context_used: snap.context_used,
        context_window: snap.context_window,
        total_tokens: snap.total_tokens,
        elapsed_ms: snap.elapsed_ms,
        summary: snap.summary,
        error: snap.error,
    }
}

pub(super) fn handle_tasks_command(
    agent: &Agent<Endpoint>,
    store: &Store,
    subagents: &Arc<SubagentManager>,
    plain: bool,
) -> Result<()> {
    let entries = build_task_entries(store, subagents, &agent.session)?;
    match browse_tasks(&entries, plain)? {
        TasksOutcome::Close => Ok(()),
        TasksOutcome::Stop(id) => {
            if subagents.stop(&agent.session, &id) {
                tui_println!("\n  Stopped subagent.");
            }
            Ok(())
        }
        TasksOutcome::Inspect(session_id) => {
            inspect_subagent_transcript(agent, store, subagents, &session_id, plain)
        }
    }
}

pub(super) fn inspect_subagent_transcript(
    agent: &Agent<Endpoint>,
    store: &Store,
    subagents: &Arc<SubagentManager>,
    session_id: &str,
    plain: bool,
) -> Result<()> {
    let entries = build_task_entries(store, subagents, &agent.session)?;
    let meta = entries.into_iter().find(|e| e.session_id == session_id);
    let history = store.history_messages(session_id)?;
    let messages: Vec<(String, String)> = history
        .into_iter()
        .filter(|m| m.role != Role::System)
        .map(|m| {
            let role = match m.role {
                Role::User => "User".to_owned(),
                Role::Assistant => "Assistant".to_owned(),
                Role::Tool => format!("Tool {}", m.tool_call_id.as_deref().unwrap_or("")),
                Role::System => "System".to_owned(),
            };
            let mut body = m.content.unwrap_or_default();
            if !m.tool_calls.is_empty() {
                let calls: Vec<String> = m
                    .tool_calls
                    .iter()
                    .map(|c| format!("{}({})", c.function.name, c.function.arguments))
                    .collect();
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(&calls.join("\n"));
            }
            (role, body)
        })
        .collect();

    let (
        call_id,
        description,
        model,
        status_label,
        is_active,
        actions,
        context_used,
        context_window,
        total_tokens,
        elapsed_ms,
    ) = match meta {
        Some(m) => (
            m.call_id,
            m.description,
            m.model,
            m.status_label,
            m.is_active,
            m.actions,
            m.context_used,
            m.context_window,
            m.total_tokens,
            m.elapsed_ms,
        ),
        None => (
            session_id.to_owned(),
            format!("Subagent {}", builder::terminal::ui::short_id(session_id)),
            agent.profile.model.clone(),
            "completed".to_owned(),
            false,
            0,
            0,
            None,
            0,
            0,
        ),
    };

    let view = TranscriptView {
        session_id: session_id.to_owned(),
        call_id,
        description: description.clone(),
        model,
        status_label,
        is_active,
        actions,
        context_used,
        context_window,
        total_tokens,
        elapsed_ms,
        messages,
    };

    match view_transcript(&view, plain)? {
        TranscriptOutcome::Close => Ok(()),
        TranscriptOutcome::Stop(id) => {
            if subagents.stop(&agent.session, &id) {
                tui_println!("\n  Stopped subagent.");
            }
            Ok(())
        }
        TranscriptOutcome::SendMessage {
            session_id,
            message,
        } => {
            let endpoint_key = agent.profile.endpoint_key();
            let gate_active = subagents.is_endpoint_gate_managed(&endpoint_key);
            let resolved = subagents.resolve_subagent_model(
                &endpoint_key,
                &agent.profile.model,
                gate_active,
                None,
            );
            let profile = if resolved.model != agent.profile.model {
                agent.profile.effective_for_model(&resolved.model)
            } else {
                agent.profile.clone()
            };
            if let Some(provider) = agent.provider.background_provider(&profile)? {
                let child_store = store.reopen()?;
                subagents.send_followup_message(
                    child_store,
                    FollowupSubagentRequest {
                        parent_session: agent.session.clone(),
                        child_session: session_id,
                        description,
                        message,
                        profile,
                        workspace: agent.workspace.clone(),
                        tool_filter: agent.tool_filter.clone(),
                        provider,
                        gate_active,
                    },
                )?;
                tui_println!("\n  Sent follow-up message to subagent (running in background).");
            }
            Ok(())
        }
    }
}
