//! Durable tool-state interpretation and replay/liveness guards.

use builder_core::{
    domain::execution::ToolOutcome,
    domain::protocol::{Message, Role, ToolCall},
};
use builder_tools::{Action, Risk};

/// Observational signal recorded when a file returns to an earlier SHA-256
/// content digest in the same turn without an intervening passing verification
/// (A→B→A oscillation). Pure telemetry: never enforces a call-count cap or
/// injects a per-round runtime nudge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOscillation {
    pub path: String,
}

/// Stateful per-run SHA-256 A→B→A file-oscillation tracker.
///
/// Tracks per-file SHA-256 snapshots across and within rounds of the active
/// user turn and resets whenever a verification command passes or a new user
/// turn starts. Purely observational (zero call-count caps or runtime nudges).
#[derive(Debug, Default)]
pub struct AgentGuard {
    /// Number of journal messages already ingested into this guard.
    ingested_len: usize,
    /// Per-file chronological SHA-256 digests since latest user message or
    /// passing verification.
    file_hashes: std::collections::HashMap<String, Vec<String>>,
    /// Most recent A→B→A oscillation observed (cleared on passing verification
    /// or new user turn).
    active_oscillation: Option<FileOscillation>,
}

impl AgentGuard {
    /// Record an observed baseline hash (e.g. from `read_file`) for `path` if
    /// no hashes are recorded yet or the latest hash differs.
    pub fn record_baseline(&mut self, path: &str, hash: &str) {
        let norm = super::micro_compact::normalize_tool_path(path);
        let entry = self.file_hashes.entry(norm).or_default();
        if entry.last().map(String::as_str) != Some(hash) {
            entry.push(hash.to_owned());
        }
    }

    /// Record a `ToolOutcome::Changed` mutation to `path` with its resulting
    /// `after_sha256`. Returns `Some(FileOscillation)` when the file returns to
    /// an earlier hash from the same turn (A→B→A oscillation).
    pub fn record_edit(&mut self, path: &str, after_sha256: &str) -> Option<FileOscillation> {
        self.record_edit_batch(path, after_sha256, 1)
    }

    /// Record `batch_edits` (`>= 1`) `ToolOutcome::Changed` mutations to `path`
    /// observed in a single sync window ending at `after_sha256`. Handles both
    /// cross-round oscillation (hash matches an earlier snapshot before the
    /// latest) and single-round multi-edit oscillation (`batch_edits >= 2`
    /// returning to the pre-round hash, e.g. A→B→A within one tool batch).
    fn record_edit_batch(
        &mut self,
        path: &str,
        after_sha256: &str,
        batch_edits: usize,
    ) -> Option<FileOscillation> {
        let norm = super::micro_compact::normalize_tool_path(path);
        let hashes = self.file_hashes.entry(norm.clone()).or_default();
        let cross_round_oscillation = hashes.len() >= 2
            && hashes.last().map(String::as_str) != Some(after_sha256)
            && hashes[..hashes.len() - 1]
                .iter()
                .any(|prev| prev == after_sha256);
        let single_round_oscillation =
            batch_edits >= 2 && hashes.iter().any(|prev| prev == after_sha256);
        if hashes.last().map(String::as_str) != Some(after_sha256) {
            hashes.push(after_sha256.to_owned());
        }
        if cross_round_oscillation || single_round_oscillation {
            let signal = FileOscillation { path: norm };
            self.active_oscillation = Some(signal.clone());
            return Some(signal);
        }
        None
    }

    /// Clear oscillation state after a verification command/check passes.
    pub fn record_verification_passed(&mut self) {
        for hashes in self.file_hashes.values_mut() {
            if let Some(latest) = hashes.pop() {
                hashes.clear();
                hashes.push(latest);
            }
        }
        self.active_oscillation = None;
    }

