//! OpenAI-compatible `/chat/completions` (llama.cpp, Strata, Ollama, vLLM, gateways).
use super::{Options, RESPONSE_LIMIT, Request, sensitive};
use crate::{
    Activity, Event, OutputLimit, SseDecoder,
    failure::Failure,
    reply::{Reply, validate},
};
use anyhow::{Result, bail, ensure};
use builder_core::config::{Profile, Secret, SessionRuntimeConfig};
use builder_core::protocol::{Function, Message, Role, Timings, ToolCall, Usage};
use futures_util::StreamExt;
use reqwest::header::{AUTHORIZATION, HeaderMap};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const OPEN_THINK: &str = "<think>";
const CLOSE_THINK: &str = "</think>";

/// Bearer auth from `api_key` or `api_key_env`. Explicit proxy auth wins, and
/// a shadowed API-key env var need not exist.
pub(super) fn authorize(profile: &Profile, headers: &mut HeaderMap) -> Result<()> {
    if headers.contains_key(AUTHORIZATION) {
        return Ok(());
    }
    let key = match (&profile.api_key, &profile.api_key_env) {
        (Some(secret), _) => Some(secret.resolve()?),
        (_, Some(env)) => Some(Secret::Environment { env: env.clone() }.resolve()?),
        _ => None,
    };
    if let Some(key) = key {
        headers.insert(
            AUTHORIZATION,
            sensitive(&format!("Bearer {key}"), "API key")?,
        );
    }
    Ok(())
}

pub(super) fn encode(
    runtime: &SessionRuntimeConfig,
    messages: &[Message],
    tools: &[Value],
    options: &Options,
) -> Result<Request> {
    // Some Jinja chat templates accept exactly one leading system message.
    // Preserve all policy text, order, and durable records; merge only the
    // consecutive leading system messages in the outbound representation.
    let leading = messages
        .iter()
        .take_while(|m| m.role == Role::System)
        .count();
    let mut outbound = messages.to_vec();
    if leading > 1 {
        ensure!(
            messages[..leading]
                .iter()
                .all(|m| m.tool_calls.is_empty() && m.tool_call_id.is_none()),
            "Leading system messages must not contain tool metadata"
        );
        let system = Message::text(
            Role::System,
            messages[..leading]
                .iter()
                .filter_map(|m| m.content.as_deref())
                .collect::<Vec<_>>()
                .join("\n\n"),
        );
        outbound.splice(..leading, [system]);
    }
    // Earlier-turn reasoning stays transcript-only unless the profile asks
    // for it; see `builder_core::config::ReasoningHistory`.
    let send_reasoning = runtime.sends_reasoning();
    let mut wire = Vec::with_capacity(outbound.len());
    for message in &outbound {
        let mut value = serde_json::to_value(message)?;
        let object = value
            .as_object_mut()
            .expect("a message serializes as an object");
        object.remove("reasoning");
        if send_reasoning
            && message.role == Role::Assistant
            && let Some(text) = message
                .reasoning
                .as_deref()
                .filter(|t| !t.trim().is_empty())
        {
            object.insert("reasoning_content".into(), Value::String(text.to_owned()));
        }
        wire.push(value);
    }
    let prompt_bytes = serde_json::to_vec(&wire)?.len();
    let mut body = json!({
        "model": runtime.model,
        "messages": wire,
        "stream": runtime.stream,
        "max_tokens": options.max_output_tokens,
    });
    if runtime.stream && runtime.stream_usage {
        // Streams carry usage only on request; it calibrates the context budget.
        body["stream_options"] = json!({"include_usage": true});
    }
    if runtime.tools && !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    if options.json_mode {
        body["response_format"] = json!({"type": "json_object"});
    }
    let completion = serde_json::to_value(&runtime.completion)?;
    for (key, value) in completion.as_object().expect("completion is a struct") {
        if !value.is_null() {
            body[key] = value.clone();
        }
    }
    for (key, value) in &runtime.extra_body {
        body[key] = value.clone();
    }
    if options.suppress_thinking
        && (runtime.extra_body.contains_key("chat_template_kwargs") || options.llama_cpp)
    {
        // Only where the switch is understood: an explicit extra_body entry
        // or a server that answered the llama.cpp probe.
        if !body["chat_template_kwargs"].is_object() {
            body["chat_template_kwargs"] = json!({});
        }
        body["chat_template_kwargs"]["enable_thinking"] = json!(false);
    }
    Ok(Request { body, prompt_bytes })
}

