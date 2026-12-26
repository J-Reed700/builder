//! Post-run subagent finalization and worktree handoff shared by direct
//! foreground delegation and managed subagent workers.

use super::{
    report::{WorktreeReport, clip, describe_apply, evidence},
    spec::{MAX_REPORT_BYTES, MAX_WORKTREE_REPORT_BYTES},
};
use crate::agent::worktree::{ApplyOutcome, IsolatedWorktree, WorktreeFileCheckpoint};
use anyhow::Result;
use builder_core::domain::{
    execution::ToolOutcome,
    protocol::Message,
    session::{FileCheckpointRepository, JournalRepository, TurnFileCheckpointInput},
    subagent::SubagentStatus,
};

/// Finalized result of a subagent run (read-only or worktree, foreground or
/// background).
pub(crate) struct Finalized {
    pub status: SubagentStatus,
    pub report: String,
    pub outcome: ToolOutcome,
    pub summary_source: Option<String>,
    pub error: Option<String>,
}

/// How subagent finalization handles failed post-run reads (transcript or
/// worktree changes/diff) and runs that stopped before reporting with nothing
/// gathered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FinalizePolicy {
    /// Direct foreground delegation calls propagate post-run read errors and
    /// unreported-child errors directly to fail the parent's tool call.
    Strict,
    /// Managed workers (including foreground managed workers that may detach
    /// to the background via Ctrl+B) treat failed post-run reads as empty and
    /// convert unreported stops into a failed [`Finalized`] outcome so the
    /// worker's report and completion are never discarded.
    Lenient,
}

/// A read of what a finished child left behind: its transcript, or its
/// worktree's changes and diff. Under [`FinalizePolicy::Strict`] a failed read
/// fails the parent's tool call. Under [`FinalizePolicy::Lenient`] a managed
/// worker's report is all that survives its run, so a failed read counts as
/// empty and the report is kept.
fn read_left_behind<T: Default>(policy: FinalizePolicy, read: Result<T>) -> Result<T> {
    match policy {
        FinalizePolicy::Strict => read,
        FinalizePolicy::Lenient => Ok(read.unwrap_or_default()),
    }
}

/// The end of a child that stopped before reporting and gathered nothing to
/// return. Under [`FinalizePolicy::Strict`] the parent's tool call fails with
/// `error` under `stopped`. Under [`FinalizePolicy::Lenient`] `error` is
/// recorded as it is, and the report says what stopped.
fn unreported(
    policy: FinalizePolicy,
    stopped: &'static str,
    error: anyhow::Error,
) -> Result<Finalized> {
    match policy {
        FinalizePolicy::Strict => Err(error.context(stopped)),
        FinalizePolicy::Lenient => {
            let reason = format!("{error:#}");
            Ok(Finalized {
                status: SubagentStatus::Failed,
                report: format!("ERROR: {stopped}: {reason}"),
                outcome: ToolOutcome::Failed,
                summary_source: None,
                error: Some(reason),
            })
        }
    }
}

/// Format a read-only subagent's report, falling back to gathered evidence when
/// the child ran tools before stopping. `history` reads the child's
/// transcript, which only that evidence needs. `policy` decides what a failed
/// read, or a child that stopped before reporting or making any tool calls,
/// does ([`read_left_behind`], [`unreported`]).
pub(crate) fn finalize_readonly_outcome(
    policy: FinalizePolicy,
    description: &str,
    session: &str,
    calls: usize,
    written: Result<String>,
    history: impl FnOnce() -> Result<Vec<Message>>,
) -> Result<Finalized> {
    match written {
        Ok(report) => {
            let trimmed = report.trim().to_owned();
            let short = crate::short_id(session);
            let full = format!(
                "Subagent report · {} · {calls} tool calls · session {short}\n\n{}",
                description.trim(),
                clip(&trimmed, MAX_REPORT_BYTES)
            );
            Ok(Finalized {
                status: SubagentStatus::Completed,
                report: full,
                outcome: ToolOutcome::Succeeded,
                summary_source: Some(trimmed),
                error: None,
            })
        }
        // Minutes of gathered evidence are worth more to the parent than
        // an error, so a missing report never discards them.
        Err(error) if calls > 0 => {
            let reason = format!("{error:#}");
            let history = read_left_behind(policy, history())?;
            let body = clip(
                &evidence(description, session, calls, &reason, &history),
                MAX_REPORT_BYTES,
            );
            Ok(Finalized {
                status: SubagentStatus::Failed,
                report: body,
                outcome: ToolOutcome::Failed,
                summary_source: None,
                error: Some(reason),
            })
        }
        Err(error) => unreported(policy, "Subagent stopped before reporting", error),
    }
}

/// Inputs for finalizing a completed worktree-isolated subagent run.
pub(crate) struct WorktreeFinalizeInput<'a> {
    /// Decides what a failed read, or a child that stopped with nothing to
    /// return, does ([`read_left_behind`], [`unreported`]).
    pub policy: FinalizePolicy,
    pub description: &'a str,
    pub session: &'a str,
    pub parent_session: &'a str,
    pub calls: usize,
    pub apply_patch: bool,
    pub parent_workspace: &'a builder_tools::Workspace,
}

