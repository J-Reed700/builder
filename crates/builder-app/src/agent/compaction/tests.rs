use super::checkpoint::extract_notes;
use super::{SummaryProgress, expected_handoff, handoff_limit, working_budget};
use crate::agent::{AgentEvent, SummaryStage};
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::protocol::{Message, Role};
use builder_core::domain::research::ResearchRepository;
use builder_core::domain::session::{JournalRepository, SessionRepository};
use builder_store::ToolOutcome;
use std::collections::HashMap;

fn fraction(progress: &SummaryProgress, stage: SummaryStage, prefill: bool) -> f64 {
    match progress.event(stage, prefill) {
        AgentEvent::CompactionProgress { fraction, .. } => fraction,
        _ => unreachable!(),
    }
}

#[test]
fn notes_from_an_unsummarized_part_keep_the_newest_in_order_within_the_limit() {
    let mut messages: Vec<Message> = (0..10)
        .map(|n| {
            Message::text(
                Role::Assistant,
                format!("{}Conclusion {n}.", "é".repeat(3000)),
            )
        })
        .collect();
    messages.push(Message {
        reasoning: Some("private note".into()),
        ..Message::text(Role::Assistant, "")
    });
    messages.push(Message::text(Role::Tool, "tool output"));
    let notes = extract_notes(&messages, 6000);
    assert!(notes.len() <= 6000, "{}", notes.len());
    assert!(notes.ends_with("\n\n- private note"), "{notes}");
    assert!(!notes.contains("tool output"));
    let at = |n: usize| notes.find(&format!("Conclusion {n}."));
    assert!(at(8).unwrap() < at(9).unwrap());
    assert_eq!(at(0), None);
    // With no room or nothing to quote, it still says what happened.
    assert!(extract_notes(&messages, 0).starts_with("[The model did not finish"));
    assert!(extract_notes(&[], 6000).ends_with("earlier work.]"));
}

#[test]
fn summary_progress_advances_monotonically_and_never_claims_completion() {
    let second_of_two = SummaryProgress {
        done: 600,
        share: 400,
        total: 1000,
        fragment: 2,
    };
    let writing = |summary_bytes, reasoning_bytes| SummaryStage::Writing {
        summary_bytes,
        reasoning_bytes,
        expected: 1000,
    };
    let stages = [
        (SummaryStage::Waiting, true),
        (
            SummaryStage::Reading {
                processed: 10,
                total: 100,
            },
            true,
        ),
        (
            SummaryStage::Reading {
                processed: 100,
                total: 100,
            },
            true,
        ),
        (writing(200, 0), true),
        (writing(50_000, 0), true),
    ];
    let values: Vec<f64> = stages
        .iter()
        .map(|(stage, prefill)| fraction(&second_of_two, *stage, *prefill))
        .collect();
    assert!(
        values.windows(2).all(|pair| pair[0] <= pair[1]),
        "{values:?}"
    );
    assert_eq!(values[0], 0.6, "earlier fragments count as done");
    assert!(
        (values[2] - 0.84).abs() < 1e-9,
        "a read prompt is 60% of a fragment"
    );
    assert!(values[4] < 1.0);

    // Without prefill reports, writing covers the whole fragment.
    let only = SummaryProgress {
        done: 0,
        share: 1000,
        total: 1000,
        fragment: 1,
    };
    assert!((fraction(&only, writing(500, 0), false) - 0.5).abs() < 1e-9);
    assert_eq!(fraction(&only, writing(9_999, 0), false), 0.97);
    // Hidden reasoning advances the estimate, at a quarter of its weight.
    assert!((fraction(&only, writing(0, 1000), false) - 0.25).abs() < 1e-9);
}

#[test]
fn a_provider_retry_restarts_the_stage_instead_of_counting_the_handoff_twice() {
    use super::next_stage;
    use builder_provider::Event;
    let whole = SummaryProgress {
        done: 0,
        share: 1000,
        total: 1000,
        fragment: 1,
    };
    let write = |stage, text: &str| next_stage(stage, &Event::Delta(text.into()), 1000);
    let mut stage = SummaryStage::Waiting;
    stage = next_stage(
        stage,
        &Event::Attempt {
            number: 1,
            maximum: 3,
        },
        1000,
    );
    stage = write(stage, &"x".repeat(600));
    stage = next_stage(stage, &Event::Reasoning("r".repeat(400)), 1000);
    let failed = fraction(&whole, stage, false);
    assert!((failed - 0.7).abs() < 1e-9, "{failed}");
    // The failed attempt is retried: Retry, then Attempt.
    let retry = Event::Retry {
        delay_ms: 0,
        reason: "reset".into(),
    };
    assert_eq!(
        next_stage(stage, &retry, 1000),
        stage,
        "a retry notice alone changes nothing"
    );
    stage = next_stage(
        stage,
        &Event::Attempt {
            number: 2,
            maximum: 3,
        },
        1000,
    );
    assert_eq!(stage, SummaryStage::Waiting);
    stage = write(stage, &"x".repeat(100));
    assert!(
        (fraction(&whole, stage, false) - 0.1).abs() < 1e-9,
        "the retry starts from zero, not from the failed attempt's 700"
    );
}

#[test]
fn the_expected_handoff_tracks_the_fragment_and_then_what_the_model_wrote() {
    // A handoff ends far below the ceiling the model is told to respect, so
    // the estimate follows the fragment rather than that ceiling.
    assert_eq!(expected_handoff(192_000, 32_640, None), 6_000);
    assert_eq!(
        expected_handoff(192_000, 32_640, Some(8_400)),
        8_400,
        "a measured fragment replaces the estimate"
    );
    assert_eq!(expected_handoff(2_000_000, 32_640, None), 32_640, "capped");
    assert_eq!(expected_handoff(400, 32_640, None), 512, "never zero");

    // A typical handoff now sweeps most of the bar instead of a fraction.
    let fragment = SummaryProgress {
        done: 0,
        share: 192_000,
        total: 192_000,
        fragment: 1,
    };
    let typical = SummaryStage::Writing {
        summary_bytes: 6_000,
        reasoning_bytes: 0,
        expected: expected_handoff(192_000, 32_640, None),
    };
    assert!(fraction(&fragment, typical, false) > 0.9);
}

