//! Profile-local research policy. CLI updates and transient overrides share the
//! same typed decoder and validation; unknown keys never silently do nothing.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

/// Zero-sized marker for a retired configuration key: saved files containing
/// it still load, the value is discarded and never written back, and equality
/// ignores whether the retired key appeared on disk.
#[doc(hidden)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Retired;

impl<'de> Deserialize<'de> for Retired {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let _ = Option::<u64>::deserialize(deserializer)?;
        Ok(Self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PipelineSettings {
    pub enabled: bool,
    pub guidance: bool,
    pub planning: bool,
    pub observations: bool,
    pub symbols: bool,
    pub semantic: bool,
    pub hypotheses: bool,
    pub verification: bool,
    pub candidates: bool,
    pub review: bool,
    pub completion_gate: bool,
    /// Opt-in zero-LLM pre-completion gate for ordinary coding turns (pending
    /// current-turn todos, unverified code edits, unresolved failed tests).
    /// Off by default so finished answers are never silently discarded unless
    /// explicitly enabled.
    pub turn_completion_gate: bool,
    pub procedures: bool,
    pub auto_recall: bool,
    pub history: bool,
    pub analysis: bool,
    pub phase_routing: bool,
    pub code_index: bool,
    pub code_index_background: bool,
    pub code_index_watch: bool,
    pub code_index_semantic: bool,
    pub code_index_auto_context: bool,
    pub code_index_telemetry: bool,
    pub code_history: bool,
    pub todos: bool,
    pub subagents: bool,
    /// Tool calls without new inspection evidence or a file change after
    /// which a run counts as stalled for `routing.escalate_on_stall`. Only
    /// that opt-in routing reads it: the model's tools are never paused and
    /// its run is never ended on this count.
    pub progress_check_calls: usize,
    pub failure_check_calls: usize,
    pub identical_shell_calls: usize,
    pub tool_calls_per_response: usize,
    pub parallel_tools: usize,
    pub subagent_parallel: usize,
    pub completion_retries: usize,
    pub analysis_artifacts: usize,
    /// Seconds an analysis or review call may go without hearing from the
    /// model before it is abandoned. Silence, not duration: a slow model that
    /// keeps reporting progress is never cut off.
    pub analysis_timeout_secs: u64,
    pub analysis_output_tokens: usize,
    /// A cap in seconds on one shell or research command; 0, the default,
    /// sets none.
    pub command_timeout_secs: u64,
    pub semantic_timeout_secs: u64,
    pub diagnostic_wait_secs: u64,
    pub history_page_bytes: usize,
    pub history_search_results: usize,
    pub procedure_results: usize,
    pub retrieval_records: usize,
    pub code_index_max_files: usize,
    pub code_index_max_file_bytes: usize,
    pub code_index_max_bytes: usize,
    pub code_index_max_chunks: usize,
    pub code_index_refresh_secs: u64,
    pub code_index_debounce_ms: u64,
    pub code_index_embedding_timeout_secs: u64,
    pub code_index_embedding_batch: usize,
    pub code_search_results: usize,
    pub code_index_lexical_candidates: usize,
    pub code_index_exact_candidates: usize,
    pub code_index_dense_candidates: usize,
    pub code_index_history_results: usize,
    pub code_index_chunks_per_file: usize,
    pub code_index_auto_candidates: usize,
    pub code_index_auto_files: usize,
    pub code_index_min_similarity_percent: usize,
    pub code_index_graph_hops: usize,
    pub code_index_graph_symbols: usize,
    pub code_index_graph_candidates: usize,
    pub code_history_commits: usize,
    pub code_history_timeout_secs: u64,
    pub memory_min_similarity_percent: usize,
    pub memory_min_margin_percent: usize,
    /// Retired round budgets. Saved configurations still load, the values
    /// are ignored and never written back: a run continues until its work is
    /// done or the user stops it.
    #[doc(hidden)]
    #[serde(rename = "max_rounds", skip_serializing)]
    pub retired_max_rounds: Retired,
    #[doc(hidden)]
    #[serde(rename = "subagent_rounds", skip_serializing)]
    pub retired_subagent_rounds: Retired,
    /// Retired: failure recovery guides the model for as long as a failure
    /// streak lasts instead of ending the run after a set number of rounds.
    #[doc(hidden)]
    #[serde(rename = "failure_recovery_rounds", skip_serializing)]
    pub retired_failure_recovery_rounds: Retired,
    /// Retired: a model is no longer told to conclude without tools after a
    /// set number of calls without new evidence.
    #[doc(hidden)]
    #[serde(rename = "progress_recovery_rounds", skip_serializing)]
    pub retired_progress_recovery_rounds: Retired,
    /// Retired: a todo step that takes many calls no longer has search and
    /// reads paused until the model edits a file.
    #[doc(hidden)]
    #[serde(rename = "edit_focus_calls", skip_serializing)]
    pub retired_edit_focus_calls: Retired,
    /// Retired: a research snapshot hashes every source file, whatever its
    /// size and however many there are, instead of failing past a limit.
    #[doc(hidden)]
    #[serde(rename = "snapshot_max_files", skip_serializing)]
    pub retired_snapshot_max_files: Retired,
    #[doc(hidden)]
    #[serde(rename = "snapshot_max_file_bytes", skip_serializing)]
    pub retired_snapshot_max_file_bytes: Retired,
    #[doc(hidden)]
    #[serde(rename = "snapshot_max_bytes", skip_serializing)]
    pub retired_snapshot_max_bytes: Retired,
    /// Retired: candidate tests are not limited per user turn.
    #[doc(hidden)]
    #[serde(rename = "candidate_attempts", skip_serializing)]
    pub retired_candidate_attempts: Retired,
    /// Retired: a research review may run again after every fix, so a
    /// needs_work verdict never makes a verified finish impossible.
    #[doc(hidden)]
    #[serde(rename = "review_rounds", skip_serializing)]
    pub retired_review_rounds: Retired,
}
impl Default for PipelineSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            guidance: true,
            planning: true,
            observations: true,
            symbols: true,
            semantic: true,
            hypotheses: true,
            verification: true,
            candidates: true,
            review: true,
            completion_gate: true,
            turn_completion_gate: false,
            procedures: true,
            auto_recall: true,
            history: true,
            analysis: true,
            phase_routing: true,
            code_index: true,
            code_index_background: true,
            code_index_watch: true,
            code_index_semantic: true,
            code_index_auto_context: true,
            code_index_telemetry: true,
            code_history: true,
            todos: true,
            subagents: true,
            progress_check_calls: 12,
            failure_check_calls: 3,
            identical_shell_calls: 3,
            tool_calls_per_response: 128,
            parallel_tools: 8,
            subagent_parallel: 0,
            completion_retries: 2,
            analysis_artifacts: 4,
            analysis_timeout_secs: 45,
            analysis_output_tokens: 2048,
            command_timeout_secs: 0,
            semantic_timeout_secs: 20,
            diagnostic_wait_secs: 5,
            history_page_bytes: 8000,
            history_search_results: 16,
            procedure_results: 4,
            retrieval_records: 256,
            code_index_max_files: 20_000,
            code_index_max_file_bytes: 2 * 1024 * 1024,
            code_index_max_bytes: 64 * 1024 * 1024,
            code_index_max_chunks: 100_000,
            code_index_refresh_secs: 30,
            code_index_debounce_ms: 500,
            code_index_embedding_timeout_secs: 60,
            code_index_embedding_batch: 16,
            code_search_results: 10,
            code_index_lexical_candidates: 100,
            code_index_exact_candidates: 100,
            code_index_dense_candidates: 100,
            code_index_history_results: 20,
            code_index_chunks_per_file: 2,
            code_index_auto_candidates: 40,
            code_index_auto_files: 4,
            code_index_min_similarity_percent: 25,
            code_index_graph_hops: 2,
            code_index_graph_symbols: 16,
            code_index_graph_candidates: 80,
            code_history_commits: 500,
            code_history_timeout_secs: 5,
            memory_min_similarity_percent: 25,
            memory_min_margin_percent: 3,
            retired_max_rounds: Retired,
            retired_subagent_rounds: Retired,
            retired_failure_recovery_rounds: Retired,
            retired_progress_recovery_rounds: Retired,
            retired_edit_focus_calls: Retired,
            retired_snapshot_max_files: Retired,
            retired_snapshot_max_file_bytes: Retired,
            retired_snapshot_max_bytes: Retired,
            retired_candidate_attempts: Retired,
            retired_review_rounds: Retired,
        }
    }
}
/// Settings that no longer exist but may remain in saved configurations.
/// Removed settings and why. Saved configurations that still name one load
/// with the value ignored; setting one is refused with its reason.
const RETIRED: [(&str, &str); 10] = [
    ("max_rounds", RUNS_FINISH),
    ("subagent_rounds", RUNS_FINISH),
    ("failure_recovery_rounds", RUNS_FINISH),
    ("progress_recovery_rounds", NO_CALL_COUNT),
    ("edit_focus_calls", NO_CALL_COUNT),
    ("snapshot_max_files", WHOLE_SNAPSHOT),
    ("snapshot_max_file_bytes", WHOLE_SNAPSHOT),
    ("snapshot_max_bytes", WHOLE_SNAPSHOT),
    (
        "candidate_attempts",
        "candidate tests are not limited per turn",
    ),
    (
        "review_rounds",
        "a research review may run again after every fix",
    ),
];
const RUNS_FINISH: &str = "runs continue until their work is done or you stop them";
const NO_CALL_COUNT: &str = "no call count pauses the model's tools or ends its run";
const WHOLE_SNAPSHOT: &str =
    "a research snapshot hashes every source file, whatever its size or number";

