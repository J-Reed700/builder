use serde::{Deserialize, Serialize};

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
}

impl Message {
    pub fn text(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: Some(content.into()),
            reasoning: None,
            tool_calls: vec![],
            tool_call_id: None,
        }
    }
    pub fn tool(id: &str, content: String) -> Self {
        Self {
            tool_call_id: Some(id.into()),
            ..Self::text(Role::Tool, content)
        }
    }

    /// Serialized size of the representation that belongs in a future model
    /// prompt. Reasoning is transcript-only and providers deliberately omit it.
    pub fn prompt_bytes(&self) -> Result<usize, serde_json::Error> {
        #[derive(Serialize)]
        struct PromptMessage<'a> {
            role: Role,
            content: Option<&'a str>,
            #[serde(skip_serializing_if = "<[ToolCall]>::is_empty")]
            tool_calls: &'a [ToolCall],
            #[serde(skip_serializing_if = "Option::is_none")]
            tool_call_id: Option<&'a str>,
        }

        serde_json::to_vec(&PromptMessage {
            role: self.role,
            content: self.content.as_deref(),
            tool_calls: &self.tool_calls,
            tool_call_id: self.tool_call_id.as_deref(),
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
