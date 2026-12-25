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
//! The OpenAI-family models take different subsets of the levels
//! ([`openai_levels`]); a level a model does not take clamps to the nearest
//! one it does, a tie going to the higher. Other model names, including every
//! non-OpenAI model behind a compatible server, are passed through.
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
use crate::protocol::descriptor;
use builder_config::{Api, CompletionOptions, ReasoningEffort, SessionRuntimeConfig};
use serde_json::{Value, json};
use std::collections::BTreeMap;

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

/// Whether the `thinking` the user set in `extra_body` turns thinking on.
pub(crate) fn extra_body_thinks(extra_body: &BTreeMap<String, Value>) -> bool {
    extra_body
        .get("thinking")
        .is_some_and(|thinking| thinking["type"] != "disabled")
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

/// The level as OpenAI-family models take it: the nearest of the levels the
/// model has ([`openai_levels`]). `max` has no wire form of its own and is
/// `xhigh`.
pub(crate) fn openai_level(model: &str, effort: ReasoningEffort) -> &'static str {
    let effort = if effort == ReasoningEffort::Max {
        ReasoningEffort::Xhigh
    } else {
        effort
    };
    openai_levels(model)
        .iter()
        .copied()
        // Nearest wins; between two, the higher: spend the reasoning rather
        // than silently take it away.
        .min_by_key(|level| ((rank(*level) - rank(effort)).abs(), -rank(*level)))
        .unwrap_or(effort)
        .as_str()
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

/// The nearest of `levels` to `asked`; between two, the higher.
fn nearest(levels: &[ReasoningEffort], asked: ReasoningEffort) -> ReasoningEffort {
    levels
        .iter()
        .copied()
        .min_by_key(|level| ((rank(*level) - rank(asked)).abs(), -rank(*level)))
        .unwrap_or(asked)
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
/// effort ([`claude_note`] says so).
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

#[cfg(test)]
mod tests {
    use super::*;
    use ReasoningEffort::{High, Low, Max, Medium, Minimal, None as Off, Xhigh};

    static NO_BODY: BTreeMap<String, Value> = BTreeMap::new();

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
                responses(model, Some(asked), false),
                if model.starts_with("gpt-4") {
                    Responses::NotReasoning
                } else {
                    Responses::Effort(sent)
                },
                "{model} {asked}"
            );
        }
        assert_eq!(responses("o3", None, false), Responses::ModelDefault);
        assert!(!responses("gpt-4.1", None, false).sends_reasoning());
    }

    #[test]
    fn anthropic_budgets_stay_below_max_tokens_and_never_ask_for_room_that_is_not_there() {
        const M: &str = "claude-sonnet-4-5";
        assert_eq!(anthropic_budget(M, Off, 64_000), None);
        assert_eq!(anthropic_budget(M, Minimal, 64_000), Some(1024));
        assert_eq!(anthropic_budget(M, High, 64_000), Some(24576));
        assert_eq!(anthropic_budget(M, Max, 64_000), Some(49152));
        // Clamped to leave the reply 1024 tokens.
        assert_eq!(anthropic_budget(M, High, 8192), Some(7168));
        // No room for the 1024 minimum plus a reply: no thinking at all.
        assert_eq!(anthropic_budget(M, Low, 2047), None);
        assert_eq!(anthropic_budget(M, Low, 2048), Some(1024));
        // Claude 3.5 and older have no extended thinking to ask for.
        assert_eq!(
            anthropic_budget("claude-3-5-sonnet-latest", High, 64_000),
            None
        );
        assert_eq!(
            anthropic_budget("claude-3-7-sonnet-latest", High, 64_000),
            Some(24576)
        );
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
    }

    #[test]
    fn every_level_has_a_description_on_every_api() {
        for api in Api::ALL {
            for level in ReasoningEffort::ALL {
                let text = describe(api, "gpt-5.1", level, 8192, &NO_BODY);
                assert!(
                    !text.is_empty() && !text.contains("unreachable"),
                    "{api} {level}"
                );
            }
        }
        assert!(describe(Api::OpenAiResponses, "o3", Off, 8192, &NO_BODY).contains("\"low\""));
        assert!(
            describe(Api::OpenAiResponses, "gpt-5.1", Off, 8192, &NO_BODY)
                .contains("turns reasoning off")
        );
        assert!(
            describe(Api::Gemini, "gemini-2.0-flash", High, 8192, &NO_BODY)
                .starts_with("no effect")
        );
    }

    /// The numbers `describe` prints are the ones the encoder sends, at an
    /// allowance far below the old hard-coded 64k and 65k.
    #[test]
    fn describe_gives_the_numbers_the_encoded_body_carries_at_a_small_allowance() {
        use crate::protocol::{Options, Protocol};
        use builder_core::domain::protocol::{Message, Role};
        let options = |max_output_tokens| Options {
            max_output_tokens,
            json_mode: false,
            suppress_thinking: false,
            llama_cpp: false,
        };
        let runtime = |model: &str| SessionRuntimeConfig {
            model: model.into(),
            reasoning_effort: Some(High),
            ..SessionRuntimeConfig::from_profile(&builder_config::Profile::default())
        };
        let messages = [Message::text(Role::User, "hi")];
        for max in [4096, 8192] {
            let anthropic = Protocol::Anthropic
                .encode(&runtime("claude-sonnet-4-5"), &messages, &[], &options(max))
                .unwrap()
                .body;
            let budget = anthropic["thinking"]["budget_tokens"].as_u64().unwrap();
            let text = describe(Api::Anthropic, "claude-sonnet-4-5", High, max, &NO_BODY);
            assert!(
                text.contains(&format!("budget_tokens={budget}")),
                "{max}: {text}"
            );
            assert_eq!(budget as usize, max - OUTPUT_RESERVE);

            let gemini = Protocol::Gemini
                .encode(&runtime("gemini-2.5-pro"), &messages, &[], &options(max))
                .unwrap()
                .body;
            let budget = gemini["generationConfig"]["thinkingConfig"]["thinkingBudget"]
                .as_u64()
                .unwrap();
            let text = describe(Api::Gemini, "gemini-2.5-pro", High, max, &NO_BODY);
            assert!(
                text.contains(&format!("thinkingBudget={budget}")),
                "{max}: {text}"
            );
            assert_eq!(budget as usize, max - OUTPUT_RESERVE);
        }
        // No room at all: both say so.
        let text = describe(Api::Anthropic, "claude-sonnet-4-5", High, 1500, &NO_BODY);
        assert!(text.contains("no room"), "{text}");
    }

    #[test]
    fn effort_clamps_to_the_levels_each_model_family_takes() {
        for (model, asked, sent) in [
            ("gpt-5-codex", Minimal, "low"),
            ("gpt-5-codex", Off, "low"),
            ("gpt-5-pro", Low, "high"),
            ("gpt-5.1", Minimal, "low"),
            ("gpt-5.1", Xhigh, "high"),
            ("gpt-5.1-codex-max", Xhigh, "xhigh"),
            ("gpt-5.1-codex", Off, "low"),
            ("gpt-5.2-pro", Low, "medium"),
            ("openai/o3", Off, "low"),
        ] {
            assert_eq!(
                chat(model, asked, false),
                Chat::Field(sent),
                "{model} {asked}"
            );
        }
    }

    #[test]
    fn sampling_is_dropped_only_where_the_api_rejects_it() {
        let names = |api, model, on| rejected_sampling(api, model, on).to_vec();
        // Anthropic with thinking: the three it rejects.
        assert_eq!(
            names(Api::Anthropic, "claude-sonnet-4-5", true),
            ["temperature", "top_p", "top_k"]
        );
        assert!(names(Api::Anthropic, "claude-sonnet-4-5", false).is_empty());
        // OpenAI reasoning families, on both OpenAI APIs.
        for api in [Api::OpenAi, Api::OpenAiResponses] {
            for model in [
                "o1",
                "o3-mini",
                "o4-mini",
                "gpt-5",
                "gpt-5.1",
                "codex-mini-latest",
                "openai/gpt-5-mini",
            ] {
                assert_eq!(names(api, model, true), ALL_SAMPLING, "{api} {model}");
                // `reasoning.effort = none` takes sampling again.
                assert!(names(api, model, false).is_empty(), "{api} {model}");
            }
            for model in [
                "gpt-4o",
                "gpt-5-chat-latest",
                "chatgpt-4o-latest",
                "qwen3-32b",
            ] {
                assert!(names(api, model, true).is_empty(), "{api} {model}");
            }
        }
        // Gemini and Chat Completions to anything else keep everything.
        assert!(names(Api::Gemini, "gemini-2.5-pro", true).is_empty());
        assert!(names(Api::OpenAi, "qwen3-32b", true).is_empty());
        assert!(names(Api::OpenAi, "deepseek-reasoner", true).is_empty());
    }

    #[test]
    fn the_note_names_what_is_not_sent_and_why() {
        let completion = CompletionOptions {
            temperature: Some(0.3),
            top_k: Some(20),
            min_p: Some(0.05),
            ..CompletionOptions::default()
        };
        let note = |api, model, effort| {
            sampling_note(api, model, effort, None, 8192, &completion, &NO_BODY)
        };
        let text = note(Api::Anthropic, "claude-sonnet-4-5", Some(High)).unwrap();
        assert!(
            text.contains("temperature, top_k not sent: extended thinking"),
            "{text}"
        );
        assert!(text.contains("min_p not sent"), "{text}");
        // Thinking off: only what the API has no field for.
        let text = note(Api::Anthropic, "claude-sonnet-4-5", None).unwrap();
        assert!(!text.contains("temperature"), "{text}");
        let text = note(Api::OpenAi, "o3", None).unwrap();
        assert!(
            text.contains("temperature, min_p not sent: o3 reasons"),
            "{text}"
        );
        assert!(note(Api::OpenAi, "qwen3-32b", Some(High)).is_none());
        assert!(note(Api::OpenAi, "o3", Some(High)).is_some());
        // `gpt-5.1` does not reason unless asked to, so it is told nothing by default.
        assert!(note(Api::OpenAi, "gpt-5.1", None).is_none());
        assert!(note(Api::OpenAi, "gpt-5.1", Some(Low)).is_some());
        let text = note(Api::Gemini, "gemini-2.5-pro", Some(High)).unwrap();
        assert!(!text.contains("temperature"), "{text}");
        assert!(
            sampling_note(
                Api::OpenAi,
                "o3",
                None,
                None,
                8192,
                &CompletionOptions::default(),
                &NO_BODY
            )
            .is_none()
        );
    }

    /// The note and the encoder answer "is thinking on" from the same inputs:
    /// an `extra_body.thinking` the user wrote counts, as it does in the body.
    #[test]
    fn the_note_reads_extra_body_thinking_like_the_encoder() {
        let completion = CompletionOptions {
            temperature: Some(0.3),
            ..CompletionOptions::default()
        };
        let mut body = BTreeMap::new();
        body.insert(
            "thinking".into(),
            json!({"type": "enabled", "budget_tokens": 2048}),
        );
        let text = sampling_note(
            Api::Anthropic,
            "claude-sonnet-4-5",
            None,
            None,
            8192,
            &completion,
            &body,
        )
        .expect("thinking is on through extra_body");
        assert!(text.contains("temperature not sent"), "{text}");
        body.insert("thinking".into(), json!({"type": "disabled"}));
        assert!(
            sampling_note(
                Api::Anthropic,
                "claude-sonnet-4-5",
                Some(High),
                None,
                8192,
                &completion,
                &body
            )
            .is_none_or(|text| !text.contains("temperature")),
        );
        // `describe` says when the user's own key replaces the translation.
        let text = describe(Api::Anthropic, "claude-sonnet-4-5", High, 8192, &body);
        assert!(text.contains("extra_body.thinking"), "{text}");
    }

    /// The Anthropic id shapes it goes by on Bedrock, Vertex and OpenRouter,
    /// parsed by one normaliser in either order of family and version.
    #[test]
    fn the_anthropic_gate_reads_every_wrapper_of_a_claude_id() {
        let (budget, adaptive) = ("B", "A");
        const TOO_OLD: &str = "O";
        const UNKNOWN: &str = "U";
        for (id, expected) in [
            // Bedrock, with region, vendor, date, `-v` and `:N`.
            ("anthropic.claude-3-5-sonnet-20241022-v2:0", TOO_OLD),
            ("us.anthropic.claude-3-5-sonnet-20241022-v2:0", TOO_OLD),
            ("eu.anthropic.claude-3-7-sonnet-20250219-v1:0", budget),
            ("apac.anthropic.claude-sonnet-4-20250514-v1:0", budget),
            ("bedrock/anthropic.claude-3-opus-20240229-v1:0", TOO_OLD),
            // Vertex, with `@date`.
            ("claude-3-5-sonnet-v2@20241022", TOO_OLD),
            ("claude-3-5-sonnet@20240620", TOO_OLD),
            ("claude-sonnet-4@20250514", budget),
            ("vertex/claude-opus-4-1@20250805", budget),
            // OpenRouter, dotted versions and variants.
            ("anthropic/claude-3.5-sonnet", TOO_OLD),
            ("anthropic/claude-3.7-sonnet:thinking", budget),
            ("anthropic/claude-sonnet-4.5", budget),
            // Direct ids, family first or version first.
            ("claude-3-5-sonnet", TOO_OLD),
            ("claude-3.5-sonnet", TOO_OLD),
            ("claude-3-7-sonnet", budget),
            ("claude-3-7-sonnet-latest", budget),
            ("claude-3-haiku-20240307", TOO_OLD),
            ("claude-3-opus", TOO_OLD),
            ("claude-haiku-4-5", budget),
            ("claude-haiku-4-5-20251001", budget),
            ("claude-opus-4-1", budget),
            ("claude-sonnet-4-6", adaptive),
            ("CLAUDE-SONNET-4-5", budget),
            // 4.7 and later take adaptive thinking and answer 400 to a budget.
            ("claude-opus-4-7", adaptive),
            ("claude-opus-5-5", adaptive),
            ("claude-sonnet-5", adaptive),
            // Not family-and-version: unknown, so no thinking block.
            ("claude-v2", UNKNOWN),
            ("claude-2.1", UNKNOWN),
            ("claude-instant-1.2", UNKNOWN),
            ("claude", UNKNOWN),
            ("my-deployment", UNKNOWN),
            ("claude-sonnet", UNKNOWN),
        ] {
            let kind = match claude_mode(id) {
                ClaudeMode::Off => TOO_OLD,
                ClaudeMode::Budget { .. } => budget,
                ClaudeMode::Adaptive { .. } => adaptive,
                ClaudeMode::Unknown => UNKNOWN,
            };
            assert_eq!(kind, expected, "{id}");
            assert_eq!(
                anthropic_budget(id, High, 64_000).is_some(),
                expected == budget,
                "{id}"
            );
        }
        // An unknown id is told, once, that the effort is ignored.
        let notes = request_notes(
            Api::Anthropic,
            "my-deployment",
            Some(High),
            None,
            8192,
            &CompletionOptions::default(),
            &NO_BODY,
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains("reasoning_effort high is ignored")),
            "{notes:?}"
        );
        // ...unless the user wrote the thinking block themselves.
        let mut body = BTreeMap::new();
        body.insert(
            "thinking".into(),
            json!({"type": "enabled", "budget_tokens": 2048}),
        );
        assert!(
            request_notes(
                Api::Anthropic,
                "my-deployment",
                Some(High),
                None,
                8192,
                &CompletionOptions::default(),
                &body
            )
            .is_empty()
        );
    }

    /// OpenAI families by explicit grammar: look-alike ids are not families.
    #[test]
    fn openai_families_are_an_explicit_grammar_not_a_prefix() {
        for yes in [
            "o1",
            "o3",
            "o3-mini",
            "o4-mini",
            "o4-mini-2025-04-16",
            "o3-pro",
            "o3-deep-research",
            "o1-preview",
            "openai/o3",
            "gpt-5",
            "gpt-5-mini",
            "gpt-5.1",
            "gpt-5.2-pro",
            "gpt-5-codex",
            "gpt-5.1-codex-max",
            "gpt-5-2025-08-07",
            "codex-mini-latest",
        ] {
            assert!(is_reasoning_family(yes), "{yes}");
        }
        for no in [
            "o1-like-local",
            "o200k",
            "o3pro",
            "o-lora",
            "gpt-5-chat-latest",
            "gpt-5.1-chat-latest",
            "gpt-4o",
            "gpt-4.1",
            "chatgpt-4o-latest",
            "gpt-50",
            "gpt-5.x",
            "gpt-5-llama-merge",
            "qwen3-32b",
            "deepseek-reasoner",
            "codex-experimental",
            "my-azure-o3",
            "prod-gpt5",
        ] {
            assert!(!is_reasoning_family(no), "{no}");
        }
        // An effort on another vendor's `-chat` model is the user's opt-in.
        assert_eq!(
            responses("qwen-chat", Some(High), false),
            Responses::Effort("high")
        );
        assert_eq!(
            responses("deepseek-chat", Some(Low), false),
            Responses::Effort("low")
        );
        assert_eq!(
            responses("gpt-5-chat-latest", Some(High), false),
            Responses::NotReasoning
        );
        assert_eq!(
            responses("gpt-4o", Some(High), false),
            Responses::NotReasoning
        );
    }

    #[test]
    fn claude_budget_and_gemini_budget_clamp_to_valid_ranges() {
        assert_eq!(
            claude_budget("claude-sonnet-4-5-20250929", 3072, 16384),
            Some(json!({"type": "enabled", "budget_tokens": 3072}))
        );
        assert_eq!(
            claude_budget("claude-sonnet-4-5-20250929", 20_000, 4096),
            Some(json!({"type": "enabled", "budget_tokens": 3072}))
        );
        assert_eq!(
            claude_budget("claude-sonnet-4-5-20250929", 512, 16384),
            Some(json!({"type": "enabled", "budget_tokens": 1024}))
        );
        assert_eq!(claude_budget("claude-sonnet-4-5-20250929", 512, 1500), None);

        assert_eq!(
            gemini_budget("gemini-2.5-pro", 3072, 16384),
            Some(Thinking::Budget(3072))
        );
        assert_eq!(
            gemini_budget("gemini-2.5-pro", 64, 16384),
            Some(Thinking::Budget(128))
        );
        assert_eq!(gemini_budget("gemini-3-pro-preview", 3072, 16384), None);

        // Without room for the model's least budget, a model that must think
        // gets that one and any other does not think. Sending none would leave
        // the budget to the model, which can use up the whole reply.
        for (model, max_output, sent) in [
            ("gemini-2.5-pro", 512, 128),
            ("gemini-2.5-pro", 1151, 128),
            ("gemini-2.5-pro", 1153, 129),
            ("gemini-2.5-flash", 512, 0),
            ("gemini-2.5-flash", 1024, 0),
            ("gemini-2.5-flash", 1025, 1),
            ("gemini-2.5-flash-lite", 1535, 0),
            ("gemini-2.5-flash-lite", 1536, 512),
        ] {
            let sent = Some(Thinking::Budget(sent));
            assert_eq!(
                gemini(model, High, max_output),
                sent,
                "{model} {max_output}"
            );
            assert_eq!(
                gemini_budget(model, 4096, max_output),
                sent,
                "{model} {max_output}"
            );
        }
        for max_output in [100, 16384] {
            assert_eq!(
                gemini("gemini-2.5-pro", Off, max_output),
                Some(Thinking::Budget(128))
            );
            assert_eq!(
                gemini("gemini-2.5-flash", Off, max_output),
                Some(Thinking::Budget(0))
            );
        }
    }

    /// `/effort` and the notes say what the encoders do with a budget.
    #[test]
    fn a_budget_is_described_as_sent_or_noted_as_ignored() {
        let describe = |api, model, effort| {
            describe_reasoning(api, model, effort, Some(3072), 16_384, &NO_BODY)
        };
        let claude = describe(Api::Anthropic, "claude-sonnet-4-5", Some(High));
        assert!(claude.contains("budget_tokens=3072"), "{claude}");
        assert!(!claude.contains("budget_tokens=15360"), "{claude}");
        let gemini = describe(Api::Gemini, "gemini-2.5-pro", None);
        assert!(gemini.contains("thinkingBudget=3072"), "{gemini}");
        let chat = describe(Api::OpenAi, "qwen3-32b", Some(High));
        assert!(chat.contains("reasoning_effort=\"high\""), "{chat}");
        assert!(chat.contains("reasoning_budget_tokens=3072"), "{chat}");

        let sampling = CompletionOptions {
            temperature: Some(0.3),
            ..CompletionOptions::default()
        };
        let notes = |api, model, effort| {
            request_notes(api, model, effort, Some(3072), 16_384, &sampling, &NO_BODY)
        };
        for (api, model, effort) in [
            (Api::Anthropic, "claude-opus-4-7", None),
            (Api::Anthropic, "claude-sonnet-4-5", Some(Off)),
            (Api::Gemini, "gemini-3-pro-preview", None),
            (Api::OpenAiResponses, "gpt-5", None),
            (Api::OpenAi, "o3", None),
        ] {
            let notes = notes(api, model, effort);
            assert!(
                notes
                    .iter()
                    .any(|n| n.starts_with("reasoning_budget_tokens 3072 is ignored")),
                "{model}: {notes:?}"
            );
        }
        // The budget alone turns thinking on, which drops the temperature.
        let notes = notes(Api::Anthropic, "claude-sonnet-4-5", None);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("temperature"), "{notes:?}");
    }
}
