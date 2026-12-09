//! Anthropic Messages API (`/messages`), selected by `api = "anthropic"`.
//! Authenticates like pi and Claude Code: API keys as `x-api-key`, Claude
//! Pro/Max OAuth tokens as a bearer token with the OAuth beta and identity.
use super::{
    Options, Progress, Request, in_stream_error, read_events, resolve_credential, sensitive,
    split_system, tool_parts,
};
use crate::{
    Activity, Event, OutputLimit, effort,
    failure::Failure,
    reply::{Reply, validate},
};
use anyhow::{Result, bail};
use builder_core::config::{Profile, SessionRuntimeConfig, ToolChoice};
use builder_core::protocol::{Function, Message, Role, ToolCall, Usage};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) const VERSION: &str = "2023-06-01";
/// Claude Pro/Max subscription tokens carry this marker; API keys never do.
const OAUTH_MARKER: &str = "sk-ant-oat";
const OAUTH_BETAS: &str = "claude-code-20250219,oauth-2025-04-20";
/// Subscription tokens are only accepted from requests that identify as
/// Claude Code (same identity pi sends).
const OAUTH_USER_AGENT: &str = "claude-cli/2.1.280";
const OAUTH_IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

/// Adds Anthropic auth and version headers. Returns whether the credential is
/// a subscription OAuth token, which changes the request body.
pub(super) fn authorize(profile: &Profile, headers: &mut HeaderMap) -> Result<bool> {
    headers
        .entry(HeaderName::from_static("anthropic-version"))
        .or_insert(HeaderValue::from_static(VERSION));
    // Explicit proxy auth wins, as for OpenAI-compatible profiles.
    if headers.contains_key(AUTHORIZATION) || headers.contains_key("x-api-key") {
        return Ok(false);
    }
    let Some(token) = resolve_credential(profile)? else {
        bail!(
            "No Claude credential. Set `api_key` or `api_key_env` on the profile, or, for api.anthropic.com, ANTHROPIC_API_KEY or ANTHROPIC_OAUTH_TOKEN"
        );
    };
    let token = token.trim();
    if !token.contains(OAUTH_MARKER) {
        headers.insert(
            HeaderName::from_static("x-api-key"),
            sensitive(token, "Claude credential")?,
        );
        return Ok(false);
    }
    headers.insert(
        AUTHORIZATION,
        sensitive(&format!("Bearer {token}"), "Claude credential")?,
    );
    let beta = HeaderName::from_static("anthropic-beta");
    match headers.get(&beta).and_then(|v| v.to_str().ok()) {
        Some(existing) if existing.contains("oauth-2025-04-20") => {}
        Some(existing) => {
            let merged = format!("{OAUTH_BETAS},{existing}");
            headers.insert(beta, HeaderValue::from_str(&merged)?);
        }
        None => {
            headers.insert(beta, HeaderValue::from_static(OAUTH_BETAS));
        }
    }
    headers
        .entry(USER_AGENT)
        .or_insert(HeaderValue::from_static(OAUTH_USER_AGENT));
    headers
        .entry(HeaderName::from_static("x-app"))
        .or_insert(HeaderValue::from_static("cli"));
    Ok(true)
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
            text.starts_with(builder_core::markers::RUNTIME_PREFIX)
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
                .find(|block| !is_ephemeral_runtime_block(block))
        {
            block["cache_control"] = json!({"type": "ephemeral"});
            return;
        }
    }
}

