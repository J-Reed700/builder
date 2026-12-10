//! OpenAI Responses API (`/responses`), selected by `api = "openai-responses"`.
//!
//! Requests are stateless: `store` is off, so nothing is kept on the server,
//! and the model's reasoning comes back as encrypted items
//! (`include: ["reasoning.encrypted_content"]`) that this protocol stores as
//! the turn's [`ProviderState`] and sends again with the history.
use super::{
    Descriptor, Options, Progress, Request, in_stream_error, normalize_tool_calls, read_events,
    split_system, tool_parts,
};
use crate::{
    Activity, Event, OutputLimit,
    endpoint::failure::Failure,
    protocol::effort,
    protocol::reply::{Reply, validate},
};
use anyhow::{Result, ensure};
use builder_core::config::{Api, ReasoningEffort, SessionRuntimeConfig, ToolChoice};
use builder_core::domain::protocol::{Function, Message, ProviderState, Role, ToolCall, Usage};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Reasoning items to send back, from the turn's stored state.
fn reasoning_items<'a>(
    message: &'a Message,
    runtime: &SessionRuntimeConfig,
) -> impl Iterator<Item = &'a Value> {
    message
        .provider_state_for(Api::OpenAiResponses, &runtime.model, &runtime.endpoint)
        .and_then(|data| data["reasoning"].as_array())
        .into_iter()
        .flatten()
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
                input.extend(reasoning_items(message, runtime).cloned());
                if let Some(text) = message.content.as_deref().filter(|t| !t.is_empty()) {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": text}],
                    }));
                }
                for call in &message.tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.function.name,
                        "arguments": call.function.arguments,
                    }));
                }
            }
            Role::Tool => {
                let id = message.tool_call_id.as_deref().unwrap_or_default();
                ensure!(!id.is_empty(), "A tool result has no tool_call_id");
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": id,
                    "output": message.content.as_deref().unwrap_or(""),
                }));
            }
        }
    }
    let prompt_bytes =
        serde_json::to_vec(&input)?.len() + instructions.as_deref().map_or(0, str::len);

    let mut body = json!({
        "model": runtime.model,
        "input": input,
        "stream": runtime.stream,
        "max_output_tokens": options.max_output_tokens,
        // A coding agent's conversation is not kept on the server.
        "store": false,
    });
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
    if reasoning.sends_reasoning() {
        // The items come back whatever the level, so the history can replay them.
        body["include"] = json!(["reasoning.encrypted_content"]);
        body["reasoning"] = match reasoning {
            effort::Responses::Effort("none") => json!({"effort": "none"}),
            effort::Responses::Effort(level) => json!({"effort": level, "summary": "auto"}),
            _ => json!({"summary": "auto"}),
        };
    }
    for (key, value) in &runtime.extra_body {
        body[key] = value.clone();
    }
    // Judged on the final body: reasoning is off only by an explicit `none`.
    let reasoning_on = effort::openai_reasoning_on(
        &runtime.model,
        body.get("reasoning")
            .and_then(|reasoning| reasoning.get("effort"))
            .and_then(Value::as_str),
    );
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
    /// Encrypted reasoning items to send back with the turn.
    items: Vec<Value>,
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
        let mut tool_calls: Vec<ToolCall> = std::mem::take(&mut self.calls).into_values().collect();
        normalize_tool_calls(&mut tool_calls);
        let message = Message {
            images: vec![],
            role: Role::Assistant,
            content: (!self.content.is_empty()).then_some(self.content),
            reasoning: (!self.reasoning.is_empty()).then_some(self.reasoning),
            tool_calls,
            tool_call_id: None,
            provider_state: (!self.items.is_empty()).then(|| ProviderState {
                api: Api::OpenAiResponses,
                model: None,
                endpoint: None,
                data: json!({"reasoning": self.items}),
            }),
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
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Err(in_stream_error("OpenAI", error));
    }
    let mut parts = Parts {
        usage: value.get("usage").and_then(parse_usage),
        ..Parts::default()
    };
    match value.get("status").and_then(Value::as_str) {
        Some("incomplete") => parts.incomplete = Some(incomplete(value)),
        Some("failed" | "cancelled") => {
            return Err(Failure::permanent("The response did not complete"));
        }
        _ => {}
    }
    for (index, item) in value["output"].as_array().into_iter().flatten().enumerate() {
        match item["type"].as_str() {
            Some("reasoning") => {
                parts.thinking = true;
                let text = reasoning_text(item);
                if !text.is_empty() {
                    emit(Event::Activity(Activity::Thinking));
                    emit(Event::Reasoning(text.clone()));
                    parts.reasoning.push_str(&text);
                }
                parts.items.push(item.clone());
            }
            Some("message") => {
                for part in item["content"].as_array().into_iter().flatten() {
                    let text = match part["type"].as_str() {
                        Some("output_text") => part["text"].as_str(),
                        Some("refusal") => part["refusal"].as_str(),
                        _ => None,
                    };
                    if let Some(text) = text.filter(|t| !t.is_empty()) {
                        emit(Event::Delta(text.to_owned()));
                        parts.content.push_str(text);
                    }
                }
            }
            Some("function_call") => {
                parts.calls.insert(index as u64, function_call(item)?);
            }
            _ => {}
        }
    }
    parts.finish(emit)
}

/// Accumulates a streamed response. Deltas are what the user sees; the final
/// `output_item.done` events carry the whole reasoning items and call arguments.
#[derive(Default)]
struct StreamState {
    parts: Parts,
    /// Output index of each item id, for events that name only the id.
    index_of: HashMap<String, u64>,
    /// Items whose text arrived in deltas, so their `.done` repeats nothing.
    streamed: HashSet<String>,
    preparing_tools: bool,
}

