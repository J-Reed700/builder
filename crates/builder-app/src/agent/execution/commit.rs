//! Durable tool result commitment and turn file checkpoint recording.

use super::Admitted;
use crate::agent::{Agent, AgentEvent};
use anyhow::Result;
use builder_core::domain::{
    execution::{ExecutionRepository, ToolOutcome},
    session::{FileCheckpointRepository, JournalRepository, TurnFileCheckpointInput},
};
use builder_provider::Provider;
use builder_tools::{Action, FileChange, FileMutationRecord, Workspace};

/// One file edit to record as an undo checkpoint.
pub(super) struct FileEdit<'a> {
    path: &'a str,
    existed: bool,
    backup_path: Option<&'a str>,
    before_sha256: Option<&'a str>,
    after_sha256: Option<&'a str>,
}

impl<'a> From<&'a FileMutationRecord> for FileEdit<'a> {
    fn from(record: &'a FileMutationRecord) -> Self {
        Self {
            path: &record.relative_path,
            existed: record.existed,
            backup_path: record.backup_path.as_deref(),
            before_sha256: record.before_sha256.as_deref(),
            after_sha256: Some(&record.after_sha256),
        }
    }
}

impl<P: Provider> Agent<P> {
    /// Record `edits` as undo checkpoints of the latest user turn and protect
    /// their backups from pruning. Returns a warning naming every edit that
    /// `/undo` will not cover, so a failure to record is never silent.
    pub(super) fn record_checkpoints<'a>(
        &self,
        store: &mut (impl JournalRepository + FileCheckpointRepository),
        edits: impl Iterator<Item = FileEdit<'a>>,
    ) -> Option<String> {
        let edits: Vec<_> = edits.collect();
        if edits.is_empty() {
            return None;
        }
        let turn_id = match store.latest_user_seq(&self.session) {
            Ok(turn_id) if turn_id > 0 => turn_id,
            // Tools only run in answer to a user message, so this is not
            // expected; if it ever happens the edits are uncovered, not hidden.
            Ok(_) => return Some(uncovered_all(&edits, "the session has no user turn")),
            Err(error) => return Some(uncovered_all(&edits, &format!("{error:#}"))),
        };
        let mut failures = Vec::new();
        for edit in &edits {
            if let Err(error) = store.record_turn_file_checkpoint(&TurnFileCheckpointInput {
                session_id: &self.session,
                turn_id,
                path: edit.path,
                existed: edit.existed,
                backup_path: edit.backup_path,
                before_sha256: edit.before_sha256,
                after_sha256: edit.after_sha256,
            }) {
                failures.push((edit.path, format!("{error:#}")));
            }
        }
        if let Ok(referenced) = store.backups_to_keep(&self.session) {
            self.workspace.set_protected_backups(referenced.clone());
            let _ = self.workspace.prune_backups(&referenced);
        }
        (!failures.is_empty()).then(|| {
            failures
                .iter()
                .map(|(path, reason)| uncovered(path, reason))
                .collect::<Vec<_>>()
                .join("\n")
        })
    }

    /// Durably record one result, in call order, then report it.
    pub(super) fn commit(
        &self,
        store: &mut dyn ExecutionRepository,
        entry: Admitted<'_>,
        result: String,
        outcome: ToolOutcome,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<()> {
        let Admitted {
            call,
            action,
            detail,
            pre_context,
            feedback,
            ..
        } = entry;
        let combined_feedback = match (pre_context, feedback) {
            (Some(pre), Some(post)) => {
                Some(format!("[hook:pre_tool_use context]\n{pre}\n\n{post}"))
            }
            (Some(pre), None) => Some(format!("[hook:pre_tool_use context]\n{pre}")),
            (None, Some(post)) => Some(post),
            (None, None) => None,
        };
        let is_research = matches!(&action, Ok(Action::Research { .. }));
        // A research record is JSON that is read back, so its hook feedback
        // goes inside it; any other result carries the feedback after it.
        let result = match (
            is_research
                .then(|| serde_json::from_str::<serde_json::Value>(&result).ok())
                .flatten(),
            combined_feedback,
        ) {
            (Some(mut value), feedback) if value["builder_research"] == 1 => {
                value["record_id"] = serde_json::json!(format!("{}:{}", self.session, call.id));
                if let Some(feedback) = feedback {
                    value["hook_feedback"] = serde_json::json!(feedback);
                }
                serde_json::to_string(&value)?
            }
            (_, Some(feedback)) => Workspace::with_post_feedback(result, &feedback),
            (_, None) => result,
        };
        store.complete_tool_with_outcome(&self.session, &call.id, &result, outcome)?;
        let failed = matches!(
            outcome,
            ToolOutcome::Failed | ToolOutcome::Denied | ToolOutcome::Uncertain
        ) || (is_research
            && serde_json::from_str::<serde_json::Value>(&result)
                .is_ok_and(|value| value["passed"] == false || value["verdict"] == "needs_work"));
        let name = call.function.name.clone();
        let change = action
            .as_ref()
            .ok()
            .filter(|_| !failed)
            .and_then(|action| FileChange::after(action, &self.workspace))
            .map(Box::new);
        emit(AgentEvent::ToolFinished {
            note: if failed {
                builder_tools::failure_note(&name, &result)
            } else {
                builder_tools::result_note(&name, &result)
            },
            name,
            detail,
            failed,
            change,
        });
        if outcome == ToolOutcome::Succeeded
            && let Ok(Action::TodoWrite { todos }) = action
        {
            emit(AgentEvent::TodosUpdated(todos));
        }
        Ok(())
    }
}

fn uncovered(path: &str, reason: &str) -> String {
    format!(
        "WARNING: /undo will not restore {path}: its checkpoint could not be recorded ({reason})."
    )
}

fn uncovered_all(edits: &[FileEdit<'_>], reason: &str) -> String {
    edits
        .iter()
        .map(|edit| uncovered(edit.path, reason))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A tool result followed by any warnings about its side effects.
pub(super) fn with_warnings(result: String, warnings: &[String]) -> String {
    if warnings.is_empty() {
        result
    } else {
        format!("{result}\n\n{}", warnings.join("\n"))
    }
}