/// Extract OpenAI `usage` and llama.cpp/Strata `timings` from a response or SSE chunk.
fn parse_usage_and_timings(value: &Value) -> Option<Usage> {
    let mut usage = Usage::default();
    if let Some(u) = value.get("usage").filter(|v| v.is_object()) {
        usage.prompt_tokens = u.get("prompt_tokens").and_then(Value::as_u64);
        usage.completion_tokens = u.get("completion_tokens").and_then(Value::as_u64);
        usage.cached_tokens = u
            .pointer("/prompt_tokens_details/cached_tokens")
            .and_then(Value::as_u64)
            .or_else(|| u.get("cache_read_input_tokens").and_then(Value::as_u64));
        usage.cache_creation_tokens = u.get("cache_creation_input_tokens").and_then(Value::as_u64);
    }
    if let Some(t) = value.get("timings").filter(|v| v.is_object()) {
        let timings = Timings {
            cache_n: t.get("cache_n").and_then(Value::as_u64),
            prompt_n: t.get("prompt_n").and_then(Value::as_u64),
            predicted_n: t.get("predicted_n").and_then(Value::as_u64),
            prompt_per_second: t.get("prompt_per_second").and_then(Value::as_f64),
            predicted_per_second: t.get("predicted_per_second").and_then(Value::as_f64),
        };
        if !timings.is_empty() {
            usage.timings = Some(timings);
        }
    }
    (!usage.is_empty()).then_some(usage)
}

/// Stateful incremental `<think>...</think>` splitter that handles arbitrary
/// SSE chunk boundaries without mangling normal text.
#[derive(Default)]
struct ThinkTagSplitter {
    in_think: bool,
    pending: String,
    saw_think: bool,
}

