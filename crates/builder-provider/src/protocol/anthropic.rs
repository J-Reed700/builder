//! Anthropic Messages API (`/messages`), selected by `api = "anthropic"`.
//! Authenticates with an API key sent as `x-api-key`.
use super::{
    Descriptor, MAX_TOOL_CALLS, Options, Progress, Request, check_error_field, emit_tool_progress,
    has_explicit_auth, in_stream_error, insert_sensitive_header, merge_extra_body,
    normalize_tool_calls, orphan_tool_result_text, read_events, resolve_credential, split_system,
    tool_parts,
};
use crate::{
    Activity, Event, OutputLimit,
    endpoint::failure::Failure,
    protocol::effort,
    protocol::reply::{Reply, validate},
};
use anyhow::{Result, bail, ensure};
use builder_config::{Api, Profile, ReasoningEffort, SessionRuntimeConfig, ToolChoice};
use builder_core::domain::protocol::{Function, Message, ProviderState, Role, ToolCall, Usage};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

pub(super) const VERSION: &str = "2023-06-01";
/// Claude Pro/Max subscription tokens carry this marker; API keys never do.
const SUBSCRIPTION_MARKER: &str = "sk-ant-oat";

/// Refuse a Claude Pro/Max subscription token: Anthropic permits those only
/// in Claude Code and Claude.ai. Checked on every connection, and when a key
/// is stored, so the person learns it before the first run.
pub fn refuse_subscription_token(token: &str) -> Result<()> {
    ensure!(
        !token.contains(SUBSCRIPTION_MARKER),
        "This is a Claude Pro/Max subscription token, which Anthropic permits only in Claude Code and Claude.ai. Use an API key from console.anthropic.com instead"
    );
    Ok(())
}

/// Adds Anthropic auth and version headers.
pub(super) fn authorize(profile: &Profile, headers: &mut HeaderMap) -> Result<()> {
    let key_header = HeaderName::from_static("x-api-key");
    headers
        .entry(HeaderName::from_static("anthropic-version"))
        .or_insert(HeaderValue::from_static(VERSION));
    // Explicit proxy auth wins, as for OpenAI-compatible profiles.
    if has_explicit_auth(headers, Some(&key_header)) {
        return Ok(());
    }
    let Some(token) = resolve_credential(profile)? else {
        bail!(
            "No Claude credential. Set `api_key` or `api_key_env` on the profile, or, for api.anthropic.com, ANTHROPIC_API_KEY"
        );
    };
    let token = token.trim();
    refuse_subscription_token(token)?;
    insert_sensitive_header(headers, key_header, token, "Claude credential")?;
    Ok(())
}

/// Anthropic tool IDs must match `^[a-zA-Z0-9_-]+$`; history written by other
/// providers may not. The mapping is deterministic so pairs stay matched.
fn tool_id(id: &str) -> String {
    let id: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if id.is_empty() { "tool".into() } else { id }
}

fn text_block(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

/// Ephemeral per-round runtime notices appended by the agent loop after durable
/// history. Excluded from the rolling history cache breakpoint so the cached
/// prefix ends on the last durable conversation block that will repeat verbatim
/// on the next round.
fn is_ephemeral_runtime_block(block: &Value) -> bool {
    block["type"] == "text"
        && block["text"].as_str().is_some_and(|text| {
            use builder_core::domain::markers::{WORKFLOW_PREFIX, is_runtime_note};
            // A workflow's notes are saved with the conversation, so they repeat.
            is_runtime_note(text) && !text.starts_with(WORKFLOW_PREFIX)
                || text.starts_with("<system>\n")
        })
}

/// Appends content to the conversation, merging into the previous turn when
/// the role repeats (the API requires alternation in practice for tool results).
fn push(wire: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = wire.last_mut()
        && last["role"] == role
        && let Some(content) = last["content"].as_array_mut()
    {
        // Tool results must lead a user turn that answers tool calls.
        let results_first = blocks.iter().any(|b| b["type"] == "tool_result");
        if results_first {
            let at = content
                .iter()
                .take_while(|b| b["type"] == "tool_result")
                .count();
            content.splice(at..at, blocks);
        } else {
            content.extend(blocks);
        }
        return;
    }
    wire.push(json!({"role": role, "content": blocks}));
}

/// Mark the latest stable conversation block with an ephemeral cache breakpoint
/// so multi-turn Anthropic runs hit the prompt cache on conversation history.
fn apply_rolling_history_cache_breakpoint(wire: &mut [Value]) {
    for turn in wire.iter_mut().rev() {
        if let Some(content) = turn["content"].as_array_mut()
            && let Some(block) = content
                .iter_mut()
                .rev()
                // Thinking blocks cannot carry a cache breakpoint.
                .find(|block| {
                    !is_ephemeral_runtime_block(block)
                        && !matches!(
                            block["type"].as_str(),
                            Some("thinking" | "redacted_thinking")
                        )
                })
        {
            block["cache_control"] = json!({"type": "ephemeral"});
            return;
        }
    }
}

/// Optional exact interleaved block sequence stored alongside signed thinking
/// blocks so interleaved thinking replays in its original position.
fn interleaved_sequence<'a>(
    message: &'a Message,
    runtime: &SessionRuntimeConfig,
) -> Option<&'a [Value]> {
    message
        .provider_state_for(Api::Anthropic, &runtime.model, &runtime.endpoint)
        .and_then(|data| data["sequence"].as_array())
        .map(Vec::as_slice)
        .filter(|seq| !seq.is_empty())
}

fn encode_tool_use(call: &ToolCall) -> Value {
    let input: Value = serde_json::from_str(&call.function.arguments)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    json!({
        "type": "tool_use",
        "id": tool_id(&call.id),
        "name": call.function.name,
        "input": input,
    })
}

/// The signed thinking blocks stored with an assistant turn made by `model`,
/// in the order the model produced them. Empty for a turn without any, one
/// from before they were kept, or one another model made: its signatures are
/// not valid for this one.
fn thinking_blocks<'a>(message: &'a Message, runtime: &SessionRuntimeConfig) -> &'a [Value] {
    message
        .provider_state_for(Api::Anthropic, &runtime.model, &runtime.endpoint)
        .and_then(|data| data["blocks"].as_array())
        .map_or(&[], Vec::as_slice)
}

/// The `thinking` block this request carries, or `None`.
///
/// It is the user's level as a budget, or an `extra_body.thinking`, which
/// replaces it. What the API asks of the history, from Anthropic's "Thinking"
/// documentation (platform.claude.com/docs/en/build-with-claude/thinking,
/// "Thinking with tool use"):
///
/// - "A tool-use loop is one assistant turn", and "the entire turn runs in a
///   single thinking mode: you can't toggle thinking in the middle of a turn".
/// - "when you return tool results, you must pass the thinking blocks from the
///   assistant message back to the API, complete and unmodified".
/// - "In extended (manual) mode, the API additionally enforces that the final
///   assistant turn of a thinking-enabled request starts with a thinking
///   block." The turn is the whole loop, so it is the loop's first assistant
///   message that must start with one; later steps need one only when the
///   model made one (Claude thinks once at the start of a turn unless the
///   interleaved-thinking beta, which is not sent, is on).
/// - A toggle mid-turn is not an error: the API "silently disables thinking
///   for that request".
///
/// So: in a tool loop, thinking is sent only when the loop's first assistant
/// message has stored blocks for this model and server ([`thinking_blocks`]);
/// every stored block of the loop goes back, and a step that has none is sent
/// as it is. A loop that began without them (older history, another model or
/// server, or a loop that ran with thinking off) stays in the mode it began
/// in, thinking off, until the next final answer.
fn thinking_for(
    runtime: &SessionRuntimeConfig,
    messages: &[Message],
    options: &Options,
) -> Option<Value> {
    if options.suppress_thinking {
        return None;
    }
    let wanted = match runtime.extra_body.get("thinking") {
        Some(thinking) => thinking.clone(),
        None => effort::explicit_budget(runtime, options.suppress_thinking)
            .and_then(|budget| {
                effort::claude_budget(&runtime.model, budget, options.max_output_tokens)
            })
            .or_else(|| {
                effort::claude_request(
                    &runtime.model,
                    runtime.reasoning_effort?,
                    options.max_output_tokens,
                )
                .thinking
            })?,
    };
    let current_turn = || {
        messages.iter().rev().take_while(|m| {
            m.role != Role::User
                || m.content
                    .as_deref()
                    .is_some_and(builder_core::domain::markers::is_non_turn_user_marker)
        })
    };
    let mid_tool_loop = current_turn()
        .find(|m| m.role == Role::Assistant)
        .is_some_and(|m| !m.tool_calls.is_empty());
    let first_step_is_signed = current_turn()
        .filter(|m| m.role == Role::Assistant)
        .last()
        .is_some_and(|m| !thinking_blocks(m, runtime).is_empty());
    (!mid_tool_loop || first_step_is_signed).then_some(wanted)
}

