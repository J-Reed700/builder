//! Claude model classification, extended/adaptive thinking modes, and request
//! shaping for Anthropic Messages.

use super::{OUTPUT_RESERVE, nearest};
use builder_config::ReasoningEffort;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// A Claude model family, as far as the thinking table distinguishes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaudeFamily {
    Sonnet,
    Opus,
    Haiku,
    Fable,
    Mythos,
}

/// The family and `(major, minor)` of a Claude model id, in any of the shapes
/// it goes by: `claude-3-7-sonnet-20250219`, `claude-sonnet-4-5`,
/// `claude-opus-4.1`, the OpenRouter `anthropic/claude-3.5-sonnet`, Bedrock
/// `us.anthropic.claude-3-5-sonnet-20241022-v2:0`, Vertex
/// `claude-3-5-sonnet-v2@20241022`. Wrappers (a path prefix, a region, the
/// `anthropic.` vendor, an `@date`, a `:N` suffix) are stripped, dots read as
/// dashes, and the family and version are found in either order. `None` for
/// `claude-v2`, `claude-instant-1.2`, `claude-mythos-preview` or anything
/// that is not family-and-version.
fn claude_model(model: &str) -> Option<(ClaudeFamily, u32, u32)> {
    let model = model.trim().to_ascii_lowercase();
    let model = model.rsplit('/').next().unwrap_or_default();
    let model = model.split(['@', ':']).next().unwrap_or_default();
    let model = ["us.", "eu.", "apac.", "global.", "jp.", "au.", "ca."]
        .iter()
        .find_map(|region| model.strip_prefix(region))
        .unwrap_or(model);
    let model = model.strip_prefix("anthropic.").unwrap_or(model);
    let model = model.replace('.', "-");
    let mut words = model.split('-');
    if words.next() != Some("claude") {
        return None;
    }
    let mut family = None;
    let mut version = Vec::new();
    for word in words {
        match word {
            "sonnet" => family = Some(ClaudeFamily::Sonnet),
            "opus" => family = Some(ClaudeFamily::Opus),
            "haiku" => family = Some(ClaudeFamily::Haiku),
            "fable" => family = Some(ClaudeFamily::Fable),
            "mythos" => family = Some(ClaudeFamily::Mythos),
            "latest" | "thinking" => {}
            // Dates and Bedrock's `-v1`/`-v2` are not versions.
            _ if word.len() >= 6 && word.bytes().all(|b| b.is_ascii_digit()) => {}
            _ if word.starts_with('v') && word[1..].bytes().all(|b| b.is_ascii_digit()) => {}
            _ if !word.is_empty()
                && word.len() <= 2
                && word.bytes().all(|b| b.is_ascii_digit()) =>
            {
                version.push(word.parse::<u32>().ok()?);
            }
            _ => return None,
        }
    }
    let major = *version.first()?;
    Some((family?, major, version.get(1).copied().unwrap_or(0)))
}

/// How a Claude model takes thinking and effort. The one table, by parsed
/// `(family, version)`, from Anthropic's documentation (checked 2026-12): the
/// "Effort" page, `platform.claude.com/docs/en/build-with-claude/effort`
/// ("Effort levels" and the per-model sections), the "Steering thinking" page,
/// `.../build-with-claude/thinking-steering-and-cost` (which
/// `.../adaptive-thinking` now redirects to), and the "Thinking" pages:
///
/// | Models | `thinking` | `output_config.effort` | Sampling |
/// |---|---|---|---|
/// | below 3.7 | none | none | allowed |
/// | 3.7, Sonnet 4, Opus 4, Opus 4.1, Sonnet 4.5, Haiku 4.5 | `enabled` + `budget_tokens` | none (the models error on it) | not with thinking |
/// | Opus 4.5 | `enabled` + `budget_tokens` | low, medium, high | not with thinking |
/// | Opus 4.6, Sonnet 4.6 | `adaptive` (a budget is deprecated); off unless sent | low, medium, high, max | not with thinking |
/// | Opus 4.7, 4.8 | `adaptive`; off unless sent; `enabled` is a 400 | low, medium, high, xhigh, max | removed (400) |
/// | 5 and later (Opus, Sonnet, Haiku, Fable, Mythos) | adaptive and always or by default on: omit `thinking`; `enabled` is a 400 | low, medium, high, xhigh, max | removed (400) |
///
/// "Removed" is the Thinking page's "non-default `temperature`, `top_p`, or
/// `top_k` values return a 400 error on every request, regardless of whether
/// thinking is used". Before API version 2026-10-21 (the `anthropic-version`
/// sent is older) other models reject `temperature` and `top_k` only while
/// thinking is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaudeMode {
    /// No extended thinking, no effort: Claude 3.5 and older.
    Off,
    /// A thinking budget, and `output_config.effort` at `effort` levels when
    /// the model takes it (Opus 4.5).
    Budget { effort: &'static [ReasoningEffort] },
    /// Adaptive thinking steered by `output_config.effort` at `levels`.
    Adaptive {
        /// Thinking is off unless the request sends `{type: "adaptive"}`
        /// (4.6, 4.7, 4.8). On the 5 generation it is on, and sending nothing
        /// is how to leave it on.
        off_unless_sent: bool,
        levels: &'static [ReasoningEffort],
        /// `temperature`, `top_p` and `top_k` are a 400 at any value.
        sampling_removed: bool,
    },
    /// The id does not parse as a Claude family and version.
    Unknown,
}