enum ThinkPiece<'a> {
    Visible(&'a str),
    Think(&'a str),
    ThinkClosed,
}

impl ThinkTagSplitter {
    fn push(&mut self, chunk: &str, mut on_text: impl FnMut(&str), mut on_think: impl FnMut(&str)) {
        self.push_pieces(chunk, |piece| match piece {
            ThinkPiece::Visible(text) => on_text(text),
            ThinkPiece::Think(think) => on_think(think),
            ThinkPiece::ThinkClosed => {}
        });
    }

    fn push_pieces(&mut self, chunk: &str, mut on_piece: impl FnMut(ThinkPiece<'_>)) {
        self.pending.push_str(chunk);
        loop {
            let needle = if self.in_think {
                CLOSE_THINK
            } else {
                OPEN_THINK
            };
            if let Some(pos) = self.pending.find(needle) {
                if pos > 0 {
                    let before = &self.pending[..pos];
                    if self.in_think {
                        on_piece(ThinkPiece::Think(before));
                    } else {
                        on_piece(ThinkPiece::Visible(before));
                    }
                }
                self.pending.drain(..pos + needle.len());
                self.in_think = !self.in_think;
                if self.in_think {
                    self.saw_think = true;
                } else {
                    on_piece(ThinkPiece::ThinkClosed);
                }
                continue;
            }
            // Keep only the longest suffix that could be a partial match of `needle`.
            let keep = partial_tag_suffix_len(&self.pending, needle);
            let flush_len = self.pending.len().saturating_sub(keep);
            if flush_len > 0 {
                let flushed: String = self.pending.drain(..flush_len).collect();
                if self.in_think {
                    on_piece(ThinkPiece::Think(&flushed));
                } else {
                    on_piece(ThinkPiece::Visible(&flushed));
                }
            }
            break;
        }
    }

    fn finish(&mut self, mut on_text: impl FnMut(&str), mut on_think: impl FnMut(&str)) {
        if !self.pending.is_empty() {
            let rest = std::mem::take(&mut self.pending);
            if self.in_think {
                on_think(&rest);
            } else {
                on_text(&rest);
            }
        }
    }
}

fn partial_tag_suffix_len(haystack: &str, needle: &str) -> usize {
    let max_check = haystack.len().min(needle.len().saturating_sub(1));
    for len in (1..=max_check).rev() {
        let start = haystack.len() - len;
        if haystack.is_char_boundary(start) && needle.starts_with(&haystack[start..]) {
            return len;
        }
    }
    0
}

/// Merge a streaming `id` or `function.name` delta without duplicating servers
/// that resend the full identifier on subsequent chunks, while never dropping
/// incremental suffix fragments (such as `["edit", "_fil", "e"]`).
fn merge_stream_identifier(target: &mut String, incoming: &str) {
    if incoming.is_empty() {
        return;
    }
    if target.is_empty() {
        target.push_str(incoming);
    } else if target == incoming && target.len() > 1 {
        // Repeated full-identifier resend; keep existing value.
    } else if target.len() > 1 && incoming.starts_with(target.as_str()) {
        // Cumulative resend containing the previous prefix plus new suffix.
        target.clear();
        target.push_str(incoming);
    } else {
        // Genuine incremental fragment.
        target.push_str(incoming);
    }
}

/// Normalize empty OpenAI tool-call arguments (`""` -> `"{}"`) so zero-arg
/// tools validate identically across OpenAI-compatible and Anthropic servers.
fn normalize_tool_calls(calls: &mut [ToolCall]) {
    for call in calls {
        if call.function.arguments.trim().is_empty() {
            call.function.arguments = "{}".into();
        }
    }
}

/// Decode a buffered (non-streaming) completion.
pub(super) fn parse(
    value: &Value,
    emit: &mut dyn FnMut(Event),
) -> std::result::Result<Reply, Failure> {
    // Reported even when the reply is then rejected: the agent sizes the retry
    // of a response cut off at the output limit from this prompt size.
    let usage = parse_usage_and_timings(value);
    if let Some(u) = &usage {
        emit(Event::Usage(u.clone()));
    }
    let choice = &value["choices"][0];
    check_finish(choice["finish_reason"].as_str()).map_err(Failure::finish)?;
    let mut message: Message = serde_json::from_value(choice["message"].clone())
        .map_err(|e| Failure::permanent(e.to_string()))?;
    normalize_tool_calls(&mut message.tool_calls);

    let mut reasoning = reasoning_text(&choice["message"]).map(str::to_owned);
    if let Some(raw_content) = message.content.take() {
        let mut visible = String::new();
        let mut inline_think = String::new();
        let mut splitter = ThinkTagSplitter::default();
        splitter.push(
            &raw_content,
            |t| visible.push_str(t),
            |r| inline_think.push_str(r),
        );
        splitter.finish(|t| visible.push_str(t), |r| inline_think.push_str(r));
        if splitter.saw_think {
            let trimmed_visible = visible.trim_start_matches(['\r', '\n']);
            message.content = Some(trimmed_visible.to_owned());
            if !inline_think.is_empty() {
                reasoning
                    .get_or_insert_with(String::new)
                    .push_str(&inline_think);
            }
        } else {
            message.content = Some(raw_content);
        }
    }

    let has_reasoning = reasoning.as_deref().is_some_and(|s| !s.trim().is_empty());
    validate(&message, has_reasoning).map_err(Failure::validation)?;
    if let Some(text) = reasoning {
        emit(Event::Reasoning(text.clone()));
        message.reasoning = Some(text);
    }
    if let Some(content) = &message.content
        && !content.is_empty()
    {
        emit(Event::Delta(content.clone()));
    }
    Ok(Reply { message, usage })
}

struct StreamAccumulator {
    message: Message,
    calls: BTreeMap<u64, ToolCall>,
    finish: Option<String>,
    thinking: bool,
    preparing_tools: bool,
    think_splitter: ThinkTagSplitter,
    trim_leading_newlines_after_think: bool,
    usage: Usage,
}

impl StreamAccumulator {
    fn new() -> Self {
        Self {
            message: Message::text(Role::Assistant, ""),
            calls: BTreeMap::new(),
            finish: None,
            thinking: false,
            preparing_tools: false,
            think_splitter: ThinkTagSplitter::default(),
            trim_leading_newlines_after_think: false,
            usage: Usage::default(),
        }
    }

    fn record_reasoning(&mut self, text: &str, emit: &mut dyn FnMut(Event)) {
        if text.is_empty() {
            return;
        }
        if !self.thinking {
            self.thinking = true;
            emit(Event::Activity(Activity::Thinking));
        }
        self.message
            .reasoning
            .get_or_insert_with(String::new)
            .push_str(text);
        emit(Event::Reasoning(text.to_owned()));
    }

    fn record_visible(&mut self, text: &str, emit: &mut dyn FnMut(Event)) {
        let mut slice = text;
        if self.trim_leading_newlines_after_think {
            slice = slice.trim_start_matches(['\r', '\n']);
            if !slice.is_empty() {
                self.trim_leading_newlines_after_think = false;
            }
        }
        if slice.is_empty() {
            return;
        }
        self.message.content.as_mut().unwrap().push_str(slice);
        emit(Event::Delta(slice.to_owned()));
    }

    /// Process one decoded SSE event string. Returns `Ok(true)` if `[DONE]` was received.
    fn process_event(
        &mut self,
        event: &str,
        emit: &mut dyn FnMut(Event),
    ) -> std::result::Result<bool, Failure> {
        if event == "[DONE]" {
            return Ok(true);
        }
        let value: Value = serde_json::from_str(event)
            .map_err(|e| Failure::permanent(format!("Invalid SSE JSON: {e}")))?;
        if value.get("error").is_some() {
            return Err(Failure::transient("Endpoint returned an in-stream error"));
        }
        if let Some(u) = parse_usage_and_timings(&value) {
            self.usage.merge(u);
        }
        let progress = &value["prompt_progress"];
        if let (Some(processed), Some(total)) =
            (progress["processed"].as_u64(), progress["total"].as_u64())
            && total > 0
        {
            emit(Event::PromptProgress {
                processed: processed.min(total),
                total,
            });
        }
        let choice = &value["choices"][0];
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finish = Some(reason.to_owned());
        }
        let delta = &choice["delta"];
        if let Some(text) = reasoning_text(delta) {
            self.record_reasoning(text, emit);
        }
        if let Some(content) = delta["content"].as_str().filter(|s| !s.is_empty()) {
            enum OwnedPiece {
                Visible(String),
                Think(String),
                ThinkClosed,
            }
            let mut pieces: Vec<OwnedPiece> = Vec::new();
            self.think_splitter
                .push_pieces(content, |piece| match piece {
                    ThinkPiece::Visible(t) => pieces.push(OwnedPiece::Visible(t.to_owned())),
                    ThinkPiece::Think(r) => pieces.push(OwnedPiece::Think(r.to_owned())),
                    ThinkPiece::ThinkClosed => pieces.push(OwnedPiece::ThinkClosed),
                });
            for piece in pieces {
                match piece {
                    OwnedPiece::Think(r) => self.record_reasoning(&r, emit),
                    OwnedPiece::ThinkClosed => {
                        if self.message.content.as_deref().is_none_or(str::is_empty) {
                            self.trim_leading_newlines_after_think = true;
                        }
                    }
                    OwnedPiece::Visible(t) => self.record_visible(&t, emit),
                }
            }
        }
        if let Some(parts) = delta["tool_calls"].as_array() {
            if !self.preparing_tools && !parts.is_empty() {
                self.preparing_tools = true;
                emit(Event::Activity(Activity::PreparingTools));
            }
            for part in parts {
                let index = part["index"]
                    .as_u64()
                    .ok_or_else(|| Failure::permanent("Tool delta has no index"))?;
                if index >= 128 {
                    return Err(Failure::permanent("Too many tool calls"));
                }
                let call = self.calls.entry(index).or_insert_with(|| ToolCall {
                    id: String::new(),
                    kind: "function".into(),
                    function: Function::default(),
                });
                if let Some(id) = part["id"].as_str() {
                    merge_stream_identifier(&mut call.id, id);
                }
                if let Some(name) = part["function"]["name"].as_str() {
                    merge_stream_identifier(&mut call.function.name, name);
                }
                if let Some(args) = part["function"]["arguments"].as_str() {
                    call.function.arguments.push_str(args);
                }
            }
            if let Some(latest) = self.calls.values().next_back() {
                emit(Event::ToolProgress {
                    name: latest.function.name.clone(),
                    calls: self.calls.len(),
                    bytes: self
                        .calls
                        .values()
                        .map(|call| call.function.arguments.len())
                        .sum(),
                });
            }
        }
        Ok(false)
    }

    fn finalize(mut self, emit: &mut dyn FnMut(Event)) -> std::result::Result<Reply, Failure> {
        let mut visible_chunks = Vec::new();
        let mut think_chunks = Vec::new();
        self.think_splitter.finish(
            |t| visible_chunks.push(t.to_owned()),
            |r| think_chunks.push(r.to_owned()),
        );
        for r in think_chunks {
            self.record_reasoning(&r, emit);
        }
        for t in visible_chunks {
            self.record_visible(&t, emit);
        }

        let has_reasoning = self
            .message
            .reasoning
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        // Reported even when the reply is then rejected: the agent sizes the
        // retry of a response cut off at the output limit from this prompt size.
        let usage = (!self.usage.is_empty()).then_some(self.usage);
        if let Some(u) = &usage {
            emit(Event::Usage(u.clone()));
        }
        assemble(
            self.message,
            self.calls,
            self.finish.as_deref(),
            has_reasoning || self.thinking,
            usage,
        )
    }
}

/// Decode a streamed completion.
pub(super) async fn stream(
    response: reqwest::Response,
    emit: &mut dyn FnMut(Event),
) -> std::result::Result<Reply, Failure> {
    let mut stream = response.bytes_stream();
    let mut decoder = SseDecoder::default();
    let mut acc = StreamAccumulator::new();
    let mut received = 0usize;
    let mut saw_done = false;
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| Failure::transient(e.without_url().to_string()))?;
        received += bytes.len();
        if received > RESPONSE_LIMIT {
            return Err(Failure::permanent("Response exceeds 16 MiB"));
        }
        for event in decoder
            .push(&bytes)
            .map_err(|e| Failure::permanent(e.to_string()))?
        {
            if acc.process_event(&event, emit)? {
                saw_done = true;
                break;
            }
        }
        if saw_done {
            break;
        }
    }
    if !saw_done {
        // Flush any trailing buffered SSE event at EOF even without trailing `\n\n`.
        for event in decoder
            .finish()
            .map_err(|e| Failure::permanent(e.to_string()))?
        {
            if acc.process_event(&event, emit)? {
                saw_done = true;
                break;
            }
        }
    }
    if saw_done {
        if acc.finish.is_none() {
            return Err(Failure::transient("Stream ended without a finish reason"));
        }
        return acc.finalize(emit);
    }
    // Some compatible servers use a finish_reason plus EOF instead of [DONE].
    if acc.finish.is_some() {
        acc.finalize(emit)
    } else {
        Err(Failure::transient(
            "Connection ended before the generation completed",
        ))
    }
}

