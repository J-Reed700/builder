use crate::config::Api;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
/// API's encrypted reasoning items. Builder never reads `data`; it stores it
/// with the message and hands it back to the API that produced it
/// ([`Message::provider_state_for`]), never to another.
///
/// It is part of the durable history, so it persists and resumes with the
/// session, counts toward prompt-size estimates (it is sent on every request),
/// and is dropped when compaction replaces the turn with a summary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderState {
    pub api: Api,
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
        }
    }
    pub fn tool(id: &str, content: String) -> Self {
        Self {
            tool_call_id: Some(id.into()),
            ..Self::text(Role::Tool, content)
        }
    }

    /// The provider state to replay when this turn goes to `api`: `None` when
    /// there is none or it came from a different API.
    pub fn provider_state_for(&self, api: Api) -> Option<&Value> {
        self.provider_state
            .as_ref()
            .filter(|state| state.api == api)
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

        serde_json::to_vec(&PromptMessage {
            role: self.role,
            content: self.content.as_deref(),
            tool_calls: &self.tool_calls,
            tool_call_id: self.tool_call_id.as_deref(),
            provider_state: self.provider_state.as_ref(),
        })
        .map(|bytes| bytes.len())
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

/// Real token usage and optional inference timings reported by a model server.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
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
            && self.cached_tokens.is_none()
            && self.cache_creation_tokens.is_none()
            && self.timings.as_ref().is_none_or(Timings::is_empty)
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn with_state(api: Api) -> Message {
        Message {
            provider_state: Some(ProviderState {
                api,
                data: json!({"calls": {"c1": "opaque-signature-bytes"}}),
            }),
            ..Message::text(Role::Assistant, "answer")
        }
    }

    #[test]
    fn provider_state_is_replayed_only_to_the_api_that_made_it() {
        let message = with_state(Api::Gemini);
        assert_eq!(
            message.provider_state_for(Api::Gemini),
            Some(&json!({"calls": {"c1": "opaque-signature-bytes"}}))
        );
        for api in [Api::OpenAi, Api::OpenAiResponses, Api::Anthropic] {
            assert!(message.provider_state_for(api).is_none(), "{api}");
        }
        assert!(
            Message::text(Role::Assistant, "x")
                .provider_state_for(Api::Gemini)
                .is_none()
        );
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
}