/// Whether a `thinking` value turns thinking on.
fn thinks(thinking: &Value) -> bool {
    thinking["type"] != "disabled"
}

/// Encode a Messages request. `json_mode` has no wire equivalent here; the
/// caller parses and validates the object, as for servers without
/// `response_format`. `llama_cpp` never applies to hosted Claude.
pub(super) fn encode(
    runtime: &SessionRuntimeConfig,
    messages: &[Message],
    tools: &[Value],
    options: &Options,
) -> Result<Request> {
    let (system_texts, conversation) = split_system(messages)?;
    let thinking = thinking_for(runtime, messages, options);
    let thinking_on = effort::claude_thinks(&runtime.model, thinking.as_ref());
    let mut system: Vec<Value> = system_texts.into_iter().map(text_block).collect();
    let mut wire: Vec<Value> = Vec::with_capacity(messages.len());
    let mut seen_call_ids: HashSet<String> = HashSet::new();
    for message in conversation {
        let text = message.content.as_deref().filter(|t| !t.trim().is_empty());
        match message.role {
            // Later system messages are request-only context; the API has one
            // top-level system field, so they travel as tagged user content.
            Role::System => {
                if let Some(text) = text {
                    push(
                        &mut wire,
                        "user",
                        vec![text_block(&format!("<system>\n{text}\n</system>"))],
                    );
                }
            }
            Role::User => {
                // Pictures first, as the API recommends, then the text.
                let mut blocks = Vec::with_capacity(message.images.len() + 1);
                for image in &message.images {
                    let (media_type, data) = super::image_payload(image)?;
                    blocks.push(json!({
                        "type": "image",
                        "source": {"type": "base64", "media_type": media_type, "data": data},
                    }));
                }
                blocks.push(text_block(text.unwrap_or("(empty)")));
                push(&mut wire, "user", blocks);
            }
            Role::Assistant => {
                for call in &message.tool_calls {
                    seen_call_ids.insert(tool_id(&call.id));
                }
                let stored_thinking = thinking_blocks(message, runtime);
                let blocks: Vec<Value> =
                    if thinking_on && let Some(sequence) = interleaved_sequence(message, runtime) {
                        let mut out = Vec::with_capacity(sequence.len());
                        for entry in sequence {
                            match entry["type"].as_str() {
                                Some("thinking") => {
                                    if let Some(idx) = entry["idx"].as_u64()
                                        && let Some(block) = stored_thinking.get(idx as usize)
                                    {
                                        out.push(block.clone());
                                    }
                                }
                                Some("text") => {
                                    if let Some(t) =
                                        entry["text"].as_str().filter(|t| !t.trim().is_empty())
                                    {
                                        out.push(text_block(t));
                                    }
                                }
                                Some("tool_use") => {
                                    if let Some(idx) = entry["idx"].as_u64()
                                        && let Some(call) = message.tool_calls.get(idx as usize)
                                    {
                                        out.push(encode_tool_use(call));
                                    }
                                }
                                _ => {}
                            }
                        }
                        out
                    } else {
                        // The thinking blocks come first, as the model made them.
                        let mut out: Vec<Value> = if thinking_on {
                            stored_thinking.to_vec()
                        } else {
                            Vec::new()
                        };
                        out.extend(text.map(text_block));
                        for call in &message.tool_calls {
                            out.push(encode_tool_use(call));
                        }
                        out
                    };
                push(&mut wire, "assistant", blocks);
            }
            Role::Tool => {
                let id = message.tool_call_id.as_deref().unwrap_or_default();
                let sanitized = tool_id(id);
                let block = if !id.is_empty() && seen_call_ids.contains(&sanitized) {
                    json!({
                        "type": "tool_result",
                        "tool_use_id": sanitized,
                        "content": text.unwrap_or("(no output)"),
                    })
                } else {
                    text_block(&orphan_tool_result_text(
                        message.content.as_deref().unwrap_or(""),
                    ))
                };
                push(&mut wire, "user", vec![block]);
            }
        }
    }
    // The conversation must open with a user turn.
    if wire.first().is_none_or(|m| m["role"] != "user") {
        wire.insert(
            0,
            json!({"role": "user", "content": [text_block("(continue)")]}),
        );
    }
    // Cache the stable prefix: system prompt, tool definitions, and rolling
    // latest stable conversation turn.
    if let Some(last) = system.last_mut() {
        last["cache_control"] = json!({"type": "ephemeral"});
    }
    apply_rolling_history_cache_breakpoint(&mut wire);
    let prompt_bytes =
        builder_core::text::json_byte_len(&wire)? + builder_core::text::json_byte_len(&system)?;
    let mut body = json!({
        "model": runtime.model,
        "messages": wire,
        "max_tokens": options.max_output_tokens,
        "stream": runtime.stream,
    });
    if !system.is_empty() {
        body["system"] = Value::Array(system);
    }
    if runtime.tools && !tools.is_empty() {
        let mut defs: Vec<Value> = tools
            .iter()
            .map(|tool| {
                let (name, description, schema) = tool_parts(tool);
                json!({"name": name, "description": description, "input_schema": schema})
            })
            .collect();
        if let Some(last) = defs.last_mut() {
            last["cache_control"] = json!({"type": "ephemeral"});
        }
        body["tools"] = Value::Array(defs);
        if runtime.tool_choice == ToolChoice::None {
            body["tool_choice"] = json!({"type": "none"});
        }
    }
    let c = &runtime.completion;
    if let Some(v) = c.temperature {
        // Anthropic accepts 0..=1.
        body["temperature"] = json!(v.min(1.0));
    }
    if let Some(v) = c.top_p {
        body["top_p"] = json!(v);
    }
    if let Some(v) = c.top_k {
        body["top_k"] = json!(v);
    }
    if !c.stop.is_empty() {
        body["stop_sequences"] = json!(c.stop);
    }
    if let Some(thinking) = thinking {
        body["thinking"] = thinking;
    }
    if !options.suppress_thinking
        && let Some(effort) = runtime.reasoning_effort
        && let Some(level) =
            effort::claude_request(&runtime.model, effort, options.max_output_tokens).effort
    {
        body["output_config"] = json!({"effort": level});
    }
    merge_extra_body(&mut body, &runtime.extra_body);
    // `extra_body.thinking` of a request that must not think (memory
    // extraction) or whose loop cannot replay its blocks was not sent above;
    // the merge must not bring it back.
    if (!thinking_on || options.suppress_thinking)
        && let Some(object) = body.as_object_mut()
        && object.get("thinking").is_some_and(thinks)
    {
        object.remove("thinking");
    }
    if options.suppress_thinking
        && let Some(object) = body.as_object_mut()
    {
        let remove_output_config = object
            .get_mut("output_config")
            .and_then(Value::as_object_mut)
            .is_some_and(|cfg| {
                cfg.remove("effort");
                cfg.is_empty()
            });
        if remove_output_config {
            object.remove("output_config");
        }
    }
    // Thinking takes no `top_k`, `top_p` outside 0.95..1 or `temperature`
    // other than 1, so none is sent with it. Judged on the final body.
    effort::enforce_sampling(&mut body, Api::Anthropic, &runtime.model, thinking_on);
    Ok(Request { body, prompt_bytes })
}

fn parse_usage(u: &Value) -> Option<Usage> {
    if !u.is_object() {
        return None;
    }
    let input = u.get("input_tokens").and_then(Value::as_u64);
    let cache_read = u.get("cache_read_input_tokens").and_then(Value::as_u64);
    let cache_creation = u.get("cache_creation_input_tokens").and_then(Value::as_u64);
    // Only synthesize `prompt_tokens` when `input_tokens` is present (e.g. on
    // `message_start` or buffered responses), so a `message_delta` carrying
    // only partial cache/output fields never clobbers `message_start`'s total.
    let prompt_tokens = input.map(|i| {
        i.saturating_add(cache_read.unwrap_or(0))
            .saturating_add(cache_creation.unwrap_or(0))
    });
    let usage = Usage {
        prompt_tokens,
        completion_tokens: u.get("output_tokens").and_then(Value::as_u64),
        reasoning_tokens: None,
        cached_tokens: cache_read,
        cache_creation_tokens: cache_creation,
        timings: None,
    };
    (!usage.is_empty()).then_some(usage)
}