/// Encode a Messages request. `json_mode` has no wire equivalent here; the
/// caller parses and validates the object, as for servers without
/// `response_format`. `llama_cpp` never applies to hosted Claude.
pub(super) fn encode(
    runtime: &SessionRuntimeConfig,
    messages: &[Message],
    tools: &[Value],
    options: &Options,
    oauth: bool,
) -> Result<Request> {
    let (system_texts, conversation) = split_system(messages)?;
    let mut system: Vec<Value> = Vec::new();
    if oauth {
        system.push(text_block(OAUTH_IDENTITY));
    }
    system.extend(system_texts.into_iter().map(text_block));
    let mut wire: Vec<Value> = Vec::with_capacity(messages.len());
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
            Role::User => push(
                &mut wire,
                "user",
                vec![text_block(text.unwrap_or("(empty)"))],
            ),
            Role::Assistant => {
                let mut blocks: Vec<Value> = text.map(text_block).into_iter().collect();
                for call in &message.tool_calls {
                    let input: Value = serde_json::from_str(&call.function.arguments)
                        .ok()
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({}));
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": tool_id(&call.id),
                        "name": call.function.name,
                        "input": input,
                    }));
                }
                push(&mut wire, "assistant", blocks);
            }
            Role::Tool => {
                let id = message.tool_call_id.as_deref().unwrap_or_default();
                push(
                    &mut wire,
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": tool_id(id),
                        "content": text.unwrap_or("(no output)"),
                    })],
                );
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
    let prompt_bytes = serde_json::to_vec(&wire)?.len() + serde_json::to_vec(&system)?.len();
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
    // The user's level, as a thinking block. The budget stays below
    // `max_tokens`, which this never raises: the request's output allowance is
    // the caller's to size. An `extra_body.thinking` replaces it.
    if !options.suppress_thinking
        && let Some(level) = runtime.reasoning_effort
        && let Some(budget) = effort::anthropic_budget(level, options.max_output_tokens)
    {
        body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
    }
    for (key, value) in &runtime.extra_body {
        body[key] = value.clone();
    }
    // With extended thinking on, the API requires the signed `thinking` block
    // to be passed back for the last assistant message of a tool-use loop;
    // earlier turns' blocks may be omitted. The durable `Message` keeps only
    // reasoning text, never the signature, so that block cannot be replayed
    // and the continuation would be rejected with a 400. Thinking is
    // therefore off while the last assistant message made a tool call, that
    // is for the rest of the loop. It is back on for the first request after
    // a final answer (a new user turn), whose history needs no signature.
    let mid_tool_loop = messages
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .is_some_and(|m| !m.tool_calls.is_empty());
    if (options.suppress_thinking || mid_tool_loop)
        && let Some(object) = body.as_object_mut()
    {
        object.remove("thinking");
    }
    // Thinking takes no `top_k`, `top_p` outside 0.95..1 or `temperature`
    // other than 1, so none is sent with it. Judged on the final body: it
    // depends on whether the thinking survived the drop above.
    if body.get("thinking").is_some_and(|t| t["type"] == "enabled") {
        effort::drop_sampling(&mut body, ["temperature", "top_p", "top_k"]);
    }
    Ok(Request { body, prompt_bytes })
}

