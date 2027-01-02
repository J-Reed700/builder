//! Typed tool registry, workspace boundaries, and bounded execution.

mod jsonrpc;
mod paths;
mod process;
mod registry;
mod safe_io;
mod text;
mod workspace;

pub mod code;
pub mod command_words;
pub mod extensions;
pub mod security;
pub mod web;

pub use code::semantic::{LspOperation, LspQuery};
pub use extensions::hooks::{
    HookConfig, HookContext, HookEvent, HookRunner, LifecycleHook, LifecycleHookOutput,
    LifecycleOutcome, PostToolOutput, PreToolDecision,
};
pub use registry::action::{
    ASK_USER_TOOL, Action, MAX_EDITS, MAX_USER_QUESTION_OPTIONS, MAX_USER_QUESTIONS,
    PHASE_HANDOFF_TOOL, PhaseHandoffOutcome, REVIEW_TOOL, Risk, SUBAGENT_DESCRIPTION_BYTES,
    SUBAGENT_EVIDENCE, SUBAGENT_PROMPT_BYTES, SUBAGENT_TOOL, TOOL_NAMES, UserQuestion,
    UserQuestionAnswer, format_user_answers, validate_user_questions,
};
pub use registry::display::{SKIPPED, action_diff_note, call_summary, failure_note, result_note};
pub use registry::memory::{
    definitions as memory_definitions, read_definitions as memory_read_definitions,
};
pub(crate) use registry::schema;
pub use registry::{
    ask_user_definition, definitions, definitions_with_pipeline,
    definitions_with_pipeline_and_phase, offered_read_only, phase_handoff_definition,
    review_definition,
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