#[test]
fn working_source_fills_the_room_compaction_frees() {
    // A manual compaction well below the threshold halves the prompt.
    assert_eq!(working_budget(74_400, 6_000, 0, 163_840, 75, 8_192), 31_200);
    // At the threshold it lands at half of it.
    assert_eq!(
        working_budget(130_000, 6_000, 0, 163_840, 75, 8_192),
        55_440
    );
    assert_eq!(working_budget(25_000, 6_000, 0, 32_768, 75, 4_096), 6_288);
    // Retained instructions and the handoff come first.
    assert_eq!(working_budget(25_000, 14_000, 0, 32_768, 75, 4_096), 0);
    // Never past the room a response needs.
    assert_eq!(working_budget(60_000, 2_000, 0, 64_000, 90, 40_000), 20_976);
    // Request overhead reduces both the half-threshold target and window room
    // so working reads/edits never push post-compaction context back near threshold.
    assert_eq!(
        working_budget(130_000, 6_000, 8_000, 163_840, 75, 8_192),
        47_440
    );
    assert_eq!(
        working_budget(60_000, 2_000, 10_000, 64_000, 90, 40_000),
        10_976
    );
}

#[test]
fn working_set_meter_accounts_for_piecewise_linear_calibration_past_anchor() {
    use super::working_set::WorkingSetMeter;
    use crate::agent::calibration::Calibration;
    use builder_core::domain::usage::UsageSample;

    // Anchor at 10_000 raw -> 5_000 accepted (0.5 density up to 10_000, 1.0 raw above).
    let cal = Calibration::from_sample_for_test(UsageSample {
        conversation: 10_000,
        overhead: 0,
        accepted: 5_000,
    });
    // Baseline is already at the anchor (10_000 raw = 5_000 calibrated).
    // Any added pair past the anchor counts at 1.0x raw, NOT 0.5x!
    let mut meter = WorkingSetMeter::new(&cal, 10_000);
    // Budget is 2_500 calibrated tokens. Adding a 2_000-raw pair costs 2_000
    // (fits), and adding another 1_000-raw pair would cost 3_000 > 2_500 (rejected),
    // even though `cal.conversation(2_000) + cal.conversation(1_000)` would only be 1_500!
    assert!(meter.try_add(2_000, 2_500));
    assert!(!meter.try_add(1_000, 2_500));
    assert!(meter.try_add(500, 2_500));
}

#[test]
fn handoff_budget_scales_but_always_reclaims_most_old_context() {
    assert_eq!(handoff_limit(8_000, 32_768), 4_096);
    assert_eq!(handoff_limit(60_000, 163_840), 15_000);
    assert_eq!(handoff_limit(200_000, 163_840), 16_384);
}

fn tool_call_msg(
    id: &str,
    name: &str,
    args: serde_json::Value,
) -> builder_core::domain::protocol::Message {
    let mut msg = builder_core::domain::protocol::Message::text(
        builder_core::domain::protocol::Role::Assistant,
        "",
    );
    msg.tool_calls
        .push(builder_core::domain::protocol::ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: builder_core::domain::protocol::Function {
                name: name.into(),
                arguments: args.to_string(),
            },
        });
    msg
}

fn numbered_range(path: &str, first: usize, last: usize) -> String {
    let mut out = format!(
        "File: \"{path}\" · 4000 bytes\nSource-SHA256: deadbeef\nLine format: number|source.\n"
    );
    for i in first..=last {
        out.push_str(&format!(
            "{i:>5}|fn line_{i}() {{ let value = \"padding-content-{i:04}\"; }}\n"
        ));
    }
    out
}

/// One assistant round: a call and its result.
fn round(
    messages: &mut Vec<builder_core::domain::protocol::Message>,
    id: &str,
    name: &str,
    args: serde_json::Value,
    result: String,
) {
    messages.push(tool_call_msg(id, name, args));
    messages.push(builder_core::domain::protocol::Message::tool(id, result));
}

fn result<'a>(messages: &'a [builder_core::domain::protocol::Message], id: &str) -> &'a str {
    messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some(id))
        .and_then(|m| m.content.as_deref())
        .unwrap()
}

/// The stored outcomes the journal would hold: every edit changed its
/// file and every other call succeeded.
fn stored_outcomes(
    messages: &[builder_core::domain::protocol::Message],
) -> HashMap<String, ToolOutcome> {
    messages
        .iter()
        .flat_map(|m| &m.tool_calls)
        .map(|call| {
            let outcome = if call.function.name == "edit_file" {
                ToolOutcome::Changed
            } else {
                ToolOutcome::Succeeded
            };
            (call.id.clone(), outcome)
        })
        .collect()
}

fn is_tombstone(text: &str) -> bool {
    text.starts_with("[superseded read of ")
}

fn assistant_with_state() -> builder_core::domain::protocol::Message {
    use builder_config::Api;
    use builder_core::domain::protocol::{Message, ProviderState, Role};
    Message {
        reasoning: Some("thought".into()),
        provider_state: Some(ProviderState {
            api: Api::Gemini,
            model: Some("m".into()),
            endpoint: Some("https://e".into()),
            data: serde_json::json!({"calls": {"c1": "sig"}}),
        }),
        ..Message::text(Role::Assistant, "answer")
    }
}

#[test]
fn the_summarizer_sees_neither_reasoning_nor_provider_state() {
    let picture = builder_core::domain::image::ImageRef::describe(
        "shot.png",
        b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x04\0\0\0\x03\x08\x06\0\0\0",
    )
    .unwrap();
    let seen = super::summarizer_view(&[builder_core::domain::protocol::Message::text(
        builder_core::domain::protocol::Role::User,
        "look",
    )
    .with_images(vec![picture])]);
    assert!(seen[0].images.is_empty());
    assert!(
        seen[0]
            .content
            .as_deref()
            .unwrap()
            .contains("[image omitted: shot.png")
    );
    let view = super::summarizer_view(&[assistant_with_state()]);
    assert_eq!(view[0].content.as_deref(), Some("answer"));
    assert!(view[0].reasoning.is_none() && view[0].provider_state.is_none());
    let sent = serde_json::to_string(&view).unwrap();
    assert!(!sent.contains("sig") && !sent.contains("thought"), "{sent}");
}

