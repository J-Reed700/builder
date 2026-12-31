//! Gemini model classification and `thinkingConfig` shaping.

use super::OUTPUT_RESERVE;
use builder_config::ReasoningEffort;
use serde_json::{Value, json};

/// A Gemini model family's thinking controls.
enum Family {
    /// `thinkingBudget` within `min..=max`; `can_disable` allows 0.
    Budget {
        min: usize,
        max: usize,
        can_disable: bool,
    },
    /// Gemini 3: `thinkingLevel`. Flash adds `minimal` and `medium`.
    Level { flash: bool },
    /// No thinking control (Gemini 2.0, Gemma): send nothing.
    None,
}

/// Whether `model` is a Gemini 3 model, which requires the signatures of its
/// earlier thoughts back and thinks by `thinkingLevel`.
pub(crate) fn is_gemini_3(model: &str) -> bool {
    model.to_ascii_lowercase().contains("gemini-3")
}

fn family(model: &str) -> Family {
    let model = model.trim().to_ascii_lowercase();
    let model = model.strip_prefix("models/").unwrap_or(&model);
    if is_gemini_3(model) {
        Family::Level {
            flash: model.contains("flash"),
        }
    } else if !model.contains("gemini-2.5") {
        Family::None
    } else if model.contains("flash-lite") {
        Family::Budget {
            min: 512,
            max: 24576,
            can_disable: true,
        }
    } else if model.contains("flash") {
        Family::Budget {
            min: 1,
            max: 24576,
            can_disable: true,
        }
    } else {
        Family::Budget {
            min: 128,
            max: 32768,
            can_disable: false,
        }
    }
}

/// Whether `model` thinks by default when no explicit `reasoning_effort` is configured.
pub(crate) fn gemini_thinks_by_default(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    match family(model) {
        Family::None => false,
        Family::Level { .. } => true,
        Family::Budget { .. } => !lower.contains("flash-lite"),
    }
}

/// A Gemini `thinkingConfig`.
#[derive(Debug, PartialEq)]
pub(crate) enum Thinking {
    /// `thinkingBudget` tokens; 0 is off.
    Budget(usize),
    /// Gemini 3's `thinkingLevel`.
    Level(&'static str),
}

impl Thinking {
    pub(crate) fn config(&self) -> Value {
        match self {
            Self::Budget(0) => json!({"thinkingBudget": 0}),
            Self::Budget(budget) => json!({"thinkingBudget": budget, "includeThoughts": true}),
            Self::Level(level) => json!({"thinkingLevel": level, "includeThoughts": true}),
        }
    }
}

/// The thinking `effort` asks of a Gemini model, or `None` when the model has
/// no thinking control. A budget is kept `OUTPUT_RESERVE` below `max_output`:
/// thinking tokens count toward `maxOutputTokens`, so a larger one ends the
/// reply at the limit before any visible text. See [`fitted_budget`] for a
/// `max_output` with no room for one.
pub(crate) fn gemini(model: &str, effort: ReasoningEffort, max_output: usize) -> Option<Thinking> {
    match family(model) {
        Family::None => None,
        Family::Level { flash } => Some(Thinking::Level(match effort {
            ReasoningEffort::None | ReasoningEffort::Minimal if flash => "minimal",
            ReasoningEffort::None | ReasoningEffort::Minimal | ReasoningEffort::Low => "low",
            ReasoningEffort::Medium if flash => "medium",
            _ => "high",
        })),
        Family::Budget {
            min,
            max,
            can_disable,
        } => {
            if effort == ReasoningEffort::None {
                // Off where the model allows it, else as little as it allows.
                return Some(Thinking::Budget(if can_disable { 0 } else { min }));
            }
            let wanted = match effort {
                ReasoningEffort::None | ReasoningEffort::Minimal => 1024,
                ReasoningEffort::Low => 4096,
                ReasoningEffort::Medium => 10240,
                ReasoningEffort::High => 24576,
                ReasoningEffort::Xhigh | ReasoningEffort::Max => 32768,
            };
            Some(fitted_budget(wanted, max_output, min, max, can_disable))
        }
    }
}

/// Explicit numeric thinking cap for Gemini 2.5 budget-based models, clamped to
/// the model's valid range and kept `OUTPUT_RESERVE` below `max_output`.
pub(crate) fn gemini_budget(model: &str, wanted: usize, max_output: usize) -> Option<Thinking> {
    match family(model) {
        Family::Budget {
            min,
            max,
            can_disable,
        } => Some(fitted_budget(wanted, max_output, min, max, can_disable)),
        Family::None | Family::Level { .. } => None,
    }
}

/// `wanted` thinking tokens within `min..=max` and `OUTPUT_RESERVE` below
/// `max_output`. Where not even `min` fits, thinking is off, or `min` on a model
/// that cannot turn it off. A budget is always sent: without one the model
/// picks its own, which can use up all of a small `max_output`.
fn fitted_budget(
    wanted: usize,
    max_output: usize,
    min: usize,
    max: usize,
    can_disable: bool,
) -> Thinking {
    let available = max_output.saturating_sub(OUTPUT_RESERVE);
    Thinking::Budget(if available < min && can_disable {
        0
    } else {
        wanted.min(available).clamp(min, max)
    })
}