fn check_stop(reason: Option<&str>) -> std::result::Result<(), Failure> {
    match reason {
        Some("end_turn" | "stop_sequence" | "tool_use") => Ok(()),
        Some("max_tokens") => Err(Failure::finish(OutputLimit.into())),
        // Not an output limit: raising the output budget cannot help, and
        // asking for more would only shrink the room left for the prompt.
        Some("model_context_window_exceeded") => Err(Failure::permanent(
            "The prompt filled the model's context window. Run /compact, or lower `context_tokens` in the profile",
        )),
        Some("refusal") => Err(Failure::permanent("Claude declined to respond (refusal)")),
        Some(other) => Err(Failure::permanent(format!(
            "Unsupported stop reason: {other}"
        ))),
        None => Err(Failure::transient("Response ended without a stop reason")),
    }
}

/// Ordered content-block marker recorded while decoding an assistant reply so
/// interleaved thinking replays in its exact original block order.
#[derive(Debug, Clone)]
enum OrderedBlock {
    Thinking,
    Text(String),
    ToolUse,
}

/// The thinking blocks of a reply, as the API needs them back: a thinking
/// block with its signature, or a redacted one with its data. A block
/// without either cannot be replayed and is not kept. Interleaved thinking
/// blocks are preserved together with their exact block ordering (`sequence`).
fn replayable(
    blocks: BTreeMap<u64, Value>,
    ordered: &BTreeMap<u64, OrderedBlock>,
    interleaved: bool,
) -> Option<ProviderState> {
    let mut valid_blocks = Vec::with_capacity(blocks.len());
    let mut thinking_pos = std::collections::HashMap::with_capacity(blocks.len());
    for (index, block) in blocks {
        let keep = match block["type"].as_str() {
            Some("thinking") => block["signature"].as_str().is_some_and(|s| !s.is_empty()),
            Some("redacted_thinking") => block["data"].as_str().is_some_and(|s| !s.is_empty()),
            _ => false,
        };
        if keep {
            thinking_pos.insert(index, valid_blocks.len());
            valid_blocks.push(block);
        }
    }
    if valid_blocks.is_empty() {
        return None;
    }
    let data = if interleaved {
        let mut sequence = Vec::with_capacity(ordered.len());
        let mut call_idx = 0usize;
        for (&index, entry) in ordered {
            match entry {
                OrderedBlock::Thinking => {
                    if let Some(&idx) = thinking_pos.get(&index) {
                        sequence.push(json!({"type": "thinking", "idx": idx}));
                    }
                }
                OrderedBlock::Text(text) => {
                    if !text.trim().is_empty() {
                        sequence.push(json!({"type": "text", "text": text}));
                    }
                }
                OrderedBlock::ToolUse => {
                    sequence.push(json!({"type": "tool_use", "idx": call_idx}));
                    call_idx += 1;
                }
            }
        }
        // Anthropic requires thinking-enabled assistant turns to begin with a
        // signed thinking/redacted_thinking block; if an unsigned leading
        // block was dropped leaving text/tool_use first, do not store an
        // unreplayable sequence.
        if sequence.first().and_then(|item| item["type"].as_str()) != Some("thinking") {
            return None;
        }
        json!({"blocks": valid_blocks, "sequence": sequence})
    } else {
        json!({"blocks": valid_blocks})
    };
    Some(ProviderState {
        api: Api::Anthropic,
        model: None,
        endpoint: None,
        data,
    })
}

struct CompletedBlocks {
    calls: BTreeMap<u64, ToolCall>,
    blocks: BTreeMap<u64, Value>,
    ordered: BTreeMap<u64, OrderedBlock>,
    interleaved: bool,
}

fn finish(
    mut message: Message,
    parts: CompletedBlocks,
    reason: Option<&str>,
    usage: Option<Usage>,
    emit: &mut dyn FnMut(Event),
) -> std::result::Result<Reply, Failure> {
    // Reported even when the reply is then rejected: the agent sizes the retry
    // of a response cut off at the output limit from this prompt size.
    if let Some(u) = &usage {
        emit(Event::Usage(u.clone()));
    }
    check_stop(reason)?;
    let mut tool_calls: Vec<ToolCall> = parts.calls.into_values().collect();
    normalize_tool_calls(&mut tool_calls);
    message.tool_calls = tool_calls;
    let thinking = message
        .reasoning
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || !parts.blocks.is_empty();
    validate(&message, thinking).map_err(Failure::validation)?;
    message.provider_state = replayable(parts.blocks, &parts.ordered, parts.interleaved);
    Ok(Reply { message, usage })
}

fn new_call(block: &Value) -> ToolCall {
    ToolCall {
        id: block["id"].as_str().unwrap_or_default().into(),
        kind: "function".into(),
        function: Function {
            name: block["name"].as_str().unwrap_or_default().into(),
            arguments: String::new(),
        },
    }
}

/// Parse a non-streaming Messages response.
pub(super) fn parse(
    value: &Value,
    emit: &mut dyn FnMut(Event),
) -> std::result::Result<Reply, Failure> {
    check_error_field("Claude", value)?;
    if value.get("type").and_then(Value::as_str) == Some("error") {
        return Err(in_stream_error("Claude", value));
    }
    let mut message = Message::text(Role::Assistant, "");
    let mut calls = BTreeMap::new();
    let mut blocks = BTreeMap::new();
    let mut ordered = BTreeMap::new();
    let (mut content_seen, mut interleaved) = (false, false);
    for (index, block) in value["content"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let idx = index as u64;
        match block["type"].as_str() {
            Some("text") => {
                content_seen = true;
                let text = block["text"].as_str().unwrap_or_default();
                message
                    .content
                    .get_or_insert_with(String::new)
                    .push_str(text);
                ordered.insert(idx, OrderedBlock::Text(text.to_owned()));
            }
            Some("thinking") => {
                interleaved |= content_seen;
                let text = block["thinking"].as_str().unwrap_or_default();
                message
                    .reasoning
                    .get_or_insert_with(String::new)
                    .push_str(text);
                blocks.insert(
                    idx,
                    json!({
                        "type": "thinking",
                        "thinking": text,
                        "signature": block["signature"],
                    }),
                );
                ordered.insert(idx, OrderedBlock::Thinking);
            }
            Some("redacted_thinking") => {
                interleaved |= content_seen;
                blocks.insert(idx, block.clone());
                ordered.insert(idx, OrderedBlock::Thinking);
            }
            Some("tool_use") => {
                content_seen = true;
                if calls.len() >= MAX_TOOL_CALLS {
                    return Err(Failure::permanent("Too many tool calls"));
                }
                let mut call = new_call(block);
                call.function.arguments = block["input"].to_string();
                calls.insert(idx, call);
                ordered.insert(idx, OrderedBlock::ToolUse);
            }
            _ => {}
        }
    }
    let usage = parse_usage(&value["usage"]);
    let reply = finish(
        message,
        CompletedBlocks {
            calls,
            blocks,
            ordered,
            interleaved,
        },
        value["stop_reason"].as_str(),
        usage,
        emit,
    )?;
    if let Some(text) = reply.message.reasoning.as_deref().filter(|t| !t.is_empty()) {
        emit(Event::Reasoning(text.to_owned()));
    }
    if let Some(text) = reply.message.content.as_deref().filter(|t| !t.is_empty()) {
        emit(Event::Delta(text.to_owned()));
    }
    Ok(reply)
}

struct StreamState {
    message: Message,
    calls: BTreeMap<u64, ToolCall>,
    /// The thinking blocks, by content index, for the turn's provider state.
    blocks: BTreeMap<u64, Value>,
    /// All content blocks, by content index, so interleaved thinking keeps order.
    ordered: BTreeMap<u64, OrderedBlock>,
    /// Text or a call has started, so thinking after it is interleaved.
    content_seen: bool,
    interleaved: bool,
    stop: Option<String>,
    thinking: bool,
    preparing_tools: bool,
    usage: Usage,
}

impl StreamState {
    fn new() -> Self {
        Self {
            message: Message::text(Role::Assistant, ""),
            calls: BTreeMap::new(),
            blocks: BTreeMap::new(),
            ordered: BTreeMap::new(),
            content_seen: false,
            interleaved: false,
            stop: None,
            thinking: false,
            preparing_tools: false,
            usage: Usage::default(),
        }
    }

