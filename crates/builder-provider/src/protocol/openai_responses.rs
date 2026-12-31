//! OpenAI Responses API (`/responses`), selected by `api = "openai-responses"`.
//!
//! Requests are stateless: `store` is off, so nothing is kept on the server,
//! and the model's reasoning comes back as encrypted items
//! (`include: ["reasoning.encrypted_content"]`) that this protocol stores as
//! the turn's [`ProviderState`] and sends again with the history.
use super::{
    Descriptor, MAX_TOOL_CALLS, Options, Progress, Request, check_error_field, emit_tool_progress,
    in_stream_error, merge_extra_body, normalize_tool_calls, orphan_tool_result_text, read_events,
    split_system, tool_parts,
};
use crate::{
    Activity, Event, OutputLimit,
    endpoint::failure::Failure,
    protocol::effort,
    protocol::reply::{Reply, validate},
};
use anyhow::Result;
use builder_config::{Api, ReasoningEffort, SessionRuntimeConfig, ToolChoice};
use builder_core::domain::protocol::{Function, Message, ProviderState, Role, ToolCall, Usage};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Reasoning items to send back, from the turn's stored state.
fn reasoning_items<'a>(message: &'a Message, runtime: &SessionRuntimeConfig) -> &'a [Value] {
    message
        .provider_state_for(Api::OpenAiResponses, &runtime.model, &runtime.endpoint)
        .and_then(|data| data["reasoning"].as_array())
        .map_or(&[], Vec::as_slice)
}

/// Optional exact interleaved item order stored alongside encrypted reasoning.
fn replay_sequence<'a>(
    message: &'a Message,
    runtime: &SessionRuntimeConfig,
) -> Option<&'a [Value]> {
    message
        .provider_state_for(Api::OpenAiResponses, &runtime.model, &runtime.endpoint)
        .and_then(|data| data["sequence"].as_array())
        .map(Vec::as_slice)
        .filter(|seq| !seq.is_empty())
}

fn encode_function_call(call: &ToolCall) -> Value {
    json!({
        "type": "function_call",
        "call_id": call.id,
        "name": call.function.name,
        "arguments": call.function.arguments,
    })
}

fn encode_assistant_message(text: &str) -> Value {
    json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": text}],
    })
}

pub(super) fn encode(
    runtime: &SessionRuntimeConfig,
    messages: &[Message],
    tools: &[Value],
    options: &Options,
) -> Result<Request> {
    let (system, conversation) = split_system(messages)?;
    let instructions = (!system.is_empty()).then(|| system.join("\n\n"));

    let mut input = Vec::with_capacity(conversation.len());
    let mut seen_call_ids: HashSet<&str> = HashSet::new();
    for message in conversation {
        match message.role {
            Role::System => {
                if let Some(text) = message.content.as_deref().filter(|t| !t.trim().is_empty()) {
                    input.push(user_text(&format!("<system>\n{text}\n</system>")));
                }
            }
            Role::User => {
                let mut item = user_text(message.content.as_deref().unwrap_or(""));
                for image in &message.images {
                    let (media_type, data) = super::image_payload(image)?;
                    item["content"].as_array_mut().expect("content is an array").push(
                        json!({"type": "input_image", "image_url": format!("data:{media_type};base64,{data}")}),
                    );
                }
                input.push(item);
            }
            Role::Assistant => {
                for call in &message.tool_calls {
                    seen_call_ids.insert(call.id.as_str());
                }
                let reasoning = reasoning_items(message, runtime);
                if let Some(sequence) = replay_sequence(message, runtime) {
                    for entry in sequence {
                        match entry["type"].as_str() {
                            Some("reasoning") => {
                                if let Some(idx) = entry["idx"].as_u64()
                                    && let Some(item) = reasoning.get(idx as usize)
                                {
                                    input.push(item.clone());
                                }
                            }
                            Some("message") => {
                                if let Some(text) = entry["text"].as_str().filter(|t| !t.is_empty())
                                {
                                    input.push(encode_assistant_message(text));
                                }
                            }
                            Some("function_call") => {
                                if let Some(idx) = entry["idx"].as_u64()
                                    && let Some(call) = message.tool_calls.get(idx as usize)
                                {
                                    input.push(encode_function_call(call));
                                }
                            }
                            _ => {}
                        }
                    }
                } else {
                    input.extend(reasoning.iter().cloned());
                    if let Some(text) = message.content.as_deref().filter(|t| !t.is_empty()) {
                        input.push(encode_assistant_message(text));
                    }
                    for call in &message.tool_calls {
                        input.push(encode_function_call(call));
                    }
                }
            }
            Role::Tool => {
                let id = message.tool_call_id.as_deref().unwrap_or_default();
                let output = message.content.as_deref().unwrap_or("");
                if !id.is_empty() && seen_call_ids.contains(id) {
                    input.push(json!({
                        "type": "function_call_output",
                        "call_id": id,
                        "output": output,
                    }));
                } else {
                    input.push(user_text(&orphan_tool_result_text(output)));
                }
            }
        }
    }
    let prompt_bytes =
        builder_core::text::json_byte_len(&input)? + instructions.as_deref().map_or(0, str::len);

    let mut body = json!({
        "model": runtime.model,
        "input": input,
        "stream": runtime.stream,
        "max_output_tokens": options.max_output_tokens,
        // A coding agent's conversation is not kept on the server.
        "store": false,
    });
    if let Some(cache_key) = runtime
        .prompt_cache_key
        .as_deref()
        .filter(|key| !key.is_empty())
    {
        body["prompt_cache_key"] = Value::String(cache_key.to_owned());
    }
    if let Some(instructions) = instructions {
        body["instructions"] = Value::String(instructions);
    }
    if runtime.tools && !tools.is_empty() {
        body["tools"] = Value::Array(
            tools
                .iter()
                .map(|tool| {
                    let (name, description, parameters) = tool_parts(tool);
                    json!({
                        "type": "function",
                        "name": name,
                        "description": description,
                        "parameters": parameters,
                    })
                })
                .collect(),
        );
        // Only with tools: a server rejects a choice among none.
        if runtime.tool_choice == ToolChoice::None {
            body["tool_choice"] = json!("none");
        }
    }
    if options.json_mode {
        body["text"] = json!({"format": {"type": "json_object"}});
    }
    if let Some(temperature) = runtime.completion.temperature {
        body["temperature"] = json!(temperature);
    }
    if let Some(top_p) = runtime.completion.top_p {
        body["top_p"] = json!(top_p);
    }
    let reasoning = effort::responses(
        &runtime.model,
        runtime.reasoning_effort,
        options.suppress_thinking,
    );
    let reasoning_field = reasoning.sends_reasoning().then(|| match reasoning {
        effort::Responses::Effort("none") => json!({"effort": "none"}),
        effort::Responses::Effort(level) => json!({"effort": level, "summary": "auto"}),
        _ => json!({"summary": "auto"}),
    });
    if let Some(field) = &reasoning_field {
        // The items come back whatever the level, so the history can replay them.
        body["include"] = json!(["reasoning.encrypted_content"]);
        body["reasoning"] = field.clone();
    }
    merge_extra_body(&mut body, &runtime.extra_body);
    // A derived request that suppresses thinking must not let `extra_body.reasoning`
    // re-enable hidden reasoning.
    if options.suppress_thinking {
        match reasoning_field {
            Some(field) => body["reasoning"] = field,
            None => {
                if let Some(object) = body.as_object_mut() {
                    object.remove("reasoning");
                }
            }
        }
    }
    // Judged on the final body: reasoning is off only by an explicit `none`.
    let reasoning_on = if options.suppress_thinking {
        let wire = match reasoning {
            effort::Responses::Effort(level) => Some(level),
            _ => None,
        };
        effort::openai_reasoning_on(&runtime.model, wire)
    } else {
        effective_reasoning_on(
            &runtime.model,
            runtime.reasoning_effort,
            &runtime.extra_body,
        )
    };
    effort::enforce_sampling(
        &mut body,
        Api::OpenAiResponses,
        &runtime.model,
        reasoning_on,
    );
    Ok(Request { body, prompt_bytes })
}