/// Capture worktree diff, optionally apply changes with undo checkpoints, clean
/// up the worktree, and render the bounded report. Shared by direct foreground
/// calls and managed workers so security redaction, apply gating, and cleanup
/// cannot diverge.
pub(crate) async fn finalize_worktree_outcome(
    input: WorktreeFinalizeInput<'_>,
    child_store: &mut (impl JournalRepository + FileCheckpointRepository),
    worktree: &mut IsolatedWorktree,
    written: Result<String>,
) -> Result<Finalized> {
    let changed_files = read_left_behind(input.policy, worktree.changed_files())?;
    let raw_diff = read_left_behind(input.policy, worktree.diff())?;
    let redacted_diff = builder_tools::security::redact::redact_secrets(&raw_diff);

    let finished = written.is_ok();
    let (prefix, summary_body, err_msg) = match written {
        Ok(report) => (
            "Subagent report",
            clip(report.trim(), MAX_REPORT_BYTES),
            None,
        ),
        Err(error) if input.calls > 0 || !changed_files.is_empty() => {
            let reason = format!("{error:#}");
            let history =
                read_left_behind(input.policy, child_store.history_messages(input.session))?;
            (
                builder_tools::SUBAGENT_EVIDENCE,
                evidence(
                    input.description,
                    input.session,
                    input.calls,
                    &reason,
                    &history,
                ),
                Some(reason),
            )
        }
        Err(error) => {
            let _ = worktree.cleanup();
            return unreported(
                input.policy,
                "Worktree subagent stopped before reporting",
                error,
            );
        }
    };

    // From here on nothing returns early: a refused or failed apply or
    // cleanup is reported next to the child's own report and diff. A child
    // that never produced a report is unfinished, so its changes are only
    // shown, never applied.
    let apply = if !input.apply_patch || changed_files.is_empty() {
        ApplyOutcome::default()
    } else if finished {
        apply_worktree_changes(
            input.parent_workspace,
            input.parent_session,
            child_store,
            worktree,
        )
        .await
    } else {
        ApplyOutcome {
            error: Some(anyhow::anyhow!(
                "the subagent stopped before reporting, so its unfinished changes were not applied"
            )),
            ..ApplyOutcome::default()
        }
    };
    let mut warnings = apply.warnings.clone();
    if let Err(error) = worktree.cleanup() {
        warnings.push(format!(
            "Worktree cleanup failed ({error:#}); remove {} manually.",
            worktree.path().display()
        ));
    }

    let outcome = match (&apply.error, apply.applied.is_empty()) {
        (_, false) => ToolOutcome::Changed,
        (Some(_), true) => ToolOutcome::Failed,
        (None, true) => ToolOutcome::Succeeded,
    };
    let report = WorktreeReport {
        header_prefix: prefix,
        description: input.description.trim(),
        calls: input.calls,
        session: input.session,
        summary: &summary_body,
        changed_files: &changed_files,
        diff: &redacted_diff,
        apply: describe_apply(input.apply_patch, &changed_files, &apply),
        warnings: &warnings,
    };
    let status = if finished && apply.error.is_none() {
        SubagentStatus::Completed
    } else {
        SubagentStatus::Failed
    };
    let error = err_msg.or_else(|| apply.error.as_ref().map(|e| format!("{e:#}")));
    let report = clip(&report.render(), MAX_WORKTREE_REPORT_BYTES);
    Ok(Finalized {
        status,
        report,
        outcome,
        summary_source: Some(summary_body),
        error,
    })
}

pub(super) async fn apply_worktree_changes(
    parent_workspace: &builder_tools::Workspace,
    parent_session: &str,
    store: &mut (impl JournalRepository + FileCheckpointRepository),
    worktree: &IsolatedWorktree,
) -> ApplyOutcome {
    let refuse = |reason: String| ApplyOutcome {
        error: Some(anyhow::anyhow!(
            "no undo records can be saved ({reason}), so nothing was applied"
        )),
        ..ApplyOutcome::default()
    };
    let turn_id = match store.latest_user_seq(parent_session) {
        Ok(turn_id) if turn_id > 0 => turn_id,
        Ok(_) => return refuse("the session has no user turn".into()),
        Err(error) => return refuse(format!("{error:#}")),
    };
    let mut record = |checkpoint: &WorktreeFileCheckpoint| -> Result<()> {
        store.record_turn_file_checkpoint(&TurnFileCheckpointInput {
            session_id: parent_session,
            turn_id,
            path: &checkpoint.path,
            existed: checkpoint.existed,
            backup_path: checkpoint.backup_path.as_deref(),
            before_sha256: checkpoint.before_sha256.as_deref(),
            after_sha256: checkpoint.after_sha256.as_deref(),
        })?;
        let referenced = store.backups_to_keep(parent_session)?;
        parent_workspace.set_protected_backups(referenced);
        Ok(())
    };
    let outcome = worktree
        .apply_to_parent(parent_workspace, &mut record)
        .await;
    if let Ok(referenced) = store.backups_to_keep(parent_session) {
        let _ = parent_workspace.prune_backups(&referenced);
    }
    outcome
}