#[test]
fn micro_compaction_keeps_provider_state_on_the_messages_it_leaves_intact() {
    use super::micro_compact_messages;
    use builder_core::domain::protocol::{Message, Role, ToolCall};
    let mut messages = vec![
        Message::text(Role::User, "go"),
        assistant_with_state(),
        Message::tool("c1", "x".repeat(10_000)),
        Message::text(Role::User, "next"),
        assistant_with_state(),
    ];
    messages[1].tool_calls = vec![ToolCall {
        id: "c1".into(),
        kind: "function".into(),
        function: builder_core::domain::protocol::Function {
            name: "shell".into(),
            arguments: "{}".into(),
        },
    }];
    let outcomes = HashMap::from([("c1".to_owned(), ToolOutcome::Succeeded)]);
    let (out, stats) = micro_compact_messages(&messages, &outcomes, 1, 100);
    assert_eq!(stats.folded_outputs, 1, "the bulky result is folded");
    for index in [1, 4] {
        assert_eq!(out[index].provider_state, messages[index].provider_state);
    }
}

#[test]
fn a_read_is_covered_only_by_a_later_read_that_returned_its_lines() {
    use super::micro_compact_messages;
    use serde_json::json;
    let mut messages = Vec::new();
    // Whole-file read, then a later request for the same range that came
    // back truncated: the later read does not hold the early lines.
    round(
        &mut messages,
        "full",
        "read_file",
        json!({"path": "src/a.rs", "start_line": 1, "end_line": 60}),
        numbered_range("src/a.rs", 1, 60),
    );
    round(
        &mut messages,
        "cut",
        "read_file",
        json!({"path": "src/a.rs", "start_line": 1, "end_line": 60}),
        numbered_range("src/a.rs", 1, 20),
    );
    // A narrower earlier read is covered by a later wider one even though
    // the requests differ.
    round(
        &mut messages,
        "narrow",
        "read_file",
        json!({"path": "src/b.rs", "start_line": 10, "end_line": 30}),
        numbered_range("src/b.rs", 10, 30),
    );
    round(
        &mut messages,
        "wide",
        "read_file",
        json!({"path": "src/b.rs"}),
        numbered_range("src/b.rs", 1, 60),
    );
    // Identical returned lines of another file do not cover this one.
    round(
        &mut messages,
        "other",
        "read_file",
        json!({"path": "src/c.rs"}),
        numbered_range("src/c.rs", 1, 60),
    );
    round(
        &mut messages,
        "last",
        "read_file",
        json!({"path": "src/d.rs"}),
        numbered_range("src/d.rs", 1, 60),
    );
    let (out, stats) =
        micro_compact_messages(&messages, &stored_outcomes(&messages), 1, usize::MAX);
    assert!(
        !is_tombstone(result(&out, "full")),
        "the cut-off read kept lines 21-60 alive"
    );
    assert!(
        !is_tombstone(result(&out, "cut")),
        "the latest read of the file"
    );
    assert!(is_tombstone(result(&out, "narrow")));
    assert!(!is_tombstone(result(&out, "wide")));
    assert!(!is_tombstone(result(&out, "other")));
    assert!(!is_tombstone(result(&out, "last")));
    assert_eq!(stats.superseded_reads, 1);
}

#[test]
fn an_edit_invalidates_only_older_reads_and_never_the_recent_window() {
    use super::micro_compact_messages;
    use serde_json::json;
    let edit = |messages: &mut Vec<_>, id: &str| {
        round(
            messages,
            id,
            "edit_file",
            json!({"path": "src/a.rs", "old": "a", "new": "b"}),
            "Wrote 4000 bytes to src/a.rs.".into(),
        );
    };
    let mut messages = Vec::new();
    round(
        &mut messages,
        "before",
        "read_file",
        json!({"path": "src/a.rs"}),
        numbered_range("src/a.rs", 1, 60),
    );
    edit(&mut messages, "edit");
    round(
        &mut messages,
        "after",
        "read_file",
        json!({"path": "src/a.rs"}),
        numbered_range("src/a.rs", 1, 60),
    );
    // A read of a changed file inside the recent window stays, though an
    // edit followed it.
    round(
        &mut messages,
        "recent",
        "read_file",
        json!({"path": "src/e.rs"}),
        numbered_range("src/e.rs", 1, 60),
    );
    round(
        &mut messages,
        "recent_edit",
        "edit_file",
        json!({"path": "src/e.rs", "old": "a", "new": "b"}),
        "Wrote 4000 bytes to src/e.rs.".into(),
    );
    // Four rounds stay verbatim: `recent`, `recent_edit` and two more.
    let (out, stats) =
        micro_compact_messages(&messages, &stored_outcomes(&messages), 2, usize::MAX);
    assert!(is_tombstone(result(&out, "before")), "older than the edit");
    assert!(!is_tombstone(result(&out, "after")), "read after the edit");
    assert!(
        !is_tombstone(result(&out, "recent")),
        "inside the protected window"
    );
    assert_eq!(stats.superseded_reads, 1);
    // The same history with a wider window protects the first read too.
    let (kept, stats) =
        micro_compact_messages(&messages, &stored_outcomes(&messages), 6, usize::MAX);
    assert!(!is_tombstone(result(&kept, "before")));
    assert!(!stats.changed());
}

#[test]
fn an_edit_that_changed_nothing_does_not_invalidate_earlier_reads() {
    use super::micro_compact_messages;
    use serde_json::json;
    let mut messages = Vec::new();
    round(
        &mut messages,
        "read",
        "read_file",
        json!({"path": "src/a.rs"}),
        numbered_range("src/a.rs", 1, 60),
    );
    round(
        &mut messages,
        "noop",
        "edit_file",
        json!({"path": "src/a.rs", "old": "a", "new": "a"}),
        "UNCHANGED: nothing to do".into(),
    );
    round(
        &mut messages,
        "tail",
        "shell",
        json!({"command": "true"}),
        "ok".into(),
    );
    // The stored outcome says nothing changed, whatever the text says.
    let outcomes = HashMap::from([
        ("read".to_owned(), ToolOutcome::Succeeded),
        ("noop".to_owned(), ToolOutcome::Succeeded),
    ]);
    let (out, stats) = micro_compact_messages(&messages, &outcomes, 1, usize::MAX);
    assert!(!is_tombstone(result(&out, "read")));
    assert!(!stats.changed());
    // The same history with the edit recorded as a change collapses it.
    let outcomes = HashMap::from([
        ("read".to_owned(), ToolOutcome::Succeeded),
        ("noop".to_owned(), ToolOutcome::Changed),
    ]);
    let (out, _) = micro_compact_messages(&messages, &outcomes, 1, usize::MAX);
    assert!(is_tombstone(result(&out, "read")));
}