    fn process_event(
        &mut self,
        event: &str,
        emit: &mut dyn FnMut(Event),
    ) -> std::result::Result<Progress, Failure> {
        let value: Value = serde_json::from_str(event)
            .map_err(|e| Failure::permanent(format!("Invalid SSE JSON: {e}")))?;
        match value["type"].as_str() {
            Some("error") => {
                let error = value
                    .get("error")
                    .filter(|error| !error.is_null())
                    .unwrap_or(&value);
                return Err(in_stream_error("Claude", error));
            }
            Some("message_start") => {
                if let Some(u) = parse_usage(&value["message"]["usage"]) {
                    self.usage.merge(u);
                }
            }
            Some("content_block_start") => {
                let index = value["index"].as_u64().unwrap_or_default();
                let block = &value["content_block"];
                match block["type"].as_str() {
                    Some("text") => {
                        self.content_seen = true;
                        let initial = block["text"].as_str().unwrap_or_default().to_owned();
                        self.ordered.insert(index, OrderedBlock::Text(initial));
                    }
                    Some("tool_use") => {
                        self.content_seen = true;
                        if !self.calls.contains_key(&index) && self.calls.len() >= MAX_TOOL_CALLS {
                            return Err(Failure::permanent("Too many tool calls"));
                        }
                        if !self.preparing_tools {
                            self.preparing_tools = true;
                            emit(Event::Activity(Activity::PreparingTools));
                        }
                        self.calls.insert(index, new_call(block));
                        self.ordered.insert(index, OrderedBlock::ToolUse);
                    }
                    Some(kind @ ("thinking" | "redacted_thinking")) => {
                        self.interleaved |= self.content_seen;
                        if kind == "redacted_thinking" {
                            self.blocks.insert(index, block.clone());
                        } else {
                            self.blocks.insert(
                                index,
                                json!({"type": "thinking", "thinking": "", "signature": ""}),
                            );
                        }
                        self.ordered.insert(index, OrderedBlock::Thinking);
                        if !self.thinking {
                            self.thinking = true;
                            emit(Event::Activity(Activity::Thinking));
                        }
                    }
                    _ => {}
                }
            }
            Some("content_block_delta") => {
                let index = value["index"].as_u64().unwrap_or_default();
                let delta = &value["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(text) = delta["text"].as_str().filter(|s| !s.is_empty()) {
                            self.message
                                .content
                                .get_or_insert_with(String::new)
                                .push_str(text);
                            if let Some(OrderedBlock::Text(existing)) = self.ordered.get_mut(&index)
                            {
                                existing.push_str(text);
                            } else {
                                self.ordered
                                    .insert(index, OrderedBlock::Text(text.to_owned()));
                            }
                            emit(Event::Delta(text.into()));
                        }
                    }
                    Some("signature_delta") => {
                        if let Some(block) = self.blocks.get_mut(&index)
                            && let Value::String(signature) = &mut block["signature"]
                            && let Some(part) = delta["signature"].as_str()
                        {
                            signature.push_str(part);
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(block) = self.blocks.get_mut(&index)
                            && let Value::String(thinking) = &mut block["thinking"]
                        {
                            thinking.push_str(delta["thinking"].as_str().unwrap_or_default());
                        }
                        if let Some(text) = delta["thinking"].as_str() {
                            self.message
                                .reasoning
                                .get_or_insert_with(String::new)
                                .push_str(text);
                            emit(Event::Reasoning(text.into()));
                        }
                    }
                    Some("input_json_delta") => {
                        if let (Some(call), Some(part)) =
                            (self.calls.get_mut(&index), delta["partial_json"].as_str())
                        {
                            call.function.arguments.push_str(part);
                        }
                        emit_tool_progress(&self.calls, emit);
                    }
                    _ => {}
                }
            }
            Some("message_delta") => {
                if let Some(reason) = value["delta"]["stop_reason"].as_str() {
                    self.stop = Some(reason.into());
                }
                if let Some(u) = parse_usage(&value["usage"]) {
                    self.usage.merge(u);
                }
            }
            Some("message_stop") => return Ok(Progress::Terminal),
            _ => {
                check_error_field("Claude", &value)?;
            }
        }
        Ok(if self.stop.is_some() {
            Progress::Finished
        } else {
            Progress::Streaming
        })
    }
}

/// Consume a streaming Messages response.
pub(super) async fn stream(
    response: reqwest::Response,
    emit: &mut dyn FnMut(Event),
) -> std::result::Result<Reply, Failure> {
    let mut state = StreamState::new();
    let progress = read_events(response, |event| state.process_event(event, emit)).await?;
    let usage = (!state.usage.is_empty()).then_some(state.usage);
    // A cut inside `message_stop` (or its usage) loses nothing but the usage.
    if progress >= Progress::Finished {
        finish(
            state.message,
            CompletedBlocks {
                calls: state.calls,
                blocks: state.blocks,
                ordered: state.ordered,
                interleaved: state.interleaved,
            },
            state.stop.as_deref(),
            usage,
            emit,
        )
    } else {
        Err(Failure::transient(
            "Connection ended before the generation completed",
        ))
    }
}

/// How Anthropic carries thinking and which sampling fields it takes: no
/// `min_p` or penalties exist on this wire, and thinking rejects the rest.
pub(super) const DESCRIPTOR: Descriptor = Descriptor {
    extra_body_replaces: Some("thinking"),
    unsupported_sampling: &["min_p", "presence_penalty", "frequency_penalty"],
    rejected_sampling: |model, reasoning_on| {
        if reasoning_on || sampling_removed(model) {
            &["temperature", "top_p", "top_k"]
        } else {
            &[]
        }
    },
    rejection_why: |model| {
        if sampling_removed(model) {
            format!("{model} rejects them at any value")
        } else {
            "extended thinking rejects them".to_owned()
        }
    },
    reasoning_on: |model, effort, max_output_tokens, extra_body| {
        if extra_body.contains_key("thinking") {
            effort::extra_body_thinks(extra_body)
        } else {
            let sent =
                effort.and_then(|e| effort::claude_request(model, e, max_output_tokens).thinking);
            effort::claude_thinks(model, sent.as_ref())
        }
    },
    effort_note: |model, level, extra_body| {
        if level == ReasoningEffort::None
            && matches!(
                effort::claude_mode(model),
                effort::ClaudeMode::Adaptive {
                    off_unless_sent: false,
                    ..
                }
            )
        {
            return Some(format!(
                "reasoning_effort none cannot turn thinking off on {model}: thinking stays on, and low is the lowest level"
            ));
        }
        let mode = effort::claude_mode(model);
        (!extra_body.contains_key("thinking")
            && matches!(mode, effort::ClaudeMode::Off | effort::ClaudeMode::Unknown))
        .then(|| {
            effort::ignored(
                level,
                match mode {
                    effort::ClaudeMode::Off => "this model has no extended thinking",
                    _ => "the model id is not one Buildog can tell has extended thinking; set extra_body.thinking for a thinking block of your own",
                },
            )
        })
    },
    describe: describe_effort,
    budget: |model, budget, max_output_tokens, extra_body| {
        if extra_body.contains_key("thinking") {
            return Err("extra_body.thinking is sent instead".into());
        }
        match effort::claude_budget(model, budget, max_output_tokens) {
            Some(thinking) => Ok(format!("budget_tokens={}", thinking["budget_tokens"])),
            None => Err(match effort::claude_mode(model) {
                effort::ClaudeMode::Budget { .. } => format!(
                    "max_tokens ({max_output_tokens}) leaves no room for the 1024-token minimum"
                ),
                effort::ClaudeMode::Adaptive { .. } => {
                    "this model takes an effort, not a token budget".into()
                }
                effort::ClaudeMode::Off => "this model has no extended thinking".into(),
                effort::ClaudeMode::Unknown => {
                    "the model id is not one Buildog can tell has extended thinking".into()
                }
            }),
        }
    },
};

/// `temperature`, `top_p` and `top_k` are a 400 at any value on this model.
fn sampling_removed(model: &str) -> bool {
    matches!(
        effort::claude_mode(model),
        effort::ClaudeMode::Adaptive {
            sampling_removed: true,
            ..
        }
    )
}

