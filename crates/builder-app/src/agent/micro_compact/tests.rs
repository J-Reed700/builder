use super::*;
use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
use serde_json::json;
use std::collections::HashMap;

fn tool_call_msg(id: &str, name: &str, args: serde_json::Value) -> Message {
    let mut msg = Message::text(Role::Assistant, "");
    msg.tool_calls.push(ToolCall {
        id: id.into(),
        kind: "function".into(),
        function: Function {
            name: name.into(),
            arguments: args.to_string(),
        },
    });
    msg
}

fn round(
    messages: &mut Vec<Message>,
    id: &str,
    name: &str,
    args: serde_json::Value,
    result: String,
) {
    messages.push(tool_call_msg(id, name, args));
    messages.push(Message::tool(id, result));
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

fn result<'a>(messages: &'a [Message], id: &str) -> &'a str {
    messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some(id))
        .and_then(|m| m.content.as_deref())
        .unwrap()
}

fn stored_outcomes(messages: &[Message]) -> HashMap<String, ToolOutcome> {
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

#[test]
fn outbound_target_tokens_lands_in_healthy_headroom_band() {
    assert_eq!(outbound_target_tokens(100_000, 90), 70_000);
    assert_eq!(outbound_target_tokens(100_000, 85), 70_000);
    assert_eq!(outbound_target_tokens(100_000, 80), 65_000);
    assert_eq!(outbound_target_tokens(100_000, 75), 60_000);
    assert_eq!(outbound_target_tokens(100_000, 60), 45_000);
    assert_eq!(outbound_target_tokens(100_000, 50), 40_000);
}

#[test]
fn budgeted_micro_compaction_stops_oldest_first_once_target_is_met() {
    let big = "a".repeat(8_000);
    let mut messages = vec![Message::text(Role::User, "turn 1")];
    round(&mut messages, "c1", "run_command", json!({}), big.clone());
    round(&mut messages, "c2", "run_command", json!({}), big.clone());
    round(&mut messages, "c3", "run_command", json!({}), big.clone());
    messages.push(Message::text(Role::User, "turn 2"));
    round(&mut messages, "c4", "run_command", json!({}), "ok".into());
    round(&mut messages, "c5", "run_command", json!({}), "ok".into());

    let outcomes = stored_outcomes(&messages);
    // One 8 KiB output sheds ~3.7k tokens; target 3_000 should fold ONLY c1
    // and leave c2 and c3 completely intact.
    let (out, stats) = micro_compact_messages_with_policy(
        &messages,
        &HashMap::new(),
        &outcomes,
        MicroCompactPolicy {
            recent_rounds: 2,
            bulky_bytes: 1024,
            budget: CompactionBudget::TargetShedTokens(3_000),
            active_turn: ActiveTurnProtection::PreserveActiveTurnReads,
        },
    );
    assert_eq!(stats.folded_outputs, 1);
    assert_eq!(stats.after_tokens, crate::agent::estimate_tokens(&out));
    assert!(result(&out, "c1").contains(FOLD_MARKER));
    assert_eq!(result(&out, "c2"), big.as_str());
    assert_eq!(result(&out, "c3"), big.as_str());
}

#[test]
fn superseded_reads_evict_before_prior_turn_bulky_outputs() {
    let mut messages = vec![Message::text(Role::User, "turn 1")];
    let big_log = "log-line\n".repeat(1_000);
    round(
        &mut messages,
        "s1",
        "run_command",
        json!({}),
        big_log.clone(),
    );
    round(
        &mut messages,
        "r_old",
        "read_file",
        json!({"path": "src/a.rs"}),
        numbered_range("src/a.rs", 1, 120),
    );
    round(
        &mut messages,
        "r_new",
        "read_file",
        json!({"path": "src/a.rs"}),
        numbered_range("src/a.rs", 1, 140),
    );
    messages.push(Message::text(Role::User, "turn 2"));
    round(
        &mut messages,
        "r_tail",
        "read_file",
        json!({"path": "src/b.rs"}),
        "small".into(),
    );

    let outcomes = stored_outcomes(&messages);
    // Budget is met purely by collapsing r_old; even though s1 is older
    // chronologically, tier 1 (superseded read) runs before tier 2 (bulky output).
    let (out, stats) = micro_compact_messages_with_policy(
        &messages,
        &HashMap::new(),
        &outcomes,
        MicroCompactPolicy {
            recent_rounds: 1,
            bulky_bytes: 1024,
            budget: CompactionBudget::TargetShedTokens(1_500),
            active_turn: ActiveTurnProtection::PreserveActiveTurnReads,
        },
    );
    assert_eq!(stats.superseded_reads, 1);
    assert_eq!(stats.folded_outputs, 0);
    assert_eq!(stats.after_tokens, crate::agent::estimate_tokens(&out));
    assert!(result(&out, "r_old").starts_with("[superseded read of src/a.rs"));
    assert_eq!(result(&out, "s1"), big_log.as_str());
}

#[test]
fn active_turn_reads_stay_verbatim_while_aged_non_reads_fold_as_last_resort() {
    let mut messages = vec![Message::text(Role::User, "prior turn")];
    let prior_log = "old-output\n".repeat(400);
    round(
        &mut messages,
        "prior",
        "run_command",
        json!({}),
        prior_log.clone(),
    );
    // Active review turn: bulky command output + 6 rounds of read_file calls (> recent_rounds=4).
    messages.push(Message::text(Role::User, "review pls"));
    let diff_out = "+pub fn reviewed_change() {}\n".repeat(300);
    round(
        &mut messages,
        "diff",
        "run_command",
        json!({"command": "git diff"}),
        diff_out.clone(),
    );
    let file_a = numbered_range("src/command_table.rs", 104, 220);
    let file_b = numbered_range("src/overrides.rs", 226, 340);
    round(
        &mut messages,
        "r1",
        "read_file",
        json!({"path": "src/command_table.rs"}),
        file_a.clone(),
    );
    round(
        &mut messages,
        "r2",
        "read_file",
        json!({"path": "src/overrides.rs"}),
        file_b.clone(),
    );
    for n in 3..=7 {
        round(
            &mut messages,
            &format!("r{n}"),
            "read_file",
            json!({"path": format!("src/f{n}.rs")}),
            "small".into(),
        );
    }

    let outcomes = stored_outcomes(&messages);

    // When prior-turn eviction alone satisfies the budget, active-turn diff
    // and reads ALL stay verbatim (tier 2 runs strictly before tier 3).
    let (out_modest, stats_modest) = micro_compact_messages_with_policy(
        &messages,
        &HashMap::new(),
        &outcomes,
        MicroCompactPolicy::outbound(1_500),
    );
    assert_eq!(stats_modest.folded_outputs, 1);
    assert!(result(&out_modest, "prior").contains(FOLD_MARKER));
    assert_eq!(result(&out_modest, "diff"), diff_out.as_str());
    assert_eq!(result(&out_modest, "r1"), file_a.as_str());
    assert_eq!(result(&out_modest, "r2"), file_b.as_str());

    // When a larger budget is needed (as on a long single-message run),
    // tier 3 folds the aged active-turn command/diff output before hitting
    // lossy LLM checkpoint compaction, while active-turn read_file outputs
    // remain 100% verbatim.
    let (out_large, stats_large) = micro_compact_messages_with_policy(
        &messages,
        &HashMap::new(),
        &outcomes,
        MicroCompactPolicy::outbound(50_000),
    );
    assert_eq!(stats_large.folded_outputs, 2);
    assert!(result(&out_large, "prior").contains(FOLD_MARKER));
    assert!(result(&out_large, "diff").contains(FOLD_MARKER));
    assert_eq!(result(&out_large, "r1"), file_a.as_str());
    assert_eq!(result(&out_large, "r2"), file_b.as_str());
}

#[test]
fn active_turn_superseded_read_is_still_collapsed_when_edited_or_covered() {
    let mut messages = vec![Message::text(Role::User, "fix bug")];
    let old_read = numbered_range("src/a.rs", 10, 80);
    let wide_read = numbered_range("src/a.rs", 1, 120);
    round(
        &mut messages,
        "r_narrow",
        "read_file",
        json!({"path": "src/a.rs"}),
        old_read,
    );
    round(
        &mut messages,
        "r_wide",
        "read_file",
        json!({"path": "src/a.rs"}),
        wide_read.clone(),
    );
    for n in 1..=5 {
        round(
            &mut messages,
            &format!("t{n}"),
            "run_command",
            json!({}),
            "ok".into(),
        );
    }

    let outcomes = stored_outcomes(&messages);
    let (out, stats) = micro_compact_messages_with_policy(
        &messages,
        &HashMap::new(),
        &outcomes,
        MicroCompactPolicy::outbound(50_000),
    );
    assert_eq!(stats.superseded_reads, 1);
    assert_eq!(stats.folded_outputs, 0);
    assert!(result(&out, "r_narrow").starts_with("[superseded read of src/a.rs (lines 10-80)"));
    assert_eq!(result(&out, "r_wide"), wide_read.as_str());
}

#[test]
fn mask_watermark_pins_discrete_batch_and_keeps_prefix_byte_identical_across_subsequent_rounds() {
    let mut watermark = MaskWatermark::default();
    let big = "line-of-verbose-log-output\n".repeat(400);
    let mut messages = vec![Message::text(Role::User, "turn 1")];
    round(&mut messages, "c1", "run_command", json!({}), big.clone());
    round(&mut messages, "c2", "run_command", json!({}), big.clone());
    round(&mut messages, "c3", "run_command", json!({}), big.clone());
    messages.push(Message::text(Role::User, "turn 2"));
    round(&mut messages, "c4", "run_command", json!({}), "ok".into());
    round(&mut messages, "c5", "run_command", json!({}), "ok".into());

    let outcomes = stored_outcomes(&messages);
    let seqs: HashMap<String, i64> = ["c1", "c2", "c3", "c4", "c5"]
        .into_iter()
        .enumerate()
        .map(|(i, id)| (id.to_owned(), (i as i64) + 1))
        .collect();

    // Cross threshold once: pin a discrete batch shedding ~5_000 tokens.
    let mut batch1 = messages.clone();
    let stats = watermark.plan_and_pin_batch(&messages, &mut batch1, &seqs, &outcomes, 5_000);
    assert!(stats.changed());
    assert_eq!(stats.after_tokens, crate::agent::estimate_tokens(&batch1));
    assert!(!watermark.is_empty());
    let pinned_count = watermark.len();

    // Subsequent round appends new messages without crossing the threshold:
    // watermark.apply() must reproduce the exact byte-identical prefix!
    let mut next_round = messages.clone();
    round(
        &mut next_round,
        "c6",
        "run_command",
        json!({}),
        "small".into(),
    );
    let applied_count = watermark.apply(&mut next_round);
    assert_eq!(applied_count, pinned_count);
    assert_eq!(watermark.len(), pinned_count);
    for (idx, prev_msg) in batch1.iter().enumerate() {
        assert_eq!(
            next_round[idx].content, prev_msg.content,
            "prefix message {idx} mutated between rounds, which would break KV prefix cache"
        );
    }
    // Clearing watermark on checkpoint resets all pinned entries.
    watermark.clear();
    assert!(watermark.is_empty());
}

#[test]
fn mask_watermark_second_batch_detects_covering_read_against_unmasked_messages() {
    let mut watermark = MaskWatermark::default();
    let mut messages = vec![Message::text(Role::User, "turn 1")];
    let narrow = numbered_range("src/a.rs", 10, 60);
    let wide = numbered_range("src/a.rs", 1, 100);
    let big_log = "verbose-log-line\n".repeat(400);
    round(&mut messages, "log1", "run_command", json!({}), big_log);
    round(
        &mut messages,
        "r_narrow",
        "read_file",
        json!({"path": "src/a.rs"}),
        narrow.clone(),
    );
    // Batch 1 occurs before `r_wide` exists; `r_narrow` is prior-turn bulky
    // (and could be folded if budget were huge), while `log1` is folded first
    // under a modest budget.
    messages.push(Message::text(Role::User, "turn 2"));
    round(&mut messages, "t1", "run_command", json!({}), "ok".into());
    round(&mut messages, "t2", "run_command", json!({}), "ok".into());
    round(&mut messages, "t3", "run_command", json!({}), "ok".into());
    round(&mut messages, "t4", "run_command", json!({}), "ok".into());
    round(&mut messages, "t5", "run_command", json!({}), "ok".into());

    let outcomes1 = stored_outcomes(&messages);
    let mut out1 = messages.clone();
    // Batch 1 folds `log1` only (modest budget stops before `r_narrow`).
    let stats1 =
        watermark.plan_and_pin_batch(&messages, &mut out1, &HashMap::new(), &outcomes1, 2_000);
    assert_eq!(stats1.folded_outputs, 1);
    assert_eq!(stats1.after_tokens, crate::agent::estimate_tokens(&out1));
    assert!(result(&out1, "log1").contains(FOLD_MARKER));
    assert_eq!(result(&out1, "r_narrow"), narrow.as_str());

    // Later, a second read covers `src/a.rs` lines 1..100 and ages past the
    // recent window (so batch 2 crosses threshold again). Even if an earlier
    // read in `out2` were folded, planning against UNMASKED `messages` still
    // sees `r_narrow` (lines 10-60) covered by `r_wide` (lines 1-100) and
    // collapses `r_narrow` as a SupersededRead while keeping `log1` byte-identical!
    round(
        &mut messages,
        "r_wide",
        "read_file",
        json!({"path": "src/a.rs"}),
        wide.clone(),
    );
    for n in 6..=10 {
        round(
            &mut messages,
            &format!("t{n}"),
            "run_command",
            json!({}),
            "ok".into(),
        );
    }
    let outcomes2 = stored_outcomes(&messages);
    let mut out2 = messages.clone();
    watermark.apply(&mut out2);
    let log1_after_batch1 = result(&out1, "log1").to_owned();
    let stats2 =
        watermark.plan_and_pin_batch(&messages, &mut out2, &HashMap::new(), &outcomes2, 2_000);
    assert_eq!(stats2.superseded_reads, 1);
    assert_eq!(stats2.after_tokens, crate::agent::estimate_tokens(&out2));
    assert!(
        result(&out2, "r_narrow").starts_with("[superseded read of src/a.rs (lines 10-60)"),
        "{}",
        result(&out2, "r_narrow")
    );
    assert_eq!(result(&out2, "r_wide"), wide.as_str());
    assert_eq!(
        result(&out2, "log1"),
        log1_after_batch1.as_str(),
        "previously pinned mask must remain byte-identical across batch 2"
    );
}

#[test]
fn mask_watermark_apply_prunes_rewound_call_ids() {
    let mut watermark = MaskWatermark::default();
    let big = "line-of-verbose-log-output\n".repeat(400);
    let mut messages = vec![Message::text(Role::User, "turn 1")];
    round(&mut messages, "c1", "run_command", json!({}), big.clone());
    round(&mut messages, "c2", "run_command", json!({}), big);
    messages.push(Message::text(Role::User, "turn 2"));
    for n in 3..=7 {
        round(
            &mut messages,
            &format!("c{n}"),
            "run_command",
            json!({}),
            "ok".into(),
        );
    }
    let outcomes = stored_outcomes(&messages);
    let mut out = messages.clone();
    let stats =
        watermark.plan_and_pin_batch(&messages, &mut out, &HashMap::new(), &outcomes, 50_000);
    assert_eq!(stats.folded_outputs, 2);
    assert_eq!(watermark.len(), 2);

    // Simulate /undo removing `c2` from the active message window.
    let mut rewound = messages[..3].to_vec();
    let applied = watermark.apply(&mut rewound);
    assert_eq!(applied, 1);
    assert_eq!(watermark.len(), 1);
    assert!(watermark.folded_ids().contains("c1"));
    assert!(!watermark.folded_ids().contains("c2"));
}

#[test]
fn normalize_tool_path_handles_posix_and_windows_separators() {
    assert_eq!(normalize_tool_path("src/a.rs"), "src/a.rs");
    assert_eq!(normalize_tool_path("./src/a.rs"), "src/a.rs");
    assert_eq!(normalize_tool_path(".\\src\\a.rs "), "src/a.rs");
}

#[test]
fn watermark_target_preserves_usable_conversation_headroom_when_fixed_floor_is_large() {
    // 32k window, compact at 80% (threshold = 26_214), fixed overhead+reserved = 14_000 (43%).
    // Usable conversation headroom = 26_214 - 14_000 = 12_214; keeping half leaves 20_107
    // instead of the naive 45% * 32_768 = 14_745 that would evict ~97% of conversation.
    let target = super::watermark_target_tokens(32_768, 80, 14_000);
    let threshold = 32_768 * 80 / 100;
    assert_eq!(target, 14_000 + (threshold - 14_000) / 2);
    assert!(target < threshold);

    // When fixed overhead is small (10% of 200k), base 45% target still applies.
    let large_target = super::watermark_target_tokens(200_000, 80, 20_000);
    assert_eq!(large_target, 90_000);
}