#[test]
fn the_read_that_replaced_a_collapsed_one_keeps_its_text() {
    use super::micro_compact_messages;
    use serde_json::json;
    let mut messages = Vec::new();
    round(
        &mut messages,
        "old",
        "read_file",
        json!({"path": "src/a.rs"}),
        numbered_range("src/a.rs", 1, 60),
    );
    round(
        &mut messages,
        "cover",
        "read_file",
        json!({"path": "src/a.rs"}),
        numbered_range("src/a.rs", 1, 60),
    );
    // A bulky read nothing replaced is still folded once it is old.
    round(
        &mut messages,
        "alone",
        "read_file",
        json!({"path": "src/b.rs"}),
        numbered_range("src/b.rs", 1, 60),
    );
    round(
        &mut messages,
        "tail",
        "shell",
        json!({"command": "true"}),
        "ok".into(),
    );
    let (out, stats) = micro_compact_messages(&messages, &stored_outcomes(&messages), 1, 1024);
    assert!(is_tombstone(result(&out, "old")));
    assert_eq!(result(&out, "cover"), numbered_range("src/a.rs", 1, 60));
    assert!(result(&out, "alone").contains("[... folded"));
    assert_eq!((stats.superseded_reads, stats.folded_outputs), (1, 1));
}

#[test]
fn protection_follows_the_stored_outcome_and_never_the_text() {
    use super::micro_compact_messages;
    use serde_json::json;
    let mut quoting = numbered_range("src/quote.rs", 1, 60);
    quoting.push_str("    9|// Execution uncertain\n");
    let quoted_len = quoting.len();
    let mut messages = Vec::new();
    // A file that quotes the runtime's own phrases is still just a file.
    round(
        &mut messages,
        "quote",
        "read_file",
        json!({"path": "src/quote.rs"}),
        quoting,
    );
    // A result whose outcome is a failure, a denial or an uncertain one is
    // kept, whatever it says. So is one with no outcome that says it was
    // ordinary: an old journal's row, or a request that was cancelled.
    for id in [
        "failed",
        "denied",
        "uncertain",
        "unknown",
        "unrecorded",
        "fine",
    ] {
        round(
            &mut messages,
            id,
            "shell",
            json!({"command": id}),
            "x".repeat(4096),
        );
    }
    round(
        &mut messages,
        "tail",
        "shell",
        json!({"command": "true"}),
        "ok".into(),
    );
    let outcomes = HashMap::from([
        ("quote".to_owned(), ToolOutcome::Succeeded),
        ("failed".to_owned(), ToolOutcome::Failed),
        ("denied".to_owned(), ToolOutcome::Denied),
        ("uncertain".to_owned(), ToolOutcome::Uncertain),
        ("unknown".to_owned(), ToolOutcome::Unknown),
        ("fine".to_owned(), ToolOutcome::Succeeded),
    ]);
    let (out, stats) = micro_compact_messages(&messages, &outcomes, 1, 1024);
    assert!(result(&out, "quote").len() < quoted_len, "compacted");
    for id in ["failed", "denied", "uncertain", "unknown", "unrecorded"] {
        assert_eq!(result(&out, id).len(), 4096, "{id} is verbatim");
    }
    assert!(result(&out, "fine").contains("[... folded"));
    assert_eq!(stats.folded_outputs, 2);
}

#[test]
fn a_checkpoint_preserves_the_constraints_the_outcome_names_and_never_those_the_text_quotes() {
    use serde_json::json;
    let mut messages = Vec::new();
    round(
        &mut messages,
        "quotes",
        "read_file",
        json!({"path": "src/a.rs"}),
        "    9|// Execution uncertain\n   10|// DENIED: not this\n".into(),
    );
    round(
        &mut messages,
        "refused",
        "shell",
        json!({"command": "rm"}),
        "no".into(),
    );
    round(
        &mut messages,
        "unsure",
        "shell",
        json!({"command": "make"}),
        "no".into(),
    );
    let outcomes = HashMap::from([
        ("quotes".to_owned(), ToolOutcome::Succeeded),
        ("refused".to_owned(), ToolOutcome::Denied),
        ("unsure".to_owned(), ToolOutcome::Uncertain),
    ]);

    let systems = super::collect_preserved_systems(&messages, &messages, &outcomes).unwrap();

    let kept: Vec<_> = systems
        .iter()
        .filter_map(|m| m.content.as_deref())
        .collect();
    assert_eq!(kept.len(), 2, "{kept:?}");
    assert!(
        kept.iter().all(|text| !text.contains("src/a.rs")),
        "{kept:?}"
    );
    assert!(kept.iter().any(|text| text.contains("rm")));
    assert!(kept.iter().any(|text| text.contains("make")));
}

#[test]
fn the_read_inventory_skips_failed_reads_by_outcome_and_keeps_those_of_old_journals() {
    use serde_json::json;
    let mut messages = Vec::new();
    round(
        &mut messages,
        "old",
        "read_file",
        json!({"path": "src/old.rs"}),
        numbered_range("src/old.rs", 1, 3),
    );
    round(
        &mut messages,
        "bad",
        "read_file",
        json!({"path": "src/bad.rs"}),
        numbered_range("src/bad.rs", 1, 3),
    );
    let outcomes = HashMap::from([("bad".to_owned(), ToolOutcome::Failed)]);

    let inventory = super::read_inventory(&messages, &outcomes);

    assert!(
        inventory.contains("src/old.rs"),
        "no outcome recorded: {inventory}"
    );
    assert!(!inventory.contains("src/bad.rs"), "{inventory}");
}

#[test]
fn the_recent_window_is_verbatim_even_for_a_bulky_or_superseded_result() {
    use super::micro_compact_messages;
    use serde_json::json;
    let mut messages = Vec::new();
    for id in ["a", "b", "c"] {
        round(
            &mut messages,
            id,
            "read_file",
            json!({"path": "src/a.rs"}),
            numbered_range("src/a.rs", 1, 60),
        );
    }
    // Every read is covered by a later one, but with a window of three
    // rounds none of them is old enough to change.
    let (out, stats) = micro_compact_messages(&messages, &stored_outcomes(&messages), 3, 100);
    assert_eq!(out, messages);
    assert!(!stats.changed());
}