fn user_text(text: &str) -> Value {
    json!({
        "type": "message",
        "role": "user",
        "content": [{"type": "input_text", "text": text}],
    })
}

fn parse_usage(value: &Value) -> Option<Usage> {
    let usage = Usage {
        prompt_tokens: value.get("input_tokens").and_then(Value::as_u64),
        completion_tokens: value.get("output_tokens").and_then(Value::as_u64),
        reasoning_tokens: value
            .pointer("/output_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64),
        cached_tokens: value
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64),
        cache_creation_tokens: None,
        timings: None,
    };
    (!usage.is_empty()).then_some(usage)
}

/// The failure for a response that ended `incomplete`.
fn incomplete(response: &Value) -> Failure {
    match response
        .pointer("/incomplete_details/reason")
        .and_then(Value::as_str)
    {
        Some("max_output_tokens") => Failure::finish(OutputLimit.into()),
        Some(reason) => Failure::finish(anyhow::anyhow!("Response incomplete: {reason}")),
        None => Failure::finish(anyhow::anyhow!("Response incomplete")),
    }
}

/// The readable text of a reasoning item: its summary parts, or its content.
fn reasoning_text(item: &Value) -> String {
    ["summary", "content"]
        .iter()
        .filter_map(|key| item.get(*key).and_then(Value::as_array))
        .flatten()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect()
}

fn function_call(item: &Value) -> std::result::Result<ToolCall, Failure> {
    let text = |key: &str| item.get(key).and_then(Value::as_str).unwrap_or_default();
    // Only `call_id` pairs with the output the next request sends; the item's
    // own `id` (`fc_…`) does not.
    let id = text("call_id");
    if id.is_empty() {
        return Err(Failure::permanent(
            "The model made a tool call with no call_id",
        ));
    }
    Ok(ToolCall {
        id: id.into(),
        kind: "function".into(),
        function: Function {
            name: text("name").into(),
            arguments: text("arguments").into(),
        },
    })
}

/// Everything a reply is assembled from, whether it arrived whole or in events.
#[derive(Default)]
struct Parts {
    content: String,
    reasoning: String,
    /// Encrypted reasoning items keyed by `output_index` to preserve exact
    /// interleaved order alongside messages and tool calls.
    items: BTreeMap<u64, Value>,
    /// Assistant message text keyed by `output_index`.
    messages: BTreeMap<u64, String>,
    calls: BTreeMap<u64, ToolCall>,
    thinking: bool,
    usage: Option<Usage>,
    /// The response ended `incomplete`; assembling it reports this.
    incomplete: Option<Failure>,
}

impl Parts {
    fn finish(mut self, emit: &mut dyn FnMut(Event)) -> std::result::Result<Reply, Failure> {
        // Reported even when the reply is then rejected: the agent sizes the
        // retry of a response cut off at the output limit from this prompt size.
        if let Some(usage) = &self.usage {
            emit(Event::Usage(usage.clone()));
        }
        if let Some(failure) = self.incomplete {
            return Err(failure);
        }
        let mut reasoning_vec = Vec::with_capacity(self.items.len());
        let mut reasoning_pos = HashMap::with_capacity(self.items.len());
        for (out_idx, item) in std::mem::take(&mut self.items) {
            reasoning_pos.insert(out_idx, reasoning_vec.len());
            reasoning_vec.push(item);
        }
        let mut tool_calls = Vec::with_capacity(self.calls.len());
        let mut call_pos = HashMap::with_capacity(self.calls.len());
        for (out_idx, call) in std::mem::take(&mut self.calls) {
            call_pos.insert(out_idx, tool_calls.len());
            tool_calls.push(call);
        }
        normalize_tool_calls(&mut tool_calls);

        let mut all_indices: Vec<u64> = reasoning_pos
            .keys()
            .chain(self.messages.keys())
            .chain(call_pos.keys())
            .copied()
            .collect();
        all_indices.sort_unstable();
        all_indices.dedup();
        let mut sequence = Vec::with_capacity(all_indices.len());
        for out_idx in all_indices {
            if let Some(&idx) = reasoning_pos.get(&out_idx) {
                sequence.push(json!({"type": "reasoning", "idx": idx}));
            }
            if let Some(text) = self.messages.get(&out_idx)
                && !text.is_empty()
            {
                sequence.push(json!({"type": "message", "text": text}));
            }
            if let Some(&idx) = call_pos.get(&out_idx) {
                sequence.push(json!({"type": "function_call", "idx": idx}));
            }
        }
        if self.messages.is_empty() && !self.content.is_empty() {
            sequence.push(json!({"type": "message", "text": self.content}));
        }

        let provider_state = (!reasoning_vec.is_empty()).then(|| ProviderState {
            api: Api::OpenAiResponses,
            model: None,
            endpoint: None,
            data: json!({"reasoning": reasoning_vec, "sequence": sequence}),
        });
        let message = Message {
            images: vec![],
            role: Role::Assistant,
            content: (!self.content.is_empty()).then_some(self.content),
            reasoning: (!self.reasoning.is_empty()).then_some(self.reasoning),
            tool_calls,
            tool_call_id: None,
            provider_state,
        };
        validate(&message, self.thinking).map_err(Failure::validation)?;
        Ok(Reply {
            message,
            usage: self.usage,
        })
    }
}

/// Decode a buffered (non-streaming) response.
pub(super) fn parse(
    value: &Value,
    emit: &mut dyn FnMut(Event),
) -> std::result::Result<Reply, Failure> {
    check_error_field("OpenAI", value)?;
    let mut parts = Parts {
        usage: value.get("usage").and_then(parse_usage),
        ..Parts::default()
    };
    match value.get("status").and_then(Value::as_str) {
        Some("completed") => {}
        Some("incomplete") => parts.incomplete = Some(incomplete(value)),
        Some("in_progress" | "queued") | None => {
            return Err(Failure::transient("The response did not finish"));
        }
        Some(other) => {
            return Err(Failure::permanent(format!(
                "The response did not complete (status: {other})"
            )));
        }
    }
    for (index, item) in value["output"].as_array().into_iter().flatten().enumerate() {
        let out_idx = index as u64;
        match item["type"].as_str() {
            Some("reasoning") => {
                parts.thinking = true;
                let text = reasoning_text(item);
                if !text.is_empty() {
                    parts.reasoning.push_str(&text);
                }
                parts.items.insert(out_idx, item.clone());
            }
            Some("message") => {
                let mut msg_text = String::new();
                for part in item["content"].as_array().into_iter().flatten() {
                    let text = match part["type"].as_str() {
                        Some("output_text") => part["text"].as_str(),
                        Some("refusal") => part["refusal"].as_str(),
                        _ => None,
                    };
                    if let Some(text) = text.filter(|t| !t.is_empty()) {
                        parts.content.push_str(text);
                        msg_text.push_str(text);
                    }
                }
                if !msg_text.is_empty() {
                    parts.messages.insert(out_idx, msg_text);
                }
            }
            Some("function_call") => {
                if parts.calls.len() >= MAX_TOOL_CALLS {
                    return Err(Failure::permanent("Too many tool calls"));
                }
                parts.calls.insert(out_idx, function_call(item)?);
            }
            _ => {}
        }
    }
    let reply = parts.finish(emit)?;
    if let Some(text) = reply.message.reasoning.as_deref().filter(|t| !t.is_empty()) {
        emit(Event::Activity(Activity::Thinking));
        emit(Event::Reasoning(text.to_owned()));
    }
    if let Some(text) = reply.message.content.as_deref().filter(|t| !t.is_empty()) {
        emit(Event::Delta(text.to_owned()));
    }
    Ok(reply)
}

