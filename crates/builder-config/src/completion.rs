//! What a request asks of the model: reasoning effort and history, sampling
//! options, tool choice, and the runtime settings a session derives from them.

use crate::Profile;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::str::FromStr;

/// How much hidden reasoning a model may spend on a reply.
///
/// The levels are the union of what the APIs accept; `builder-provider`
/// translates each into the nearest thing the profile's API and model family
/// support, clamping the rest (see its `effort` module for the per-API table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ReasoningEffort {
    pub const ALL: [Self; 7] = [
        Self::None,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl std::fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReasoningEffort {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let text = text.trim();
        Self::ALL
            .into_iter()
            .find(|effort| effort.as_str().eq_ignore_ascii_case(text))
            .with_context(|| {
                let names: Vec<_> = Self::ALL.iter().map(|e| e.as_str()).collect();
                format!("reasoning_effort must be one of: {}", names.join(", "))
            })
    }
}

/// What happens to an assistant turn's reasoning when the history goes back
/// to the server.
///
/// Reasoning is stored with the transcript either way. Sent back, it is
/// usually most of the prompt in a long run (several times the visible output
/// per round), and it buys no prompt-cache reuse: request-only context trails
/// the durable history, so the server's cached prefix ends before the turn it
/// just generated and that turn is re-processed whether or not it carries its
/// reasoning. Some servers also reject the field.
///
/// This governs the visible reasoning text only. The opaque provider state
/// (Gemini thought signatures, Responses encrypted reasoning items, Anthropic
/// signed thinking blocks) is a different thing: the API needs it back to keep
/// a tool loop valid, so `strip` does not remove it, and it counts toward the
/// prompt size. It is replayed only to the model that made it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningHistory {
    /// Return `reasoning_content` with every assistant turn. Token estimates,
    /// and so automatic compaction, then count it.
    Send,
    /// Replay `reasoning_content` for assistant turns inside the active user
    /// turn (after the latest user message) and strip it for completed prior
    /// turns. Preserves interleaved thinking across tool rounds and keeps the
    /// active turn's KV prefix warm without bloating completed history.
    #[default]
    #[serde(alias = "auto", alias = "current-turn")]
    CurrentTurn,
    /// Keep the history to visible output across all turns.
    Strip,
}

impl ReasoningHistory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::CurrentTurn => "current_turn",
            Self::Strip => "strip",
        }
    }
}

impl std::fmt::Display for ReasoningHistory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReasoningHistory {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "send" => Ok(Self::Send),
            "current_turn" | "current-turn" | "auto" => Ok(Self::CurrentTurn),
            "strip" => Ok(Self::Strip),
            _ => anyhow::bail!(
                "reasoning_history must be 'current_turn' (or 'auto'), 'send', or 'strip'"
            ),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompletionOptions {
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<u32>,
    pub min_p: Option<f64>,
    pub presence_penalty: Option<f64>,
    pub frequency_penalty: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stop: Vec<String>,
}

impl CompletionOptions {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Take every setting `other` makes, keeping the rest of `self`.
    pub fn merge_from(&mut self, other: &Self) {
        self.temperature = other.temperature.or(self.temperature);
        self.top_p = other.top_p.or(self.top_p);
        self.top_k = other.top_k.or(self.top_k);
        self.min_p = other.min_p.or(self.min_p);
        self.presence_penalty = other.presence_penalty.or(self.presence_penalty);
        self.frequency_penalty = other.frequency_penalty.or(self.frequency_penalty);
        if !other.stop.is_empty() {
            self.stop.clone_from(&other.stop);
        }
    }

    /// Each sampling value must be finite and inside the range servers accept.
    pub fn validate(&self) -> Result<()> {
        for (value, min, max, name) in [
            (self.temperature, 0.0, 2.0, "temperature"),
            (self.top_p, 0.0, 1.0, "top_p"),
            (self.min_p, 0.0, 1.0, "min_p"),
            (self.presence_penalty, -2.0, 2.0, "presence_penalty"),
            (self.frequency_penalty, -2.0, 2.0, "frequency_penalty"),
        ] {
            ensure!(
                value.is_none_or(|v| v.is_finite() && (min..=max).contains(&v)),
                "Invalid {name} range"
            );
        }
        Ok(())
    }
}

/// Whether a request lets the model call the tools it is sent. `None` keeps
/// the definitions in the request and asks the server not to use them, so the
/// tool-definition prefix stays the same; Anthropic counts a change of
/// `tool_choice` against its cached message content, so a request that flips
/// it re-reads the conversation. A server that rejects the field gets the
/// request again without it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
}

/// Request-scoped runtime configuration separated from immutable HTTP transport
/// settings (`api`, `base_url`, credentials, headers, and client timeouts).
///
/// Keeping these separate gives `Agent` and `Endpoint` a single source of truth
/// for per-request model/budget/sampling choices without rebuilding
/// `reqwest::Client` on `/model`, `/set`, or `/settings`.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRuntimeConfig {
    /// Whether this request lets the model call the tools it is sent. Not a
    /// profile setting: a caller that needs a tool-free answer sets it per
    /// request.
    pub tool_choice: ToolChoice,
    pub model: String,
    pub stream: bool,
    pub stream_usage: bool,
    pub tools: bool,
    pub max_output_tokens: usize,
    pub max_attempts: u32,
    pub reasoning_history: ReasoningHistory,
    pub completion: CompletionOptions,
    pub extra_body: BTreeMap<String, serde_json::Value>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub reasoning_budget_tokens: Option<usize>,
    /// Which server these requests go to ([`Profile::endpoint_key`]); stamped
    /// on the provider state a reply carries.
    pub endpoint: String,
    /// Stable cache routing key (e.g. derived from session ID) sent on APIs
    /// that support `prompt_cache_key` such as OpenAI Responses.
    pub prompt_cache_key: Option<String>,
}

impl SessionRuntimeConfig {
    pub fn from_profile(profile: &Profile) -> Self {
        Self {
            tool_choice: ToolChoice::Auto,
            model: profile.model.clone(),
            stream: profile.stream,
            stream_usage: profile.stream_usage,
            tools: profile.tools,
            max_output_tokens: profile.max_output_tokens,
            max_attempts: profile.max_attempts,
            reasoning_history: profile.reasoning_history,
            completion: profile.completion.clone(),
            extra_body: profile.extra_body.clone(),
            reasoning_effort: profile.reasoning_effort,
            reasoning_budget_tokens: profile.reasoning_budget_tokens,
            endpoint: profile.endpoint_key(),
            prompt_cache_key: None,
        }
    }

    pub fn sends_reasoning(&self) -> bool {
        self.reasoning_history == ReasoningHistory::Send
    }
}

impl From<&Profile> for SessionRuntimeConfig {
    fn from(profile: &Profile) -> Self {
        Self::from_profile(profile)
    }
}
