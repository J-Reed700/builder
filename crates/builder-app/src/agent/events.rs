//! Transport-neutral runtime events and interactive ports consumed by application adapters.
use builder_provider::Event;

/// Transport-neutral port through which the `ask_user` tool collects
/// structured clarification answers from an interactive user.
///
/// Interactive frontends (such as the terminal REPL) attach an implementation
/// on [`super::Agent`] via [`super::Agent::with_question_handler`] or
/// [`super::Agent::set_question_handler`]. Headless, non-interactive, and
/// subagent runs leave it unset, omitting `ask_user` from their tool schema
/// and failing gracefully if invoked.
pub trait UserQuestionHandler: Send + Sync {
    fn ask_user(
        &self,
        questions: &[builder_tools::UserQuestion],
    ) -> anyhow::Result<Vec<builder_tools::UserQuestionAnswer>>;
}

#[derive(Debug)]
pub enum AgentEvent {
    Model(Event),
    /// Token usage from an auxiliary internal call (compaction fragments,
    /// source-backed user memory extraction). Already persisted to the session
    /// usage ledger; kept separate from `AgentEvent::Model(Event::Usage)` so
    /// auxiliary calls never overwrite main-turn context meters or telemetry.
    AuxiliaryUsage {
        /// The model that answered, which can be the utility target's.
        model: String,
        /// Whether it runs on a local endpoint, which is what prices it.
        local: bool,
        usage: builder_core::domain::protocol::Usage,
    },
    /// Canonical context-window accounting updated (request prepared, trimmed,
    /// calibrated, compacting, compacted, or model/profile/phase switched).
    ContextUpdated(builder_core::domain::context::ContextAccounting),
    /// The calibrated size of the request about to be sent: the estimate,
    /// adjusted by the session's last accepted usage report when there is one.
    PromptSize {
        tokens: usize,
    },
    /// Why an automatic compaction was triggered. The terms are reported
    /// separately because the schema, images, and output reservations, not the
    /// conversation alone, are usually what crosses the threshold. Sizes here
    /// and in `Compacting`/`Compacted` are calibrated by the session's last
    /// usage report when there is one (with images unscaled), so they agree
    /// with each other and with [`Self::ContextUpdated`].
    AutoCompact {
        /// Calibrated tokens of conversation text and sent reasoning.
        conversation: usize,
        /// Unscaled image tokens (outside text-density calibration).
        images: usize,
        /// Calibrated tokens of tool definitions and runtime packets.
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
        /// `true` when retrying a compaction summary fragment; `false` for a
        /// normal assistant turn response.
        compacting: bool,
    },
    SummaryRecovery {
        size: usize,
        limit: usize,
    },
    /// Consecutive tool failures triggered corrective guidance.
    ExplorationRecovery {
        calls: usize,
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
    /// The server is loading `model` before the next request, which can take
    /// minutes. [`Self::PhaseRouted`] follows once it is in use.
    ModelLoading {
        model: String,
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
        /// Effective context window of the newly active model.
        context_tokens: usize,
        /// Reasoning effort of the newly active profile, if configured.
        effort: Option<String>,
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
    /// Queued on an endpoint concurrency slot before model execution starts.
    WaitingForSlot {
        in_use: usize,
        limit: usize,
        queue_position: usize,
    },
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
    /// that is still waiting for a slot or its first byte.
    pub fn is_live(&self) -> bool {
        !matches!(self, Self::Waiting | Self::WaitingForSlot { .. })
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
