//! Research and isolated-worktree subagents. Each runs a complete agent loop
//! in its own durable child session and hands back only its final report (plus
//! captured file changes and bounded diff for worktree mode), so broad
//! investigations or isolated edits never flood or corrupt the parent's context.

mod finalize;
mod progress;
mod report;
mod run;
mod spec;
#[cfg(test)]
mod tests;

pub(super) use finalize::{
    FinalizePolicy, WorktreeFinalizeInput, finalize_readonly_outcome, finalize_worktree_outcome,
};
pub(super) use progress::Progress;
pub(super) use report::{clip, final_answer};
pub(super) use run::conclude_child_run;
pub(crate) use spec::WorktreeSubagentRequest;
pub use spec::{Delegated, SYSTEM, WORKTREE_SYSTEM};
pub(super) use spec::{
    INSPECTION_TOOLS, IsolationSpec, MAX_REPORT_BYTES, ToolAllowlist, effective_isolation,
    isolation_spec_with_custom, prepare_child_profile, resolve_child_profile,
    validate_requested_model, validate_subagent_inputs,
};
