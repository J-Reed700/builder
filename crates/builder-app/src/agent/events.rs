//! Transport-neutral runtime events consumed by application adapters.
use builder_provider::Event;

#[derive(Debug)]
pub enum AgentEvent {
    Model(Event),
    /// The calibrated size of the request about to be sent: the estimate,
    /// adjusted by the session's last accepted usage report when there is one.
    PromptSize {
        tokens: usize,
    },
    /// Why an automatic compaction was triggered. The terms are reported
    /// separately because the schema and output reservations, not the
    /// conversation alone, are usually what crosses the threshold. Sizes here
    /// and in `Compacting`/`Compacted` are calibrated by the session's last
    /// usage report when there is one, so they agree with each other.
    AutoCompact {
        /// Tokens of conversation history.
        conversation: usize,
        /// Tokens of tool definitions and runtime packets.
        overhead: usize,
        reserved: usize,
        threshold: usize,
        context_tokens: usize,
    },
    /// Outbound history was trimmed to fit under the compaction threshold:
    /// superseded reads and aged outputs were folded in the request only, and
    /// the saved history keeps them whole. Sent once per stretch over the
    /// threshold, with calibrated sizes like `AutoCompact`'s.
    ContextTrimmed {
        /// Tokens of conversation history before and after trimming.
        before: usize,
        after: usize,
        superseded_reads: usize,
        folded_outputs: usize,
    },
    Compacting {
        before: usize,
        context_tokens: usize,
    },
    Compacted {
        before: usize,
        after: usize,
        context_tokens: usize,
    },
    /// Estimated summarization progress across all fragments, 0.0 to 1.0.
    CompactionProgress {
        fraction: f64,
        fragment: usize,
        stage: SummaryStage,
    },
    OutputRecovery {
        budget: usize,
    },
    SummaryRecovery {
        size: usize,
        limit: usize,
    },
    /// Consecutive tool failures triggered corrective guidance.
    ExplorationRecovery {
        calls: usize,
    },
    /// The model reached the progress check without new evidence or a file
    /// change and was nudged to commit. Repeats at each further multiple.
    ProgressNudge {
        calls: usize,
        /// Current todo item and item count, when a list is active.
        step: Option<(usize, usize)>,
        /// Reads of a file that was already read since the last file change.
        repeated_reads: usize,
        /// The nudge recommended writing a todo list.
        planning: bool,
    },
    MemoryNotice(String),
    /// The runtime told the model it is repeating itself. The user sees the
    /// same warning, so a developing loop is visible before the guard stops it.
    RepetitionNotice {
        name: String,
        count: usize,
        limit: usize,
    },
    ToolStarted {
        name: String,
        detail: String,
    },
    ToolFinished {
        name: String,
        detail: String,
        note: Option<String>,
        failed: bool,
    },
    /// The current todo item went too long without a file change, so Builder
    /// narrowed the tools to finishing it. Emitted once per stage per run.
    EditFocus {
        calls: usize,
        /// Item number and list length.
        step: (usize, usize),
        /// `read_file` is still offered.
        reads: bool,
    },
    /// A todo list was recorded. Emitted after its `ToolFinished`.
    TodosUpdated(builder_core::domain::todo::List),
    /// Swap-minimizing macro-phase router switched active model or profile.
    PhaseRouted {
        phase: super::MacroPhase,
        profile: String,
        model: String,
        /// Only the model changed on the endpoint already in use; otherwise
        /// the agent moved to another profile or endpoint.
        same_endpoint: bool,
        reason: super::TransitionReason,
    },
    /// Automated `/plan execute --auto` Implement <-> Review workflow advanced
    /// or completed.
    WorkflowStageChanged {
        stage: String,
        cycle: u8,
        max_cycles: u8,
        detail: String,
    },
    /// What a running subagent is doing now. Streamed model data is reported
    /// at most about once a second; finished tool calls always are.
    SubagentProgress {
        call_id: String,
        session_id: Option<String>,
        description: String,
        model: String,
        actions: usize,
        /// Model rounds started.
        round: usize,
        /// Its tools are done and the model is writing its report.
        reporting: bool,
        /// Calibrated prompt size of the subagent's latest request.
        context_used: usize,
        /// Effective context window of the subagent's model, when known.
        context_window: Option<usize>,
        /// Cumulative prompt + output tokens consumed by this subagent.
        total_tokens: u64,
        /// Elapsed wall-clock time since the subagent started, in milliseconds.
        elapsed_ms: u64,
        activity: SubagentActivity,
    },
    /// Lifecycle notice about background subagents (e.g. moved to background,
    /// waiting for active subagents before switching models).
    SubagentNotice(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum SubagentActivity {
    /// One of its tool calls finished.
    Tool {
        name: String,
        detail: String,
    },
    /// A model request is sent and nothing has come back yet.
    Waiting,
    /// The server is processing the request's prompt.
    Reading {
        processed: u64,
        total: u64,
    },
    Thinking,
    /// The model is writing tool calls.
    Preparing,
    /// The model is writing prose, usually its report.
    Writing,
    /// Summarizing its own context, 0.0 to 1.0.
    Compacting {
        fraction: f64,
    },
}

impl SubagentActivity {
    /// Whether this update means data just arrived, as opposed to a request
    /// that is still waiting for its first byte.
    pub fn is_live(&self) -> bool {
        !matches!(self, Self::Waiting)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SummaryStage {
    /// Request sent; the server has not reported anything yet.
    Waiting,
    /// The server is processing the fragment's prompt.
    Reading { processed: u64, total: u64 },
    /// The model is producing the handoff. Hidden reasoning is counted apart
    /// from handoff text, and `expected` is the size the estimate runs against.
    Writing {
        summary_bytes: usize,
        reasoning_bytes: usize,
        expected: usize,
    },
}