impl StreamState {
    fn index(&mut self, event: &Value) -> std::result::Result<u64, Failure> {
        let id = event["item_id"].as_str();
        if let Some(index) = event["output_index"].as_u64() {
            if let Some(id) = id {
                self.index_of.insert(id.to_owned(), index);
            }
            return Ok(index);
        }
        id.and_then(|id| self.index_of.get(id).copied())
            .ok_or_else(|| Failure::permanent("Response event names no output item"))
    }

    fn key(event: &Value) -> String {
        format!("{}:{}", event["item_id"], event["output_index"])
    }

    fn call(&mut self, index: u64, emit: &mut dyn FnMut(Event)) -> &mut ToolCall {
        if !self.preparing_tools {
            self.preparing_tools = true;
            emit(Event::Activity(Activity::PreparingTools));
        }
        self.parts.calls.entry(index).or_insert_with(|| ToolCall {
            id: String::new(),
            kind: "function".into(),
            function: Function::default(),
        })
    }

    fn progress(&self, emit: &mut dyn FnMut(Event)) {
        if let Some(latest) = self.parts.calls.values().next_back() {
            emit(Event::ToolProgress {
                name: latest.function.name.clone(),
                calls: self.parts.calls.len(),
                bytes: self
                    .parts
                    .calls
                    .values()
                    .map(|call| call.function.arguments.len())
                    .sum(),
            });
        }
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
                return Err(in_stream_error(
                    "OpenAI",
                    &json!({"code": value["code"], "message": value["message"]}),
                ));
            }
            Some("response.failed") => {
                return Err(in_stream_error("OpenAI", &value["response"]["error"]));
            }
            Some("response.completed") => {
                self.parts.usage = parse_usage(&value["response"]["usage"]);
                return Ok(Progress::Terminal);
            }
            Some("response.incomplete") => {
                self.parts.usage = parse_usage(&value["response"]["usage"]);
                self.parts.incomplete = Some(incomplete(&value["response"]));
                return Ok(Progress::Terminal);
            }
            Some("response.output_item.added") => {
                let index = self.index(&value)?;
                let item = &value["item"];
                if let Some(id) = item["id"].as_str() {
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
                        *self.call(index, emit) = function_call(item)?;
                    }
                    _ => {}
                }
            }
            Some("response.output_text.delta") => {
                if let Some(delta) = value["delta"].as_str().filter(|d| !d.is_empty()) {
                    self.streamed.insert(Self::key(&value));
                    self.parts.content.push_str(delta);
                    emit(Event::Delta(delta.to_owned()));
                }
            }
            Some("response.output_text.done") => {
                if let Some(text) = value["text"].as_str()
                    && !self.streamed.contains(&Self::key(&value))
                {
                    self.parts.content.push_str(text);
                    emit(Event::Delta(text.to_owned()));
                }
            }
            Some("response.reasoning_summary_text.delta" | "response.reasoning_text.delta") => {
                if let Some(delta) = value["delta"].as_str().filter(|d| !d.is_empty()) {
                    self.streamed.insert(Self::key(&value));
                    self.reasoning(delta, emit);
                }
            }
            Some("response.reasoning_summary_text.done" | "response.reasoning_text.done") => {
                if let Some(text) = value["text"].as_str().filter(|t| !t.is_empty())
                    && !self.streamed.contains(&Self::key(&value))
                {
                    self.reasoning(text, emit);
                }
            }
            Some("response.function_call_arguments.delta") => {
                if let Some(delta) = value["delta"].as_str() {
                    let index = self.index(&value)?;
                    self.call(index, emit).function.arguments.push_str(delta);
                    self.progress(emit);
                }
            }
            Some("response.output_item.done") => {
                let item = &value["item"];
                match item["type"].as_str() {
                    Some("reasoning") => self.parts.items.push(item.clone()),
                    Some("function_call") => {
                        let index = self.index(&value)?;
                        *self.call(index, emit) = function_call(item)?;
                        self.progress(emit);
                    }
                    _ => {}
                }
            }
            _ => {}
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

/// How Responses carries a reasoning level and which sampling fields it takes:
/// no `top_k`, `min_p` or penalties exist on this wire.
pub(super) const DESCRIPTOR: Descriptor = Descriptor {
    extra_body_replaces: Some("reasoning"),
    unsupported_sampling: &["top_k", "min_p", "presence_penalty", "frequency_penalty"],
    rejected_sampling: effort::rejected_by_reasoning_family,
    rejection_why: |model| format!("{model} reasons and rejects them"),
    reasoning_on: |model, effort, _, _| {
        let wire = match effort::responses(model, effort, false) {
            effort::Responses::Effort(level) => Some(level),
            _ => None,
        };
        effort::openai_reasoning_on(model, wire)
    },
    effort_note: |model, level, _| {
        (effort::responses(model, Some(level), false) == effort::Responses::NotReasoning)
            .then(|| effort::ignored(level, "this model does not reason"))
    },
    describe: describe_effort,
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
    use builder_core::config::{Profile, ReasoningEffort};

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
            ..Message::text(Role::Tool, "x")
        };
        assert!(encode(&runtime("o3", None), &[orphan], &[], &options()).is_err());
    }

    #[test]
    fn reasoning_history_strip_keeps_provider_state_and_send_changes_nothing_here() {
        use builder_core::config::ReasoningHistory;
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
}