#[test]
fn a_tombstone_names_the_real_call_only_when_the_tool_is_offered() {
    use super::micro_compact_messages_with_seqs;
    use serde_json::json;
    let mut messages = Vec::new();
    round(
        &mut messages,
        "old",
        "read_file",
        json!({"path": "src/a.rs"}),
        numbered_range("src/a.rs", 1, 60),
    );
    round(
        &mut messages,
        "new",
        "read_file",
        json!({"path": "src/a.rs"}),
        numbered_range("src/a.rs", 1, 60),
    );
    round(
        &mut messages,
        "log",
        "shell",
        json!({"command": "cargo test"}),
        "log line padding padding\n".repeat(200),
    );
    round(
        &mut messages,
        "tail",
        "shell",
        json!({"command": "true"}),
        "ok".into(),
    );
    let seqs = std::collections::HashMap::from([("old".into(), 7), ("log".into(), 9)]);
    let (offered, _) =
        micro_compact_messages_with_seqs(&messages, &seqs, &stored_outcomes(&messages), 1, 1024);
    let call = |seq: i64| {
        format!(
            "research tool with request {{\"operation\":\"history_read\",\"seq\":{seq},\"offset\":0}}"
        )
    };
    assert!(
        result(&offered, "old").contains(&call(7)),
        "{}",
        result(&offered, "old")
    );
    assert!(
        result(&offered, "log").contains(&call(9)),
        "{}",
        result(&offered, "log")
    );

    let (silent, stats) = micro_compact_messages_with_seqs(
        &messages,
        &HashMap::new(),
        &stored_outcomes(&messages),
        1,
        1024,
    );
    assert!(stats.changed());
    for id in ["old", "log"] {
        let text = result(&silent, id);
        assert!(!text.contains("history_read"), "{text}");
        assert!(!text.contains("research"), "{text}");
    }
}

#[test]
fn micro_compact_folds_aged_bulky_outputs_preserves_recent_rounds_safety_and_sqlite_history() {
    use super::{
        MICRO_COMPACT_BULKY_BYTES, MICRO_COMPACT_RECENT_ROUNDS, micro_compact_messages_with_seqs,
    };
    use builder_core::domain::protocol::{Message, Role};
    use builder_store::Store;
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("micro-compact", "local", home.path(), "system instructions")
        .unwrap();
    store
        .append(
            &session,
            &Message::text(Role::User, "PIN: never skip verification"),
        )
        .unwrap();

    let bulky_aged = format!(
        "HEAD_MARKER_OLD\n{}TAIL_MARKER_OLD\n",
        "aged shell log line padding padding padding\n".repeat(120)
    );
    let denied_aged = format!("DENIED: user refused shell command {}", "x".repeat(3000));
    let bulky_recent = format!(
        "HEAD_MARKER_RECENT\n{}TAIL_MARKER_RECENT\n",
        "recent shell log line padding padding padding\n".repeat(120)
    );

    // Round 1 (aged): bulky shell output -> should fold
    store
        .append(
            &session,
            &tool_call_msg("s1", "shell", json!({"command": "cargo test"})),
        )
        .unwrap();
    store.claim_tool(&session, "s1").unwrap();
    store
        .complete_tool_with_outcome(&session, "s1", &bulky_aged, ToolOutcome::Succeeded)
        .unwrap();

    // Round 2 (aged): denied tool output (> 2 KiB) -> MUST stay verbatim for safety!
    store
        .append(
            &session,
            &tool_call_msg("s2", "shell", json!({"command": "rm -rf"})),
        )
        .unwrap();
    store.claim_tool(&session, "s2").unwrap();
    store
        .complete_tool_with_outcome(&session, "s2", &denied_aged, ToolOutcome::Denied)
        .unwrap();

    // Rounds 3..=6 (last 4 recent rounds): MUST stay verbatim
    for idx in 3..=6 {
        let id = format!("s{idx}");
        store
            .append(
                &session,
                &tool_call_msg(&id, "shell", json!({"command": format!("step {idx}")})),
            )
            .unwrap();
        store.claim_tool(&session, &id).unwrap();
        store
            .complete_tool_with_outcome(&session, &id, &bulky_recent, ToolOutcome::Succeeded)
            .unwrap();
    }

    let messages = store.messages(&session).unwrap();
    let seqs = store.tool_result_seqs(&session).unwrap();
    let s1_seq = seqs["s1"];

    let (compacted, stats) = micro_compact_messages_with_seqs(
        &messages,
        &seqs,
        &store.tool_outcomes(&session).unwrap(),
        MICRO_COMPACT_RECENT_ROUNDS,
        MICRO_COMPACT_BULKY_BYTES,
    );
    assert_eq!(stats.superseded_reads, 0);
    assert_eq!(stats.folded_outputs, 1);
    assert!(stats.saved_tokens() > 1500, "{stats:?}");

    // Aged bulky output s1 was folded with head, tail, and the exact history_read call.
    let s1_msg = compacted
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("s1"))
        .unwrap();
    let s1_text = s1_msg.content.as_deref().unwrap();
    assert!(s1_text.contains("HEAD_MARKER_OLD"), "{s1_text}");
    assert!(s1_text.contains("TAIL_MARKER_OLD"), "{s1_text}");
    assert!(
        s1_text.contains(&format!(
            "research tool with request {{\"operation\":\"history_read\",\"seq\":{s1_seq},\"offset\":0}}"
        )),
        "{s1_text}"
    );

    // Aged DENIED result stayed 100% verbatim.
    let s2_msg = compacted
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("s2"))
        .unwrap();
    assert_eq!(s2_msg.content.as_deref(), Some(denied_aged.as_str()));

    // Recent 4 rounds (s3..=s6) stayed 100% verbatim.
    for idx in 3..=6 {
        let id = format!("s{idx}");
        let msg = compacted
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some(id.as_str()))
            .unwrap();
        assert_eq!(msg.content.as_deref(), Some(bulky_recent.as_str()));
    }

    // SQLite journal stays 100% lossless: history_read returns full original s1!
    let page = store.evidence_page(&session, s1_seq, 0).unwrap();
    let raw_json = page["original_json_page"].as_str().unwrap();
    assert!(raw_json.contains("HEAD_MARKER_OLD"));
    assert!(raw_json.contains("TAIL_MARKER_OLD"));
    assert_eq!(
        store
            .history_messages(&session)
            .unwrap()
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("s1"))
            .unwrap()
            .content
            .as_deref(),
        Some(bulky_aged.as_str())
    );
}

