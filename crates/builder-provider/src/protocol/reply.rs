//! Protocol-independent checks on a decoded assistant reply. Every wire
//! protocol decodes into [`Reply`] (a [`Message`] plus optional server [`Usage`])
//! and must pass [`validate`] before the reply can enter the durable
//! conversation or dispatch a tool.
use anyhow::{Result, ensure};
use builder_core::domain::protocol::{Message, Role, Usage};
use serde_json::Value;

/// A validated assistant message paired with optional real token usage / timings.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub message: Message,
    pub usage: Option<Usage>,
}

#[derive(Debug)]
pub(crate) enum MissingResponse {
    Empty,
    ReasoningOnly,
}
impl std::fmt::Display for MissingResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self {
            Self::Empty => "Empty model response: endpoint finished without an answer or tool call",
            Self::ReasoningOnly => "Model returned only reasoning, without an answer or tool call",
        };
        write!(f, "{reason}. No response was committed")
    }
}
impl std::error::Error for MissingResponse {}

/// The model produced syntactically invalid or non-object tool-call arguments.
/// Retryable within `max_attempts` so a single stray token does not kill a turn.
#[derive(Debug)]
pub(crate) struct MalformedToolCall(pub(crate) String);
impl std::fmt::Display for MalformedToolCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Malformed tool call arguments: {}", self.0)
    }
}
impl std::error::Error for MalformedToolCall {}

pub(crate) fn validate(message: &Message, thinking: bool) -> Result<()> {
    ensure!(message.role == Role::Assistant, "Expected assistant role");
    ensure!(
        message
            .content
            .as_ref()
            .is_some_and(|s| !s.trim().is_empty())
            || !message.tool_calls.is_empty(),
        if thinking {
            MissingResponse::ReasoningOnly
        } else {
            MissingResponse::Empty
        }
    );
    let mut ids = std::collections::HashSet::new();
    for call in &message.tool_calls {
        ensure!(
            !call.id.is_empty() && ids.insert(&call.id),
            "Missing or duplicate tool call ID"
        );
        ensure!(
            call.kind == "function" && !call.function.name.is_empty(),
            "Invalid tool call"
        );
        let args: Value = serde_json::from_str(&call.function.arguments)
            .map_err(|err| MalformedToolCall(format!("incomplete or invalid JSON: {err}")))?;
        if !args.is_object() {
            return Err(MalformedToolCall("tool arguments must be a JSON object".into()).into());
        }
    }
    Ok(())
}
