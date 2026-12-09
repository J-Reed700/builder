//! The one place a [`ReasoningEffort`] becomes request fields.
//!
//! Every protocol asks this module what to send, and [`describe`] renders the
//! same answers as text, so the encoders and the `/effort` help cannot
//! disagree. A level an API cannot express clamps to the nearest one it can;
//! the table below says how, and where the API documents it.
//!
//! | API | `none` | `minimal`..`high` | `xhigh` / `max` |
//! |---|---|---|---|
//! | Chat Completions | `reasoning_effort: "none"`, or the llama.cpp chat-template switch | the level | `xhigh` |
//! | Responses | `reasoning.effort: "none"` (really off) | the level | `xhigh` |
//!
//! The o-series and the original `gpt-5` do not take every level; `none`, `minimal` and
//! `xhigh` clamp to the nearest one they do (`low`, `minimal`, `high`).
//! | Anthropic | no `thinking` block | `budget_tokens` 1024, 4096, 10240, 24576 | 32768 / 49152 |
//! | Gemini 2.5, 3 | budget 0 where the model can be switched off, else its minimum; Gemini 3 its lowest `thinkingLevel` | a budget, or a `thinkingLevel` on Gemini 3 | the top budget or level |
//!
//! Sources: OpenAI API reference (`reasoning_effort`, `reasoning.effort`);
//! Anthropic extended thinking (`budget_tokens` at least 1024 and below
//! `max_tokens`); Google "Gemini thinking" (`thinkingBudget` ranges per model,
//! `thinkingLevel` on Gemini 3).
//!
//! Chat Completions only gets `reasoning_effort` when the user set a level:
//! most servers speaking that API do not know the field, and some reject it.
//! The OpenAI-family APIs pass `minimal` and `xhigh` through, so a model that
//! does not accept one answers with an error naming it.
//!
//! A reasoning request does not take sampling parameters. Each encoder asks
//! [`drop_sampling`] to remove `temperature`, `top_p` and `top_k` from the
//! final body whenever thinking is on in it, whoever turned it on.
use builder_core::config::{Api, ReasoningEffort, SessionRuntimeConfig};
use serde_json::{Value, json};

/// Output tokens kept clear of a thinking budget, so the reply has room.
const OUTPUT_RESERVE: usize = 1024;

/// What a request asks of the model's reasoning: the user's level, or none at
/// all for derived requests (memory extraction) that must not spend their
/// small budget on it.
pub(crate) fn requested(
    runtime: &SessionRuntimeConfig,
    suppress_thinking: bool,
) -> Option<ReasoningEffort> {
    if suppress_thinking {
        Some(ReasoningEffort::None)
    } else {
        runtime.reasoning_effort
    }
}

/// Remove sampling parameters from `object`, given the names this protocol
/// uses for temperature, top-p and top-k.
pub(crate) fn drop_sampling(object: &mut Value, names: [&str; 3]) {
    if let Some(object) = object.as_object_mut() {
        for name in names {
            object.remove(name);
        }
    }
}

/// How a Chat Completions request carries a level.
#[derive(Debug, PartialEq)]
pub(crate) enum Chat {
    /// `reasoning_effort` in the body.
    Field(&'static str),
    /// `chat_template_kwargs.enable_thinking = false`, which llama.cpp
    /// understands and the `reasoning_effort` field would not reach.
    TemplateOff,
}

/// The level as OpenAI-family models take it. `max` has no wire form of its
/// own and clamps to `xhigh`; models that accept fewer levels clamp further:
/// the o-series takes `low`..`high`, and the original `gpt-5` takes
/// `minimal`..`high` (OpenAI reasoning guide). Other model names, including
/// every non-OpenAI model behind a compatible server, are passed through.
fn openai_level(model: &str, effort: ReasoningEffort) -> &'static str {
    let model = model.trim().to_ascii_lowercase();
    let o_series = model
        .strip_prefix('o')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    let gpt5_base = model.starts_with("gpt-5") && !model.starts_with("gpt-5.");
    match effort {
        ReasoningEffort::None if o_series => "low",
        ReasoningEffort::None if gpt5_base => "minimal",
        ReasoningEffort::None => "none",
        ReasoningEffort::Minimal if o_series => "low",
        ReasoningEffort::Minimal => "minimal",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Xhigh | ReasoningEffort::Max if o_series || gpt5_base => "high",
        ReasoningEffort::Xhigh | ReasoningEffort::Max => "xhigh",
    }
}

pub(crate) fn chat(model: &str, effort: ReasoningEffort, llama_cpp: bool) -> Chat {
    if effort == ReasoningEffort::None && llama_cpp {
        Chat::TemplateOff
    } else {
        Chat::Field(openai_level(model, effort))
    }
}

