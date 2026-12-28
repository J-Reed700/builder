//! Typed tool registry, workspace boundaries, and bounded execution.

mod jsonrpc;
mod registry;
mod safe_io;
mod text;
mod workspace;

pub mod code;
pub mod command_words;
pub mod extensions;
pub mod security;

pub use extensions::hooks::{
    HookConfig, HookContext, HookEvent, HookRunner, LifecycleHook, LifecycleHookOutput,
    LifecycleOutcome, PostToolOutput, PreToolDecision,
};
pub use registry::action::{
    Action, MAX_EDITS, PHASE_HANDOFF_TOOL, PhaseHandoffOutcome, REVIEW_TOOL, Risk,
    SUBAGENT_DESCRIPTION_BYTES, SUBAGENT_EVIDENCE, SUBAGENT_PROMPT_BYTES, SUBAGENT_TOOL,
};
pub use registry::display::{call_summary, result_note};
pub use registry::memory::{
    definitions as memory_definitions, read_definitions as memory_read_definitions,
};
pub(crate) use registry::schema;
pub use registry::{
    definitions, definitions_with_pipeline, definitions_with_pipeline_and_phase,
    phase_handoff_definition, review_definition,
};
pub use security::sandbox::SandboxPolicy;
pub use text::nearest;
pub use workspace::{
    BACKUPS_REL_DIR, BackupPruneStats, BackupRetentionPolicy, BgJobInfo, BgJobStatus,
    BgShellManager, DEFAULT_MAX_BACKUP_BYTES, DEFAULT_MAX_BACKUP_COUNT, FileEdit,
    FileMutationRecord, MAX_FILE, MAX_PATCH_EDITS, PreToolEffect, Recorded, SPILL_THRESHOLD_BYTES,
    ShellFailure, ShellFailureKind, SpilledOutput, Workspace, WorkspacePolicy, diagnostics,
    hashline, is_sensitive_path, validate_backup_path,
};
