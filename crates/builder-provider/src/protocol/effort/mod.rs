//! The one place a [`ReasoningEffort`] becomes request fields, and the one
//! place that decides which sampling parameters a request may carry.
//!
//! Every protocol asks this module what to send, and [`describe`] renders the
//! same answers as text, so the encoders and the `/effort` help cannot
//! disagree. A level an API cannot express clamps to the nearest one it can;
//! the table below says how, and where the API documents it.
//!
//! What differs by API (how a level reads, which sampling fields are taken or
//! rejected, the note for an ignored level) is the protocol's own `DESCRIPTOR`
//! in `protocol/<api>.rs`; this module holds the model-id tables they share and
//! reads the descriptors, so a new API adds only its protocol file.
//!
//! | API | `none` | `minimal`..`high` | `xhigh` / `max` |
//! |---|---|---|---|
//! | Chat Completions | `reasoning_effort: "none"`, or the llama.cpp chat-template switch | the level | `xhigh` |
//! | Responses | `reasoning.effort: "none"` (really off) | the level | `xhigh` |
//! | Anthropic | no `thinking` block | `budget_tokens` 1024, 4096, 10240, 24576 | 32768 / 49152 |
//! | Gemini 2.5, 3 | budget 0 where the model can be switched off, else its minimum; Gemini 3 its lowest `thinkingLevel` | a budget, or a `thinkingLevel` on Gemini 3 | the top budget or level |
//!
//! The OpenAI-family models take different subsets of the levels; a level a
//! model does not take clamps to the nearest one it does, a tie going to the
//! higher. Other model names, including every non-OpenAI model behind a
//! compatible server, are passed through.
//!
//! Sources: OpenAI API reference and model pages (`reasoning_effort`,
//! `reasoning.effort`; `none` arrived with `gpt-5.1`, `xhigh` with
//! `gpt-5.1-codex-max` and `gpt-5.2`); Anthropic extended thinking
//! (`budget_tokens` at least 1024 and below `max_tokens`; no thinking on
//! Claude 3.5 and older); Google "Gemini thinking" (`thinkingBudget` ranges per
//! model, `thinkingLevel` on Gemini 3).
//!
//! Chat Completions only gets `reasoning_effort` when the user set a level:
//! most servers speaking that API do not know the field, and some reject it.
//! Responses only gets `reasoning` (and the encrypted items it returns) when a
//! level is set or the model is a reasoning family ([`is_reasoning_family`]):
//! `chatgpt-4o-latest`, `gpt-5-chat-latest` and most compatible gateways
//! answer 400 to it.
//!
//! # Sampling
//!
//! [`rejected_sampling`] is the one predicate for which sampling parameters an
//! API rejects, and every encoder removes exactly those from its final body
//! with [`enforce_sampling`]:
//!
//! | Request | Dropped |
//! |---|---|
//! | Anthropic with thinking on | `temperature`, `top_p`, `top_k` |
//! | Chat Completions or Responses to an OpenAI reasoning family, reasoning not `none` | `temperature`, `top_p`, `presence_penalty`, `frequency_penalty`, `min_p` |
//! | Gemini, and Chat Completions to any other model | nothing |
//!
//! Gemini thinking models accept `temperature`, `topP` and `topK`; Qwen3,
//! DeepSeek, vLLM and llama.cpp expect sampling beside `reasoning_effort`.
//! Fields an API has no wire form for (Responses: `top_k`, `min_p` and the
//! penalties; Anthropic and Gemini: `min_p` and the penalties) are never sent;
//! [`sampling_note`] says so.

mod anthropic;
mod gemini;
mod openai;
#[cfg(test)]
mod tests;

pub(crate) use anthropic::{
    ClaudeMode, anthropic_budget, claude_budget, claude_mode, claude_request, claude_thinks,
    extra_body_thinks,
};
pub(crate) use gemini::{Thinking, gemini, gemini_budget, gemini_thinks_by_default, is_gemini_3};
pub(crate) use openai::{
    Chat, Responses, chat, is_reasoning_family, openai_level, openai_reasoning_on, responses,
};

use crate::protocol::descriptor;
use builder_config::{Api, CompletionOptions, ReasoningEffort, SessionRuntimeConfig};
use serde_json::Value;
use std::collections::BTreeMap;

/// Output tokens kept clear of a thinking budget, so the reply has room.
pub(super) const OUTPUT_RESERVE: usize = 1024;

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