/// What a Responses request does about reasoning.
#[derive(Debug, PartialEq)]
pub(crate) enum Responses {
    /// The model family does not reason (`gpt-3*`, `gpt-4*`): no `reasoning`
    /// field, and no encrypted reasoning to ask for.
    NotReasoning,
    /// A reasoning model with no level set: its own default applies.
    ModelDefault,
    /// `reasoning.effort`; `"none"` switches reasoning off.
    Effort(&'static str),
}

impl Responses {
    /// Whether the model can return reasoning items to round-trip.
    pub(crate) fn can_reason(&self) -> bool {
        !matches!(self, Self::NotReasoning)
    }
}

pub(crate) fn responses(model: &str, effort: Option<ReasoningEffort>) -> Responses {
    let model = model.trim().to_ascii_lowercase();
    if model.starts_with("gpt-3") || model.starts_with("gpt-4") {
        return Responses::NotReasoning;
    }
    match effort {
        None => Responses::ModelDefault,
        Some(effort) => Responses::Effort(openai_level(&model, effort)),
    }
}

/// The `budget_tokens` of an Anthropic thinking block for `effort`, or `None`
/// for no thinking: the level is off, or `max_tokens` leaves no room for the
/// 1024-token minimum plus a reply.
pub(crate) fn anthropic_budget(effort: ReasoningEffort, max_tokens: usize) -> Option<usize> {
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

/// A Gemini `thinkingConfig`.
#[derive(Debug, PartialEq)]
pub(crate) enum Thinking {
    /// `thinkingBudget` tokens; 0 is off.
    Budget(usize),
    /// Gemini 3's `thinkingLevel`.
    Level(&'static str),
}

impl Thinking {
    pub(crate) fn is_on(&self) -> bool {
        *self != Self::Budget(0)
    }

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
/// reply at the limit before any visible text.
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
            Some(Thinking::Budget(
                wanted
                    .min(max_output.saturating_sub(OUTPUT_RESERVE))
                    .clamp(min, max),
            ))
        }
    }
}

/// What `effort` does on `api` for `model`, in words, from the same tables
/// the encoders use.
pub fn describe(api: Api, model: &str, effort: ReasoningEffort) -> String {
    match api {
        Api::OpenAi => match chat(model, effort, false) {
            Chat::Field("none") => "sends reasoning_effort=\"none\", or sets chat_template_kwargs.enable_thinking=false on llama.cpp".into(),
            Chat::Field(level) => format!(
                "sends reasoning_effort=\"{level}\"{}; servers that do not know the field may reject it",
                clamped(effort, level)
            ),
            Chat::TemplateOff => "sets chat_template_kwargs.enable_thinking=false".into(),
        },
        Api::OpenAiResponses => match responses(model, Some(effort)) {
            Responses::NotReasoning => format!("no effect: {model} does not reason"),
            Responses::ModelDefault => "uses the model's own default".into(),
            Responses::Effort("none") => {
                "sends reasoning.effort=\"none\", which turns reasoning off".into()
            }
            Responses::Effort(level) => {
                format!("sends reasoning.effort=\"{level}\"{}", clamped(effort, level))
            }
        },
        Api::Anthropic => match anthropic_budget(effort, 64_000) {
            None if effort == ReasoningEffort::None => "sends no thinking block: extended thinking off".into(),
            None => "sends no thinking block: max_tokens leaves no room for the 1024-token minimum".into(),
            Some(budget) => format!(
                "extended thinking with budget_tokens={budget}, kept 1024 below max_tokens"
            ),
        },
        Api::Gemini => match gemini(model, effort, 65_536) {
            None => format!("no effect: {model} has no thinking control"),
            Some(Thinking::Budget(0)) => "thinkingBudget=0: thinking off".into(),
            Some(Thinking::Budget(budget)) => format!(
                "thinkingBudget={budget}, clamped to the model's range and kept 1024 below maxOutputTokens"
            ),
            Some(Thinking::Level(level)) => {
                format!("thinkingLevel=\"{level}\", the nearest level the model has")
            }
        },
    }
}

fn clamped(asked: ReasoningEffort, sent: &str) -> String {
    if asked.as_str() == sent {
        String::new()
    } else {
        format!(" ({asked} clamps to it)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ReasoningEffort::{High, Low, Max, Medium, Minimal, None as Off, Xhigh};

    #[test]
    fn chat_sends_the_level_or_flips_the_llama_cpp_template() {
        assert_eq!(chat("m", Medium, false), Chat::Field("medium"));
        assert_eq!(chat("m", Off, false), Chat::Field("none"));
        assert_eq!(chat("m", Off, true), Chat::TemplateOff);
        // Only `none` has a template form; the rest is the field even on llama.cpp.
        assert_eq!(chat("m", High, true), Chat::Field("high"));
        assert_eq!(chat("m", Max, false), Chat::Field("xhigh"));
    }

    #[test]
    fn openai_models_clamp_to_the_levels_they_accept() {
        for (model, asked, sent) in [
            ("o3", Off, "low"),
            ("o4-mini", Minimal, "low"),
            ("o3", Max, "high"),
            ("gpt-5", Off, "minimal"),
            ("gpt-5-mini", Xhigh, "high"),
            ("gpt-5.1", Off, "none"),
            ("gpt-5.2", Max, "xhigh"),
            ("gpt-4.1", Low, "low"),
            ("qwen3:8b", Off, "none"),
            ("deepseek-reasoner", Medium, "medium"),
        ] {
            assert_eq!(
                chat(model, asked, false),
                Chat::Field(sent),
                "{model} {asked}"
            );
            assert_eq!(
                responses(model, Some(asked)),
                if model.starts_with("gpt-4") {
                    Responses::NotReasoning
                } else {
                    Responses::Effort(sent)
                },
                "{model} {asked}"
            );
        }
        assert_eq!(responses("o3", None), Responses::ModelDefault);
        assert!(!responses("gpt-4.1", None).can_reason());
    }

    #[test]
    fn anthropic_budgets_stay_below_max_tokens_and_never_ask_for_room_that_is_not_there() {
        assert_eq!(anthropic_budget(Off, 64_000), None);
        assert_eq!(anthropic_budget(Minimal, 64_000), Some(1024));
        assert_eq!(anthropic_budget(High, 64_000), Some(24576));
        assert_eq!(anthropic_budget(Max, 64_000), Some(49152));
        // Clamped to leave the reply 1024 tokens.
        assert_eq!(anthropic_budget(High, 8192), Some(7168));
        // No room for the 1024 minimum plus a reply: no thinking at all.
        assert_eq!(anthropic_budget(Low, 2047), None);
        assert_eq!(anthropic_budget(Low, 2048), Some(1024));
    }

    #[test]
    fn gemini_budgets_follow_the_model_family_and_the_output_allowance() {
        let budget = |model: &str, effort, max_output| {
            gemini(model, effort, max_output).map(|thinking| match thinking {
                Thinking::Budget(n) => n.to_string(),
                Thinking::Level(level) => level.to_owned(),
            })
        };
        // 2.5 Pro cannot be switched off: `none` is its minimum.
        assert_eq!(
            budget("gemini-2.5-pro", Off, 65_536).as_deref(),
            Some("128")
        );
        assert_eq!(
            budget("gemini-2.5-flash", Off, 65_536).as_deref(),
            Some("0")
        );
        assert_eq!(
            budget("gemini-2.5-flash-lite", Off, 65_536).as_deref(),
            Some("0")
        );
        // Flash tops out at 24576; Pro at 32768.
        assert_eq!(
            budget("gemini-2.5-flash", Max, 65_536).as_deref(),
            Some("24576")
        );
        assert_eq!(
            budget("gemini-2.5-pro", Max, 65_536).as_deref(),
            Some("32768")
        );
        assert_eq!(
            budget("models/gemini-2.5-pro", Medium, 65_536).as_deref(),
            Some("10240")
        );
        // Thinking counts toward maxOutputTokens: keep 1024 for the reply.
        assert_eq!(
            budget("gemini-2.5-pro", High, 16_384).as_deref(),
            Some("15360")
        );
        // Gemini 3 thinks by level; Flash has more of them.
        assert_eq!(
            budget("gemini-3-pro", Minimal, 8192).as_deref(),
            Some("low")
        );
        assert_eq!(
            budget("gemini-3-flash", Minimal, 8192).as_deref(),
            Some("minimal")
        );
        assert_eq!(
            budget("gemini-3-flash", Medium, 8192).as_deref(),
            Some("medium")
        );
        assert_eq!(budget("gemini-3-pro", Max, 8192).as_deref(), Some("high"));
        // No thinking control: nothing to send.
        assert_eq!(budget("gemini-2.0-flash", High, 8192), None);
        assert!(
            Thinking::Budget(0)
                .config()
                .get("includeThoughts")
                .is_none()
        );
        assert!(!Thinking::Budget(0).is_on() && Thinking::Level("low").is_on());
    }

    #[test]
    fn every_level_has_a_description_on_every_api() {
        for api in Api::ALL {
            for level in ReasoningEffort::ALL {
                let text = describe(api, "gpt-5.1", level);
                assert!(
                    !text.is_empty() && !text.contains("unreachable"),
                    "{api} {level}"
                );
            }
        }
        assert!(describe(Api::OpenAiResponses, "o3", Off).contains("\"low\""));
        assert!(describe(Api::OpenAiResponses, "gpt-5.1", Off).contains("turns reasoning off"));
        assert!(describe(Api::Gemini, "gemini-2.0-flash", High).starts_with("no effect"));
    }
}