    /// Reset all per-turn state when a new user turn begins.
    pub fn reset_for_turn(&mut self) {
        self.file_hashes.clear();
        self.active_oscillation = None;
    }

    /// Advance this guard over any newly committed messages in `history`,
    /// reading live SHA-256 digests from `workspace` when files change.
    /// Tracks both cross-round and single-round multi-edit A→B→A oscillations.
    pub fn sync_from_history(
        &mut self,
        history: &[Message],
        outcomes: &std::collections::HashMap<String, ToolOutcome>,
        workspace: &builder_tools::Workspace,
    ) {
        if history.len() < self.ingested_len {
            self.reset_for_turn();
            self.ingested_len = 0;
        }
        if history.len() == self.ingested_len {
            return;
        }
        let calls: std::collections::HashMap<&str, &ToolCall> = history
            .iter()
            .flat_map(|m| &m.tool_calls)
            .map(|c| (c.id.as_str(), c))
            .collect();

        // Track edits accumulated in this sync window per normalized path so
        // multiple `Changed` edits to the same file in a single round (A→B→A)
        // are recognized when the on-disk hash equals the pre-round hash.
        let mut pending_edits: std::collections::HashMap<String, (usize, String)> =
            std::collections::HashMap::new();
        let flush_edits =
            |guard: &mut Self, pending: &mut std::collections::HashMap<String, (usize, String)>| {
                for (path, (count, fallback_args)) in pending.drain() {
                    let hash = workspace.source_hash(&path).unwrap_or_else(|_| {
                        builder_core::domain::memory::digest(fallback_args.as_bytes())
                    });
                    let _ = guard.record_edit_batch(&path, &hash, count);
                }
            };

        for message in &history[self.ingested_len..] {
            if message.role == Role::User
                && !message
                    .content
                    .as_deref()
                    .is_some_and(builder_core::domain::markers::is_runtime_synthesized)
            {
                pending_edits.clear();
                self.reset_for_turn();
                continue;
            }
            if message.role != Role::Tool {
                continue;
            }
            let Some(id) = message.tool_call_id.as_deref() else {
                continue;
            };
            let Some(&call) = calls.get(id) else {
                continue;
            };
            let outcome = outcomes.get(id).copied().unwrap_or(ToolOutcome::Unknown);
            let Ok(action) = Action::from_call(call) else {
                continue;
            };
            if let Action::ReadFile { path, .. } = &action {
                if outcome == ToolOutcome::Succeeded
                    && let Some(hash) = message
                        .content
                        .as_deref()
                        .and_then(super::micro_compact::parse_source_hash)
                {
                    let norm = super::micro_compact::normalize_tool_path(path);
                    if pending_edits.contains_key(&norm) {
                        flush_edits(self, &mut pending_edits);
                    }
                    self.record_baseline(path, hash);
                }
                continue;
            }
            if action.is_file_mutation() && outcome == ToolOutcome::Changed {
                if let Some(path) = action.target_path() {
                    let norm = super::micro_compact::normalize_tool_path(path);
                    let entry = pending_edits
                        .entry(norm)
                        .or_insert_with(|| (0, String::new()));
                    entry.0 += 1;
                    entry.1 = call.function.arguments.clone();
                }
                continue;
            }
            if super::completion_gate::is_verification_call(call)
                && outcome == ToolOutcome::Succeeded
            {
                let failed_payload = message
                    .content
                    .as_deref()
                    .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
                    .is_some_and(|v| v["passed"] == false || v["verdict"] == "needs_work");
                if !failed_payload {
                    pending_edits.clear();
                    self.record_verification_passed();
                }
            }
        }
        flush_edits(self, &mut pending_edits);
        self.ingested_len = history.len();
    }

    pub fn active_oscillation(&self) -> Option<&FileOscillation> {
        self.active_oscillation.as_ref()
    }
}

