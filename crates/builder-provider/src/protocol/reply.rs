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
    /// The end of the reasoning the reply stopped after, at most
    /// [`REASONING_TAIL`] bytes. Empty when the server says the model reasoned
    /// but not what.
    ReasoningOnly(String),
}

/// How much of a discarded reply's reasoning the retry carries: its end is
/// where the model settled what to do next, capped so the ephemeral retry note
/// adds only modest overhead to the prompt.
const REASONING_TAIL: usize = 3_000;

/// The last [`REASONING_TAIL`] bytes of `text`, on a character boundary.
pub(crate) fn reasoning_tail(text: &str) -> String {
    let text = text.trim();
    let start = text.ceil_char_boundary(text.len().saturating_sub(REASONING_TAIL));
    text[start..].to_owned()
}
impl std::fmt::Display for MissingResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self {
            Self::Empty => "Empty model response: endpoint finished without an answer or tool call",
            Self::ReasoningOnly(_) => {
                "Model returned only reasoning, without an answer or tool call"
            }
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

/// `thinking` is whether the reply reasoned. Its text, when the server gave it,
/// is read from `message.reasoning`, so set that first.
pub(crate) fn validate(message: &Message, thinking: bool) -> Result<()> {
    ensure!(message.role == Role::Assistant, "Expected assistant role");
    ensure!(
        message
            .content
            .as_ref()
            .is_some_and(|s| !s.trim().is_empty())
            || !message.tool_calls.is_empty(),
        if thinking {
            MissingResponse::ReasoningOnly(reasoning_tail(
                message.reasoning.as_deref().unwrap_or_default(),
            ))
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
        // Names the tool: the retry says what was wrong, and the discarded call
        // is not in its history.
        let malformed =
            |problem: String| MalformedToolCall(format!("{}: {problem}", call.function.name));
        let args: Value = serde_json::from_str(&call.function.arguments)
            .map_err(|err| malformed(format!("incomplete or invalid JSON: {err}")))?;
        if !args.is_object() {
            return Err(malformed("the arguments must be a JSON object".into()).into());
        }
    }
    Ok(())
}