/// Stack-only index key for deduplicating streamed `.delta` / `.done` parts
/// without formatting strings on every token delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PartIndices {
    output_index: Option<u64>,
    content_index: Option<u64>,
    summary_index: Option<u64>,
}

/// Accumulates a streamed response. Deltas are what the user sees; the final
/// `output_item.done` events carry the whole reasoning items and call arguments.
#[derive(Default)]
struct StreamState {
    parts: Parts,
    /// Output index of each item id, for events that name only the id.
    index_of: HashMap<String, u64>,
    /// Items/parts whose text arrived in deltas, so their `.done` repeats nothing.
    streamed: HashMap<PartIndices, Vec<Option<String>>>,
    /// Output indices of reasoning items whose readable text was already emitted.
    streamed_reasoning: HashSet<u64>,
    preparing_tools: bool,
}

impl StreamState {
    fn index(&mut self, event: &Value) -> std::result::Result<u64, Failure> {
        let id = event["item_id"].as_str();
        if let Some(index) = event["output_index"].as_u64() {
            if let Some(id) = id
                && self.index_of.get(id) != Some(&index)
            {
                self.index_of.insert(id.to_owned(), index);
            }
            return Ok(index);
        }
        id.and_then(|id| self.index_of.get(id).copied())
            .ok_or_else(|| Failure::permanent("Response event names no output item"))
    }

    fn part_key(event: &Value) -> (PartIndices, Option<&str>) {
        (
            PartIndices {
                output_index: event["output_index"].as_u64(),
                content_index: event["content_index"].as_u64(),
                summary_index: event["summary_index"].as_u64(),
            },
            event["item_id"].as_str(),
        )
    }

    fn mark_streamed(&mut self, event: &Value) {
        let (indices, item_id) = Self::part_key(event);
        let ids = self.streamed.entry(indices).or_default();
        if !ids.iter().any(|existing| existing.as_deref() == item_id) {
            ids.push(item_id.map(str::to_owned));
        }
    }

    fn has_streamed(&self, event: &Value) -> bool {
        let (indices, item_id) = Self::part_key(event);
        self.streamed
            .get(&indices)
            .is_some_and(|ids| ids.iter().any(|existing| existing.as_deref() == item_id))
    }

    fn call(
        &mut self,
        index: u64,
        emit: &mut dyn FnMut(Event),
    ) -> std::result::Result<&mut ToolCall, Failure> {
        if !self.parts.calls.contains_key(&index) && self.parts.calls.len() >= MAX_TOOL_CALLS {
            return Err(Failure::permanent("Too many tool calls"));
        }
        if !self.preparing_tools {
            self.preparing_tools = true;
            emit(Event::Activity(Activity::PreparingTools));
        }
        Ok(self.parts.calls.entry(index).or_insert_with(|| ToolCall {
            id: String::new(),
            kind: "function".into(),
            function: Function::default(),
        }))
    }

    fn progress(&self, emit: &mut dyn FnMut(Event)) {
        emit_tool_progress(&self.parts.calls, emit);
    }

    fn reasoning(&mut self, text: &str, emit: &mut dyn FnMut(Event)) {
        if !self.parts.thinking {
            self.parts.thinking = true;
            emit(Event::Activity(Activity::Thinking));
        }
        self.parts.reasoning.push_str(text);
        emit(Event::Reasoning(text.to_owned()));
    }

    fn process_event(
        &mut self,
        event: &str,
        emit: &mut dyn FnMut(Event),
    ) -> std::result::Result<Progress, Failure> {
        let value: Value = serde_json::from_str(event)
            .map_err(|e| Failure::permanent(format!("Invalid SSE JSON: {e}")))?;
        match value["type"].as_str() {
            // The error event carries `code` and `message` at its top level.
            Some("error") => {
                let error_obj = value
                    .get("error")
                    .filter(|error| !error.is_null())
                    .cloned()
                    .unwrap_or_else(|| json!({"code": value["code"], "message": value["message"]}));
                return Err(in_stream_error("OpenAI", &error_obj));
            }
            Some("response.failed") => {
                return Err(in_stream_error("OpenAI", &value["response"]["error"]));
            }
            Some("response.completed") => {
                if let Some(u) = parse_usage(&value["response"]["usage"]) {
                    self.parts.usage.get_or_insert_with(Usage::default).merge(u);
                }
                return Ok(Progress::Terminal);
            }
            Some("response.incomplete") => {
                if let Some(u) = parse_usage(&value["response"]["usage"]) {
                    self.parts.usage.get_or_insert_with(Usage::default).merge(u);
                }
                self.parts.incomplete = Some(incomplete(&value["response"]));
                return Ok(Progress::Terminal);
            }
            Some("response.output_item.added") => {
                let index = self.index(&value)?;
                let item = &value["item"];
                if let Some(id) = item["id"].as_str()
                    && self.index_of.get(id) != Some(&index)
                {
                    self.index_of.insert(id.to_owned(), index);
                }
                match item["type"].as_str() {
                    Some("reasoning") if !self.parts.thinking => {
                        self.parts.thinking = true;
                        emit(Event::Activity(Activity::Thinking));
                    }
                    Some("function_call") => {
                        // Whole once the item is done; named already so a
                        // response that never says so still dispatches.
                        *self.call(index, emit)? = function_call(item)?;
                    }
                    _ => {}
                }
            }
            Some("response.output_text.delta" | "response.refusal.delta") => {
                if let Some(delta) = value["delta"].as_str().filter(|d| !d.is_empty()) {
                    self.mark_streamed(&value);
                    if let Ok(index) = self.index(&value) {
                        self.parts
                            .messages
                            .entry(index)
                            .or_default()
                            .push_str(delta);
                    }
                    self.parts.content.push_str(delta);
                    emit(Event::Delta(delta.to_owned()));
                }
            }
            Some("response.output_text.done") => {
                if let Some(text) = value["text"].as_str().filter(|t| !t.is_empty())
                    && !self.has_streamed(&value)
                {
                    if let Ok(index) = self.index(&value) {
                        self.parts.messages.entry(index).or_default().push_str(text);
                    }
                    self.parts.content.push_str(text);
                    emit(Event::Delta(text.to_owned()));
                }
            }
            Some("response.refusal.done") => {
                if let Some(text) = value["refusal"]
                    .as_str()
                    .or_else(|| value["text"].as_str())
                    .filter(|t| !t.is_empty())
                    && !self.has_streamed(&value)
                {
                    if let Ok(index) = self.index(&value) {
                        self.parts.messages.entry(index).or_default().push_str(text);
                    }
                    self.parts.content.push_str(text);
                    emit(Event::Delta(text.to_owned()));
                }
            }
            Some("response.reasoning_summary_text.delta" | "response.reasoning_text.delta") => {
                if let Some(delta) = value["delta"].as_str().filter(|d| !d.is_empty()) {
                    self.mark_streamed(&value);
                    if let Ok(index) = self.index(&value) {
                        self.streamed_reasoning.insert(index);
                    }
                    self.reasoning(delta, emit);
                }
            }
            Some("response.reasoning_summary_text.done" | "response.reasoning_text.done") => {
                if let Some(text) = value["text"].as_str().filter(|t| !t.is_empty())
                    && !self.has_streamed(&value)
                {
                    if let Ok(index) = self.index(&value) {
                        self.streamed_reasoning.insert(index);
                    }
                    self.reasoning(text, emit);
                }
            }
            Some("response.function_call_arguments.delta") => {
                if let Some(delta) = value["delta"].as_str() {
                    let index = self.index(&value)?;
                    self.call(index, emit)?.function.arguments.push_str(delta);
                    self.progress(emit);
                }
            }
            Some("response.output_item.done") => {
                let item = &value["item"];
                match item["type"].as_str() {
                    Some("reasoning") => {
                        let fallback = self
                            .parts
                            .items
                            .keys()
                            .chain(self.parts.messages.keys())
                            .chain(self.parts.calls.keys())
                            .max()
                            .map_or(0, |max_idx| max_idx.saturating_add(1));
                        let index = self.index(&value).unwrap_or(fallback);
                        if !self.streamed_reasoning.contains(&index) {
                            let text = reasoning_text(item);
                            if !text.is_empty() {
                                self.streamed_reasoning.insert(index);
                                self.reasoning(&text, emit);
                            }
                        }
                        if !self.parts.thinking {
                            self.parts.thinking = true;
                            emit(Event::Activity(Activity::Thinking));
                        }
                        self.parts.items.insert(index, item.clone());
                    }
                    Some("function_call") => {
                        let index = self.index(&value)?;
                        *self.call(index, emit)? = function_call(item)?;
                        self.progress(emit);
                    }
                    _ => {}
                }
            }
            _ => {
                check_error_field("OpenAI", &value)?;
            }
        }
        Ok(Progress::Streaming)
    }
}

