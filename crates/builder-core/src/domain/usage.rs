//! What a session has used of its models: the latest server-counted prompt
//! size per endpoint and model, which context calibration starts from, and the
//! ledger of calls and tokens per model that `/cost` reports.
//! [`UsageRepository`] is the port the application keeps them through.
use crate::domain::protocol::Usage;
use anyhow::Result;

/// How the server counted one request, against Builder's estimate of its parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageSample {
    /// Estimated tokens of the history as sent.
    pub conversation: usize,
    /// Estimated tokens of the rest of the request: tool definitions, runtime
    /// packets and notices.
    pub overhead: usize,
    /// The prompt token count that calibration reproduces for
    /// `conversation + overhead`: the server's report after the caller's
    /// partial-report and over-report guards and its ratchet.
    pub accepted: usize,
}

/// What one model has used in a session so far.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelUsage {
    pub model: String,
    pub calls: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
}

/// Usage samples and the per-model ledger of each session. Samples survive
/// rebuilding an agent, resuming a session or switching models back and forth;
/// a subagent's usage is added to its parent's ledger.
pub trait UsageRepository {
    /// The session's latest sample counted by `source`, an opaque endpoint and
    /// model identity. Samples of other sources, such as the model before a
    /// switch, are kept apart and never read here.
    ///
    /// `None` also covers a damaged sample. An `Err` means the sample could
    /// not be read at all (a busy database, a value of the wrong type), so the
    /// stored sample may be intact.
    fn usage_sample(&self, session: &str, source: &str) -> Result<Option<UsageSample>>;
    /// Replace the session's sample counted by `source`, leaving the samples of
    /// its other sources alone.
    fn save_usage_sample(&mut self, session: &str, source: &str, sample: UsageSample)
    -> Result<()>;
    /// Add one response from `model` to the session's ledger.
    fn record_usage(&mut self, session: &str, model: &str, usage: &Usage) -> Result<()>;
    /// The session's ledger, one entry per model, in model order.
    fn session_usage(&self, session: &str) -> Result<Vec<ModelUsage>>;
}