fn describe_effort(model: &str, effort: ReasoningEffort, max_output_tokens: usize) -> String {
    if matches!(
        effort::claude_mode(model),
        effort::ClaudeMode::Adaptive { .. }
    ) {
        let request = effort::claude_request(model, effort, max_output_tokens);
        return match (request.effort, request.thinking.is_some()) {
            (Some(level), sent) => format!(
                "sends output_config.effort=\"{level}\"{}{}",
                if sent { " with adaptive thinking" } else { " (adaptive thinking is already on)" },
                effort::clamped(effort, level)
            ),
            (None, _) if effort == ReasoningEffort::None && matches!(effort::claude_mode(model), effort::ClaudeMode::Adaptive { off_unless_sent: true, .. }) => {
                "sends no thinking block and no effort: thinking off".into()
            }
            (None, _) => "thinking stays on at the model's default effort: it cannot be turned off, and low is the lowest level".into(),
        };
    }
    match effort::anthropic_budget(model, effort, max_output_tokens) {
        None if effort == ReasoningEffort::None => {
            "sends no thinking block: extended thinking off".into()
        }
        None => match effort::claude_mode(model) {
            effort::ClaudeMode::Off => format!("no effect: {model} has no extended thinking"),
            effort::ClaudeMode::Unknown => format!(
                "no effect: Buildog cannot tell from the id {model} that it has extended thinking (extra_body.thinking sets a block of your own)"
            ),
            effort::ClaudeMode::Budget { .. } => format!(
                "sends no thinking block: max_tokens ({max_output_tokens}) leaves no room for the 1024-token minimum"
            ),
            effort::ClaudeMode::Adaptive { .. } => unreachable!("handled above"),
        },
        Some(budget) => format!(
            "extended thinking with budget_tokens={budget}, kept 1024 below max_tokens ({max_output_tokens}); \
             the signed thinking blocks are kept with the history, so it also runs inside tool loops \
             (a loop whose first step has no stored blocks, from another model or server or from older history, runs without thinking until the next answer)"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::{Api, Secret};
    use reqwest::header::AUTHORIZATION;

    fn call(id: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: "read".into(),
                arguments: args.into(),
            },
        }
    }

    #[test]
    fn every_runtime_authored_text_block_is_ephemeral() {
        for text in [
            "[Buildog runtime context, not a user request] notes",
            "[Buildog runtime continuation, not a new user request] go on",
            // The subagent's conclusion request has a comma after "runtime".
            "[Buildog runtime, not a new request] Stop investigating",
            "<system>\nlate note",
        ] {
            assert!(is_ephemeral_runtime_block(&text_block(text)), "{text}");
        }
        assert!(!is_ephemeral_runtime_block(&text_block("run the builder")));
    }

    #[test]
    fn maps_history_tools_and_rolling_history_cache_breakpoint() {
        let profile = Profile {
            model: "claude-sonnet-4-5".into(),
            ..Default::default()
        };
        let runtime = SessionRuntimeConfig::from(&profile);
        let mut assistant = Message::text(Role::Assistant, "");
        assistant.tool_calls = vec![call("call:1", r#"{"path":"a"}"#), call("call_2", "")];
        let messages = vec![
            Message::text(Role::System, "policy"),
            Message::text(Role::User, "hi"),
            assistant,
            Message::tool("call:1", "one".into()),
            Message::tool("call_2", "two".into()),
            Message::text(
                Role::User,
                "[Buildog runtime context, not a user request] dynamic notes",
            ),
            Message::text(Role::System, "late note"),
        ];
        let tools = vec![
            json!({"type":"function","function":{"name":"read","description":"d","parameters":{"type":"object"}}}),
        ];
        let body = encode(&runtime, &messages, &tools, &options())
            .unwrap()
            .body;
        assert_eq!(body["system"][0]["text"], "policy");
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        let wire = body["messages"].as_array().unwrap();
        assert_eq!(wire.len(), 3);
        assert_eq!(wire[1]["content"][0]["id"], "call_1");
        assert_eq!(wire[1]["content"][1]["input"], json!({}));
        let results = wire[2]["content"].as_array().unwrap();
        assert_eq!(results[0]["tool_use_id"], "call_1");
        assert_eq!(results[1]["tool_use_id"], "call_2");
        // Rolling breakpoint lands on the last stable block (tool_result call_2),
        // NOT on the trailing ephemeral runtime context or late <system> note!
        assert_eq!(results[1]["cache_control"], json!({"type": "ephemeral"}));
        assert!(results[2].get("cache_control").is_none());
        assert!(results[3].get("cache_control").is_none());
        assert_eq!(body["tools"][0]["input_schema"], json!({"type":"object"}));
        assert_eq!(
            body["tools"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn thinking_is_dropped_only_while_the_last_assistant_message_made_a_tool_call() {
        let mut profile = Profile::default();
        profile.extra_body.insert(
            "thinking".into(),
            json!({"type": "enabled", "budget_tokens": 1024}),
        );
        let runtime = SessionRuntimeConfig::from(&profile);
        let mut with_call = Message::text(Role::Assistant, "");
        with_call.tool_calls = vec![call("call_1", "{}")];
        let mut history = vec![Message::text(Role::User, "hi")];
        let thinking = |messages: &[Message]| {
            encode(&runtime, messages, &[], &options())
                .unwrap()
                .body
                .get("thinking")
                .cloned()
        };
        // First request of a turn: no assistant message yet.
        assert_eq!(thinking(&history).unwrap()["budget_tokens"], 1024);
        // Mid-loop: the last assistant message made a tool call.
        history.push(with_call.clone());
        history.push(Message::tool("call_1", "out".into()));
        assert!(thinking(&history).is_none());
        history.push(with_call);
        history.push(Message::tool("call_1", "out".into()));
        assert!(thinking(&history).is_none());
        // The loop ends with a final answer, and a new user turn follows.
        history.push(Message::text(Role::Assistant, "done"));
        history.push(Message::text(Role::User, "again"));
        assert_eq!(thinking(&history).unwrap()["budget_tokens"], 1024);
    }

    #[test]
    fn tool_choice_none_keeps_the_definitions_and_declines_their_use() {
        let tools = vec![
            json!({"type":"function","function":{"name":"read","description":"d","parameters":{"type":"object"}}}),
        ];
        let messages = [Message::text(Role::User, "hi")];
        let mut runtime = SessionRuntimeConfig::from(&Profile::default());
        let auto = encode(&runtime, &messages, &tools, &options())
            .unwrap()
            .body;
        assert!(auto.get("tool_choice").is_none());
        runtime.tool_choice = ToolChoice::None;
        let none = encode(&runtime, &messages, &tools, &options())
            .unwrap()
            .body;
        assert_eq!(none["tool_choice"], json!({"type": "none"}));
        assert_eq!(none["tools"], auto["tools"], "the cached prefix is kept");
        let bare = encode(&runtime, &messages, &[], &options()).unwrap().body;
        assert!(bare.get("tool_choice").is_none());
    }

    fn options() -> Options {
        Options {
            max_output_tokens: 100,
            json_mode: false,
            suppress_thinking: false,
            llama_cpp: false,
        }
    }

    #[test]
    fn auth_sends_an_api_key_and_refuses_a_subscription_token() {
        let mut headers = HeaderMap::new();
        let profile = Profile {
            api_key: Some(Secret::Literal("sk-ant-api03-test".into())),
            ..Default::default()
        };
        authorize(&profile, &mut headers).unwrap();
        assert_eq!(headers["x-api-key"], "sk-ant-api03-test");
        assert_eq!(headers["anthropic-version"], VERSION);
        assert!(!headers.contains_key(AUTHORIZATION));

        let mut headers = HeaderMap::new();
        let profile = Profile {
            api_key: Some(Secret::Literal("sk-ant-oat01-test".into())),
            ..Default::default()
        };
        let error = authorize(&profile, &mut headers).unwrap_err().to_string();
        assert!(error.contains("Claude Code and Claude.ai"), "{error}");
        assert!(!error.contains("sk-ant-oat01-test"), "{error}");
        assert!(!headers.contains_key(AUTHORIZATION));
        assert!(!headers.contains_key("x-api-key"));
    }

    #[test]
    fn parses_tool_use_usage_and_limits() {
        let value = json!({
            "stop_reason":"tool_use",
            "usage":{"input_tokens":100,"cache_read_input_tokens":800,"cache_creation_input_tokens":50,"output_tokens":25},
            "content":[
                {"type":"text","text":"ok"},
                {"type":"tool_use","id":"toolu_1","name":"read","input":{"path":"a"}}
            ]
        });
        let reply = parse(&value, &mut |_| {}).unwrap();
        assert_eq!(reply.message.content.as_deref(), Some("ok"));
        assert_eq!(
            reply.message.tool_calls[0].function.arguments,
            r#"{"path":"a"}"#
        );
        let usage = reply.usage.expect("usage parsed");
        assert_eq!(usage.prompt_tokens, Some(950));
        assert_eq!(usage.cached_tokens, Some(800));
        assert_eq!(usage.cache_creation_tokens, Some(50));
        assert_eq!(usage.completion_tokens, Some(25));

        let limit = json!({"stop_reason":"max_tokens","content":[{"type":"text","text":"x"}]});
        assert!(parse(&limit, &mut |_| {}).unwrap_err().output_limit);
    }

    #[test]
    fn a_full_context_window_is_a_permanent_failure_that_never_raises_the_output_budget() {
        let value = json!({"stop_reason":"model_context_window_exceeded",
            "content":[{"type":"text","text":"x"}]});
        let failure = parse(&value, &mut |_| {}).unwrap_err();
        assert!(!failure.output_limit);
        assert!(!failure.retry);
        assert!(failure.reason.contains("/compact"), "{}", failure.reason);
        assert!(
            failure.reason.contains("context_tokens"),
            "{}",
            failure.reason
        );
    }

    #[test]
    fn usage_counts_cached_prompt_tokens_even_when_the_reply_is_cut_off() {
        let value = json!({"stop_reason":"max_tokens","content":[{"type":"text","text":"x"}],
            "usage":{"input_tokens":12,"cache_creation_input_tokens":300,
                "cache_read_input_tokens":40000,"output_tokens":9}});
        let mut usage = vec![];
        let result = parse(&value, &mut |event| {
            if let Event::Usage(u) = event {
                usage.push(u.effective_prompt_tokens());
            }
        });
        assert!(result.unwrap_err().output_limit);
        assert_eq!(usage, [Some(40_312)]);
    }

    fn thinking_options(max_output_tokens: usize) -> Options {
        Options {
            max_output_tokens,
            json_mode: false,
            suppress_thinking: false,
            llama_cpp: false,
        }
    }

    fn sampled(effort: Option<builder_config::ReasoningEffort>) -> SessionRuntimeConfig {
        let mut profile = Profile {
            model: "claude-sonnet-4-5".into(),
            ..Profile::default()
        };
        profile.completion.temperature = Some(0.6);
        profile.completion.top_p = Some(0.9);
        profile.completion.top_k = Some(40);
        profile.reasoning_effort = effort;
        SessionRuntimeConfig::from(&profile)
    }

    fn encode_user(runtime: &SessionRuntimeConfig, max: usize) -> Value {
        encode(
            runtime,
            &[Message::text(Role::User, "hi")],
            &[],
            &thinking_options(max),
        )
        .unwrap()
        .body
    }

    /// The (thinking, output_config, sampling sent) of a request on `model` at
    /// `effort`, with `max_tokens` 16384 and temperature, top_p and top_k set.
    /// The rows of the table in `effort::claude_mode`, from Anthropic's
    /// "Steering thinking" and "Effort" pages
    /// (`platform.claude.com/docs/en/build-with-claude/{thinking-steering-and-cost,effort}`).
    fn table_row(model: &str, effort: builder_config::ReasoningEffort) -> (Value, Value, bool) {
        let mut runtime = sampled(Some(effort));
        runtime.model = model.into();
        let body = encode_user(&runtime, 16_384);
        let sampling = ["temperature", "top_p", "top_k"]
            .iter()
            .all(|key| body.get(key).is_some());
        let none = |key: &str| body.get(key).cloned().unwrap_or(Value::Null);
        (none("thinking"), none("output_config"), sampling)
    }

    #[test]
    fn row_up_to_3_5_sends_no_thinking_and_no_effort() {
        use builder_config::ReasoningEffort::High;
        assert_eq!(
            table_row("claude-3-5-sonnet-latest", High),
            (Value::Null, Value::Null, true)
        );
    }

    #[test]
    fn row_3_7_to_sonnet_4_5_sends_a_budget_and_no_effort() {
        use builder_config::ReasoningEffort::Medium;
        for model in [
            "claude-3-7-sonnet-latest",
            "claude-sonnet-4",
            "claude-opus-4-1",
            "claude-sonnet-4-5",
            "claude-haiku-4-5",
        ] {
            assert_eq!(
                table_row(model, Medium),
                (
                    json!({"type": "enabled", "budget_tokens": 10_240}),
                    Value::Null,
                    false
                ),
                "{model}"
            );
        }
    }

    #[test]
    fn row_opus_4_5_sends_a_budget_and_clamps_effort_to_high() {
        use builder_config::ReasoningEffort::{Max, Medium};
        let budget = json!({"type": "enabled", "budget_tokens": 10_240});
        assert_eq!(
            table_row("claude-opus-4-5", Medium),
            (budget, json!({"effort": "medium"}), false)
        );
        let (_, output_config, _) = table_row("claude-opus-4-5", Max);
        assert_eq!(output_config, json!({"effort": "high"}));
    }

    #[test]
    fn row_4_6_sends_adaptive_thinking_and_effort_up_to_max() {
        use builder_config::ReasoningEffort::{Low, Max, None as Off, Xhigh};
        let adaptive = json!({"type": "adaptive"});
        for model in ["claude-opus-4-6", "claude-sonnet-4-6"] {
            assert_eq!(
                table_row(model, Max),
                (adaptive.clone(), json!({"effort": "max"}), false),
                "{model}"
            );
            assert_eq!(table_row(model, Low).1, json!({"effort": "low"}));
            // No xhigh on 4.6: the nearest level above.
            assert_eq!(table_row(model, Xhigh).1, json!({"effort": "max"}));
            // Off by default here: nothing sent for no thinking.
            assert_eq!(table_row(model, Off), (Value::Null, Value::Null, true));
        }
    }

    #[test]
    fn row_4_7_and_4_8_send_adaptive_thinking_effort_to_xhigh_and_no_sampling() {
        use builder_config::ReasoningEffort::{Max, Medium, None as Off, Xhigh};
        for model in ["claude-opus-4-7", "claude-opus-4-8"] {
            assert_eq!(
                table_row(model, Xhigh),
                (
                    json!({"type": "adaptive"}),
                    json!({"effort": "xhigh"}),
                    false
                ),
                "{model}"
            );
            assert_eq!(table_row(model, Max).1, json!({"effort": "max"}));
            assert_eq!(table_row(model, Medium).1, json!({"effort": "medium"}));
            // Thinking off is the default, but sampling is removed regardless.
            assert_eq!(table_row(model, Off), (Value::Null, Value::Null, false));
        }
    }

    #[test]
    fn row_5_and_later_omit_thinking_send_effort_and_no_sampling() {
        use builder_config::ReasoningEffort::{High, Low, Max, None as Off, Xhigh};
        for model in [
            "claude-opus-5",
            "claude-sonnet-5",
            "claude-haiku-5-5",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-fable-5-1",
        ] {
            assert_eq!(
                table_row(model, Xhigh),
                (Value::Null, json!({"effort": "xhigh"}), false),
                "{model}"
            );
            assert_eq!(table_row(model, Max).1, json!({"effort": "max"}));
            assert_eq!(table_row(model, Low).1, json!({"effort": "low"}));
            assert_eq!(table_row(model, High).1, json!({"effort": "high"}));
            // Thinking cannot be turned off: nothing extra is sent.
            assert_eq!(table_row(model, Off), (Value::Null, Value::Null, false));
        }
    }

    #[test]
    fn an_unparseable_claude_id_sends_no_thinking_and_no_effort() {
        use builder_config::ReasoningEffort::High;
        assert_eq!(
            table_row("my-claude-deployment", High),
            (Value::Null, Value::Null, true)
        );
    }

    #[test]
    fn an_effort_becomes_a_budget_below_max_tokens_which_is_never_raised() {
        use builder_config::ReasoningEffort::{High, Low, Medium};
        let body = encode_user(&sampled(Some(Medium)), 16_384);
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 10_240})
        );
        assert_eq!(body["max_tokens"], 16_384);
        let clamped = encode_user(&sampled(Some(High)), 8192);
        assert_eq!(clamped["thinking"]["budget_tokens"], 7168);
        assert_eq!(clamped["max_tokens"], 8192);
        // A small allowance stays as granted, and with no room there is no thinking.
        let small = encode_user(&sampled(Some(Low)), 1500);
        assert!(small.get("thinking").is_none());
        assert_eq!(small["max_tokens"], 1500);
    }

    #[test]
    fn thinking_replaces_every_sampling_parameter_judged_on_the_final_body() {
        use builder_config::ReasoningEffort::{Medium, None as Off};
        let on = encode_user(&sampled(Some(Medium)), 16_384);
        for key in ["temperature", "top_p", "top_k"] {
            assert!(on.get(key).is_none(), "{key} with thinking on");
        }
        // Level off, or no room for thinking: the user's sampling goes through.
        for body in [
            encode_user(&sampled(Some(Off)), 16_384),
            encode_user(&sampled(Some(Medium)), 1500),
            encode_user(&sampled(None), 16_384),
        ] {
            assert_eq!(
                (
                    body["temperature"].clone(),
                    body["top_p"].clone(),
                    body["top_k"].clone()
                ),
                (json!(0.6), json!(0.9), json!(40))
            );
        }
        // The user's own thinking block counts as on.
        let mut own = sampled(None);
        own.extra_body.insert(
            "thinking".into(),
            json!({"type": "enabled", "budget_tokens": 2048}),
        );
        assert!(encode_user(&own, 16_384).get("top_k").is_none());
    }

    #[test]
    fn thinking_dropped_for_the_tool_history_keeps_sampling() {
        use builder_config::ReasoningEffort::Medium;
        let runtime = sampled(Some(Medium));
        let assistant = Message {
            tool_calls: vec![call("c1", "{}")],
            ..Message::text(Role::Assistant, "")
        };
        let messages = [
            Message::text(Role::User, "go"),
            assistant,
            Message::tool("c1", "r".into()),
        ];
        let body = encode(&runtime, &messages, &[], &thinking_options(16_384))
            .unwrap()
            .body;
        assert!(body.get("thinking").is_none());
        assert_eq!(body["top_k"], 40);
        assert_eq!(body["max_tokens"], 16_384);
    }

    fn thinking_reply() -> Value {
        json!({"stop_reason": "tool_use", "content": [
            {"type": "thinking", "thinking": "plan", "signature": "SIG-1"},
            {"type": "redacted_thinking", "data": "REDACTED-1"},
            {"type": "text", "text": "Reading."},
            {"type": "tool_use", "id": "c1", "name": "read_file", "input": {"path": "a"}}
        ]})
    }

    /// The reply as the endpoint stamps it with the model that answered.
    fn thinking_turn(model: &str) -> Message {
        let mut message = parse(&thinking_reply(), &mut |_| {}).unwrap().message;
        let runtime = SessionRuntimeConfig {
            model: model.into(),
            ..SessionRuntimeConfig::from_profile(&Profile::default())
        };
        crate::protocol::stamp_state(&mut message, &runtime);
        message
    }

    #[test]
    fn signed_thinking_blocks_are_stored_in_order_with_the_turn() {
        let message = parse(&thinking_reply(), &mut |_| {}).unwrap().message;
        let state = message.provider_state.unwrap();
        assert_eq!(state.api, Api::Anthropic);
        assert_eq!(
            state.data["blocks"],
            json!([
                {"type": "thinking", "thinking": "plan", "signature": "SIG-1"},
                {"type": "redacted_thinking", "data": "REDACTED-1"},
            ])
        );
        // Thinking without a signature cannot be replayed, so nothing is kept.
        let unsigned = json!({"stop_reason": "end_turn", "content": [
            {"type": "thinking", "thinking": "plan"},
            {"type": "text", "text": "Done."}
        ]});
        assert!(
            parse(&unsigned, &mut |_| {})
                .unwrap()
                .message
                .provider_state
                .is_none()
        );
    }

    #[test]
    fn a_streamed_signature_and_thinking_text_are_stored_whole() {
        let mut state = StreamState::new();
        for event in [
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "pl"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "an"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "SIG-"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "9"}}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Done."}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
        ] {
            state
                .process_event(&event.to_string(), &mut |_| {})
                .unwrap();
        }
        let reply = finish(
            state.message,
            CompletedBlocks {
                calls: state.calls,
                blocks: state.blocks,
                ordered: state.ordered,
                interleaved: state.interleaved,
            },
            state.stop.as_deref(),
            None,
            &mut |_| {},
        );
        let message = reply.unwrap().message;
        assert_eq!(message.reasoning.as_deref(), Some("plan"));
        assert_eq!(
            message.provider_state.unwrap().data["blocks"],
            json!([{"type": "thinking", "thinking": "plan", "signature": "SIG-9"}])
        );
    }

    fn tool_loop(model: &str) -> [Message; 3] {
        let turn = thinking_turn(model);
        [
            Message::text(Role::User, "go"),
            turn,
            Message::tool("c1", "contents".into()),
        ]
    }

    #[test]
    fn thinking_survives_a_tool_loop_by_replaying_the_signed_blocks_first() {
        use builder_config::ReasoningEffort::Medium;
        let runtime = SessionRuntimeConfig {
            model: "claude-sonnet-4-5".into(),
            ..sampled(Some(Medium))
        };
        let body = encode(
            &runtime,
            &tool_loop("claude-sonnet-4-5"),
            &[],
            &thinking_options(16_384),
        )
        .unwrap()
        .body;
        assert_eq!(body["thinking"]["budget_tokens"], 10_240);
        let blocks = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["signature"], "SIG-1");
        assert_eq!(blocks[1]["type"], "redacted_thinking");
        assert_eq!(blocks[2]["type"], "text");
        assert_eq!(blocks[3]["type"], "tool_use");
        // Thinking is on, so sampling is not sent.
        assert!(body.get("top_k").is_none() && body.get("temperature").is_none());
    }

    #[test]
    fn signatures_are_not_replayed_after_a_model_change_and_thinking_waits_for_the_next_answer() {
        use builder_config::ReasoningEffort::Medium;
        let runtime = SessionRuntimeConfig {
            model: "claude-opus-4-1".into(),
            ..sampled(Some(Medium))
        };
        // The loop began on another model: its blocks are not valid here and a
        // thinking request without them would be refused, so thinking is off.
        let body = encode(
            &runtime,
            &tool_loop("claude-sonnet-4-5"),
            &[],
            &thinking_options(16_384),
        )
        .unwrap()
        .body;
        assert!(body.get("thinking").is_none());
        assert!(!body.to_string().contains("SIG-1"));
        assert_eq!(body["top_k"], 40);
        // History from before the model was recorded is treated the same.
        let body = encode(&runtime, &tool_loop(""), &[], &thinking_options(16_384))
            .unwrap()
            .body;
        assert!(body.get("thinking").is_none() && !body.to_string().contains("SIG-1"));
        // After a final answer the next turn thinks again, with no old blocks sent.
        let mut next = tool_loop("claude-sonnet-4-5").to_vec();
        next.push(Message::text(Role::Assistant, "Done."));
        next.push(Message::text(Role::User, "more"));
        let body = encode(&runtime, &next, &[], &thinking_options(16_384))
            .unwrap()
            .body;
        assert_eq!(body["thinking"]["budget_tokens"], 10_240);
        assert!(!body.to_string().contains("SIG-1"));
    }

    fn bare_call_turn(id: &str) -> Message {
        Message {
            tool_calls: vec![call(id, "{}")],
            ..Message::text(Role::Assistant, "")
        }
    }

    fn sonnet() -> SessionRuntimeConfig {
        use builder_config::ReasoningEffort::Medium;
        SessionRuntimeConfig {
            model: "claude-sonnet-4-5".into(),
            ..sampled(Some(Medium))
        }
    }

    /// Without the interleaved-thinking beta Claude thinks once, at the start
    /// of the turn: the later steps of a loop carry no thinking and the loop
    /// keeps thinking (see `thinking_for`).
    #[test]
    fn a_loop_whose_later_steps_have_no_thinking_keeps_thinking_on() {
        let messages = [
            Message::text(Role::User, "go"),
            thinking_turn("claude-sonnet-4-5"),
            Message::tool("c1", "r".into()),
            bare_call_turn("c2"),
            Message::tool("c2", "r".into()),
        ];
        let body = encode(&sonnet(), &messages, &[], &thinking_options(16_384))
            .unwrap()
            .body;
        assert_eq!(body["thinking"]["budget_tokens"], 10_240);
        // The first step's blocks go back; the later step is sent as it is.
        let first = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(first[0]["type"], "thinking");
        let later = &body["messages"][3]["content"];
        assert!(later.to_string().contains("tool_use") && !later.to_string().contains("thinking"));
    }

    /// A loop that began without stored blocks stays in the mode it began in.
    #[test]
    fn a_loop_whose_first_step_has_no_stored_blocks_stays_off() {
        let messages = [
            Message::text(Role::User, "go"),
            bare_call_turn("c1"),
            Message::tool("c1", "r".into()),
            thinking_turn("claude-sonnet-4-5"),
            Message::tool("c1", "r".into()),
        ];
        let body = encode(&sonnet(), &messages, &[], &thinking_options(16_384))
            .unwrap()
            .body;
        assert!(body.get("thinking").is_none());
        assert!(!body.to_string().contains("SIG-1"));
    }

    /// The same model on another server: its signatures are not valid there.
    #[test]
    fn signatures_are_not_replayed_to_the_same_model_on_another_endpoint() {
        let mut runtime = sonnet();
        let messages = [
            Message::text(Role::User, "go"),
            thinking_turn("claude-sonnet-4-5"),
            Message::tool("c1", "r".into()),
        ];
        let same = encode(&runtime, &messages, &[], &thinking_options(16_384)).unwrap();
        assert!(same.body.to_string().contains("SIG-1"));
        runtime.endpoint = "https://gateway.example/v1".into();
        let other = encode(&runtime, &messages, &[], &thinking_options(16_384))
            .unwrap()
            .body;
        assert!(other.get("thinking").is_none() && !other.to_string().contains("SIG-1"));
    }

    /// Interleaved thinking blocks are preserved and replayed in their exact
    /// original order relative to text and tool_use blocks when the turn begins
    /// with a signed thinking block; an interleaved reply missing a valid
    /// leading thinking block returns `None` rather than an invalid sequence.
    #[test]
    fn interleaved_thinking_is_stored_and_replayed_in_exact_order() {
        let reply = json!({"stop_reason": "tool_use", "content": [
            {"type": "thinking", "thinking": "first", "signature": "SIG-1"},
            {"type": "text", "text": "Reading."},
            {"type": "thinking", "thinking": "more", "signature": "SIG-2"},
            {"type": "tool_use", "id": "c1", "name": "read_file", "input": {"path": "a.rs"}}
        ]});
        let mut parsed = parse(&reply, &mut |_| {}).unwrap().message;
        let state = parsed
            .provider_state
            .as_ref()
            .expect("valid interleaved thinking must be stored");
        assert_eq!(state.data["blocks"][0]["signature"], "SIG-1");
        assert_eq!(state.data["blocks"][1]["signature"], "SIG-2");
        assert!(state.data["sequence"].is_array());

        let runtime = sonnet();
        crate::protocol::stamp_state(&mut parsed, &runtime);
        let messages = [
            Message::text(Role::User, "go"),
            parsed,
            Message::tool("c1", "contents".into()),
        ];
        let encoded = encode(&runtime, &messages, &[], &thinking_options(16_384))
            .unwrap()
            .body;
        let assistant_blocks = encoded["messages"][1]["content"].as_array().unwrap();
        assert_eq!(assistant_blocks.len(), 4);
        assert_eq!(assistant_blocks[0]["type"], "thinking");
        assert_eq!(assistant_blocks[0]["signature"], "SIG-1");
        assert_eq!(assistant_blocks[1]["type"], "text");
        assert_eq!(assistant_blocks[1]["text"], "Reading.");
        assert_eq!(assistant_blocks[2]["type"], "thinking");
        assert_eq!(assistant_blocks[2]["signature"], "SIG-2");
        assert_eq!(assistant_blocks[3]["type"], "tool_use");
        assert_eq!(assistant_blocks[3]["id"], "c1");

        // An unsigned leading thinking block dropped before text leaves text
        // first, which Anthropic rejects -> replayable() must return None.
        let invalid_leading = json!({"stop_reason": "end_turn", "content": [
            {"type": "thinking", "thinking": "unsigned", "signature": ""},
            {"type": "text", "text": "Hi"},
            {"type": "thinking", "thinking": "late", "signature": "SIG-3"}
        ]});
        let parsed_invalid = parse(&invalid_leading, &mut |_| {}).unwrap().message;
        assert!(
            parsed_invalid.provider_state.is_none(),
            "interleaved sequence not starting with signed thinking must return None"
        );

        // Streamed valid interleaved thinking: thinking -> text -> thinking.
        let mut state = StreamState::new();
        for event in [
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "first"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "SIG-A"}}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Hi"}}),
            json!({"type": "content_block_start", "index": 2, "content_block": {"type": "thinking", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "thinking_delta", "thinking": "plan"}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "signature_delta", "signature": "SIG-B"}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
        ] {
            state
                .process_event(&event.to_string(), &mut |_| {})
                .unwrap();
        }
        let message = finish(
            state.message,
            CompletedBlocks {
                calls: state.calls,
                blocks: state.blocks,
                ordered: state.ordered,
                interleaved: state.interleaved,
            },
            state.stop.as_deref(),
            None,
            &mut |_| {},
        )
        .unwrap()
        .message;
        let streamed_state = message
            .provider_state
            .expect("streamed interleaved thinking must be stored");
        assert_eq!(streamed_state.data["blocks"][0]["signature"], "SIG-A");
        assert_eq!(streamed_state.data["blocks"][1]["signature"], "SIG-B");
        assert_eq!(
            streamed_state.data["sequence"],
            json!([
                {"type": "thinking", "idx": 0},
                {"type": "text", "text": "Hi"},
                {"type": "thinking", "idx": 1}
            ])
        );
    }

    #[test]
    fn mid_tool_loop_ignores_trailing_runtime_user_packets() {
        let runtime = sonnet();
        let mut unsigned_call = Message::text(Role::Assistant, "");
        unsigned_call.tool_calls.push(ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: Function {
                name: "read_file".into(),
                arguments: r#"{"path":"a.rs"}"#.into(),
            },
        });
        // Even with a trailing ephemeral `[Buildog runtime...` user packet,
        // `thinking_for` must still recognize the unsigned active tool loop and
        // suppress thinking rather than sending an invalid thinking request.
        let messages = [
            Message::text(Role::User, "go"),
            unsigned_call,
            Message::tool("c1", "contents".into()),
            Message::text(
                Role::User,
                "[Buildog runtime context, not a user request]\npacket",
            ),
        ];
        assert!(
            thinking_for(&runtime, &messages, &thinking_options(16_384)).is_none(),
            "trailing runtime packet must not mask unsigned mid_tool_loop"
        );
    }

    #[test]
    fn a_cache_breakpoint_never_lands_on_a_thinking_block() {
        let mut wire = vec![json!({"role": "assistant", "content": [
            {"type": "text", "text": "answer"},
            {"type": "thinking", "thinking": "t", "signature": "s"},
        ]})];
        apply_rolling_history_cache_breakpoint(&mut wire);
        assert!(wire[0]["content"][0].get("cache_control").is_some());
        assert!(wire[0]["content"][1].get("cache_control").is_none());
    }

    #[test]
    fn a_model_without_extended_thinking_is_never_sent_a_thinking_block() {
        use builder_config::ReasoningEffort::High;
        let runtime = SessionRuntimeConfig {
            model: "claude-3-5-sonnet-latest".into(),
            ..sampled(Some(High))
        };
        let body = encode_user(&runtime, 16_384);
        assert!(body.get("thinking").is_none());
        assert_eq!(body["temperature"], 0.6);
    }

    #[test]
    fn an_ambient_credential_is_used_only_for_the_official_host_over_https() {
        let profile = |base_url: &str| Profile {
            api: Api::Anthropic,
            base_url: base_url.into(),
            ..Profile::default()
        };
        // Whatever the environment holds, a gateway is never handed it.
        for base_url in [
            "https://gateway.example.com/v1",
            "http://api.anthropic.com/v1",
            "http://localhost:4000/v1",
        ] {
            let mut headers = HeaderMap::new();
            assert!(
                authorize(&profile(base_url), &mut headers).is_err(),
                "{base_url}"
            );
            assert!(headers.get("x-api-key").is_none() && headers.get(AUTHORIZATION).is_none());
        }
    }

    #[test]
    fn parse_detects_in_body_error_objects() {
        let overloaded = parse(
            &json!({
                "type": "error",
                "error": {"type": "overloaded_error", "message": "Try again"}
            }),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(overloaded.retry, "{overloaded:?}");
        assert!(overloaded.reason.contains("overloaded_error"));

        let invalid = parse(
            &json!({
                "type": "error",
                "error": {"type": "invalid_request_error", "message": "bad input"}
            }),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(!invalid.retry, "{invalid:?}");
        assert!(invalid.reason.contains("bad input"));
    }

    #[test]
    fn orphan_tool_result_degrades_to_user_text_and_suppress_thinking_strips_extra_body() {
        let runtime = SessionRuntimeConfig::from(&Profile {
            model: "claude-sonnet-5".into(),
            ..Profile::default()
        });
        let orphan = encode(
            &runtime,
            &[
                Message::text(Role::User, "go"),
                Message::tool("ghost", "orphan-output".into()),
            ],
            &[],
            &options(),
        )
        .unwrap()
        .body;
        let serialized = orphan.to_string();
        assert!(!serialized.contains("tool_result"), "{serialized}");
        assert!(serialized.contains("orphan-output"), "{serialized}");
        assert!(
            serialized.contains("no longer in the conversation"),
            "{serialized}"
        );

        let mut suppressed_rt = runtime;
        suppressed_rt.extra_body.insert(
            "thinking".into(),
            json!({"type": "enabled", "budget_tokens": 2048}),
        );
        suppressed_rt
            .extra_body
            .insert("output_config".into(), json!({"effort": "high"}));
        let body = encode(
            &suppressed_rt,
            &[Message::text(Role::User, "hi")],
            &[],
            &Options {
                suppress_thinking: true,
                ..thinking_options(4096)
            },
        )
        .unwrap()
        .body;
        assert!(body.get("thinking").is_none(), "{body}");
        assert!(body.get("output_config").is_none(), "{body}");
    }
}