fn retired(key: &str) -> Option<&'static str> {
    RETIRED
        .iter()
        .find(|(retired, _)| *retired == key)
        .map(|(_, reason)| *reason)
}

impl PipelineSettings {
    /// If `key` names a retired `pipeline.<key>` setting, why it was removed.
    pub fn retired_reason(key: &str) -> Option<&'static str> {
        retired(&key.replace('-', "_"))
    }

    /// Every active `pipeline.<key>` setting name in struct order, derived from
    /// [`PipelineSettings::default`] so the list cannot drift from the fields.
    pub fn keys() -> Vec<String> {
        let Ok(serde_json::Value::Object(map)) = serde_json::to_value(Self::default()) else {
            return Vec::new();
        };
        map.into_iter()
            .map(|(key, _)| key)
            .filter(|key| retired(key).is_none())
            .collect()
    }

    pub fn validate(&self) -> Result<()> {
        for (name, value, min, max) in [
            ("progress_check_calls", self.progress_check_calls, 1, 1000),
            ("failure_check_calls", self.failure_check_calls, 1, 100),
            ("identical_shell_calls", self.identical_shell_calls, 1, 100),
            (
                "tool_calls_per_response",
                self.tool_calls_per_response,
                1,
                128,
            ),
            ("parallel_tools", self.parallel_tools, 1, 32),
            ("subagent_parallel", self.subagent_parallel, 0, 8),
            ("completion_retries", self.completion_retries, 0, 8),
            ("analysis_artifacts", self.analysis_artifacts, 1, 4),
            (
                "analysis_output_tokens",
                self.analysis_output_tokens,
                256,
                8192,
            ),
            ("history_page_bytes", self.history_page_bytes, 256, 8000),
            ("history_search_results", self.history_search_results, 1, 16),
            ("procedure_results", self.procedure_results, 1, 4),
            ("retrieval_records", self.retrieval_records, 1, 256),
            ("code_index_max_files", self.code_index_max_files, 1, 50_000),
            (
                "code_index_max_file_bytes",
                self.code_index_max_file_bytes,
                1024,
                2 * 1024 * 1024,
            ),
            (
                "code_index_max_bytes",
                self.code_index_max_bytes,
                1024,
                256 * 1024 * 1024,
            ),
            (
                "code_index_max_chunks",
                self.code_index_max_chunks,
                1,
                100_000,
            ),
            (
                "code_index_embedding_batch",
                self.code_index_embedding_batch,
                1,
                128,
            ),
            ("code_search_results", self.code_search_results, 1, 20),
            (
                "code_index_lexical_candidates",
                self.code_index_lexical_candidates,
                1,
                500,
            ),
            (
                "code_index_exact_candidates",
                self.code_index_exact_candidates,
                1,
                500,
            ),
            (
                "code_index_dense_candidates",
                self.code_index_dense_candidates,
                1,
                500,
            ),
            (
                "code_index_history_results",
                self.code_index_history_results,
                1,
                100,
            ),
            (
                "code_index_chunks_per_file",
                self.code_index_chunks_per_file,
                1,
                8,
            ),
            (
                "code_index_auto_candidates",
                self.code_index_auto_candidates,
                1,
                200,
            ),
            ("code_index_auto_files", self.code_index_auto_files, 1, 12),
            (
                "code_index_min_similarity_percent",
                self.code_index_min_similarity_percent,
                0,
                100,
            ),
            ("code_index_graph_hops", self.code_index_graph_hops, 0, 3),
            (
                "code_index_graph_symbols",
                self.code_index_graph_symbols,
                1,
                32,
            ),
            (
                "code_index_graph_candidates",
                self.code_index_graph_candidates,
                1,
                200,
            ),
            ("code_history_commits", self.code_history_commits, 1, 5000),
            (
                "memory_min_similarity_percent",
                self.memory_min_similarity_percent,
                0,
                100,
            ),
            (
                "memory_min_margin_percent",
                self.memory_min_margin_percent,
                0,
                100,
            ),
        ] {
            ensure!(
                (min..=max).contains(&value),
                "pipeline.{name} must be between {min} and {max}"
            );
        }
        for (name, value) in [
            ("analysis_timeout_secs", self.analysis_timeout_secs),
            ("semantic_timeout_secs", self.semantic_timeout_secs),
            ("diagnostic_wait_secs", self.diagnostic_wait_secs),
        ] {
            ensure!(
                (1..=120).contains(&value),
                "pipeline.{name} must be between 1 and 120"
            );
        }
        ensure!(
            (1..=3600).contains(&self.code_index_refresh_secs),
            "pipeline.code_index_refresh_secs must be between 1 and 3600"
        );
        ensure!(
            (50..=10_000).contains(&self.code_index_debounce_ms),
            "pipeline.code_index_debounce_ms must be between 50 and 10000"
        );
        ensure!(
            (1..=600).contains(&self.code_index_embedding_timeout_secs),
            "pipeline.code_index_embedding_timeout_secs must be between 1 and 600"
        );
        ensure!(
            (1..=30).contains(&self.code_history_timeout_secs),
            "pipeline.code_history_timeout_secs must be between 1 and 30"
        );
        Ok(())
    }

    /// The deadline for one shell or research command: the model's request,
    /// capped by `command_timeout_secs` when that is set. With neither, the
    /// command runs until it exits or the user cancels it.
    pub fn command_timeout(&self, requested: Option<u64>) -> Option<u64> {
        let cap = (self.command_timeout_secs > 0).then_some(self.command_timeout_secs);
        match (requested, cap) {
            (Some(requested), Some(cap)) => Some(requested.min(cap)),
            (requested, cap) => requested.or(cap),
        }
    }
    /// Apply a whole batch atomically. Hyphens and underscores are interchangeable
    /// in CLI keys; persisted TOML uses underscores. Values are booleans/integers.
    pub fn updated(&self, assignments: &[String]) -> Result<Self> {
        let mut value = serde_json::to_value(self)?;
        for assignment in assignments {
            let (key, text) = assignment
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("Expected pipeline KEY=VALUE"))?;
            let key = key.replace('-', "_");
            if let Some(reason) = retired(&key) {
                anyhow::bail!("pipeline.{key} was removed: {reason}");
            }
            let slot = value.get_mut(&key).ok_or_else(|| {
                anyhow::anyhow!(
                    "Unknown pipeline setting '{key}'; use config pipeline show to list settings"
                )
            })?;
            *slot =
                if slot.is_boolean() {
                    serde_json::Value::Bool(
                        text.parse::<bool>()
                            .map_err(|_| anyhow::anyhow!("pipeline.{key} expects true or false"))?,
                    )
                } else {
                    serde_json::json!(text.parse::<u64>().map_err(|_| anyhow::anyhow!(
                        "pipeline.{key} expects a nonnegative integer"
                    ))?)
                };
        }
        let settings: Self = serde_json::from_value(value)?;
        settings.validate()?;
        Ok(settings)
    }
    pub fn operation_enabled(&self, operation: &str) -> bool {
        self.enabled
            && match operation {
                "plan" => self.planning,
                "observe" => self.observations,
                "symbols" => self.symbols,
                "semantic" => self.semantic,
                "hypothesis" => self.hypotheses,
                "verify" | "recheck" => self.verification,
                "candidate_test" | "candidate_apply" => self.candidates,
                "review" => self.review && self.verification,
                "learn" => self.procedures && self.verification,
                "recall" | "retire" => self.procedures,
                "history_search" | "history_read" => self.history,
                "analyze" => self.analysis,
                "finish" | "status" => true,
                _ => false,
            }
    }
    pub fn operations(&self) -> Vec<&'static str> {
        [
            "plan",
            "observe",
            "symbols",
            "semantic",
            "hypothesis",
            "verify",
            "recheck",
            "candidate_test",
            "candidate_apply",
            "review",
            "finish",
            "learn",
            "recall",
            "retire",
            "history_search",
            "history_read",
            "analyze",
            "status",
        ]
        .into_iter()
        .filter(|op| self.operation_enabled(op))
        .collect()
    }
}