pub(crate) fn claude_mode(model: &str) -> ClaudeMode {
    use ReasoningEffort::{High, Low, Max, Medium, Xhigh};
    let Some((family, major, minor)) = claude_model(model) else {
        return ClaudeMode::Unknown;
    };
    match (major, minor) {
        (..=2, _) | (3, ..=6) => ClaudeMode::Off,
        (5.., _) => ClaudeMode::Adaptive {
            off_unless_sent: false,
            levels: &[Low, Medium, High, Xhigh, Max],
            sampling_removed: true,
        },
        (4, 7..) => ClaudeMode::Adaptive {
            off_unless_sent: true,
            levels: &[Low, Medium, High, Xhigh, Max],
            sampling_removed: true,
        },
        (4, 6) => ClaudeMode::Adaptive {
            off_unless_sent: true,
            levels: &[Low, Medium, High, Max],
            sampling_removed: false,
        },
        (4, 5) if family == ClaudeFamily::Opus => ClaudeMode::Budget {
            effort: &[Low, Medium, High],
        },
        _ => ClaudeMode::Budget { effort: &[] },
    }
}

/// What the request carries for the user's `effort` on a Claude model.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClaudeRequest {
    /// The `thinking` block, if one is sent.
    pub thinking: Option<Value>,
    /// The `output_config.effort` value, if one is sent.
    pub effort: Option<&'static str>,
}

/// The `thinking` block and `output_config.effort` for `effort` on `model`,
/// from [`ClaudeMode`]. `effort` `none` sends nothing where thinking is off by
/// default; on the always-on generation it cannot be represented, and
/// nothing extra is sent either, so thinking stays on at the model's default
/// effort.
pub(crate) fn claude_request(
    model: &str,
    effort: ReasoningEffort,
    max_tokens: usize,
) -> ClaudeRequest {
    let level = |levels: &[ReasoningEffort]| {
        (effort != ReasoningEffort::None).then(|| nearest(levels, effort).as_str())
    };
    match claude_mode(model) {
        ClaudeMode::Off | ClaudeMode::Unknown => ClaudeRequest {
            thinking: None,
            effort: None,
        },
        ClaudeMode::Budget { effort: levels } => ClaudeRequest {
            thinking: budget_tokens(effort, max_tokens)
                .map(|budget| json!({"type": "enabled", "budget_tokens": budget})),
            effort: level(levels).filter(|_| !levels.is_empty()),
        },
        ClaudeMode::Adaptive {
            off_unless_sent,
            levels,
            ..
        } => {
            let sent = level(levels);
            ClaudeRequest {
                thinking: (off_unless_sent && sent.is_some()).then(|| json!({"type": "adaptive"})),
                effort: sent,
            }
        }
    }
}

/// The `budget_tokens` for `effort`, or `None` for no thinking: the level is
/// off, or `max_tokens` leaves no room for the 1024-token minimum plus a reply.
fn budget_tokens(effort: ReasoningEffort, max_tokens: usize) -> Option<usize> {
    let wanted = match effort {
        ReasoningEffort::None => return None,
        ReasoningEffort::Minimal => 1024,
        ReasoningEffort::Low => 4096,
        ReasoningEffort::Medium => 10240,
        ReasoningEffort::High => 24576,
        ReasoningEffort::Xhigh => 32768,
        ReasoningEffort::Max => 49152,
    };
    let budget = wanted.min(max_tokens.saturating_sub(OUTPUT_RESERVE));
    (budget >= 1024).then_some(budget)
}

/// The `budget_tokens` of an Anthropic thinking block for `effort`, or `None`
/// when the model takes no budget (see [`ClaudeMode`]), the level is off, or
/// `max_tokens` leaves no room for the 1024-token minimum plus a reply.
pub(crate) fn anthropic_budget(
    model: &str,
    effort: ReasoningEffort,
    max_tokens: usize,
) -> Option<usize> {
    matches!(claude_mode(model), ClaudeMode::Budget { .. })
        .then(|| budget_tokens(effort, max_tokens))
        .flatten()
}

/// An Anthropic manual-thinking block clamped to `max_tokens - OUTPUT_RESERVE`
/// for an explicit `wanted` token cap, or `None` when the model does not take a
/// numeric budget or `max_tokens` leaves no room for the 1024-token minimum. A
/// smaller cap is sent as that minimum: falling back to the effort level's
/// budget would think many times longer than was asked for.
pub(crate) fn claude_budget(model: &str, wanted: usize, max_tokens: usize) -> Option<Value> {
    if !matches!(claude_mode(model), ClaudeMode::Budget { .. }) {
        return None;
    }
    let budget = wanted
        .max(1024)
        .min(max_tokens.saturating_sub(OUTPUT_RESERVE));
    (budget >= 1024).then(|| json!({"type": "enabled", "budget_tokens": budget}))
}

/// Whether the `thinking` the user set in `extra_body` turns thinking on.
pub(crate) fn extra_body_thinks(extra_body: &BTreeMap<String, Value>) -> bool {
    extra_body
        .get("thinking")
        .is_some_and(|thinking| thinking["type"] != "disabled")
}

/// Whether thinking is on for a request on `model` carrying `thinking` (the
/// block it sends, if any): sent and not disabled, or the always-on
/// generation, which thinks whatever is sent.
pub(crate) fn claude_thinks(model: &str, thinking: Option<&Value>) -> bool {
    thinking.is_some_and(|t| t["type"] != "disabled")
        || matches!(
            claude_mode(model),
            ClaudeMode::Adaptive {
                off_unless_sent: false,
                ..
            }
        )
}