#[test]
fn failed_inventory_captures_deterministic_failed_tool_outcomes() {
    use super::working_set::failed_inventory;
    use builder_core::domain::protocol::{Message, Role};
    use serde_json::json;

    let mut history = vec![Message::text(Role::User, "fix build")];
    round(
        &mut history,
        "f1",
        "shell",
        json!({"command": "cargo test"}),
        "error[E0308]: mismatched types\n  --> src/lib.rs:12:5".into(),
    );
    round(
        &mut history,
        "r1",
        "edit_file",
        json!({"path": "src/lib.rs", "old": "a", "new": "b"}),
        "NOT RUN: plan mode active".into(),
    );
    let outcomes = HashMap::from([
        ("f1".to_owned(), ToolOutcome::Failed),
        ("r1".to_owned(), ToolOutcome::Failed),
    ]);
    let failed = failed_inventory(&history, &outcomes);
    assert!(failed.contains("[Recent failed tool calls"), "{failed}");
    assert!(failed.contains("mismatched types"), "{failed}");
    assert!(
        !failed.contains("NOT RUN:"),
        "mode refusals should not pollute failed inventory: {failed}"
    );
}

#[test]
fn checkpoint_assembly_never_emits_consecutive_assistant_messages() {
    use super::checkpoint::CheckpointParts;
    use builder_core::domain::protocol::{Message, Role};
    use serde_json::json;

    let original = vec![
        Message::text(Role::System, "sys"),
        Message::text(Role::User, "do work"),
        Message::text(Role::Assistant, "tail plain reply"),
    ];
    let mut restored_call = Message::text(
        Role::Assistant,
        "[Restored successful file mutation. Exact historical call and result.]",
    );
    restored_call.tool_calls = tool_call_msg(
        "e1",
        "edit_file",
        json!({"path": "src/a.rs", "old": "a", "new": "b"}),
    )
    .tool_calls;
    let edits = vec![restored_call, Message::tool("e1", "Wrote src/a.rs".into())];
    let handoff = Message::text(Role::Assistant, "[Compacted handoff]\nsummary");

    let assembled = CheckpointParts {
        systems: vec![original[0].clone()],
        protected_users: &[],
        handoff,
        edits,
        working: vec![],
    }
    .assemble(&original, 1, 2);

    for pair in assembled.windows(2) {
        assert!(
            !(pair[0].role == Role::Assistant && pair[1].role == Role::Assistant),
            "found consecutive assistant messages: {assembled:?}"
        );
    }
    // Restored edit keeps its exact prefix intact.
    assert!(
        assembled.iter().any(|m| {
            m.role == Role::Assistant
                && m.content
                    .as_deref()
                    .is_some_and(|c| c.starts_with("[Restored successful file mutation."))
        }),
        "restored edit prefix was altered: {assembled:?}"
    );
    // Synthetic bridge starts with RUNTIME_PREFIX so turn trackers ignore it.
    assert!(
        assembled.iter().any(|m| {
            m.role == Role::User
                && m.content
                    .as_deref()
                    .is_some_and(|c| c.starts_with(builder_core::domain::markers::RUNTIME_PREFIX))
        }),
        "expected RUNTIME_PREFIX bridge: {assembled:?}"
    );
}

#[test]
fn checkpoint_never_merges_verbatim_tail_assistant_into_handoff() {
    use super::checkpoint::CheckpointParts;
    use builder_core::domain::protocol::{Message, Role};

    let mut tail_reply = assistant_with_state();
    tail_reply.content = Some("verbatim tail reply".into());
    let original = vec![
        Message::text(Role::System, "sys"),
        Message::text(Role::User, "do work"),
        tail_reply.clone(),
    ];
    let handoff = Message::text(Role::Assistant, "[Compacted handoff]\nsummary");
    let assembled = CheckpointParts {
        systems: vec![original[0].clone()],
        protected_users: &[],
        handoff,
        edits: vec![],
        working: vec![],
    }
    .assemble(&original, 1, 2);

    // Zero consecutive assistants, AND verbatim tail message keeps its exact
    // content, reasoning, and provider_state untouched!
    for pair in assembled.windows(2) {
        assert!(!(pair[0].role == Role::Assistant && pair[1].role == Role::Assistant));
    }
    assert!(
        assembled.iter().any(|m| m == &tail_reply),
        "verbatim tail assistant was altered or merged: {assembled:?}"
    );
}

#[tokio::test]
async fn manual_compact_clears_pinned_mask_watermark() {
    use crate::agent::{Agent, ApprovalMode};
    use builder_config::Profile;
    use builder_core::domain::protocol::{Message, Role};
    use builder_provider::{Event, Provider};
    use builder_store::Store;

    struct DummySummarizer;
    impl Provider for DummySummarizer {
        async fn complete(
            &self,
            _: &[Message],
            _: &[serde_json::Value],
            _: &mut dyn FnMut(Event),
        ) -> anyhow::Result<Message> {
            Ok(Message::text(Role::Assistant, "Compacted handoff summary."))
        }
    }

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("wm", "local", home.path(), "system prompt")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "turn 1"))
        .unwrap();
    for i in 1..=6 {
        let id = format!("c{i}");
        store
            .append(
                &session,
                &tool_call_msg(&id, "shell", serde_json::json!({"command": "echo hi"})),
            )
            .unwrap();
        store.claim_tool(&session, &id).unwrap();
        store
            .complete_tool_with_outcome(
                &session,
                &id,
                &"log-line\n".repeat(400),
                ToolOutcome::Succeeded,
            )
            .unwrap();
    }
    store
        .append(&session, &Message::text(Role::User, "turn 2"))
        .unwrap();

    let agent = Agent::new(
        DummySummarizer,
        Profile {
            context_tokens: Some(32_768),
            max_output_tokens: 2_048,
            ..Profile::default()
        },
        builder_tools::Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::ReadOnly,
        None,
    );

    // Pin a watermark batch directly, then run manual `agent.compact(...)`.
    let raw_msgs = store.messages(&session).unwrap();
    let mut msgs = raw_msgs.clone();
    let seqs = store.tool_result_seqs(&session).unwrap();
    let outcomes = store.tool_outcomes(&session).unwrap();
    {
        let mut wm = agent.mask_watermark.lock().unwrap();
        let stats = wm.plan_and_pin_batch(&raw_msgs, &mut msgs, &seqs, &outcomes, 4_000);
        assert!(stats.changed());
        assert!(!wm.is_empty());
    }

    assert!(agent.compact(&mut store, &mut |_| {}).await.unwrap());
    assert!(
        agent.mask_watermark.lock().unwrap().is_empty(),
        "manual /compact must clear pinned mask watermark after checkpointing"
    );
}

