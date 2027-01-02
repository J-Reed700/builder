use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        })
    }
}

/// Reasoning continuity a provider needs back with an assistant turn and that
/// means nothing to anyone else: Gemini's thought signatures, the Responses
/// API's encrypted reasoning items, Anthropic's signed thinking blocks.
/// Builder never reads `data`; it stores it with the message and hands it back
/// to the API and the model that produced it ([`Message::provider_state_for`]),
/// never to another: a signature from one model is rejected by the next, and
/// that rejection is permanent for the request.
///
/// It is part of the durable history, so it persists and resumes with the
/// session, counts toward prompt-size estimates (it is sent on every request),
/// and is dropped when compaction replaces the turn with a summary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderState {
    pub api: Api,
    /// The model that produced `data`. State saved before this was recorded
    /// has none, so it is never replayed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The endpoint it came from (`Profile::endpoint_key` in the configuration):
    /// the same model id on another server (a gateway, Azure, Vertex) checks
    /// signatures and encrypted items on its own terms. Without one, never
    /// replayed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub data: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Message {
    pub role: Role,
    pub content: Option<String>,
    /// The model's visible reasoning (`reasoning_content`), kept for the
    /// transcript only. Providers strip it before sending history back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Opaque reasoning state of an assistant turn; see [`ProviderState`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_state: Option<ProviderState>,
    /// Pictures the user sent with this message, kept as references to blobs
    /// in the session store. `content` stays plain text, so every text-only
    /// path is unchanged. Only user messages carry them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::domain::image::ImageRef>,
}

impl Message {
    pub fn text(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: Some(content.into()),
            reasoning: None,
            tool_calls: vec![],
            tool_call_id: None,
            provider_state: None,
            images: vec![],
        }
    }
    /// A user message with pictures attached.
    pub fn with_images(mut self, images: Vec<crate::domain::image::ImageRef>) -> Self {
        self.images = images;
        self
    }
    /// This message as text only: each image becomes its marker, in front of
    /// the text. What goes to a model that cannot see, and into summaries.
    pub fn without_images(&self) -> Self {
        if self.images.is_empty() {
            return self.clone();
        }
        let mut text: Vec<String> = self.images.iter().map(|i| i.marker()).collect();
        text.extend(self.content.clone());
        Self {
            content: Some(text.join("\n")),
            images: vec![],
            ..self.clone()
        }
    }
    /// Whether the user put this message in the chat. The runtime also writes
    /// notes in the user's role ([`RUNTIME_PREFIX`]); a note belongs to the
    /// turn it arrives in and never starts one.
    ///
    /// [`RUNTIME_PREFIX`]: crate::domain::markers::RUNTIME_PREFIX
    pub fn is_from_user(&self) -> bool {
        self.role == Role::User
            && !self
                .content
                .as_deref()
                .is_some_and(crate::domain::markers::is_runtime_note)
    }
    /// Whether this message starts a new piece of work for the model: the user
    /// wrote it, or an automated workflow handed the work to its next stage.
    /// What the agent tracks within a piece of work (failures, repeated calls,
    /// the reads it may refer back to) starts over here.
    pub fn starts_work(&self) -> bool {
        self.is_from_user()
            || self.role == Role::User
                && self.content.as_deref().is_some_and(|text| {
                    text.starts_with(crate::domain::markers::WORKFLOW_HANDOFF_PREFIX)
                })
    }
    pub fn tool(id: &str, content: String) -> Self {
        Self {
            tool_call_id: Some(id.into()),
            ..Self::text(Role::Tool, content)
        }
    }

    /// The provider state to replay when this turn goes to `model` on `api`
    /// at `endpoint`: `None` when there is none, or it came from a different
    /// API, model or endpoint, or does not say where it came from.
    pub fn provider_state_for(&self, api: Api, model: &str, endpoint: &str) -> Option<&Value> {
        self.provider_state
            .as_ref()
            .filter(|state| {
                state.api == api
                    && state.model.as_deref() == Some(model)
                    && state.endpoint.as_deref() == Some(endpoint)
            })
            .map(|state| &state.data)
    }

    /// Serialized size of the representation that belongs in a future model
    /// prompt. Reasoning text is transcript-only and providers deliberately
    /// omit it; provider state is replayed, so it counts (whichever API the
    /// session is on, so a switch never makes the estimate too small).
    pub fn prompt_bytes(&self) -> Result<usize, serde_json::Error> {
        #[derive(Serialize)]
        struct PromptMessage<'a> {
            role: Role,
            content: Option<&'a str>,
            #[serde(skip_serializing_if = "<[ToolCall]>::is_empty")]
            tool_calls: &'a [ToolCall],
            #[serde(skip_serializing_if = "Option::is_none")]
            tool_call_id: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            provider_state: Option<&'a ProviderState>,
        }

        crate::text::json_byte_len(&PromptMessage {
            role: self.role,
            content: self.content.as_deref(),
            tool_calls: &self.tool_calls,
            tool_call_id: self.tool_call_id.as_deref(),
            provider_state: self.provider_state.as_ref(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: Function,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Function {
    pub name: String,
    pub arguments: String,
}

/// Inference timing and KV-cache metrics reported by llama.cpp / Strata / llama-gate.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Timings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_n: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_n: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_n: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_per_second: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_per_second: Option<f64>,
}

impl Timings {
    pub fn is_empty(&self) -> bool {
        self.cache_n.is_none()
            && self.prompt_n.is_none()
            && self.predicted_n.is_none()
            && self.prompt_per_second.is_none()
            && self.predicted_per_second.is_none()
    }
}

/// Normalized token counts from a [`Usage`] report, preferring explicit usage
/// fields and falling back to llama.cpp / Strata `timings` counters.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EffectiveUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub predicted_per_second: Option<f64>,
}

/// Real token usage and optional inference timings reported by a model server.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings: Option<Timings>,
}