/// An explicit per-turn thinking token cap from `runtime`, suppressed when
/// thinking is turned off (`suppress_thinking` or `reasoning_effort = none`).
pub(crate) fn explicit_budget(
    runtime: &SessionRuntimeConfig,
    suppress_thinking: bool,
) -> Option<usize> {
    if suppress_thinking || runtime.reasoning_effort == Some(ReasoningEffort::None) {
        return None;
    }
    runtime.reasoning_budget_tokens.filter(|&budget| budget > 0)
}

fn rank(effort: ReasoningEffort) -> i32 {
    match effort {
        ReasoningEffort::None => 0,
        ReasoningEffort::Minimal => 1,
        ReasoningEffort::Low => 2,
        ReasoningEffort::Medium => 3,
        ReasoningEffort::High => 4,
        ReasoningEffort::Xhigh => 5,
        ReasoningEffort::Max => 6,
    }
}

/// The nearest of `levels` to `asked`; between two, the higher: spend the
/// reasoning rather than silently take it away.
pub(super) fn nearest(levels: &[ReasoningEffort], asked: ReasoningEffort) -> ReasoningEffort {
    levels
        .iter()
        .copied()
        .min_by_key(|level| ((rank(*level) - rank(asked)).abs(), -rank(*level)))
        .unwrap_or(asked)
}

/// Whether reasoning is on in a request to `api`, from the configuration
/// alone (the note shown before any request exists): what the encoders find in
/// the body they build, but for a tool loop that cannot replay its blocks.
fn reasoning_is_on(
    api: Api,
    model: &str,
    effort: Option<ReasoningEffort>,
    budget: Option<usize>,
    max_output_tokens: usize,
    extra_body: &BTreeMap<String, Value>,
) -> bool {
    (descriptor(api).reasoning_on)(model, effort, max_output_tokens, extra_body)
        || budget.is_some_and(|budget| {
            budget_sent(api, model, effort, budget, max_output_tokens, extra_body).is_ok()
        })
}

/// The field an explicit `reasoning_budget_tokens` sends, in words, or why it
/// is not sent.
fn budget_sent(
    api: Api,
    model: &str,
    effort: Option<ReasoningEffort>,
    budget: usize,
    max_output_tokens: usize,
    extra_body: &BTreeMap<String, Value>,
) -> Result<String, String> {
    if effort == Some(ReasoningEffort::None) {
        return Err("reasoning_effort is none".into());
    }
    (descriptor(api).budget)(model, budget, max_output_tokens, extra_body)
}

const ALL_SAMPLING: [&str; 5] = [
    "temperature",
    "top_p",
    "presence_penalty",
    "frequency_penalty",
    "min_p",
];

/// What the OpenAI-family protocols reject: every sampling parameter, once
/// reasoning is on in a request to one of the reasoning families.
pub(crate) fn rejected_by_reasoning_family(
    model: &str,
    reasoning_on: bool,
) -> &'static [&'static str] {
    if reasoning_on && is_reasoning_family(model) {
        &ALL_SAMPLING
    } else {
        &[]
    }
}

/// The sampling parameters `api` rejects for `model` when reasoning is
/// (`reasoning_on`) or is not on in the final request. Named as the OpenAI
/// and Anthropic wire does; Gemini keeps everything, so its spelling never
/// comes up.
pub(crate) fn rejected_sampling(
    api: Api,
    model: &str,
    reasoning_on: bool,
) -> &'static [&'static str] {
    (descriptor(api).rejected_sampling)(model, reasoning_on)
}

/// Remove from `body` the sampling parameters [`rejected_sampling`] names.
pub(crate) fn enforce_sampling(body: &mut Value, api: Api, model: &str, reasoning_on: bool) {
    if let Some(object) = body.as_object_mut() {
        for name in rejected_sampling(api, model, reasoning_on) {
            object.remove(*name);
        }
    }
}

/// What a request configuration asks that will not reach the model, one line
/// each, from the predicates the encoders use: sampling fields not sent, and
/// a reasoning effort or budget that is ignored. Computed by whoever starts or switches
/// a profile and shown once through the app's notice path, in `/effort`,
/// `/status` and `config validate`; never printed by the provider itself.
pub fn request_notes(
    api: Api,
    model: &str,
    effort: Option<ReasoningEffort>,
    budget: Option<usize>,
    max_output_tokens: usize,
    completion: &CompletionOptions,
    extra_body: &BTreeMap<String, Value>,
) -> Vec<String> {
    let mut notes = Vec::new();
    notes.extend(sampling_note(
        api,
        model,
        effort,
        budget,
        max_output_tokens,
        completion,
        extra_body,
    ));
    notes.extend(effort_note(api, model, effort, extra_body));
    if let Some(budget) = budget
        && let Err(why) = budget_sent(api, model, effort, budget, max_output_tokens, extra_body)
    {
        notes.push(format!(
            "reasoning_budget_tokens {budget} is ignored: {why}"
        ));
    }
    notes
}