/// Decode a streamed response.
pub(super) async fn stream(
    response: reqwest::Response,
    emit: &mut dyn FnMut(Event),
) -> std::result::Result<Reply, Failure> {
    let mut state = StreamState::default();
    let progress = read_events(response, |event| state.process_event(event, emit)).await?;
    if progress < Progress::Terminal {
        return Err(Failure::transient(
            "Connection ended before the generation completed",
        ));
    }
    state.parts.finish(emit)
}

/// Whether reasoning is effectively on for the Responses API given `model`,
/// configured `effort`, and `extra_body`. Shared by `encode()` and
/// `DESCRIPTOR.reasoning_on` so request notes and wire encoding never disagree.
fn effective_reasoning_on(
    model: &str,
    effort: Option<ReasoningEffort>,
    extra_body: &std::collections::BTreeMap<String, Value>,
) -> bool {
    let wire = match extra_body.get("reasoning") {
        Some(reasoning) => reasoning.get("effort").and_then(Value::as_str),
        None => match effort::responses(model, effort, false) {
            effort::Responses::Effort(level) => Some(level),
            _ => None,
        },
    };
    effort::openai_reasoning_on(model, wire)
}

/// How Responses carries a reasoning level and which sampling fields it takes:
/// no `top_k`, `min_p` or penalties exist on this wire.
pub(super) const DESCRIPTOR: Descriptor = Descriptor {
    extra_body_replaces: Some("reasoning"),
    unsupported_sampling: &["top_k", "min_p", "presence_penalty", "frequency_penalty"],
    rejected_sampling: effort::rejected_by_reasoning_family,
    rejection_why: |model| format!("{model} reasons and rejects them"),
    reasoning_on: |model, effort, _, extra_body| effective_reasoning_on(model, effort, extra_body),
    effort_note: |model, level, _| {
        (effort::responses(model, Some(level), false) == effort::Responses::NotReasoning)
            .then(|| effort::ignored(level, "this model does not reason"))
    },
    describe: describe_effort,
    budget: |_, _, _, _| Err("the Responses API takes an effort, not a token budget".into()),
};