impl Usage {
    pub fn is_empty(&self) -> bool {
        self.prompt_tokens.is_none()
            && self.completion_tokens.is_none()
            && self.reasoning_tokens.is_none()
            && self.cached_tokens.is_none()
            && self.cache_creation_tokens.is_none()
            && self.timings.as_ref().is_none_or(Timings::is_empty)
    }

    /// Normalized view over this usage report so consumers never drop
    /// llama.cpp / Strata `timings`-only servers.
    #[must_use]
    pub fn effective(&self) -> EffectiveUsage {
        EffectiveUsage {
            prompt_tokens: self.effective_prompt_tokens(),
            completion_tokens: self.effective_completion_tokens(),
            cached_tokens: self.effective_cached_tokens(),
            predicted_per_second: self
                .timings
                .as_ref()
                .and_then(|t| t.predicted_per_second)
                .filter(|tps| tps.is_finite() && *tps > 0.0),
        }
    }

    /// Best known total prompt tokens for the request, preferring `usage.prompt_tokens`
    /// and falling back to llama.cpp/Strata `timings.cache_n + timings.prompt_n`.
    pub fn effective_prompt_tokens(&self) -> Option<u64> {
        if let Some(prompt) = self.prompt_tokens {
            return Some(prompt);
        }
        let timings = self.timings.as_ref()?;
        match (timings.cache_n, timings.prompt_n) {
            (Some(c), Some(p)) => Some(c.saturating_add(p)),
            (None, Some(p)) => Some(p),
            (Some(c), None) => Some(c),
            (None, None) => None,
        }
    }

    /// Best known completion token count.
    pub fn effective_completion_tokens(&self) -> Option<u64> {
        self.completion_tokens
            .or_else(|| self.timings.as_ref().and_then(|t| t.predicted_n))
    }

    /// Best known cached prompt token count.
    pub fn effective_cached_tokens(&self) -> Option<u64> {
        self.cached_tokens
            .or_else(|| self.timings.as_ref().and_then(|t| t.cache_n))
    }

    /// Merge non-None fields from `other` (e.g. combining streaming start + delta chunks).
    pub fn merge(&mut self, other: Self) {
        if other.prompt_tokens.is_some() {
            self.prompt_tokens = other.prompt_tokens;
        }
        if other.completion_tokens.is_some() {
            self.completion_tokens = other.completion_tokens;
        }
        if other.reasoning_tokens.is_some() {
            self.reasoning_tokens = other.reasoning_tokens;
        }
        if other.cached_tokens.is_some() {
            self.cached_tokens = other.cached_tokens;
        }
        if other.cache_creation_tokens.is_some() {
            self.cache_creation_tokens = other.cache_creation_tokens;
        }
        if let Some(other_timings) = other.timings
            && !other_timings.is_empty()
        {
            match &mut self.timings {
                Some(t) => {
                    if other_timings.cache_n.is_some() {
                        t.cache_n = other_timings.cache_n;
                    }
                    if other_timings.prompt_n.is_some() {
                        t.prompt_n = other_timings.prompt_n;
                    }
                    if other_timings.predicted_n.is_some() {
                        t.predicted_n = other_timings.predicted_n;
                    }
                    if other_timings.prompt_per_second.is_some() {
                        t.prompt_per_second = other_timings.prompt_per_second;
                    }
                    if other_timings.predicted_per_second.is_some() {
                        t.predicted_per_second = other_timings.predicted_per_second;
                    }
                }
                None => self.timings = Some(other_timings),
            }
        }
    }
}