pub(super) fn failed_tool_streak(
    history: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
) -> usize {
    let mut failures = 0;
    for message in history {
        match message.role {
            Role::User => failures = 0,
            Role::Tool => {
                match message
                    .tool_call_id
                    .as_ref()
                    .and_then(|id| outcomes.get(id))
                {
                    // A call handed to the implementer did not fail.
                    Some(ToolOutcome::Failed)
                        if !message.content.as_deref().is_some_and(super::handed_off) =>
                    {
                        failures += 1;
                    }
                    // Consecutive failures only: any call that worked ends
                    // the streak.
                    Some(ToolOutcome::Changed | ToolOutcome::Succeeded) => failures = 0,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    failures
}

/// Consecutive tool calls without new inspection evidence or a file change,
/// counted over `history[since..]`. A run that hands the conversation to a
/// fresh model (a stall escalation) passes the journal length at the handoff
/// as `since`, so the new model starts a budget of its own.
pub(super) fn no_progress_streak(
    history: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
    since: usize,
) -> usize {
    let history = &history[since.min(history.len())..];
    let mut calls = std::collections::HashMap::new();
    let mut seen_evidence = std::collections::HashSet::new();
    let mut count = 0;
    for message in history {
        // A new message restarts the budget, but evidence already seen stays
        // seen: re-reading a file after "continue" is not a new finding.
        if message.role == Role::User {
            count = 0;
            calls.clear();
        }
        for call in &message.tool_calls {
            calls.insert(call.id.as_str(), call);
        }
        let Some(id) = message.tool_call_id.as_deref() else {
            continue;
        };
        let Some(call) = calls.remove(id) else {
            continue;
        };
        if outcomes.get(id) == Some(&ToolOutcome::Changed) {
            count = 0;
            seen_evidence.clear();
        } else {
            let fresh_inspection = message
                .content
                .as_deref()
                .and_then(|result| fresh_inspection_evidence(call, result, outcomes.get(id)));
            if let Some(evidence) = fresh_inspection {
                if seen_evidence.insert(evidence) {
                    count = 0;
                } else {
                    count += 1;
                }
            } else {
                // Failed, denied, uncertain, and non-inspection calls consume
                // the liveness budget. Repeated evidence does too.
                count += 1;
            }
        }
    }
    count
}

type InspectionEvidence = (String, String);

fn fresh_inspection_evidence(
    call: &ToolCall,
    result: &str,
    outcome: Option<&ToolOutcome>,
) -> Option<InspectionEvidence> {
    if outcome != Some(&ToolOutcome::Succeeded) || result.trim().is_empty() {
        return None;
    }
    let action = Action::from_call(call).ok()?;
    if !(action.is_inspection()
        || matches!(action, Action::CodeSearch { .. } | Action::Subagent { .. }))
    {
        return None;
    }
    Some((
        tool_signature(call),
        builder_core::domain::memory::digest(result.as_bytes()),
    ))
}

/// Select the smallest useful research schema from typed, durable activity
/// after the latest user instruction. This does not inspect prompt wording,
/// endpoint identity, or model output prose.
pub(super) fn tool_phase(
    history: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
) -> builder_core::domain::research::Phase {
    let start = history
        .iter()
        .rposition(|message| message.role == Role::User)
        .map_or(0, |position| position + 1);
    phase_of(&history[start..], outcomes)
}

/// Whether the newest model response since the latest user instruction
/// changed a file, or asked for a change that was handed to the implementer
/// (its results follow it). Only that round counts: what came before it is
/// the routing's past, already acted on.
pub(super) fn round_changed_files(
    history: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
) -> bool {
    let Some(start) = history
        .iter()
        .rposition(|message| matches!(message.role, Role::Assistant | Role::User))
    else {
        return false;
    };
    let round = &history[start..];
    round[0].role == Role::Assistant
        && (round[0]
            .tool_calls
            .iter()
            .any(|call| outcomes.get(&call.id) == Some(&ToolOutcome::Changed))
            || round[1..].iter().any(|message| {
                message.role == Role::Tool
                    && message
                        .content
                        .as_deref()
                        .is_some_and(super::hands_change_off)
            }))
}

/// Whether `history`, a session's active original messages, shows that its
/// implementation started: a todo list was saved, or a file changed (or was
/// handed to the implementer), at any point. The router enters
/// implementation on either and never goes back to planning by itself, so a
/// session that shows one was implementing when it was left.
pub(crate) fn implementation_started(
    history: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
) -> bool {
    use builder_core::domain::research::Phase;
    builder_core::domain::todo::List::latest(history, outcomes).is_some()
        || matches!(
            phase_of(history, outcomes),
            Phase::Implement | Phase::Verify
        )
}

/// The furthest phase the tool calls in `messages` reached.
fn phase_of(
    messages: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
) -> builder_core::domain::research::Phase {
    use builder_core::domain::research::{Phase, Request};
    let mut phase = Phase::Locate;
    for message in messages {
        // A file change the planner or a review asked for, handed to the
        // implementer, started implementation as surely as one that ran.
        if message.role == Role::Tool
            && message
                .content
                .as_deref()
                .is_some_and(super::hands_change_off)
            && phase_rank(&Phase::Implement) > phase_rank(&phase)
        {
            phase = Phase::Implement;
        }
        for call in &message.tool_calls {
            let Some(outcome) = outcomes.get(&call.id) else {
                continue;
            };
            if *outcome == ToolOutcome::Changed {
                phase = Phase::Verify;
                continue;
            }
            if *outcome != ToolOutcome::Succeeded {
                continue;
            }
            let Ok(action) = Action::from_call(call) else {
                continue;
            };
            let candidate = match action {
                Action::ReadFile { .. }
                | Action::Search { .. }
                | Action::CodeSearch { .. }
                | Action::ListFiles { .. }
                | Action::Subagent { .. } => Some(Phase::Diagnose),
                Action::Research { request } => match request {
                    Request::CandidateApply { .. }
                    | Request::Verify { .. }
                    | Request::Recheck { .. } => Some(Phase::Verify),
                    Request::Hypothesis { .. } | Request::CandidateTest { .. } => {
                        Some(Phase::Implement)
                    }
                    Request::Observe { .. }
                    | Request::Symbols { .. }
                    | Request::Semantic { .. }
                    | Request::Analyze { .. } => Some(Phase::Diagnose),
                    _ => None,
                },
                _ => None,
            };
            if let Some(candidate) = candidate
                && phase_rank(&candidate) > phase_rank(&phase)
            {
                phase = candidate;
            }
        }
    }
    phase
}

fn phase_rank(phase: &builder_core::domain::research::Phase) -> u8 {
    match phase {
        builder_core::domain::research::Phase::Locate => 0,
        builder_core::domain::research::Phase::Diagnose => 1,
        builder_core::domain::research::Phase::Implement => 2,
        builder_core::domain::research::Phase::Verify => 3,
    }
}

#[derive(Debug)]
pub(super) struct ToolRepetition {
    pub(super) name: String,
    pub(super) count: usize,
}

#[derive(Debug, Default)]
pub(super) struct ToolGuardState {
    pub(super) repetitions: std::collections::HashMap<String, ToolRepetition>,
    pub(super) blocked: std::collections::HashMap<String, ToolOutcome>,
}

#[cfg(test)]
#[derive(Debug)]
pub(super) struct GuardedCall {
    pub(super) signature: String,
}

#[derive(Debug)]
struct TrackedCall {
    signature: String,
    name: String,
    shell: bool,
    blockable: bool,
}

pub(super) enum ToolGuardViolation<'a> {
    Blocked {
        call: &'a ToolCall,
        outcome: ToolOutcome,
    },
    Repeated {
        call: &'a ToolCall,
        prior_count: usize,
    },
}

pub(super) fn tool_signature(call: &ToolCall) -> String {
    let arguments = serde_json::from_str::<serde_json::Value>(&call.function.arguments)
        .and_then(|mut value| {
            // Tool schemas preserve declaration order for constrained decoding;
            // action identity must still ignore argument object ordering.
            value.sort_all_objects();
            serde_json::to_string(&value)
        })
        .unwrap_or_else(|_| call.function.arguments.clone());
    format!("{}\0{arguments}", call.function.name)
}

pub(super) fn invalid_tool_call_id(calls: &[ToolCall]) -> Option<&str> {
    let mut seen = std::collections::HashSet::new();
    calls.iter().find_map(|call| {
        (call.id.is_empty() || !seen.insert(call.id.as_str())).then_some(call.id.as_str())
    })
}

pub(super) fn structurally_valid_tool_call(call: &ToolCall) -> bool {
    call.kind == "function"
        && !call.function.name.is_empty()
        && serde_json::from_str::<serde_json::Value>(&call.function.arguments)
            .is_ok_and(|arguments| arguments.is_object())
}

fn tracked_call(call: &ToolCall) -> Option<TrackedCall> {
    let action = Action::from_call(call).ok()?;
    let blockable = action.risk() != Risk::Read || matches!(&action, Action::MemoryUpsert { .. });
    let signature = match &action {
        // A timeout changes only how long Builder waits, not the command whose
        // side effects may already have happened.
        Action::Shell { command, .. } => format!(
            "shell\0{}",
            serde_json::to_string(command).unwrap_or_else(|_| command.clone())
        ),
        _ => serde_json::to_string(&action).unwrap_or_else(|_| tool_signature(call)),
    };
    Some(TrackedCall {
        signature,
        name: call.function.name.clone(),
        shell: matches!(action, Action::Shell { .. }),
        blockable,
    })
}

/// Calls that can carry binding `Denied`/`Uncertain` execution constraints:
/// mutations, executions, and memory writes only.
#[cfg(test)]
pub(super) fn guarded_call(call: &ToolCall) -> Option<GuardedCall> {
    let tracked = tracked_call(call)?;
    if !tracked.blockable {
        return None;
    }
    Some(GuardedCall {
        signature: tracked.signature,
    })
}

pub(super) fn tool_guard_violation<'a>(
    calls: impl IntoIterator<Item = &'a ToolCall>,
    state: &ToolGuardState,
    identical_shell_calls: usize,
) -> Option<ToolGuardViolation<'a>> {
    let mut projected = state
        .repetitions
        .iter()
        .map(|(signature, repetition)| (signature.clone(), repetition.count))
        .collect::<std::collections::HashMap<_, _>>();
    for call in calls {
        let Some(tracked) = tracked_call(call) else {
            continue;
        };
        if tracked.blockable
            && let Some(outcome) = state.blocked.get(&tracked.signature)
        {
            return Some(ToolGuardViolation::Blocked {
                call,
                outcome: *outcome,
            });
        }
        let count = projected.entry(tracked.signature).or_default();
        if *count >= identical_shell_calls {
            return Some(ToolGuardViolation::Repeated {
                call,
                prior_count: *count,
            });
        }
        if tracked.shell {
            *count += 1;
        }
    }
    None
}

pub(super) fn tool_guard_state(
    history: &[Message],
    outcomes: &std::collections::HashMap<String, ToolOutcome>,
) -> ToolGuardState {
    let mut pending = std::collections::HashMap::new();
    let mut state = ToolGuardState::default();
    for message in history {
        if message.role == Role::User {
            pending.clear();
            state = ToolGuardState::default();
        }
        for call in &message.tool_calls {
            pending.insert(call.id.as_str(), tracked_call(call));
        }
        let Some(id) = message.tool_call_id.as_deref() else {
            continue;
        };
        let Some(Some(call)) = pending.remove(id) else {
            continue;
        };
        let outcome = outcomes.get(id).copied().unwrap_or(ToolOutcome::Unknown);
        let is_non_shell_failure = !call.shell
            && outcome == ToolOutcome::Failed
            && !message.content.as_deref().is_some_and(|text| {
                text.starts_with(super::PLAN_MODE_REFUSAL_PREFIX) || super::handed_off(text)
            });
        if outcome == ToolOutcome::Changed {
            state.repetitions.clear();
        } else if call.shell || is_non_shell_failure {
            let repetition =
                state
                    .repetitions
                    .entry(call.signature.clone())
                    .or_insert(ToolRepetition {
                        name: call.name,
                        count: 0,
                    });
            repetition.count += 1;
        }
        if call.blockable && matches!(outcome, ToolOutcome::Denied | ToolOutcome::Uncertain) {
            state.blocked.insert(call.signature, outcome);
        }
    }
    state
}

pub(super) fn blocked_outcome_name(outcome: ToolOutcome) -> &'static str {
    match outcome {
        ToolOutcome::Denied => "denied",
        ToolOutcome::Uncertain => "uncertain",
        _ => "blocked",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::protocol::Function;

    #[test]
    fn only_the_newest_round_of_a_turn_tells_whether_files_changed() {
        let call = |id: &str| {
            let mut request = Message::text(Role::Assistant, "");
            request.tool_calls.push(ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: Function {
                    name: "write_file".into(),
                    arguments: serde_json::json!({"path": "a.rs", "content": ""}).to_string(),
                },
            });
            request
        };
        let mut outcomes = std::collections::HashMap::new();
        let mut history = vec![Message::text(Role::User, "review it adversarially")];
        assert!(!round_changed_files(&history, &outcomes));

        // A change handed to the implementer from the plan (as journals kept
        // before reviews handed changes over have it) or from a review.
        for refusal in [
            super::super::IMPLEMENTATION_HANDOFF_REFUSAL,
            super::super::REVIEW_HANDOFF_REFUSAL,
        ] {
            let mut handed = history.clone();
            handed.push(call("w1"));
            handed.push(Message::tool("w1", refusal.into()));
            assert!(round_changed_files(&handed, &outcomes), "{refusal}");
        }

        history.push(call("w2"));
        history.push(Message::tool("w2", "wrote a.rs".into()));
        assert!(!round_changed_files(&history, &outcomes), "no change made");
        outcomes.insert("w2".to_owned(), ToolOutcome::Changed);
        assert!(round_changed_files(&history, &outcomes));

        // The next round's response, and the next turn, start afresh.
        let mut answered = history.clone();
        answered.push(Message::text(Role::Assistant, "Found two defects."));
        assert!(!round_changed_files(&answered, &outcomes));
        history.push(Message::text(Role::User, "and the tests?"));
        assert!(!round_changed_files(&history, &outcomes));
    }

    #[test]
    fn agent_guard_detects_cross_round_and_single_round_aba_oscillation_without_call_caps() {
        let mut guard = AgentGuard::default();
        guard.record_baseline("src/lib.rs", "hash_A");
        assert_eq!(guard.record_edit("src/lib.rs", "hash_B"), None);
        // Reverting back to hash_A triggers A->B->A oscillation immediately.
        assert_eq!(
            guard.record_edit("src/lib.rs", "hash_A"),
            Some(FileOscillation {
                path: "src/lib.rs".into()
            })
        );
        // Passing verification clears active oscillation.
        guard.record_verification_passed();
        assert!(guard.active_oscillation().is_none());

        // Distinct forward edits NEVER trigger a call-count cap (no HighChurn).
        for i in 1..=10 {
            assert_eq!(guard.record_edit("src/lib.rs", &format!("h{i}")), None);
        }
        assert!(guard.active_oscillation().is_none());

        // Single-round A->B->A oscillation (two Changed edits in one sync batch
        // ending back on the pre-round on-disk hash) is also detected cleanly.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn a() {}\n").unwrap();
        let workspace = builder_tools::Workspace::unenforced(dir.path()).unwrap();
        let initial_hash = workspace.source_hash("lib.rs").unwrap();
        let mut sync_guard = AgentGuard::default();

        let mut read_msg = Message::text(Role::Assistant, "");
        read_msg.tool_calls.push(ToolCall {
            id: "r0".into(),
            kind: "function".into(),
            function: Function {
                name: "read_file".into(),
                arguments: serde_json::json!({"path": "lib.rs"}).to_string(),
            },
        });
        let read_output = format!(
            "File: \"lib.rs\" · 1 total lines · 10 bytes\nSource-SHA256: {initial_hash}\nLine format: number|source.\n    1|fn a() {{}}"
        );
        let mut msg = Message::text(Role::Assistant, "");
        for id in ["e1", "e2"] {
            msg.tool_calls.push(ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: Function {
                    name: "edit_file".into(),
                    arguments: serde_json::json!({"path": "lib.rs", "old": "a", "new": "b"})
                        .to_string(),
                },
            });
        }
        let history = vec![
            Message::text(Role::User, "edit"),
            read_msg,
            Message::tool("r0", read_output),
            msg,
            Message::tool("e1", "Wrote 10 bytes".into()),
            Message::tool("e2", "Wrote 10 bytes".into()),
        ];
        let outcomes = std::collections::HashMap::from([
            ("r0".into(), ToolOutcome::Succeeded),
            ("e1".into(), ToolOutcome::Changed),
            ("e2".into(), ToolOutcome::Changed),
        ]);
        sync_guard.sync_from_history(&history, &outcomes, &workspace);
        assert_eq!(
            sync_guard.active_oscillation(),
            Some(&FileOscillation {
                path: "lib.rs".into()
            })
        );
    }

    #[test]
    fn repeated_failing_non_shell_tools_are_detected_and_blocked() {
        let make_call = |id: &str, name: &str, args: serde_json::Value| ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: name.into(),
                arguments: args.to_string(),
            },
        };
        let mut history = vec![Message::text(Role::User, "fix it")];
        let mut outcomes = std::collections::HashMap::new();
        let bad_edit = serde_json::json!({"path": "a.rs", "old": "missing", "new": "x"});
        for i in 0..3 {
            let id = format!("e{i}");
            let mut msg = Message::text(Role::Assistant, "");
            msg.tool_calls
                .push(make_call(&id, "edit_file", bad_edit.clone()));
            history.push(msg);
            history.push(Message::tool(&id, "ERROR: old text not found".into()));
            outcomes.insert(id, ToolOutcome::Failed);
        }
        let state = tool_guard_state(&history, &outcomes);
        let next = make_call("e3", "edit_file", bad_edit);
        assert!(matches!(
            tool_guard_violation([&next], &state, 3),
            Some(ToolGuardViolation::Repeated { prior_count: 3, .. })
        ));

        // Succeeding read_file repeats are never blocked by failing-tool repetition.
        let mut read_history = vec![Message::text(Role::User, "inspect")];
        let mut read_outcomes = std::collections::HashMap::new();
        let read_args = serde_json::json!({"path": "a.rs"});
        for i in 0..5 {
            let id = format!("r{i}");
            let mut msg = Message::text(Role::Assistant, "");
            msg.tool_calls
                .push(make_call(&id, "read_file", read_args.clone()));
            read_history.push(msg);
            read_history.push(Message::tool(&id, "ok".into()));
            read_outcomes.insert(id, ToolOutcome::Succeeded);
        }
        let read_state = tool_guard_state(&read_history, &read_outcomes);
        let next_read = make_call("r5", "read_file", read_args);
        assert!(tool_guard_violation([&next_read], &read_state, 3).is_none());
    }
}
