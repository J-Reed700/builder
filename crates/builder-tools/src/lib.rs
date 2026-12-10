//! Typed tool registry, workspace boundaries, and bounded execution.

mod action;
mod display;
mod memory;
mod registry;
mod text;
mod workspace;

pub mod code_index;
pub mod command_words;
pub mod env;
pub mod git_history;
pub mod hooks;
pub mod mcp;
pub mod permission_rules;
pub mod permission_warnings;
pub mod redact;
pub mod research;
pub mod sandbox;
pub mod semantic;
pub mod skills;

pub use action::{
    Action, MAX_EDITS, Replacement, Risk, SUBAGENT_DESCRIPTION_BYTES, SUBAGENT_EVIDENCE,
    SUBAGENT_PROMPT_BYTES, SUBAGENT_TOOL,
};
pub use display::{call_summary, result_note};
pub use hooks::{HookConfig, HookContext, HookRunner, PostToolOutput, PreToolDecision};
pub use memory::definitions as memory_definitions;
pub(crate) use registry::schema;
pub use registry::{definitions, definitions_with_pipeline, definitions_with_pipeline_and_phase};
pub use sandbox::SandboxPolicy;
pub use workspace::{
    BACKUPS_REL_DIR, BackupPruneStats, BackupRetentionPolicy, BgJobInfo, BgJobStatus,
    BgShellManager, DEFAULT_MAX_BACKUP_BYTES, DEFAULT_MAX_BACKUP_COUNT, FileMutationRecord,
    LineEdit, MAX_FILE, MAX_PATCH_EDITS, Recorded, SPILL_THRESHOLD_BYTES, ShellFailure,
    ShellFailureKind, SpilledOutput, Workspace, WorkspacePolicy, is_sensitive_path,
    validate_backup_path,
};