/// The request/response protocol a profile's endpoint speaks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Api {
    /// OpenAI-compatible `/chat/completions` (llama.cpp, Ollama, vLLM, gateways).
    #[default]
    #[serde(rename = "openai")]
    OpenAi,
    /// OpenAI Responses API (`/responses`): reasoning items round-trip with
    /// the history, and `store` is off so nothing is kept server-side.
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    /// Anthropic Messages API (`/messages`). Authenticates with a Claude API
    /// key (`x-api-key`). Without a profile credential, `ANTHROPIC_API_KEY` is
    /// used for the official host.
    #[serde(rename = "anthropic")]
    Anthropic,
    /// Google Gemini `generateContent` API (`x-goog-api-key`).
    #[serde(rename = "gemini")]
    Gemini,
}
impl Api {
    pub const ALL: [Self; 4] = [
        Self::OpenAi,
        Self::OpenAiResponses,
        Self::Anthropic,
        Self::Gemini,
    ];

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Whether a server speaking this API may be a llama.cpp or `llama-gate`
    /// host that exposes `/props`, `/gate/status` and `/embeddings`. Only the
    /// OpenAI-compatible chat API may; hosted Claude, Gemini and the
    /// Responses API have none of them, so nothing is probed and there is no
    /// local KV cache to protect.
    pub fn has_server_extensions(self) -> bool {
        matches!(self, Self::OpenAi)
    }