fn describe_effort(model: &str, effort: ReasoningEffort, _max_output_tokens: usize) -> String {
    match effort::responses(model, Some(effort), false) {
        effort::Responses::NotReasoning => format!("no effect: {model} does not reason"),
        effort::Responses::NotRequested | effort::Responses::ModelDefault => {
            "uses the model's own default".into()
        }
        effort::Responses::Effort("none") => {
            "sends reasoning.effort=\"none\", which turns reasoning off".into()
        }
        effort::Responses::Effort(level) => {
            format!(
                "sends reasoning.effort=\"{level}\"{}",
                effort::clamped(effort, level)
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::{Profile, ReasoningEffort};

    fn runtime(model: &str, effort: Option<ReasoningEffort>) -> SessionRuntimeConfig {
        SessionRuntimeConfig::from(&Profile {
            api: Api::OpenAiResponses,
            base_url: "https://api.openai.com/v1".into(),
            model: model.into(),
            reasoning_effort: effort,
            ..Profile::default()
        })
    }

    fn options() -> Options {
        Options {
            max_output_tokens: 4096,
            json_mode: false,
            suppress_thinking: false,
            llama_cpp: false,
        }
    }

    fn body(config: &SessionRuntimeConfig, messages: &[Message], tools: &[Value]) -> Value {
        encode(config, messages, tools, &options()).unwrap().body
    }

    fn user() -> [Message; 1] {
        [Message::text(Role::User, "hi")]
    }

    fn tool() -> Value {
        json!({"type": "function", "function": {
            "name": "read_file", "description": "Read", "parameters": {"type": "object", "properties": {"p": {"type": "string"}}}
        }})
    }

    #[test]
    fn a_request_is_stateless_and_asks_for_the_reasoning_to_come_back() {
        let sent = body(&runtime("o3", Some(ReasoningEffort::High)), &user(), &[]);
        assert_eq!(sent["store"], false);
        assert_eq!(sent["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(
            sent["reasoning"],
            json!({"effort": "high", "summary": "auto"})
        );
        assert_eq!(sent["max_output_tokens"], 4096);
        // A reasoning model with no level keeps its own default but still reasons visibly.
        let default = body(&runtime("o3", None), &user(), &[]);
        assert_eq!(default["reasoning"], json!({"summary": "auto"}));
    }

    #[test]
    fn none_really_turns_reasoning_off_where_the_model_has_it_and_clamps_where_not() {
        let effort = |model: &str| {
            body(&runtime(model, Some(ReasoningEffort::None)), &user(), &[])["reasoning"].clone()
        };
        assert_eq!(effort("gpt-5.1"), json!({"effort": "none"}));
        assert_eq!(effort("o3")["effort"], "low");
        assert_eq!(effort("gpt-5")["effort"], "minimal");
        // A model that does not reason is sent nothing about it.
        let plain = body(
            &runtime("gpt-4.1", Some(ReasoningEffort::High)),
            &user(),
            &[],
        );
        assert!(plain.get("reasoning").is_none() && plain.get("include").is_none());
    }

    #[test]
    fn reasoning_is_sent_only_for_an_effort_or_a_reasoning_family() {
        // No effort: a family reasons by itself and the items are asked for;
        // anything else is sent nothing about reasoning.
        for model in ["o3", "gpt-5", "gpt-5.1-codex", "codex-mini-latest"] {
            let sent = body(&runtime(model, None), &user(), &[]);
            assert_eq!(sent["reasoning"], json!({"summary": "auto"}), "{model}");
            assert!(sent.get("include").is_some(), "{model}");
        }
        for model in [
            "chatgpt-4o-latest",
            "gpt-5-chat-latest",
            "gpt-4.1",
            "qwen3-32b",
            "some-gateway-model",
        ] {
            let sent = body(&runtime(model, None), &user(), &[]);
            assert!(sent.get("reasoning").is_none(), "{model}");
            assert!(sent.get("include").is_none(), "{model}");
        }
        // An effort is the user's opt-in, for a model that can take it.
        let opted = body(
            &runtime("qwen3-32b", Some(ReasoningEffort::High)),
            &user(),
            &[],
        );
        assert_eq!(opted["reasoning"]["effort"], "high");
        let chat = body(
            &runtime("gpt-5-chat-latest", Some(ReasoningEffort::High)),
            &user(),
            &[],
        );
        assert!(chat.get("reasoning").is_none());
        // A derived request switches reasoning off only where the model reasons.
        let derived = Options {
            suppress_thinking: true,
            ..options()
        };
        let sent = encode(&runtime("qwen3-32b", None), &user(), &[], &derived)
            .unwrap()
            .body;
        assert!(sent.get("reasoning").is_none());
    }

    #[test]
    fn sampling_is_kept_where_responses_accepts_it_and_dropped_where_it_is_rejected() {
        let sampled = |model: &str, effort| {
            let mut config = runtime(model, effort);
            config.completion.temperature = Some(0.7);
            config.completion.top_p = Some(0.9);
            config.completion.presence_penalty = Some(0.5);
            config.completion.frequency_penalty = Some(0.5);
            config.completion.min_p = Some(0.1);
            encode(&config, &user(), &[], &options()).unwrap()
        };
        // A reasoning family without an effort set still reasons: dropped.
        let family = sampled("o3", None);
        for key in [
            "temperature",
            "top_p",
            "presence_penalty",
            "frequency_penalty",
            "min_p",
        ] {
            assert!(family.body.get(key).is_none(), "{key}");
        }
        // A model that is not a reasoning family keeps it, effort or not.
        for effort in [None, Some(ReasoningEffort::High)] {
            let kept = sampled("qwen3-32b", effort);
            assert_eq!(kept.body["temperature"], 0.7);
            assert_eq!(kept.body["top_p"], 0.9);
        }
        assert_eq!(sampled("gpt-5-chat-latest", None).body["temperature"], 0.7);
        // `gpt-5.1` defaults to no reasoning, so with no effort set it takes
        // sampling; with one it does not.
        assert_eq!(sampled("gpt-5.1", None).body["temperature"], 0.7);
        assert!(
            sampled("gpt-5.1", Some(ReasoningEffort::Low))
                .body
                .get("temperature")
                .is_none()
        );
        // A look-alike id is not a family, so it keeps sampling and gets no `reasoning`.
        for model in ["o1-like-local", "o200k", "o3pro-local"] {
            let kept = sampled(model, None);
            assert_eq!(kept.body["temperature"], 0.7, "{model}");
            assert!(kept.body.get("reasoning").is_none(), "{model}");
        }
    }

    #[test]
    fn a_derived_request_asks_for_no_reasoning() {
        let options = Options {
            suppress_thinking: true,
            ..options()
        };
        let request = encode(
            &runtime("gpt-5.1", Some(ReasoningEffort::High)),
            &user(),
            &[],
            &options,
        )
        .unwrap();
        assert_eq!(request.body["reasoning"], json!({"effort": "none"}));
    }

    #[test]
    fn sampling_is_dropped_exactly_when_the_final_body_reasons() {
        let sampled = |model: &str, effort, extra: Option<Value>| {
            let mut config = runtime(model, effort);
            config.completion.temperature = Some(0.7);
            config.completion.top_p = Some(0.9);
            if let Some(reasoning) = extra {
                config.extra_body.insert("reasoning".into(), reasoning);
            }
            body(&config, &user(), &[])
        };
        let on = sampled("o3", Some(ReasoningEffort::High), None);
        assert!(on.get("temperature").is_none() && on.get("top_p").is_none());
        // Off, or a model that does not reason: sampling stays.
        for (model, effort) in [("gpt-5.1", Some(ReasoningEffort::None)), ("gpt-4.1", None)] {
            let kept = sampled(model, effort, None);
            assert_eq!(
                (kept["temperature"].clone(), kept["top_p"].clone()),
                (json!(0.7), json!(0.9)),
                "{model}"
            );
        }
        // The user's own reasoning object decides, not the level.
        let user_on = sampled(
            "gpt-5.1",
            Some(ReasoningEffort::None),
            Some(json!({"effort": "low"})),
        );
        assert!(user_on.get("temperature").is_none());
        let user_off = sampled(
            "o3",
            Some(ReasoningEffort::High),
            Some(json!({"effort": "none"})),
        );
        assert_eq!(user_off["temperature"], 0.7);
    }

    #[test]
    fn tool_choice_none_sends_a_string_only_beside_tools() {
        let mut config = runtime("o3", None);
        assert!(
            body(&config, &user(), &[tool()])
                .get("tool_choice")
                .is_none()
        );
        config.tool_choice = ToolChoice::None;
        assert_eq!(body(&config, &user(), &[tool()])["tool_choice"], "none");
        let bare = body(&config, &user(), &[]);
        assert!(bare.get("tool_choice").is_none() && bare.get("tools").is_none());
    }

    #[test]
    fn extra_body_cannot_replace_what_the_request_sets_itself() {
        use crate::protocol::Protocol;
        for key in [
            "input",
            "instructions",
            "max_output_tokens",
            "store",
            "previous_response_id",
            "include",
            "tool_choice",
        ] {
            let mut config = runtime("o3", None);
            config.extra_body.insert(key.into(), json!(1));
            let error = Protocol::OpenAiResponses
                .encode(&config, &user(), &[], &options())
                .err()
                .unwrap_or_else(|| panic!("{key} accepted"))
                .to_string();
            assert!(error.contains(key), "{error}");
        }
    }

    fn reasoning_turn() -> Message {
        Message {
            provider_state: Some(ProviderState {
                api: Api::OpenAiResponses,
                model: Some("o3".into()),
                endpoint: Some(runtime("o3", None).endpoint),
                data: json!({"reasoning": [{"type": "reasoning", "id": "rs_1", "encrypted_content": "ENC", "summary": []}]}),
            }),
            tool_calls: vec![ToolCall {
                id: "call_1".into(),
                kind: "function".into(),
                function: Function {
                    name: "read_file".into(),
                    arguments: "{}".into(),
                },
            }],
            ..Message::text(Role::Assistant, "Reading.")
        }
    }

    #[test]
    fn history_is_replayed_with_its_reasoning_items_first_and_the_call_ids_paired() {
        let messages = [
            Message::text(Role::System, "Be brief."),
            Message::text(Role::User, "go"),
            reasoning_turn(),
            Message::tool("call_1", "contents".into()),
        ];
        let body = body(&runtime("o3", None), &messages, &[]);
        assert_eq!(body["instructions"], "Be brief.");
        let kinds: Vec<&str> = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "message",
                "reasoning",
                "message",
                "function_call",
                "function_call_output"
            ]
        );
        assert_eq!(body["input"][1]["encrypted_content"], "ENC");
        assert_eq!(body["input"][3]["call_id"], "call_1");
        assert_eq!(body["input"][4]["call_id"], "call_1");
    }

    #[test]
    fn another_apis_state_is_not_replayed_and_a_result_needs_its_call_id() {
        let mut turn = reasoning_turn();
        turn.provider_state.as_mut().unwrap().api = Api::Gemini;
        let sent = body(
            &runtime("o3", None),
            &[Message::text(Role::User, "go"), turn],
            &[],
        )
        .to_string();
        assert!(!sent.contains("ENC"));
        let orphan = Message {
            tool_call_id: None,
            ..Message::text(Role::Tool, "orphan-output")
        };
        let encoded = body(&runtime("o3", None), &[orphan], &[]).to_string();
        assert!(!encoded.contains("function_call_output"), "{encoded}");
        assert!(encoded.contains("orphan-output"), "{encoded}");
        assert!(
            encoded.contains("no longer in the conversation"),
            "{encoded}"
        );
    }

    #[test]
    fn reasoning_history_strip_keeps_provider_state_and_send_changes_nothing_here() {
        use builder_config::ReasoningHistory;
        let messages = [Message::text(Role::User, "go"), reasoning_turn()];
        for history in [ReasoningHistory::Strip, ReasoningHistory::Send] {
            let mut config = runtime("o3", None);
            config.reasoning_history = history;
            let sent = body(&config, &messages, &[]).to_string();
            assert!(sent.contains("ENC"), "{history:?}: the API needs it back");
        }
    }

    #[test]
    fn encrypted_reasoning_is_not_replayed_to_another_model_on_the_same_api() {
        let messages = [Message::text(Role::User, "go"), reasoning_turn()];
        // Made by `o3`: replayed to `o3`, never to `gpt-5` after a `/model`.
        assert!(
            body(&runtime("o3", None), &messages, &[])
                .to_string()
                .contains("ENC")
        );
        let after = body(&runtime("gpt-5", None), &messages, &[]).to_string();
        assert!(!after.contains("ENC"), "{after}");
        // The reply is still there, only its opaque state stays behind.
        assert!(after.contains("Reading."));
    }

    #[test]
    fn a_reply_keeps_the_encrypted_items_in_its_provider_state() {
        let reply = parse(
            &json!({"status": "completed", "output": [
                {"type": "reasoning", "id": "rs_1", "encrypted_content": "ENC", "summary": [{"type": "summary_text", "text": "Checking."}]},
                {"type": "message", "content": [{"type": "output_text", "text": "Running."}]},
                {"type": "function_call", "call_id": "call_abc", "id": "fc_9", "name": "pwd", "arguments": ""}
            ], "usage": {"input_tokens": 120, "output_tokens": 35, "input_tokens_details": {"cached_tokens": 80}}}),
            &mut |_| {},
        )
        .unwrap();
        let message = reply.message;
        assert_eq!(message.reasoning.as_deref(), Some("Checking."));
        assert_eq!(message.tool_calls[0].id, "call_abc");
        assert_eq!(message.tool_calls[0].function.arguments, "{}");
        assert_eq!(
            message.provider_state.as_ref().unwrap().data["reasoning"][0]["encrypted_content"],
            "ENC"
        );
        let usage = reply.usage.unwrap();
        assert_eq!(
            (
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.cached_tokens
            ),
            (Some(120), Some(35), Some(80))
        );
    }

    #[test]
    fn a_call_with_no_call_id_is_refused_rather_than_paired_with_the_item_id() {
        let failure = parse(
            &json!({"status": "completed", "output": [{"type": "function_call", "id": "fc_1", "name": "pwd", "arguments": "{}"}]}),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(!failure.retry && failure.reason.contains("call_id"));
    }

    #[test]
    fn an_incomplete_response_still_reports_its_usage() {
        let mut usage = None;
        let failure = parse(
            &json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"},
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "cut"}]}],
                "usage": {"input_tokens": 900, "output_tokens": 4096}}),
            &mut |event| {
                if let Event::Usage(u) = event {
                    usage = Some(u);
                }
            },
        )
        .unwrap_err();
        assert!(failure.output_limit);
        assert_eq!(usage.unwrap().prompt_tokens, Some(900));
        let filtered = parse(
            &json!({"status": "incomplete", "incomplete_details": {"reason": "content_filter"}}),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(!filtered.output_limit && !filtered.retry);
    }

    fn stream_events(events: &[Value]) -> (Result<Reply, Failure>, Vec<Event>) {
        let mut state = StreamState::default();
        let mut seen = Vec::new();
        let mut progress = Progress::Streaming;
        for event in events {
            progress = match state.process_event(&event.to_string(), &mut |e| seen.push(e)) {
                Ok(progress) => progress,
                Err(failure) => return (Err(failure), seen),
            };
            if progress == Progress::Terminal {
                break;
            }
        }
        assert_eq!(progress, Progress::Terminal, "the events end the response");
        let reply = state.parts.finish(&mut |e| seen.push(e));
        (reply, seen)
    }

    #[test]
    fn a_stream_assembles_text_reasoning_items_and_streamed_call_arguments() {
        let (reply, events) = stream_events(&[
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "reasoning", "id": "rs_1"}}),
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "item_id": "rs_1", "delta": "think "}),
            json!({"type": "response.reasoning_summary_text.done", "output_index": 0, "item_id": "rs_1", "text": "think "}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "reasoning", "id": "rs_1", "encrypted_content": "ENC", "summary": []}}),
            json!({"type": "response.output_text.delta", "output_index": 1, "item_id": "msg_1", "delta": "Hello "}),
            json!({"type": "response.output_text.delta", "output_index": 1, "item_id": "msg_1", "delta": "world"}),
            json!({"type": "response.output_text.done", "output_index": 1, "item_id": "msg_1", "text": "Hello world"}),
            json!({"type": "response.output_item.added", "output_index": 2, "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "ls", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 2, "item_id": "fc_1", "delta": "{\"path\":"}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "delta": "\".\"}"}),
            json!({"type": "response.output_item.done", "output_index": 2, "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "ls", "arguments": "{\"path\":\".\"}"}}),
            json!({"type": "response.completed", "response": {"usage": {"input_tokens": 50, "output_tokens": 12}}}),
        ]);
        let reply = reply.unwrap();
        let text = |wanted: fn(&Event) -> Option<&str>| -> String {
            events.iter().filter_map(wanted).collect()
        };
        assert_eq!(
            text(|e| if let Event::Delta(t) = e {
                Some(t)
            } else {
                None
            }),
            "Hello world"
        );
        assert_eq!(
            text(|e| if let Event::Reasoning(t) = e {
                Some(t)
            } else {
                None
            }),
            "think "
        );
        assert_eq!(
            reply.message.tool_calls[0].function.arguments,
            r#"{"path":"."}"#
        );
        assert_eq!(reply.message.tool_calls[0].id, "call_1");
        assert!(reply.message.provider_state.is_some());
        assert_eq!(reply.usage.unwrap().prompt_tokens, Some(50));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::Usage(_)))
                .count(),
            1
        );
    }

    #[test]
    fn a_stream_that_only_sends_done_events_still_shows_the_text() {
        let (reply, _) = stream_events(&[
            json!({"type": "response.output_text.done", "output_index": 0, "item_id": "m", "text": "whole"}),
            json!({"type": "response.completed", "response": {}}),
        ]);
        assert_eq!(reply.unwrap().message.content.as_deref(), Some("whole"));
    }

    #[test]
    fn a_stream_that_ends_incomplete_reports_usage_then_the_limit() {
        let (reply, events) = stream_events(&[
            json!({"type": "response.output_text.delta", "output_index": 0, "item_id": "m", "delta": "cut"}),
            json!({"type": "response.incomplete", "response": {"incomplete_details": {"reason": "max_output_tokens"}, "usage": {"input_tokens": 70, "output_tokens": 4096}}}),
        ]);
        assert!(reply.unwrap_err().output_limit);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Usage(u) if u.prompt_tokens == Some(70)))
        );
    }

    #[test]
    fn a_stream_error_event_keeps_the_servers_message() {
        let (reply, _) = stream_events(&[
            json!({"type": "error", "code": "invalid_api_key", "message": "Incorrect key provided"}),
        ]);
        let failure = reply.unwrap_err();
        assert!(!failure.retry);
        assert!(failure.reason.contains("invalid_api_key"), "{failure:?}");
        assert!(
            failure.reason.contains("Incorrect key provided"),
            "{failure:?}"
        );
    }

    #[test]
    fn stream_error_events_classify_through_the_shared_rule() {
        for (event, retry) in [
            (
                json!({"type": "error", "code": "rate_limit_exceeded", "message": "slow down"}),
                true,
            ),
            (json!({"type": "error", "code": "server_error"}), true),
            (json!({"type": "error", "code": "invalid_api_key"}), false),
            (
                json!({"type": "response.failed", "response": {"error": {"code": "server_error", "message": "x"}}}),
                true,
            ),
            (
                json!({"type": "response.failed", "response": {"error": {"code": "context_length_exceeded"}}}),
                false,
            ),
        ] {
            let (reply, _) = stream_events(std::slice::from_ref(&event));
            assert_eq!(reply.unwrap_err().retry, retry, "{event}");
        }
    }

    #[test]
    fn prompt_cache_key_is_forwarded_when_present() {
        let mut config = runtime("o3", Some(ReasoningEffort::High));
        assert!(
            body(&config, &user(), &[])
                .get("prompt_cache_key")
                .is_none()
        );
        config.prompt_cache_key = Some("builder-session-123".into());
        assert_eq!(
            body(&config, &user(), &[])["prompt_cache_key"],
            "builder-session-123"
        );
    }

    #[test]
    fn interleaved_reasoning_message_and_function_call_order_is_preserved() {
        let response = json!({
            "status": "completed",
            "output": [
                {"type": "reasoning", "id": "rs_1", "encrypted_content": "ENC_1", "summary": [{"type": "summary_text", "text": "first "}]},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Checking file."}]},
                {"type": "function_call", "call_id": "call_1", "name": "read_file", "arguments": "{\"path\":\"a.rs\"}"},
                {"type": "reasoning", "id": "rs_2", "encrypted_content": "ENC_2", "summary": [{"type": "summary_text", "text": "second"}]},
                {"type": "function_call", "call_id": "call_2", "name": "read_file", "arguments": "{\"path\":\"b.rs\"}"}
            ]
        });
        let mut msg = parse(&response, &mut |_| {}).unwrap().message;
        let config = runtime("o3", Some(ReasoningEffort::High));
        crate::protocol::stamp_state(&mut msg, &config);
        let history = [
            Message::text(Role::User, "go"),
            msg,
            Message::tool("call_1", "a".into()),
            Message::tool("call_2", "b".into()),
        ];
        let encoded = body(&config, &history, &[]);
        let input = encoded["input"].as_array().unwrap();
        let types: Vec<&str> = input[1..6]
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            types,
            [
                "reasoning",
                "message",
                "function_call",
                "reasoning",
                "function_call"
            ]
        );
        assert_eq!(input[1]["id"], "rs_1");
        assert_eq!(input[3]["call_id"], "call_1");
        assert_eq!(input[4]["id"], "rs_2");
        assert_eq!(input[5]["call_id"], "call_2");
    }

    #[test]
    fn streamed_unindexed_reasoning_and_text_never_collide_or_drop_items() {
        // Case 1: output_text.delta at index 0, function_call at index 1, then
        // reasoning done WITHOUT output_index -> fallback must use max+1 (2),
        // never colliding at 0 and dropping the message.
        let events = [
            json!({"type": "response.output_text.delta", "output_index": 0, "delta": "Checking."}),
            json!({"type": "response.output_item.added", "output_index": 1, "item": {"type": "function_call", "call_id": "c1", "name": "read_file", "arguments": ""}}),
            json!({"type": "response.output_item.done", "output_index": 1, "item": {"type": "function_call", "call_id": "c1", "name": "read_file", "arguments": "{\"path\":\"a.rs\"}"}}),
            json!({"type": "response.output_item.done", "item": {"type": "reasoning", "id": "rs_late", "encrypted_content": "ENC"}}),
            json!({"type": "response.completed", "response": {}}),
        ];
        let (reply, _) = stream_events(&events);
        let msg = reply.unwrap().message;
        let seq = msg.provider_state.as_ref().unwrap().data["sequence"]
            .as_array()
            .unwrap();
        let types: Vec<&str> = seq.iter().map(|s| s["type"].as_str().unwrap()).collect();
        assert_eq!(types, ["message", "function_call", "reasoning"]);

        // Case 2: unindexed text delta (no output_index) alongside reasoning ->
        // fallback message entry must still appear in sequence.
        let unindexed_text_events = [
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "reasoning", "id": "rs_0", "encrypted_content": "ENC"}}),
            json!({"type": "response.output_text.delta", "delta": "Unindexed hello."}),
            json!({"type": "response.completed", "response": {}}),
        ];
        let (reply2, _) = stream_events(&unindexed_text_events);
        let msg2 = reply2.unwrap().message;
        let seq2 = msg2.provider_state.as_ref().unwrap().data["sequence"]
            .as_array()
            .unwrap();
        assert_eq!(seq2.len(), 2);
        assert_eq!(seq2[0]["type"], "reasoning");
        assert_eq!(seq2[1]["type"], "message");
        assert_eq!(seq2[1]["text"], "Unindexed hello.");
    }

    #[test]
    fn parse_rejects_missing_in_progress_and_queued_statuses() {
        for payload in [
            json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": "partial"}]}]}),
            json!({"status": "in_progress", "output": []}),
            json!({"status": "queued", "output": []}),
        ] {
            let failure = parse(&payload, &mut |_| {}).unwrap_err();
            assert!(failure.retry, "expected transient failure for {payload}");
        }
    }

    #[test]
    fn stream_handles_refusals_multi_content_indices_and_done_only_reasoning() {
        // Refusal deltas and done fallback.
        let (reply, _) = stream_events(&[
            json!({"type": "response.refusal.delta", "output_index": 0, "item_id": "m1", "content_index": 0, "delta": "Cannot "}),
            json!({"type": "response.refusal.delta", "output_index": 0, "item_id": "m1", "content_index": 0, "delta": "comply."}),
            json!({"type": "response.refusal.done", "output_index": 0, "item_id": "m1", "content_index": 0, "refusal": "Cannot comply."}),
            json!({"type": "response.completed", "response": {}}),
        ]);
        assert_eq!(
            reply.unwrap().message.content.as_deref(),
            Some("Cannot comply.")
        );

        let (done_only_refusal, _) = stream_events(&[
            json!({"type": "response.refusal.done", "output_index": 0, "item_id": "m2", "content_index": 0, "refusal": "Declined."}),
            json!({"type": "response.completed", "response": {}}),
        ]);
        assert_eq!(
            done_only_refusal.unwrap().message.content.as_deref(),
            Some("Declined.")
        );

        // Two distinct content_index parts on the same item must not collide in dedup.
        let (multi_part, _) = stream_events(&[
            json!({"type": "response.output_text.delta", "output_index": 0, "item_id": "m3", "content_index": 0, "delta": "Part1 "}),
            json!({"type": "response.output_text.done", "output_index": 0, "item_id": "m3", "content_index": 0, "text": "Part1 "}),
            json!({"type": "response.output_text.done", "output_index": 0, "item_id": "m3", "content_index": 1, "text": "Part2"}),
            json!({"type": "response.completed", "response": {}}),
        ]);
        assert_eq!(
            multi_part.unwrap().message.content.as_deref(),
            Some("Part1 Part2")
        );

        // Done-only reasoning extracts summary text and marks thinking = true.
        let (done_reasoning, events) = stream_events(&[
            json!({"type": "response.output_item.done", "output_index": 0, "item": {
                "type": "reasoning",
                "id": "rs_done",
                "encrypted_content": "ENC",
                "summary": [{"type": "summary_text", "text": "Analyzed carefully."}]
            }}),
            json!({"type": "response.output_text.done", "output_index": 1, "item_id": "m4", "content_index": 0, "text": "Answer."}),
            json!({"type": "response.completed", "response": {}}),
        ]);
        let reply = done_reasoning.unwrap();
        assert_eq!(
            reply.message.reasoning.as_deref(),
            Some("Analyzed carefully.")
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Reasoning(text) if text == "Analyzed carefully."))
        );

        // Done-only reasoning with no visible answer classifies as reasoning-only (unusable), not empty.
        let (reasoning_only, _) = stream_events(&[
            json!({"type": "response.output_item.done", "output_index": 0, "item": {
                "type": "reasoning",
                "id": "rs_only",
                "encrypted_content": "ENC",
                "summary": [{"type": "summary_text", "text": "Still thinking"}]
            }}),
            json!({"type": "response.completed", "response": {}}),
        ]);
        let failure = reasoning_only.unwrap_err();
        assert!(failure.unusable.is_some(), "{failure:?}");
    }

    #[test]
    fn suppress_thinking_overrides_extra_body_reasoning_and_orphan_tool_degrades_to_text() {
        let suppressed = Options {
            suppress_thinking: true,
            ..options()
        };
        let mut reasoning_rt = runtime("gpt-5.1", Some(ReasoningEffort::High));
        reasoning_rt
            .extra_body
            .insert("reasoning".into(), json!({"effort": "high"}));
        let sent = encode(&reasoning_rt, &user(), &[], &suppressed)
            .unwrap()
            .body;
        assert_eq!(sent["reasoning"], json!({"effort": "none"}));

        let mut plain_rt = runtime("qwen3-32b", None);
        plain_rt
            .extra_body
            .insert("reasoning".into(), json!({"effort": "high"}));
        let sent_plain = encode(&plain_rt, &user(), &[], &suppressed).unwrap().body;
        assert!(sent_plain.get("reasoning").is_none(), "{sent_plain}");

        // A tool result with a non-empty id whose call is no longer in history degrades to user text.
        let orphan = body(
            &runtime("o3", None),
            &[
                Message::text(Role::User, "go"),
                Message::tool("ghost", "orphan-output".into()),
            ],
            &[],
        );
        let serialized = orphan.to_string();
        assert!(!serialized.contains("function_call_output"), "{serialized}");
        assert!(serialized.contains("orphan-output"), "{serialized}");
        assert!(
            serialized.contains("no longer in the conversation"),
            "{serialized}"
        );
    }

    #[test]
    fn descriptor_reasoning_on_matches_encode_with_extra_body_reasoning_overrides() {
        // 1. gpt-5.1 defaults to reasoning off, but extra_body.reasoning.effort = "high" turns it ON.
        let mut p_on = Profile {
            api: Api::OpenAiResponses,
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-5.1".into(),
            ..Profile::default()
        };
        p_on.completion.temperature = Some(0.6);
        p_on.extra_body
            .insert("reasoning".into(), json!({"effort": "high"}));
        let sent_on = body(&SessionRuntimeConfig::from(&p_on), &user(), &[]);
        assert!(sent_on.get("temperature").is_none(), "{sent_on}");
        assert!((DESCRIPTOR.reasoning_on)(
            "gpt-5.1",
            None,
            4096,
            &p_on.extra_body
        ));
        assert!(
            !effort::request_notes(
                p_on.api,
                &p_on.model,
                p_on.reasoning_effort,
                p_on.reasoning_budget_tokens,
                4096,
                &p_on.completion,
                &p_on.extra_body,
            )
            .is_empty(),
            "request_notes must report dropped temperature when extra_body.reasoning.effort turns reasoning on"
        );

        // 2. gpt-5.1 with effort = High, but extra_body.reasoning.effort = "none" turns it OFF.
        let mut p_off = Profile {
            api: Api::OpenAiResponses,
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-5.1".into(),
            reasoning_effort: Some(ReasoningEffort::High),
            ..Profile::default()
        };
        p_off.completion.temperature = Some(0.6);
        p_off
            .extra_body
            .insert("reasoning".into(), json!({"effort": "none"}));
        let sent_off = body(&SessionRuntimeConfig::from(&p_off), &user(), &[]);
        assert_eq!(sent_off["temperature"], json!(0.6));
        assert!(!(DESCRIPTOR.reasoning_on)(
            "gpt-5.1",
            Some(ReasoningEffort::High),
            4096,
            &p_off.extra_body
        ));
        assert!(
            effort::request_notes(
                p_off.api,
                &p_off.model,
                p_off.reasoning_effort,
                p_off.reasoning_budget_tokens,
                4096,
                &p_off.completion,
                &p_off.extra_body,
            )
            .is_empty(),
            "request_notes must agree with encode() when extra_body.reasoning.effort = none"
        );
    }
}