fn parse_usage(u: &Value) -> Option<Usage> {
    if !u.is_object() {
        return None;
    }
    let input = u.get("input_tokens").and_then(Value::as_u64);
    let cache_read = u.get("cache_read_input_tokens").and_then(Value::as_u64);
    let cache_creation = u.get("cache_creation_input_tokens").and_then(Value::as_u64);
    let prompt_tokens = match (input, cache_read, cache_creation) {
        (None, None, None) => None,
        (i, r, c) => Some(
            i.unwrap_or(0)
                .saturating_add(r.unwrap_or(0))
                .saturating_add(c.unwrap_or(0)),
        ),
    };
    let usage = Usage {
        prompt_tokens,
        completion_tokens: u.get("output_tokens").and_then(Value::as_u64),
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

fn finish(
    mut message: Message,
    calls: BTreeMap<u64, ToolCall>,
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
    message.tool_calls = calls
        .into_values()
        .map(|mut call| {
            if call.function.arguments.trim().is_empty() {
                call.function.arguments = "{}".into();
            }
            call
        })
        .collect();
    let thinking = message
        .reasoning
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    validate(&message, thinking).map_err(Failure::validation)?;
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
    let mut message = Message::text(Role::Assistant, "");
    let mut calls = BTreeMap::new();
    for (index, block) in value["content"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        match block["type"].as_str() {
            Some("text") => {
                let text = block["text"].as_str().unwrap_or_default();
                message.content.as_mut().unwrap().push_str(text);
                emit(Event::Delta(text.into()));
            }
            Some("thinking") => {
                let text = block["thinking"].as_str().unwrap_or_default();
                message
                    .reasoning
                    .get_or_insert_with(String::new)
                    .push_str(text);
                emit(Event::Reasoning(text.into()));
            }
            Some("tool_use") => {
                let mut call = new_call(block);
                call.function.arguments = block["input"].to_string();
                calls.insert(index as u64, call);
            }
            _ => {}
        }
    }
    let usage = parse_usage(&value["usage"]);
    finish(message, calls, value["stop_reason"].as_str(), usage, emit)
}

struct StreamState {
    message: Message,
    calls: BTreeMap<u64, ToolCall>,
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
            Some("error") => return Err(in_stream_error("Claude", &value["error"])),
            Some("message_start") => {
                if let Some(u) = parse_usage(&value["message"]["usage"]) {
                    self.usage.merge(u);
                }
            }
            Some("content_block_start") => {
                let index = value["index"].as_u64().unwrap_or_default();
                let block = &value["content_block"];
                match block["type"].as_str() {
                    Some("tool_use") => {
                        if index >= 128 {
                            return Err(Failure::permanent("Too many tool calls"));
                        }
                        if !self.preparing_tools {
                            self.preparing_tools = true;
                            emit(Event::Activity(Activity::PreparingTools));
                        }
                        self.calls.insert(index, new_call(block));
                    }
                    Some("thinking" | "redacted_thinking") if !self.thinking => {
                        self.thinking = true;
                        emit(Event::Activity(Activity::Thinking));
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
                            self.message.content.as_mut().unwrap().push_str(text);
                            emit(Event::Delta(text.into()));
                        }
                    }
                    Some("thinking_delta") => {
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
                        if let Some(latest) = self.calls.values().next_back() {
                            emit(Event::ToolProgress {
                                name: latest.function.name.clone(),
                                calls: self.calls.len(),
                                bytes: self
                                    .calls
                                    .values()
                                    .map(|c| c.function.arguments.len())
                                    .sum(),
                            });
                        }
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
            _ => {}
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
            state.calls,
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

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::config::{Api, Secret};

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
            "[Builder runtime context, not a user request] notes",
            "[Builder runtime continuation, not a new user request] go on",
            // The subagent's conclusion request has a comma after "runtime".
            "[Builder runtime, not a new request] Stop investigating",
            "<system>\nlate note",
        ] {
            assert!(is_ephemeral_runtime_block(&text_block(text)), "{text}");
        }
        assert!(!is_ephemeral_runtime_block(&text_block("run the builder")));
    }

    #[test]
    fn maps_history_tools_oauth_and_rolling_history_cache_breakpoint() {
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
                "[Builder runtime context, not a user request] dynamic notes",
            ),
            Message::text(Role::System, "late note"),
        ];
        let tools = vec![
            json!({"type":"function","function":{"name":"read","description":"d","parameters":{"type":"object"}}}),
        ];
        let body = encode(&runtime, &messages, &tools, &options(), true)
            .unwrap()
            .body;
        assert_eq!(body["system"][0]["text"], OAUTH_IDENTITY);
        assert_eq!(body["system"][1]["text"], "policy");
        assert_eq!(
            body["system"][1]["cache_control"],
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
        let plain = encode(&runtime, &messages, &[], &options(), false)
            .unwrap()
            .body;
        assert_eq!(plain["system"][0]["text"], "policy");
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
            encode(&runtime, messages, &[], &options(), false)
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
        let auto = encode(&runtime, &messages, &tools, &options(), false)
            .unwrap()
            .body;
        assert!(auto.get("tool_choice").is_none());
        runtime.tool_choice = ToolChoice::None;
        let none = encode(&runtime, &messages, &tools, &options(), false)
            .unwrap()
            .body;
        assert_eq!(none["tool_choice"], json!({"type": "none"}));
        assert_eq!(none["tools"], auto["tools"], "the cached prefix is kept");
        let bare = encode(&runtime, &messages, &[], &options(), false)
            .unwrap()
            .body;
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
    fn auth_uses_x_api_key_or_oauth_bearer() {
        let mut headers = HeaderMap::new();
        let profile = Profile {
            api_key: Some(Secret::Literal("sk-ant-api03-test".into())),
            ..Default::default()
        };
        assert!(!authorize(&profile, &mut headers).unwrap());
        assert_eq!(headers["x-api-key"], "sk-ant-api03-test");
        assert_eq!(headers["anthropic-version"], VERSION);
        assert!(!headers.contains_key(AUTHORIZATION));

        let mut headers = HeaderMap::new();
        let profile = Profile {
            api_key: Some(Secret::Literal("sk-ant-oat01-test".into())),
            ..Default::default()
        };
        assert!(authorize(&profile, &mut headers).unwrap());
        assert_eq!(headers[AUTHORIZATION], "Bearer sk-ant-oat01-test");
        assert!(
            headers["anthropic-beta"]
                .to_str()
                .unwrap()
                .contains("oauth-2025-04-20")
        );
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

    fn sampled(effort: Option<builder_core::config::ReasoningEffort>) -> SessionRuntimeConfig {
        let mut profile = Profile::default();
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
            false,
        )
        .unwrap()
        .body
    }

    #[test]
    fn an_effort_becomes_a_budget_below_max_tokens_which_is_never_raised() {
        use builder_core::config::ReasoningEffort::{High, Low, Medium};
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
        use builder_core::config::ReasoningEffort::{Medium, None as Off};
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
        use builder_core::config::ReasoningEffort::Medium;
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
        let body = encode(&runtime, &messages, &[], &thinking_options(16_384), false)
            .unwrap()
            .body;
        assert!(body.get("thinking").is_none());
        assert_eq!(body["top_k"], 40);
        assert_eq!(body["max_tokens"], 16_384);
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
}