    /// The base URL a profile of this API gets when none is given, for the
    /// APIs with one hosted endpoint everybody uses.
    pub fn default_base_url(self) -> Option<&'static str> {
        match self {
            Self::Anthropic => Some(ANTHROPIC_BASE_URL),
            Self::OpenAi | Self::OpenAiResponses | Self::Gemini => None,
        }
    }

    /// Top-level request-body keys the protocol sets itself. `extra_body` is
    /// merged over the body, so letting it name one of these would replace
    /// the conversation, the token budget, the tool choice or the stream
    /// switch. Anything else, including `thinking` and `reasoning`, is the
    /// user's to set.
    pub fn reserved_body_keys(self) -> &'static [&'static str] {
        match self {
            Self::OpenAi => &[
                "model",
                "messages",
                "stream",
                "stream_options",
                "tools",
                "tool_choice",
                "max_tokens",
                "max_completion_tokens",
                "n",
                "system",
            ],
            Self::OpenAiResponses => &[
                "model",
                "input",
                "instructions",
                "stream",
                "tools",
                "tool_choice",
                "max_output_tokens",
                "store",
                "previous_response_id",
                "include",
            ],
            Self::Anthropic => &[
                "model",
                "messages",
                "system",
                "stream",
                "tools",
                "tool_choice",
                "max_tokens",
            ],
            Self::Gemini => &[
                "contents",
                "systemInstruction",
                "tools",
                "toolConfig",
                "generationConfig",
            ],
        }
    }

    /// Refuse an `extra_body` key this API sets itself.
    pub fn check_body_key(self, key: &str) -> Result<()> {
        ensure!(
            !self.reserved_body_keys().contains(&key),
            "extra_body cannot override '{key}': a {self} request sets it itself"
        );
        Ok(())
    }

    /// Whether any API reserves `key`. A setting typed before the profile's
    /// API is known (a session override) is checked against all of them; the
    /// profile's own API is enforced when the request is built.
    pub fn is_reserved_body_key_anywhere(key: &str) -> bool {
        Self::ALL
            .iter()
            .any(|api| api.reserved_body_keys().contains(&key))
    }

    /// The spelling used in config files, flags and displays.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenAiResponses => "openai-responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }
}
impl std::fmt::Display for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
impl FromStr for Api {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let text = text.trim();
        Self::ALL
            .into_iter()
            .find(|api| api.as_str().eq_ignore_ascii_case(text))
            .with_context(|| {
                let names: Vec<_> = Self::ALL.iter().map(|api| api.as_str()).collect();
                format!("api must be one of: {}", names.join(", "))
            })
    }
}
/// Default endpoint for [`Api::Anthropic`] profiles.
pub const ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com/v1";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn with_state(api: Api) -> Message {
        Message {
            provider_state: Some(ProviderState {
                api,
                model: Some("m1".into()),
                endpoint: Some("https://e1".into()),
                data: json!({"calls": {"c1": "opaque-signature-bytes"}}),
            }),
            ..Message::text(Role::Assistant, "answer")
        }
    }

    #[test]
    fn provider_state_is_replayed_only_to_the_api_that_made_it() {
        let message = with_state(Api::Gemini);
        assert_eq!(
            message.provider_state_for(Api::Gemini, "m1", "https://e1"),
            Some(&json!({"calls": {"c1": "opaque-signature-bytes"}}))
        );
        for api in [Api::OpenAi, Api::OpenAiResponses, Api::Anthropic] {
            assert!(
                message
                    .provider_state_for(api, "m1", "https://e1")
                    .is_none(),
                "{api}"
            );
        }
        assert!(
            Message::text(Role::Assistant, "x")
                .provider_state_for(Api::Gemini, "m1", "https://e1")
                .is_none()
        );
    }

    #[test]
    fn provider_state_is_not_replayed_to_another_model_or_when_the_model_is_unknown() {
        let message = with_state(Api::Gemini);
        assert!(
            message
                .provider_state_for(Api::Gemini, "m2", "https://e1")
                .is_none()
        );
        assert!(
            message
                .provider_state_for(Api::Gemini, "", "https://e1")
                .is_none()
        );
        // The same model id on another endpoint is another server's business.
        assert!(
            message
                .provider_state_for(Api::Gemini, "m1", "https://e2")
                .is_none()
        );
        // State stored before the model was recorded has none, and is dropped.
        let old: Message = serde_json::from_str(
            r#"{"role":"assistant","content":"x","provider_state":{"api":"gemini","data":{}}}"#,
        )
        .unwrap();
        assert_eq!(old.provider_state.as_ref().unwrap().model, None);
        assert!(
            old.provider_state_for(Api::Gemini, "gemini-3-pro", "")
                .is_none()
        );
        assert!(old.provider_state_for(Api::Gemini, "", "").is_none());
    }

    #[test]
    fn provider_state_round_trips_and_is_absent_from_messages_without_it() {
        let message = with_state(Api::OpenAiResponses);
        let restored: Message =
            serde_json::from_str(&serde_json::to_string(&message).unwrap()).unwrap();
        assert_eq!(restored, message);
        let plain = serde_json::to_string(&Message::text(Role::User, "hi")).unwrap();
        assert!(!plain.contains("provider_state"), "{plain}");
        // History stored before the field existed still loads.
        let old: Message = serde_json::from_str(r#"{"role":"assistant","content":"x"}"#).unwrap();
        assert!(old.provider_state.is_none());
    }

    #[test]
    fn prompt_size_counts_provider_state_but_not_reasoning_text() {
        let plain = Message::text(Role::Assistant, "answer");
        let stateful = with_state(Api::Gemini);
        let extra = stateful.prompt_bytes().unwrap() - plain.prompt_bytes().unwrap();
        assert!(extra >= "opaque-signature-bytes".len(), "{extra}");
        let reasoned = Message {
            reasoning: Some("long hidden reasoning ".repeat(50)),
            ..plain.clone()
        };
        assert_eq!(
            reasoned.prompt_bytes().unwrap(),
            plain.prompt_bytes().unwrap()
        );
    }

    #[test]
    fn effective_usage_falls_back_to_timings_only_counters() {
        let timings_only = Usage {
            prompt_tokens: None,
            completion_tokens: None,
            reasoning_tokens: None,
            cached_tokens: None,
            cache_creation_tokens: None,
            timings: Some(Timings {
                cache_n: Some(1_200),
                prompt_n: Some(300),
                predicted_n: Some(75),
                prompt_per_second: Some(900.0),
                predicted_per_second: Some(48.5),
            }),
        };
        let eff = timings_only.effective();
        assert_eq!(eff.prompt_tokens, Some(1_500));
        assert_eq!(eff.completion_tokens, Some(75));
        assert_eq!(eff.cached_tokens, Some(1_200));
        assert_eq!(eff.predicted_per_second, Some(48.5));
    }
}