/// `reasoning_effort` is set and this model takes no such thing.
fn effort_note(
    api: Api,
    model: &str,
    effort: Option<ReasoningEffort>,
    extra_body: &BTreeMap<String, Value>,
) -> Option<String> {
    (descriptor(api).effort_note)(model, effort?, extra_body)
}

/// The note for a level the model does not take, with the reason it is ignored.
pub(crate) fn ignored(effort: ReasoningEffort, why: &str) -> String {
    format!("reasoning_effort {effort} is ignored: {why}")
}

/// Which of the configured sampling fields would not reach the model, and
/// why, in one line; `None` when everything configured is sent.
fn sampling_note(
    api: Api,
    model: &str,
    effort: Option<ReasoningEffort>,
    budget: Option<usize>,
    max_output_tokens: usize,
    completion: &CompletionOptions,
    extra_body: &BTreeMap<String, Value>,
) -> Option<String> {
    let set = [
        ("temperature", completion.temperature.is_some()),
        ("top_p", completion.top_p.is_some()),
        ("top_k", completion.top_k.is_some()),
        ("min_p", completion.min_p.is_some()),
        ("presence_penalty", completion.presence_penalty.is_some()),
        ("frequency_penalty", completion.frequency_penalty.is_some()),
    ];
    let on = reasoning_is_on(api, model, effort, budget, max_output_tokens, extra_body);
    let rejected = rejected_sampling(api, model, on);
    let unsupported = descriptor(api).unsupported_sampling;
    let names = |list: &[&str]| -> Vec<&'static str> {
        set.iter()
            .filter(|(name, on)| *on && list.contains(name))
            .map(|(name, _)| *name)
            .collect()
    };
    let dropped = names(rejected);
    // A field that is both rejected and unsupported is told once.
    let unsent: Vec<_> = names(unsupported)
        .into_iter()
        .filter(|name| !dropped.contains(name))
        .collect();
    let mut parts = Vec::new();
    if !dropped.is_empty() {
        let why = (descriptor(api).rejection_why)(model);
        parts.push(format!("{} not sent: {why}", dropped.join(", ")));
    }
    if !unsent.is_empty() {
        parts.push(format!(
            "{} not sent: the {api} API has no field for them",
            unsent.join(", ")
        ));
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// What `effort` does on `api` for `model`, in words, from the same tables
/// the encoders use. `max_output_tokens` is the allowance a request would
/// carry (the fitted `max_output_tokens`): budgets are clamped to it.
pub fn describe(
    api: Api,
    model: &str,
    effort: ReasoningEffort,
    max_output_tokens: usize,
    extra_body: &BTreeMap<String, Value>,
) -> String {
    // A key the user wrote into `extra_body` replaces the translation.
    let descriptor = descriptor(api);
    if let Some(replaced) = descriptor.extra_body_replaces
        && extra_body.contains_key(replaced)
    {
        return format!("replaced by your extra_body.{replaced}, which is sent as written");
    }
    (descriptor.describe)(model, effort, max_output_tokens)
}

/// What the profile's level and explicit budget send together, in words. On
/// Anthropic and Gemini the budget takes the place of the level's own; on Chat
/// Completions it is a second field.
pub fn describe_reasoning(
    api: Api,
    model: &str,
    effort: Option<ReasoningEffort>,
    budget: Option<usize>,
    max_output_tokens: usize,
    extra_body: &BTreeMap<String, Value>,
) -> String {
    let level = effort.map(|level| {
        (
            level,
            describe(api, model, level, max_output_tokens, extra_body),
        )
    });
    let budget = budget.and_then(|budget| {
        budget_sent(api, model, effort, budget, max_output_tokens, extra_body).ok()
    });
    match (level, budget) {
        (Some((level, text)), None) => format!("{level}: {text}"),
        (Some((level, text)), Some(sent)) if api == Api::OpenAi => {
            format!("{level}: {text}; also sends {sent}")
        }
        (Some((level, _)), Some(sent)) => {
            format!("{level}: {sent}, from reasoning_budget_tokens instead of the level")
        }
        (None, Some(sent)) => format!("unset: sends {sent}, from reasoning_budget_tokens"),
        (None, None) => "unset: the model's own default applies".into(),
    }
}

pub(crate) fn clamped(asked: ReasoningEffort, sent: &str) -> String {
    if asked.as_str() == sent {
        String::new()
    } else {
        format!(" ({asked} clamps to it)")
    }
}