/// A subagent's report arrives in the user's role in the middle of a turn. The
/// request it is part of stays verbatim; the report is summarized like the rest.
#[tokio::test]
async fn a_checkpoint_keeps_the_request_and_not_a_runtime_note_after_it() {
    use crate::agent::{Agent, ApprovalMode};
    use builder_config::Profile;
    use builder_core::domain::{
        markers::RUNTIME_PREFIX,
        protocol::{Message, Role},
    };
    use builder_provider::{Event, Provider};
    use builder_store::Store;

    struct Summarizer;
    impl Provider for Summarizer {
        async fn complete(
            &self,
            _: &[Message],
            _: &[serde_json::Value],
            _: &mut dyn FnMut(Event),
        ) -> anyhow::Result<Message> {
            Ok(Message::text(Role::Assistant, "Compacted handoff summary."))
        }
    }

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("note", "local", home.path(), "system prompt")
        .unwrap();
    let request = Message::text(Role::User, "fix the lock");
    store.append(&session, &request).unwrap();
    for i in 1..=6 {
        let id = format!("c{i}");
        let call = tool_call_msg(&id, "shell", serde_json::json!({"command": "echo hi"}));
        store.append(&session, &call).unwrap();
        store.claim_tool(&session, &id).unwrap();
        let output = "log-line\n".repeat(400);
        store
            .complete_tool_with_outcome(&session, &id, &output, ToolOutcome::Succeeded)
            .unwrap();
        if i == 2 {
            let note = format!("{RUNTIME_PREFIX}, not a new request] a report");
            store
                .append(&session, &Message::text(Role::User, note))
                .unwrap();
        }
    }
    let agent = Agent::new(
        Summarizer,
        Profile {
            context_tokens: Some(32_768),
            max_output_tokens: 2_048,
            ..Profile::default()
        },
        builder_tools::Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::ReadOnly,
        None,
    );

    assert!(agent.compact(&mut store, &mut |_| {}).await.unwrap());
    let kept: Vec<Message> = store
        .messages(&session)
        .unwrap()
        .into_iter()
        .filter(|message| message.role == Role::User)
        .collect();
    assert_eq!(kept, [request]);
}

/// A reviewer that only thought and called tools lost its findings at every
/// checkpoint and worked them out again.
#[test]
fn notes_since_the_last_answer_go_to_the_summarizer_within_the_limit() {
    use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
    let thought = |reasoning: &str, content: &str| Message {
        reasoning: Some(reasoning.into()),
        ..Message::text(Role::Assistant, content)
    };
    let working = |id: &str, reasoning: &str| {
        let mut message = thought(reasoning, "");
        message.tool_calls.push(ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: "search".into(),
                arguments: "{}".into(),
            },
        });
        message
    };
    let messages = [
        Message::text(Role::User, "review"),
        thought("already reported", "The report."),
        Message::text(Role::User, "again"),
        working("a", "a.rs:7 is wrong"),
        Message::tool("a", "hits".into()),
        working("b", &format!("{}so b.rs:9 is fine", "\u{e9}".repeat(500))),
        Message::tool("b", "hits".into()),
    ];
    let notes = super::unreported_reasoning(&messages, 200, |_| true);
    assert_eq!(notes.keys().copied().collect::<Vec<_>>(), [3, 5]);
    assert_eq!(notes[&3], "a.rs:7 is wrong", "a short note is whole");
    assert!(notes[&5].starts_with("[start left out] \u{e9}"));
    assert!(notes[&5].ends_with("so b.rs:9 is fine"));
    assert!(notes[&5].len() <= 200, "{}", notes[&5].len());

    let whole = super::unreported_reasoning(&messages, 10_000, |_| true);
    assert!(whole[&5].starts_with('\u{e9}') && whole[&5].len() > 1_000);

    // Excluded tail notes must not shrink the byte budget for kept notes.
    let filtered = super::unreported_reasoning(&messages, 50, |i| i < 5);
    assert_eq!(filtered.keys().copied().collect::<Vec<_>>(), [3]);
    assert_eq!(filtered[&3], "a.rs:7 is wrong");

    // Many notes on a tight budget keep the newest and never exceed `limit`.
    let mut many = vec![Message::text(Role::User, "review")];
    for i in 0..40 {
        many.push(working(
            &format!("c{i}"),
            &format!("{}conclusion {i}", "x".repeat(120)),
        ));
    }
    let bounded = super::unreported_reasoning(&many, 200, |_| true);
    let total_bytes: usize = bounded.values().map(String::len).sum();
    assert!(total_bytes <= 200, "total {total_bytes} exceeded 200");
    assert!(bounded.values().any(|v| v.ends_with("conclusion 39")));
    assert!(bounded.values().all(|v| v != "[start left out] "));

    let tiny = super::unreported_reasoning(&many, 10, |_| true);
    let tiny_bytes: usize = tiny.values().map(String::len).sum();
    assert!(tiny_bytes <= 10, "total {tiny_bytes} exceeded 10");
    assert!(tiny.values().any(|v| v.ends_with("39")));
    assert!(super::unreported_reasoning(&many, 0, |_| true).is_empty());
}

