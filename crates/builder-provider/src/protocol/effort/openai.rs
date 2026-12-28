//! OpenAI-family model classification and effort shaping for Chat Completions
//! and the Responses API.

use super::nearest;
use builder_config::ReasoningEffort;

/// Consume the known suffixes of a model id: `allowed` words (each with its
/// leading `-`) and a `-YYYY-MM-DD` date, in any order. `None` when anything
/// else is left, so an id that merely starts like a family is not one.
fn known_suffixes<'a>(mut rest: &str, allowed: &[&'a str]) -> Option<Vec<&'a str>> {
    let mut seen = Vec::new();
    'next: while !rest.is_empty() {
        let bytes = rest.as_bytes();
        let is_date = rest.len() >= 11
            && bytes[0] == b'-'
            && bytes[1..11].iter().enumerate().all(|(i, b)| {
                if i == 4 || i == 7 {
                    *b == b'-'
                } else {
                    b.is_ascii_digit()
                }
            });
        if is_date {
            rest = &rest[11..];
            continue;
        }
        // Longest word first, so `-codex-max` is not read as `-codex` then junk.
        let mut words: Vec<&&str> = allowed.iter().collect();
        words.sort_by_key(|word| std::cmp::Reverse(word.len()));
        for word in words {
            if let Some(after) = rest.strip_prefix(*word)
                && (after.is_empty() || after.starts_with('-'))
            {
                seen.push(*word);
                rest = after;
                continue 'next;
            }
        }
        return None;
    }
    Some(seen)
}

/// What an OpenAI-family model id is, by an explicit grammar and not by a
/// prefix: `o1`, `o3-mini`, `o4-mini-2025-04-16` are the o-series, but `o200k`
/// and `o1-like-local` are not; `gpt-5`, `gpt-5.1-codex-max` are GPT-5 but
/// `gpt-5-chat-latest` does not reason; `codex-mini-latest` is Codex. A
/// leading `openai/` (a gateway's vendor prefix) is dropped, nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAiModel {
    OSeries,
    Gpt5 {
        /// `gpt-5.N`; `None` for the original `gpt-5`.
        minor: Option<u32>,
        chat: bool,
        codex: bool,
        codex_max: bool,
        pro: bool,
    },
    Codex,
    /// `gpt-3*`, `gpt-4*`, `chatgpt-*`: never reason.
    Classic,
    Other,
}

fn classify(model: &str) -> OpenAiModel {
    let model = model.trim().to_ascii_lowercase();
    let model = model.strip_prefix("openai/").unwrap_or(&model);
    if model.starts_with("gpt-3") || model.starts_with("gpt-4") || model.starts_with("chatgpt") {
        return OpenAiModel::Classic;
    }
    if let Some(digits) = model.strip_prefix('o') {
        let end = digits
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(digits.len());
        if (1..=2).contains(&end)
            && known_suffixes(
                &digits[end..],
                &[
                    "-mini",
                    "-preview",
                    "-pro",
                    "-deep-research",
                    "-high",
                    "-medium",
                    "-low",
                ],
            )
            .is_some()
        {
            return OpenAiModel::OSeries;
        }
    }
    if let Some(rest) = model.strip_prefix("gpt-5") {
        // `gpt-5.N`, or the original `gpt-5` with no minor version; `gpt-5.`
        // with no number is nothing known.
        let parsed = match rest.strip_prefix('.') {
            Some(after) => {
                let end = after
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(after.len());
                after[..end]
                    .parse::<u32>()
                    .ok()
                    .map(|minor| (Some(minor), &after[end..]))
            }
            None => Some((None, rest)),
        };
        if let Some((minor, rest)) = parsed
            && let Some(words) = known_suffixes(
                rest,
                &[
                    "-mini",
                    "-nano",
                    "-pro",
                    "-codex",
                    "-max",
                    "-chat",
                    "-latest",
                    "-preview",
                    "-thinking",
                    "-instant",
                    "-high",
                    "-medium",
                    "-low",
                    "-minimal",
                    "-search-api",
                ],
            )
        {
            return OpenAiModel::Gpt5 {
                minor,
                chat: words.contains(&"-chat"),
                codex: words.contains(&"-codex"),
                codex_max: words.contains(&"-max"),
                pro: words.contains(&"-pro"),
            };
        }
    }
    if let Some(rest) = model.strip_prefix("codex-mini")
        && known_suffixes(rest, &["-latest"]).is_some()
    {
        return OpenAiModel::Codex;
    }
    OpenAiModel::Other
}