fn check_finish(reason: Option<&str>) -> Result<()> {
    match reason {
        Some("stop" | "tool_calls") => Ok(()),
        Some("length") => Err(OutputLimit.into()),
        Some(other) => bail!("Unsupported finish reason: {other}"),
        None => bail!("Missing finish reason"),
    }
}

fn assemble(
    mut message: Message,
    calls: BTreeMap<u64, ToolCall>,
    reason: Option<&str>,
    thinking: bool,
    usage: Option<Usage>,
) -> std::result::Result<Reply, Failure> {
    check_finish(reason).map_err(Failure::finish)?;
    let mut tool_calls: Vec<ToolCall> = calls.into_values().collect();
    normalize_tool_calls(&mut tool_calls);
    message.tool_calls = tool_calls;
    validate(&message, thinking).map_err(Failure::validation)?;
    Ok(Reply { message, usage })
}

/// Preserve all non-empty reasoning deltas, including whitespace (`" "`, `"\n"`).
fn reasoning_text(value: &Value) -> Option<&str> {
    ["reasoning_content", "reasoning"]
        .iter()
        .find_map(|key| value[*key].as_str().filter(|s| !s.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_asks_for_usage_only_on_streams_unless_the_profile_declines() {
        let mut profile = Profile {
            stream: true,
            ..Default::default()
        };
        let runtime = SessionRuntimeConfig::from(&profile);
        let options = Options {
            max_output_tokens: 1024,
            json_mode: false,
            suppress_thinking: false,
            llama_cpp: false,
        };
        let req = encode(&runtime, &[Message::text(Role::User, "hi")], &[], &options).unwrap();
        assert_eq!(req.body["stream_options"], json!({"include_usage": true}));

        profile.stream = false;
        let runtime_non_stream = SessionRuntimeConfig::from(&profile);
        let req_non_stream = encode(
            &runtime_non_stream,
            &[Message::text(Role::User, "hi")],
            &[],
            &options,
        )
        .unwrap();
        assert!(req_non_stream.body.get("stream_options").is_none());

        profile.stream = true;
        profile.stream_usage = false;
        let runtime_declined = SessionRuntimeConfig::from(&profile);
        let req_declined = encode(
            &runtime_declined,
            &[Message::text(Role::User, "hi")],
            &[],
            &options,
        )
        .unwrap();
        assert_eq!(req_declined.body["stream"], true);
        assert!(req_declined.body.get("stream_options").is_none());
    }

    #[test]
    fn preserves_reasoning_whitespace_and_parses_usage_and_timings() {
        let mut acc = StreamAccumulator::new();
        let mut reasoning_events = Vec::new();
        let mut usage_events = Vec::new();
        let mut emit = |event: Event| match event {
            Event::Reasoning(r) => reasoning_events.push(r),
            Event::Usage(u) => usage_events.push(u),
            _ => {}
        };
        for chunk in [
            json!({"choices":[{"index":0,"delta":{"reasoning_content":"hello"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"reasoning_content":" "},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"reasoning_content":"world"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"reasoning_content":"\n"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"reasoning_content":"line2"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"content":"final answer"},"finish_reason":"stop"}]}),
            json!({
                "choices":[],
                "usage":{"prompt_tokens":1200,"completion_tokens":45,"prompt_tokens_details":{"cached_tokens":900}},
                "timings":{"cache_n":900,"prompt_n":300,"predicted_n":45,"prompt_per_second":1500.5,"predicted_per_second":42.25}
            }),
        ] {
            assert!(!acc.process_event(&chunk.to_string(), &mut emit).unwrap());
        }
        let reply = acc.finalize(&mut emit).unwrap();
        assert_eq!(
            reply.message.reasoning.as_deref(),
            Some("hello world\nline2")
        );
        assert_eq!(reasoning_events.join(""), "hello world\nline2");
        assert_eq!(reply.message.content.as_deref(), Some("final answer"));
        let usage = reply.usage.expect("usage parsed");
        assert_eq!(usage.prompt_tokens, Some(1200));
        assert_eq!(usage.completion_tokens, Some(45));
        assert_eq!(usage.cached_tokens, Some(900));
        let timings = usage.timings.as_ref().expect("timings parsed");
        assert_eq!(timings.cache_n, Some(900));
        assert_eq!(timings.prompt_n, Some(300));
        assert_eq!(timings.predicted_n, Some(45));
        assert_eq!(timings.prompt_per_second, Some(1500.5));
        assert_eq!(timings.predicted_per_second, Some(42.25));
        assert_eq!(usage_events.len(), 1);
    }

    #[test]
    fn extracts_inline_think_tags_across_split_stream_chunks_and_buffered() {
        let mut acc = StreamAccumulator::new();
        let mut deltas = Vec::new();
        let mut reasoning = Vec::new();
        let mut emit = |event: Event| match event {
            Event::Delta(d) => deltas.push(d),
            Event::Reasoning(r) => reasoning.push(r),
            _ => {}
        };
        for part in [
            "<thi",
            "nk>step 1\n",
            "step 2</th",
            "ink>\n\nVisible ",
            "answer.",
        ] {
            let chunk =
                json!({"choices":[{"index":0,"delta":{"content":part},"finish_reason":null}]});
            acc.process_event(&chunk.to_string(), &mut emit).unwrap();
        }
        let fin = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
        acc.process_event(&fin.to_string(), &mut emit).unwrap();
        let reply = acc.finalize(&mut emit).unwrap();
        assert_eq!(reply.message.reasoning.as_deref(), Some("step 1\nstep 2"));
        assert_eq!(reply.message.content.as_deref(), Some("Visible answer."));
        assert_eq!(reasoning.join(""), "step 1\nstep 2");
        assert_eq!(deltas.join(""), "Visible answer.");

        // Non-streaming parse also extracts <think>...</think> and normalizes empty tool args.
        let buffered = json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": "<think>checking files</think>\n",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "list_files", "arguments": ""}
                    }]
                }
            }]
        });
        let parsed = parse(&buffered, &mut |_| {}).unwrap();
        assert_eq!(parsed.message.reasoning.as_deref(), Some("checking files"));
        assert_eq!(parsed.message.tool_calls[0].function.arguments, "{}");
    }

    #[test]
    fn deduplicates_repeated_tool_id_and_name_and_normalizes_empty_args() {
        let mut acc = StreamAccumulator::new();
        let mut emit = |_| {};
        for chunk in [
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_abc","type":"function","function":{"name":"list_files","arguments":""}}]},"finish_reason":null}]}),
            // Server resends full id and name on subsequent delta.
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_abc","type":"function","function":{"name":"list_files","arguments":""}}]},"finish_reason":"tool_calls"}]}),
        ] {
            acc.process_event(&chunk.to_string(), &mut emit).unwrap();
        }
        let reply = acc.finalize(&mut emit).unwrap();
        assert_eq!(reply.message.tool_calls.len(), 1);
        assert_eq!(reply.message.tool_calls[0].id, "call_abc");
        assert_eq!(reply.message.tool_calls[0].function.name, "list_files");
        assert_eq!(reply.message.tool_calls[0].function.arguments, "{}");
    }

    #[test]
    fn merge_stream_identifier_preserves_incremental_suffix_fragments_and_skips_exact_resends() {
        for (chunks, expected) in [
            (vec!["edit", "_fil", "e"], "edit_file"),
            (vec!["read", "_", "r", "ange"], "read_range"),
            (vec!["list", "_fi", "l", "es"], "list_files"),
            (vec!["call_1", "call_1"], "call_1"),
            (vec!["list_files", "list_files"], "list_files"),
            (vec!["list", "list_files"], "list_files"),
            (vec!["a", "a"], "aa"),
        ] {
            let mut merged = String::new();
            for chunk in &chunks {
                merge_stream_identifier(&mut merged, chunk);
            }
            assert_eq!(merged, expected, "chunks={chunks:?}");
        }

        // End-to-end streaming tool call assembly with single-char prefix-matching suffix tokens.
        let mut acc = StreamAccumulator::new();
        let mut emit = |_| {};
        for (idx, (id_part, name_part, args_part, finish)) in [
            ("call_", "edit", "{\"path\":", None),
            ("1", "_fil", "\"a.rs\",", None),
            ("", "e", "\"old\":\"a\",\"new\":\"b\"}", Some("tool_calls")),
        ]
        .into_iter()
        .enumerate()
        {
            let mut fn_obj = serde_json::Map::new();
            if !name_part.is_empty() {
                fn_obj.insert("name".into(), json!(name_part));
            }
            fn_obj.insert("arguments".into(), json!(args_part));
            let mut tc = serde_json::Map::new();
            tc.insert("index".into(), json!(0));
            if !id_part.is_empty() {
                tc.insert("id".into(), json!(id_part));
            }
            if idx == 0 {
                tc.insert("type".into(), json!("function"));
            }
            tc.insert("function".into(), Value::Object(fn_obj));
            let chunk = json!({
                "choices": [{
                    "index": 0,
                    "delta": {"tool_calls": [Value::Object(tc)]},
                    "finish_reason": finish
                }]
            });
            acc.process_event(&chunk.to_string(), &mut emit).unwrap();
        }
        let reply = acc.finalize(&mut emit).unwrap();
        assert_eq!(reply.message.tool_calls.len(), 1);
        assert_eq!(reply.message.tool_calls[0].id, "call_1");
        assert_eq!(reply.message.tool_calls[0].function.name, "edit_file");
    }

    #[test]
    fn single_chunk_think_tag_trims_leading_newlines_before_answer() {
        for (chunks, expected_think, expected_answer) in [
            (vec!["<think>plan</think>\nanswer"], "plan", "answer"),
            (vec!["<think>plan</think>\n\nanswer"], "plan", "answer"),
            (vec!["<think>plan</think>", "\n\nanswer"], "plan", "answer"),
        ] {
            let mut acc = StreamAccumulator::new();
            let mut deltas = Vec::new();
            let mut reasoning = Vec::new();
            let mut emit = |event: Event| match event {
                Event::Delta(d) => deltas.push(d),
                Event::Reasoning(r) => reasoning.push(r),
                _ => {}
            };
            for part in &chunks {
                let chunk = json!({
                    "choices": [{"index": 0, "delta": {"content": part}, "finish_reason": null}]
                });
                acc.process_event(&chunk.to_string(), &mut emit).unwrap();
            }
            let fin = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]});
            acc.process_event(&fin.to_string(), &mut emit).unwrap();
            let reply = acc.finalize(&mut emit).unwrap();
            assert_eq!(
                reply.message.reasoning.as_deref(),
                Some(expected_think),
                "chunks={chunks:?}"
            );
            assert_eq!(
                reply.message.content.as_deref(),
                Some(expected_answer),
                "chunks={chunks:?}"
            );
            assert_eq!(reasoning.join(""), expected_think, "chunks={chunks:?}");
            assert_eq!(deltas.join(""), expected_answer, "chunks={chunks:?}");
        }
    }

    #[test]
    fn usage_is_reported_even_when_the_reply_is_cut_off() {
        let value = json!({"choices":[{"message":{"role":"assistant","content":"x"},
            "finish_reason":"length"}],"usage":{"prompt_tokens":51234,"completion_tokens":64}});
        let mut usage = vec![];
        let result = parse(&value, &mut |event| {
            if let Event::Usage(u) = event {
                usage.push(u.effective_prompt_tokens());
            }
        });
        assert!(result.unwrap_err().output_limit);
        assert_eq!(usage, [Some(51_234)]);

        let mut acc = StreamAccumulator::new();
        let mut usage = vec![];
        let mut emit = |event: Event| {
            if let Event::Usage(u) = event {
                usage.push(u.effective_prompt_tokens());
            }
        };
        for chunk in [
            json!({"choices":[{"index":0,"delta":{"content":"x"},"finish_reason":"length"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":51234}}),
            json!({"choices":[],"usage":{"prompt_tokens":51234}}),
        ] {
            acc.process_event(&chunk.to_string(), &mut emit).unwrap();
        }
        assert!(acc.finalize(&mut emit).unwrap_err().output_limit);
        assert_eq!(usage, [Some(51_234)]);
    }
}