#[tokio::test]
async fn calibrated_checkpoint_succeeds_at_80_percent_real_context_and_isolates_auxiliary_usage() {
    use crate::agent::{Agent, AgentEvent, ApprovalMode, estimate_history_text_tokens};
    use builder_config::Profile;
    use builder_core::domain::{
        protocol::{Message, Role, Usage},
        session::{JournalRepository, SessionRepository},
        usage::{UsageRepository, UsageSample},
    };
    use builder_provider::{Event, Provider};
    use builder_store::Store;

    struct UsageEmittingSummarizer;
    impl Provider for UsageEmittingSummarizer {
        async fn complete(
            &self,
            _messages: &[Message],
            _tools: &[serde_json::Value],
            emit: &mut dyn FnMut(Event),
        ) -> anyhow::Result<Message> {
            emit(Event::Usage(Usage {
                prompt_tokens: Some(4_500),
                completion_tokens: Some(120),
                ..Usage::default()
            }));
            Ok(Message::text(
                Role::Assistant,
                "Goal: finish refactor. Established: checked modules. Next: apply fix.",
            ))
        }
    }

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("cal-80", "local", home.path(), "You are Buildog.")
        .unwrap();
    // Build a conversation whose RAW estimate (~22_000 tokens) EXCEEDS the
    // 16_000-token window, while its calibrated real size (~11_000 tokens at
    // density 0.5) is ~69% of the window (with reserved output = ~81%).
    for i in 0..8 {
        store
            .append(
                &session,
                &Message::text(Role::User, format!("Turn {i}: inspect module {i}")),
            )
            .unwrap();
        store
            .append(
                &session,
                &Message::text(
                    Role::Assistant,
                    format!("Findings {i}: {}", "code ".repeat(1_050)),
                ),
            )
            .unwrap();
    }
    store
        .append(&session, &Message::text(Role::User, "apply the fix"))
        .unwrap();

    let profile = Profile {
        context_tokens: Some(16_000),
        max_output_tokens: 2_048,
        auto_compact: true,
        compact_at_percent: 80,
        ..Profile::default()
    };
    let raw_before = estimate_history_text_tokens(&store.messages(&session).unwrap(), &profile);
    assert!(
        raw_before > 16_000,
        "premise: raw tokens ({raw_before}) must exceed window (16_000)"
    );

    // Anchor calibration at 0.5 tokens/raw-estimate (~4 bytes/token).
    let identity = serde_json::json!([profile.api.as_str(), profile.base_url, profile.model]);
    let source = builder_core::domain::memory::digest(identity.to_string().as_bytes());
    store
        .save_usage_sample(
            &session,
            &source,
            UsageSample {
                conversation: raw_before,
                overhead: 0,
                accepted: raw_before / 2,
            },
        )
        .unwrap();

    let agent = Agent::new(
        UsageEmittingSummarizer,
        profile,
        builder_tools::Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::ReadOnly,
        None,
    );

    let mut events = Vec::new();
    let compacted = agent
        .compact(&mut store, &mut |e| events.push(e))
        .await
        .expect("calibrated checkpoint at ~80% real context must succeed even when raw > window");
    assert!(compacted);

    // Auxiliary summary Usage must NEVER appear as main AgentEvent::Model(Event::Usage).
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::Model(Event::Usage(_)))),
        "compaction usage must not pollute main AgentEvent::Model stream"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::AuxiliaryUsage { usage, .. } if usage.prompt_tokens == Some(4_500))),
        "compaction usage should be emitted as AuxiliaryUsage"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::ContextUpdated(_))),
        "compaction should emit ContextUpdated"
    );
    // Session usage ledger still records the compaction call accurately.
    let ledger = store.session_usage(&session).unwrap();
    assert_eq!(ledger.len(), 1);
    assert!(ledger[0].prompt_tokens >= 4_500);
}

#[tokio::test]
async fn manual_compact_ignores_stale_mask_watermark_when_auto_compact_disabled() {
    use crate::agent::{Agent, ApprovalMode};
    use builder_config::Profile;
    use builder_core::domain::{
        execution::{ExecutionRepository, ToolOutcome},
        protocol::{Function, Message, Role, ToolCall},
        session::{JournalRepository, SessionRepository},
    };
    use builder_provider::{Event, Provider};
    use builder_store::Store;
    use std::sync::{Arc, Mutex};

    struct CapturingSummarizer(Arc<Mutex<Vec<String>>>);
    impl Provider for CapturingSummarizer {
        async fn complete(
            &self,
            messages: &[Message],
            _tools: &[serde_json::Value],
            _emit: &mut dyn FnMut(Event),
        ) -> anyhow::Result<Message> {
            self.0
                .lock()
                .unwrap()
                .push(serde_json::to_string(messages).unwrap());
            Ok(Message::text(Role::Assistant, "Compacted handoff summary."))
        }
    }

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let session = store
        .create("no-auto", "local", home.path(), "You are Buildog.")
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "inspect log"))
        .unwrap();
    let mut call = Message::text(Role::Assistant, "");
    call.tool_calls.push(ToolCall {
        id: "c1".into(),
        kind: "function".into(),
        function: Function {
            name: "shell".into(),
            arguments: r#"{"command":"cat log"}"#.into(),
        },
    });
    store.append(&session, &call).unwrap();
    store.claim_tool(&session, "c1").unwrap();
    let full_body = format!("UNIQUE_UNMASKED_TOKEN\n{}", "line\n".repeat(700));
    store
        .complete_tool_with_outcome(&session, "c1", &full_body, ToolOutcome::Succeeded)
        .unwrap();
    store
        .append(&session, &Message::text(Role::User, "next step"))
        .unwrap();

    let captured = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        CapturingSummarizer(Arc::clone(&captured)),
        Profile {
            auto_compact: false,
            context_tokens: Some(32_768),
            max_output_tokens: 2_048,
            ..Profile::default()
        },
        builder_tools::Workspace::unenforced(home.path()).unwrap(),
        session.clone(),
        ApprovalMode::ReadOnly,
        None,
    );
    // Simulate a stale pinned mask left over from when auto_compact was on.
    agent.mask_watermark.lock().unwrap().replace_from_map(
        [("c1".to_owned(), "[stale masked placeholder]".to_owned())]
            .into_iter()
            .collect(),
    );

    assert!(agent.compact(&mut store, &mut |_| {}).await.unwrap());
    let summary_prompts = captured.lock().unwrap().join("\n");
    assert!(
        summary_prompts.contains("UNIQUE_UNMASKED_TOKEN"),
        "disabling auto_compact must not bake stale masks into manual /compact: {summary_prompts}"
    );
}

#[test]
fn unread_results_are_found_and_cut_only_as_far_as_they_must_be() {
    let ask = tool_call_msg("c1", "read_file", serde_json::json!({"path": "a"}));
    let mut result = Message::text(Role::Tool, "x".repeat(20_000));
    result.tool_call_id = Some("c1".into());
    let mut history = vec![Message::text(Role::User, "go"), ask, result];
    assert_eq!(super::checkpoint::unread_batch(&history), Some(1));

    let batch = &history[1..];
    let size = |messages: &[Message]| -> usize {
        messages
            .iter()
            .filter_map(|m| m.content.as_deref().map(str::len))
            .sum()
    };
    let whole = super::checkpoint::fit_results(batch, |_| true);
    assert_eq!(size(&whole), size(batch));
    let cut = super::checkpoint::fit_results(batch, |tail| size(tail) < 10_000);
    assert!((6_000..10_000).contains(&size(&cut)), "{}", size(&cut));
    assert!(
        cut[1]
            .content
            .as_deref()
            .unwrap()
            .contains(super::UNFIT_RESULT)
    );

    history.push(Message::text(Role::Assistant, "read it"));
    assert_eq!(super::checkpoint::unread_batch(&history), None);
}