/// Models that never reason, whatever is asked: an effort is not sent.
fn never_reasons(model: &str) -> bool {
    matches!(
        classify(model),
        OpenAiModel::Classic | OpenAiModel::Gpt5 { chat: true, .. }
    )
}

/// The OpenAI reasoning families: `o1`/`o3`/`o4`*, `gpt-5`* except `*-chat*`,
/// and `codex`*. They reject sampling parameters, and they reason without
/// being asked to.
pub(crate) fn is_reasoning_family(model: &str) -> bool {
    matches!(
        classify(model),
        OpenAiModel::OSeries | OpenAiModel::Codex | OpenAiModel::Gpt5 { chat: false, .. }
    )
}

/// Whether the model's own default is no reasoning (`gpt-5.1` and later, apart
/// from the codex and pro models), so a request that sets no level does not
/// reason, and takes sampling.
fn defaults_to_none(model: &str) -> bool {
    matches!(
        classify(model),
        OpenAiModel::Gpt5 { minor: Some(minor), codex: false, pro: false, chat: false, .. } if minor >= 1
    )
}

/// Whether reasoning is on in a request that sends `wire_level` (the
/// `reasoning_effort` or `reasoning.effort` of the final body, `None` when it
/// carries none). The one answer both the encoders and the notes use.
pub(crate) fn openai_reasoning_on(model: &str, wire_level: Option<&str>) -> bool {
    match wire_level {
        Some(level) => level != "none",
        None => !defaults_to_none(model),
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

/// The levels `model` takes, lowest first. Models of other vendors, and any
/// name not recognised, take every level.
fn openai_levels(model: &str) -> &'static [ReasoningEffort] {
    use ReasoningEffort::{High, Low, Medium, Minimal, None as Off, Xhigh};
    match classify(model) {
        OpenAiModel::OSeries | OpenAiModel::Codex => &[Low, Medium, High],
        OpenAiModel::Gpt5 {
            minor,
            codex,
            codex_max,
            pro,
            ..
        } => match minor {
            _ if pro && minor.is_none() => &[High],
            _ if pro => &[Medium, High, Xhigh],
            None if codex => &[Low, Medium, High],
            None => &[Minimal, Low, Medium, High],
            Some(1) if codex_max => &[Low, Medium, High, Xhigh],
            Some(1) if codex => &[Low, Medium, High],
            Some(1) => &[Off, Low, Medium, High],
            Some(_) if codex => &[Low, Medium, High, Xhigh],
            Some(_) => &[Off, Low, Medium, High, Xhigh],
        },
        OpenAiModel::Classic | OpenAiModel::Other => &[Off, Minimal, Low, Medium, High, Xhigh],
    }
}

/// The level as OpenAI-family models take it: the nearest of the levels the
/// model has ([`openai_levels`]). `max` has no wire form of its own and is
/// `xhigh`.
pub(crate) fn openai_level(model: &str, effort: ReasoningEffort) -> &'static str {
    let effort = if effort == ReasoningEffort::Max {
        ReasoningEffort::Xhigh
    } else {
        effort
    };
    nearest(openai_levels(model), effort).as_str()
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
    /// The model never reasons (`gpt-3*`, `gpt-4*`, `chatgpt-*`,
    /// `gpt-5-chat*`): no `reasoning` field, and no encrypted reasoning to ask
    /// for.
    NotReasoning,
    /// A model that is not a known reasoning family, and no level set: the
    /// request says nothing about reasoning.
    NotRequested,
    /// A reasoning family with no level set: its own default applies.
    ModelDefault,
    /// `reasoning.effort`; `"none"` switches reasoning off.
    Effort(&'static str),
}

impl Responses {
    /// Whether the request carries `reasoning` and asks for the encrypted
    /// items to round-trip.
    pub(crate) fn sends_reasoning(&self) -> bool {
        matches!(self, Self::ModelDefault | Self::Effort(_))
    }
}

/// `suppress` is a derived request that must not reason (memory extraction):
/// it switches reasoning off only where the model is a family that reasons.
pub(crate) fn responses(model: &str, effort: Option<ReasoningEffort>, suppress: bool) -> Responses {
    if never_reasons(model) {
        return Responses::NotReasoning;
    }
    let family = is_reasoning_family(model);
    let effort = if suppress {
        family.then_some(ReasoningEffort::None)
    } else {
        effort
    };
    match effort {
        Some(effort) => Responses::Effort(openai_level(model, effort)),
        None if family => Responses::ModelDefault,
        None => Responses::NotRequested,
    }
}
