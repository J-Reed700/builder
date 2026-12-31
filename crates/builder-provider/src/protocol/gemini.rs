//! Google Gemini (`generateContent` / `streamGenerateContent`), selected by
//! `api = "gemini"`. Authenticates with `x-goog-api-key`.
//!
//! Gemini attaches a `thoughtSignature` to the parts a model's thinking
//! produced, and Gemini 3 refuses a replayed function call without its own.
//! Signatures are opaque: they are stored as the turn's [`ProviderState`]
//! (`{"text": signature, "calls": {call id: signature}}`) and put back on the
//! same parts when the history is sent again.
use super::{
    Descriptor, MAX_TOOL_CALLS, Options, Progress, Request, check_error_field, has_explicit_auth,
    insert_sensitive_header, merge_extra_body, normalize_tool_calls, orphan_tool_result_text,
    read_events, resolve_credential, split_system, tool_parts,
};
use crate::{
    Activity, Event, OutputLimit,
    endpoint::failure::Failure,
    protocol::effort,
    protocol::reply::{MalformedToolCall, Reply, validate},
};
use anyhow::{Result, bail, ensure};
use builder_config::{
    Api, Profile, ReasoningEffort, SessionRuntimeConfig, ToolChoice,
    default_api_key_envs_for_profile,
};
use builder_core::domain::protocol::{Function, Message, ProviderState, Role, ToolCall, Usage};
use reqwest::header::{HeaderMap, HeaderName};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

/// What Google documents for history that did not come from Gemini 3 itself
/// (another provider, or a session from before signatures were kept): this
/// value stands in for a signature the model never made.
const SKIP_SIGNATURE_VALIDATOR: &str = "skip_thought_signature_validator";

/// Generation path for `model`. The model is part of the path, so anything
/// that could end the path segment or start a query is refused.
pub(super) fn generate_path(model: &str, stream: bool) -> Result<String> {
    let model = model.trim();
    let model = model.strip_prefix("models/").unwrap_or(model);
    ensure!(
        !model.is_empty()
            && model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b)),
        "A Gemini model id may only contain letters, digits, '-', '.' and '_'"
    );
    Ok(if stream {
        format!("models/{model}:streamGenerateContent?alt=sse")
    } else {
        format!("models/{model}:generateContent")
    })
}

pub(super) fn authorize(profile: &Profile, headers: &mut HeaderMap) -> Result<()> {
    let key_header = HeaderName::from_static("x-goog-api-key");
    if has_explicit_auth(headers, Some(&key_header)) {
        return Ok(());
    }
    if let Some(key) = resolve_credential(profile)? {
        insert_sensitive_header(headers, key_header, key.trim(), "Gemini API key")?;
    } else if !default_api_key_envs_for_profile(profile).is_empty() {
        bail!(
            "No Gemini credential. Set GEMINI_API_KEY or GOOGLE_API_KEY, or configure api_key / api_key_env"
        );
    }
    Ok(())
}

/// Reduce a JSON Schema to the subset Gemini's `Schema` accepts: drop the
/// keywords it rejects and turn a nullable type array into `nullable`.
fn sanitize_schema(value: Value) -> Value {
    match value {
        Value::Object(mut map) => {
            for key in [
                "additionalProperties",
                "$schema",
                "$id",
                "$defs",
                "definitions",
                "strict",
            ] {
                map.remove(key);
            }
            if let Some(Value::Array(types)) = map.get("type").cloned() {
                map.remove("type");
                let nullable = types.iter().any(|t| t == "null");
                if let Some(first) = types.into_iter().find(|t| t != "null") {
                    map.insert("type".into(), first);
                }
                if nullable {
                    map.insert("nullable".into(), Value::Bool(true));
                }
            }
            for key in ["items", "not"] {
                if let Some(schema) = map.remove(key) {
                    map.insert(key.into(), sanitize_schema(schema));
                }
            }
            if let Some(Value::Object(properties)) = map.remove("properties") {
                let properties = properties
                    .into_iter()
                    .map(|(name, schema)| (name, sanitize_schema(schema)))
                    .collect();
                map.insert("properties".into(), Value::Object(properties));
            }
            for key in ["anyOf", "oneOf", "allOf", "prefixItems"] {
                if let Some(Value::Array(schemas)) = map.remove(key) {
                    map.insert(
                        key.into(),
                        Value::Array(schemas.into_iter().map(sanitize_schema).collect()),
                    );
                }
            }
            Value::Object(map)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sanitize_schema).collect()),
        other => other,
    }
}

/// One function declaration. Gemini rejects an object schema with no
/// properties, so a tool without parameters declares none.
fn declaration(tool: &Value) -> Value {
    let (name, description, parameters) = tool_parts(tool);
    let parameters = sanitize_schema(parameters);
    let empty_object = parameters["type"] == "object"
        && parameters["properties"]
            .as_object()
            .is_none_or(Map::is_empty);
    let mut declaration = json!({"name": name, "description": description});
    if !empty_object {
        declaration["parameters"] = parameters;
    }
    declaration
}

/// Append `parts` to the last turn when it has the same role: Gemini wants
/// the turns to alternate, and one turn answers every call of the last.
fn push_turn(contents: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = contents.last_mut()
        && last["role"] == role
        && let Some(existing) = last["parts"].as_array_mut()
    {
        existing.extend(parts);
        return;
    }
    contents.push(json!({"role": role, "parts": parts}));
}

fn signed(mut part: Value, signature: Option<&Value>) -> Value {
    if let Some(signature) = signature.filter(|s| s.is_string()) {
        part["thoughtSignature"] = signature.clone();
    }
    part
}

/// The ids Gemini itself gave the calls of a turn, from its stored state. Only
/// those go back as `id`: one made here, or by another API before a profile
/// switch, is not something Gemini knows.
fn server_ids(state: Option<&Value>) -> std::collections::HashSet<&str> {
    state
        .and_then(|state| state["ids"].as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// The parts of an assistant turn, with the signatures it was stored with.
fn model_parts(message: &Message, runtime: &SessionRuntimeConfig) -> Vec<Value> {
    let model = runtime.model.as_str();
    let state = message.provider_state_for(Api::Gemini, model, &runtime.endpoint);
    let server_ids = server_ids(state);
    let signature_of_call = |id: &str| state.and_then(|state| state["calls"].get(id));
    let mut parts = Vec::new();
    if let Some(text) = message.content.as_deref().filter(|t| !t.is_empty()) {
        parts.push(signed(
            json!({"text": text}),
            state.and_then(|state| state.get("text")),
        ));
    }
    // Gemini 3 wants the first call of a step signed; a stand-in covers
    // history that has no signature to give.
    let mut stand_in = effort::is_gemini_3(model);
    for call in &message.tool_calls {
        let args: Value = serde_json::from_str(&call.function.arguments)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let mut part = json!({"functionCall": {"name": call.function.name, "args": args}});
        if server_ids.contains(call.id.as_str()) {
            part["functionCall"]["id"] = json!(call.id);
        }
        let signature = signature_of_call(&call.id)
            .filter(|s| s.is_string())
            .cloned()
            .or_else(|| stand_in.then(|| Value::String(SKIP_SIGNATURE_VALIDATOR.into())));
        stand_in = false;
        parts.push(signed(part, signature.as_ref()));
    }
    parts
}

pub(super) fn encode(
    runtime: &SessionRuntimeConfig,
    messages: &[Message],
    tools: &[Value],
    options: &Options,
) -> Result<Request> {
    let (system, conversation) = split_system(messages)?;
    let system = (!system.is_empty()).then(|| system.join("\n\n"));

    let mut contents: Vec<Value> = Vec::with_capacity(conversation.len());
    // Each result is answered under the name of the call it answers: the
    // nearest earlier call with its id.
    let mut call_names: HashMap<&str, &str> = HashMap::new();
    let mut echoed: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for message in conversation {
        match message.role {
            Role::System => {
                if let Some(text) = message.content.as_deref().filter(|t| !t.trim().is_empty()) {
                    push_turn(
                        &mut contents,
                        "user",
                        vec![json!({"text": format!("<system>\n{text}\n</system>")})],
                    );
                }
            }
            Role::User => {
                let mut parts = Vec::with_capacity(message.images.len() + 1);
                for image in &message.images {
                    let (mime_type, data) = super::image_payload(image)?;
                    parts.push(json!({"inline_data": {"mime_type": mime_type, "data": data}}));
                }
                parts.push(json!({"text": message.content.as_deref().filter(|t| !t.is_empty()).unwrap_or("(empty)")}));
                push_turn(&mut contents, "user", parts);
            }
            Role::Assistant => {
                for call in &message.tool_calls {
                    call_names.insert(&call.id, &call.function.name);
                }
                echoed.extend(server_ids(message.provider_state_for(
                    Api::Gemini,
                    &runtime.model,
                    &runtime.endpoint,
                )));
                push_turn(&mut contents, "model", model_parts(message, runtime));
            }
            Role::Tool => {
                let id = message.tool_call_id.as_deref().unwrap_or_default();
                let output = message.content.as_deref().unwrap_or("");
                let part = match call_names.get(id) {
                    Some(name) => {
                        let mut response = json!({
                            "name": name,
                            "response": {"output": output},
                        });
                        // The server's own id goes back with its answer, which
                        // tells two parallel calls of one name apart.
                        if echoed.contains(id) {
                            response["id"] = json!(id);
                        }
                        json!({"functionResponse": response})
                    }
                    // Rewind or compaction can leave a result without its
                    // call. The API would refuse it for the rest of the
                    // session, so it travels as text instead.
                    None => json!({"text": orphan_tool_result_text(output)}),
                };
                push_turn(&mut contents, "user", vec![part]);
            }
        }
    }
    // The conversation must open with a user turn.
    if contents.first().is_none_or(|turn| turn["role"] != "user") {
        contents.insert(
            0,
            json!({"role": "user", "parts": [{"text": "(continue)"}]}),
        );
    }
    let prompt_bytes =
        builder_core::text::json_byte_len(&contents)? + system.as_deref().map_or(0, str::len);

    let level = effort::requested(runtime, options.suppress_thinking);
    let thinking = effort::explicit_budget(runtime, options.suppress_thinking)
        .and_then(|budget| effort::gemini_budget(&runtime.model, budget, options.max_output_tokens))
        .or_else(|| {
            level.and_then(|level| effort::gemini(&runtime.model, level, options.max_output_tokens))
        });
    let mut generation = Map::new();
    generation.insert("maxOutputTokens".into(), json!(options.max_output_tokens));
    if let Some(thinking) = &thinking {
        generation.insert("thinkingConfig".into(), thinking.config());
    }
    // Gemini's thinking models take sampling beside the thinking config, so
    // nothing is dropped (`effort::rejected_sampling` is empty for this API).
    // `min_p` and the penalties have no use here and are not sent.
    let completion = &runtime.completion;
    for (key, value) in [
        ("temperature", completion.temperature.map(Value::from)),
        ("topP", completion.top_p.map(Value::from)),
        ("topK", completion.top_k.map(Value::from)),
    ] {
        if let Some(value) = value {
            generation.insert(key.into(), value);
        }
    }
    if !runtime.completion.stop.is_empty() {
        generation.insert("stopSequences".into(), json!(runtime.completion.stop));
    }
    if options.json_mode {
        generation.insert("responseMimeType".into(), json!("application/json"));
    }

    let mut body = json!({
        "contents": contents,
        "generationConfig": Value::Object(generation),
    });
    if let Some(system) = system {
        body["systemInstruction"] = json!({"parts": [{"text": system}]});
    }
    if runtime.tools && !tools.is_empty() {
        let declarations: Vec<Value> = tools.iter().map(declaration).collect();
        body["tools"] = json!([{"functionDeclarations": declarations}]);
        // Only with tools: a server rejects a choice among none.
        if runtime.tool_choice == ToolChoice::None {
            body["toolConfig"] = json!({"functionCallingConfig": {"mode": "NONE"}});
        }
    }
    merge_extra_body(&mut body, &runtime.extra_body);
    Ok(Request { body, prompt_bytes })
}

fn parse_usage(meta: &Value) -> Option<Usage> {
    let count = |key: &str| meta.get(key).and_then(Value::as_u64);
    let thoughts = count("thoughtsTokenCount");
    // Thinking tokens are billed and limited as output.
    let completion_tokens = match (count("candidatesTokenCount"), thoughts) {
        (None, None) => None,
        (visible, thoughts) => Some(visible.unwrap_or(0).saturating_add(thoughts.unwrap_or(0))),
    };
    let usage = Usage {
        prompt_tokens: count("promptTokenCount"),
        completion_tokens,
        reasoning_tokens: thoughts,
        cached_tokens: count("cachedContentTokenCount"),
        cache_creation_tokens: None,
        timings: None,
    };
    (!usage.is_empty()).then_some(usage)
}

/// Judge why the response stopped. `block` is why the prompt was refused, for
/// a response with no candidate at all.
fn check_finish(reason: Option<&str>, block: Option<&str>) -> std::result::Result<(), Failure> {
    match (reason, block) {
        (Some("STOP"), _) => Ok(()),
        (Some("MAX_TOKENS"), _) => Err(Failure::finish(OutputLimit.into())),
        (Some("MALFORMED_FUNCTION_CALL"), _) => Err(Failure::validation(
            MalformedToolCall("Gemini reported MALFORMED_FUNCTION_CALL".into()).into(),
        )),
        (Some(other), _) => Err(Failure::permanent(format!(
            "Gemini stopped generation ({other})"
        ))),
        (None, Some(block)) => Err(Failure::permanent(format!(
            "Gemini refused the prompt ({block})"
        ))),
        (None, None) => Err(Failure::transient("Response ended without a finishReason")),
    }
}

/// The prefix of the ids made here for calls the server gave none.
const LOCAL_CALL_ID: &str = "call_gemini_";

fn new_call_id() -> String {
    // Unique across turns and sessions: the answer to a call is found by id.
    format!("{LOCAL_CALL_ID}{:016x}", rand::random::<u64>())
}

#[derive(Default)]
struct Accumulator {
    content: String,
    reasoning: String,
    calls: Vec<ToolCall>,
    /// Signatures of the calls, by call id.
    call_signatures: Map<String, Value>,
    /// Ids the server gave its calls, as opposed to ones made here.
    server_ids: Vec<String>,
    /// The signature that came on a text part.
    text_signature: Option<Value>,
    finish: Option<String>,
    block: Option<String>,
    usage: Option<Usage>,
    thinking: bool,
    preparing_tools: bool,
}

impl Accumulator {
    fn process_payload(
        &mut self,
        payload: &Value,
        emit: &mut dyn FnMut(Event),
    ) -> std::result::Result<Progress, Failure> {
        check_error_field("Gemini", payload)?;
        if let Some(usage) = payload.get("usageMetadata").and_then(parse_usage) {
            self.usage.get_or_insert_with(Usage::default).merge(usage);
        }
        if let Some(block) = payload["promptFeedback"]["blockReason"].as_str() {
            self.block = Some(block.to_owned());
        }
        if let Some(candidate) = payload["candidates"].get(0) {
            if let Some(reason) = candidate["finishReason"].as_str().filter(|r| !r.is_empty()) {
                self.finish = Some(reason.to_owned());
            }
            for part in candidate["content"]["parts"]
                .as_array()
                .into_iter()
                .flatten()
            {
                self.process_part(part, emit)?;
            }
        }
        Ok(if self.finish.is_some() {
            Progress::Finished
        } else {
            Progress::Streaming
        })
    }

    fn process_part(
        &mut self,
        part: &Value,
        emit: &mut dyn FnMut(Event),
    ) -> std::result::Result<(), Failure> {
        let signature = part.get("thoughtSignature").filter(|s| s.is_string());
        if let Some(call) = part.get("functionCall").filter(|call| call.is_object()) {
            if self.calls.len() >= MAX_TOOL_CALLS {
                return Err(Failure::permanent("Too many tool calls"));
            }
            if !self.preparing_tools {
                self.preparing_tools = true;
                emit(Event::Activity(Activity::PreparingTools));
            }
            let given = call["id"].as_str().filter(|id| !id.is_empty());
            let id = given.map_or_else(new_call_id, str::to_owned);
            if given.is_some() {
                self.server_ids.push(id.clone());
            }
            let name = call["name"].as_str().unwrap_or_default().to_owned();
            if let Some(signature) = signature {
                self.call_signatures.insert(id.clone(), signature.clone());
            }
            self.calls.push(ToolCall {
                id,
                kind: "function".into(),
                function: Function {
                    name: name.clone(),
                    arguments: match &call["args"] {
                        Value::Null => "{}".into(),
                        args => args.to_string(),
                    },
                },
            });
            emit(Event::ToolProgress {
                name,
                calls: self.calls.len(),
                bytes: self.calls.iter().map(|c| c.function.arguments.len()).sum(),
            });
            return Ok(());
        }
        if let Some(signature) = signature {
            self.text_signature = Some(signature.clone());
        }
        let Some(text) = part["text"].as_str().filter(|t| !t.is_empty()) else {
            return Ok(());
        };
        if part["thought"] == true {
            if !self.thinking {
                self.thinking = true;
                emit(Event::Activity(Activity::Thinking));
            }
            self.reasoning.push_str(text);
            emit(Event::Reasoning(text.to_owned()));
        } else {
            self.content.push_str(text);
            emit(Event::Delta(text.to_owned()));
        }
        Ok(())
    }

    fn finish(mut self, emit: &mut dyn FnMut(Event)) -> std::result::Result<Reply, Failure> {
        // Reported even when the reply is then rejected: the agent sizes the
        // retry of a response cut off at the output limit from this prompt size.
        if let Some(usage) = &self.usage {
            emit(Event::Usage(usage.clone()));
        }
        check_finish(self.finish.as_deref(), self.block.as_deref())?;
        normalize_tool_calls(&mut self.calls);
        let has_state = self.text_signature.is_some()
            || !self.call_signatures.is_empty()
            || !self.server_ids.is_empty();
        let message = Message {
            images: vec![],
            role: Role::Assistant,
            content: (!self.content.is_empty()).then_some(self.content),
            reasoning: (!self.reasoning.is_empty()).then_some(self.reasoning),
            tool_calls: self.calls,
            tool_call_id: None,
            provider_state: has_state.then(|| ProviderState {
                api: Api::Gemini,
                model: None,
                endpoint: None,
                data: json!({
                    "text": self.text_signature,
                    "calls": self.call_signatures,
                    "ids": self.server_ids,
                }),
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
    let mut accumulator = Accumulator::default();
    accumulator.process_payload(value, &mut |_| {})?;
    let reply = accumulator.finish(emit)?;
    if let Some(text) = reply.message.reasoning.as_deref().filter(|t| !t.is_empty()) {
        emit(Event::Activity(Activity::Thinking));
        emit(Event::Reasoning(text.to_owned()));
    }
    if let Some(text) = reply.message.content.as_deref().filter(|t| !t.is_empty()) {
        emit(Event::Delta(text.to_owned()));
    }
    Ok(reply)
}

/// Decode a streamed response.
pub(super) async fn stream(
    response: reqwest::Response,
    emit: &mut dyn FnMut(Event),
) -> std::result::Result<Reply, Failure> {
    let mut accumulator = Accumulator::default();
    let progress = read_events(response, |event| {
        let payload: Value = serde_json::from_str(event)
            .map_err(|e| Failure::permanent(format!("Invalid SSE JSON: {e}")))?;
        accumulator.process_payload(&payload, emit)
    })
    .await?;
    // Gemini ends the stream by closing it: a stream that finished its
    // candidate is complete, and a cut inside the trailing usage loses only
    // the usage.
    if progress >= Progress::Finished || accumulator.block.is_some() {
        accumulator.finish(emit)
    } else {
        Err(Failure::transient(
            "Connection ended before the generation completed",
        ))
    }
}

/// How Gemini carries a thinking level and which sampling fields it takes:
/// no `min_p` or penalties exist on this wire, and nothing is rejected, so
/// there is no reason to give for a rejection.
pub(super) const DESCRIPTOR: Descriptor = Descriptor {
    extra_body_replaces: None,
    unsupported_sampling: &["min_p", "presence_penalty", "frequency_penalty"],
    rejected_sampling: |_, _| &[],
    rejection_why: |_| String::new(),
    reasoning_on: |model, effort, max_output_tokens, _| match effort {
        Some(level) => matches!(
            effort::gemini(model, level, max_output_tokens),
            Some(effort::Thinking::Level(_) | effort::Thinking::Budget(1..))
        ),
        None => effort::gemini_thinks_by_default(model),
    },
    effort_note: |model, level, _| {
        effort::gemini(model, level, usize::MAX / 2)
            .is_none()
            .then(|| effort::ignored(level, "this model has no thinking control"))
    },
    describe: describe_effort,
    budget: |model, budget, max_output_tokens, _| match effort::gemini_budget(
        model,
        budget,
        max_output_tokens,
    ) {
        Some(effort::Thinking::Budget(budget)) => Ok(format!("thinkingBudget={budget}")),
        _ => Err("this model takes no token budget".into()),
    },
};

fn describe_effort(model: &str, effort: ReasoningEffort, max_output_tokens: usize) -> String {
    match effort::gemini(model, effort, max_output_tokens) {
        None => format!("no effect: {model} has no thinking control"),
        Some(effort::Thinking::Budget(0)) if effort != ReasoningEffort::None => format!(
            "thinkingBudget=0: thinking off, since maxOutputTokens ({max_output_tokens}) leaves no room for it"
        ),
        Some(effort::Thinking::Budget(0)) => "thinkingBudget=0: thinking off".into(),
        Some(effort::Thinking::Budget(budget)) if budget + 1024 > max_output_tokens => format!(
            "thinkingBudget={budget}, the least {model} allows, though maxOutputTokens ({max_output_tokens}) leaves little room beside it"
        ),
        Some(effort::Thinking::Budget(budget)) => format!(
            "thinkingBudget={budget}, clamped to the model's range and kept 1024 below maxOutputTokens ({max_output_tokens})"
        ),
        Some(effort::Thinking::Level(level)) => {
            format!("thinkingLevel=\"{level}\", the nearest level the model has")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::stamp_state;
    use builder_config::ReasoningEffort;

    fn runtime(model: &str, effort: Option<ReasoningEffort>) -> SessionRuntimeConfig {
        SessionRuntimeConfig::from(&Profile {
            api: Api::Gemini,
            base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
            model: model.into(),
            reasoning_effort: effort,
            ..Profile::default()
        })
    }

    fn options(max_output_tokens: usize) -> Options {
        Options {
            max_output_tokens,
            json_mode: false,
            suppress_thinking: false,
            llama_cpp: false,
        }
    }

    fn call(id: &str, name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: name.into(),
                arguments: arguments.into(),
            },
        }
    }

    fn assistant_calling(calls: Vec<ToolCall>) -> Message {
        Message {
            tool_calls: calls,
            ..Message::text(Role::Assistant, "")
        }
    }

    fn encode_for(model: &str, messages: &[Message]) -> Result<Value> {
        encode(&runtime(model, None), messages, &[], &options(8192)).map(|r| r.body)
    }

    #[test]
    fn the_path_names_the_model_and_refuses_anything_that_could_leave_the_segment() {
        assert_eq!(
            generate_path("gemini-2.5-pro", false).unwrap(),
            "models/gemini-2.5-pro:generateContent"
        );
        assert_eq!(
            generate_path(" models/gemini-2.5-pro ", true).unwrap(),
            "models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        );
        for bad in ["", "a/b", "a?key=1", "a:b", "a b", "../x"] {
            assert!(generate_path(bad, false).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_key_travels_in_a_sensitive_header_and_a_configured_header_wins() {
        let profile = |key: Option<&str>| Profile {
            api: Api::Gemini,
            base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
            api_key: key.map(|k| builder_config::Secret::Literal(k.into())),
            ..Profile::default()
        };
        let mut headers = HeaderMap::new();
        authorize(&profile(Some("AIzaKey")), &mut headers).unwrap();
        let value = &headers["x-goog-api-key"];
        assert!(value.is_sensitive());
        assert_eq!(value.to_str().unwrap(), "AIzaKey");

        let mut explicit = HeaderMap::new();
        explicit.insert("x-goog-api-key", "from-config".parse().unwrap());
        authorize(&profile(Some("AIzaKey")), &mut explicit).unwrap();
        assert_eq!(explicit["x-goog-api-key"], "from-config");
    }

    #[test]
    fn an_official_host_with_no_credential_is_an_error_but_a_gateway_is_not() {
        // The test only reads the ambient variables: whether the official host
        // errors depends on them, the gateway never does.
        let official = Profile {
            api: Api::Gemini,
            base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
            api_key_env: None,
            ..Profile::default()
        };
        let gateway = Profile {
            base_url: "https://gateway.example.com/v1beta".into(),
            ..official.clone()
        };
        let mut headers = HeaderMap::new();
        authorize(&gateway, &mut headers).unwrap();
        assert!(headers.is_empty());
        let ambient = ["GEMINI_API_KEY", "GOOGLE_API_KEY"]
            .iter()
            .any(|var| std::env::var(var).is_ok_and(|v| !v.trim().is_empty()));
        assert_eq!(authorize(&official, &mut headers).is_err(), !ambient);
    }

    #[test]
    fn tool_schemas_are_reduced_to_what_gemini_accepts() {
        let tools = [
            json!({"type": "function", "function": {
                "name": "read_file",
                "description": "Read a file",
                "parameters": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {"path": {"type": ["string", "null"], "additionalProperties": false}}
                }
            }}),
            json!({"name": "pwd"}),
        ];
        let body = encode(
            &runtime("gemini-2.5-pro", None),
            &[Message::text(Role::User, "hi")],
            &tools,
            &options(8192),
        )
        .unwrap()
        .body;
        let declarations = &body["tools"][0]["functionDeclarations"];
        let schema = &declarations[0]["parameters"];
        assert!(schema.get("additionalProperties").is_none() && schema.get("$schema").is_none());
        assert_eq!(schema["properties"]["path"]["type"], "string");
        assert_eq!(schema["properties"]["path"]["nullable"], true);
        // An object with no properties declares no parameters at all.
        assert!(
            declarations[1].get("parameters").is_none(),
            "{}",
            declarations[1]
        );
    }

    #[test]
    fn tool_choice_none_sends_a_mode_only_beside_tools() {
        let tools = [
            json!({"name": "pwd", "parameters": {"type": "object", "properties": {"a": {"type": "string"}}}}),
        ];
        let mut config = runtime("gemini-2.5-pro", None);
        let messages = [Message::text(Role::User, "hi")];
        let body = |config: &SessionRuntimeConfig, tools: &[Value]| {
            encode(config, &messages, tools, &options(8192))
                .unwrap()
                .body
        };
        assert!(body(&config, &tools).get("toolConfig").is_none());
        config.tool_choice = ToolChoice::None;
        assert_eq!(
            body(&config, &tools)["toolConfig"],
            json!({"functionCallingConfig": {"mode": "NONE"}})
        );
        assert!(body(&config, &[]).get("toolConfig").is_none());
        assert!(body(&config, &[]).get("tools").is_none());
    }

    #[test]
    fn a_result_is_answered_under_the_name_of_its_own_call_across_turns() {
        // The same provider-supplied id on two turns, for different tools.
        let messages = [
            Message::text(Role::User, "go"),
            assistant_calling(vec![call("c1", "read_file", "{}")]),
            Message::tool("c1", "first".into()),
            assistant_calling(vec![call("c1", "list_files", "{}")]),
            Message::tool("c1", "second".into()),
        ];
        let body = encode_for("gemini-2.5-pro", &messages).unwrap();
        let responses: Vec<&str> = body["contents"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|turn| turn["parts"].as_array().unwrap())
            .filter_map(|part| part["functionResponse"]["name"].as_str())
            .collect();
        assert_eq!(responses, ["read_file", "list_files"]);
    }

    #[test]
    fn a_result_for_a_call_nobody_made_degrades_to_text_instead_of_failing_the_session() {
        let messages = [
            Message::text(Role::User, "go"),
            Message::tool("ghost", "orphan-output".into()),
        ];
        let body = encode_for("gemini-2.5-pro", &messages).unwrap();
        let text = body.to_string();
        assert!(!text.contains("functionResponse"), "{text}");
        assert!(text.contains("orphan-output"), "{text}");
        assert!(text.contains("no longer in the conversation"), "{text}");
    }

    #[test]
    fn only_ids_gemini_itself_gave_go_back_as_ids() {
        let mut turn = parse(
            &json!({"candidates": [{"content": {"parts": [
                {"functionCall": {"id": "srv-1", "name": "pwd", "args": {}}},
                {"functionCall": {"id": "srv-2", "name": "pwd", "args": {}}},
                {"functionCall": {"name": "pwd", "args": {}}}
            ]}, "finishReason": "STOP"}]}),
            &mut |_| {},
        )
        .unwrap()
        .message;
        stamp_state(&mut turn, &runtime("gemini-2.5-pro", None));
        let made_here = turn.tool_calls[2].id.clone();
        let messages = [
            Message::text(Role::User, "go"),
            turn,
            Message::tool("srv-2", "second".into()),
            Message::tool("srv-1", "first".into()),
            Message::tool(&made_here, "third".into()),
        ];
        let body = encode_for("gemini-2.5-pro", &messages).unwrap();
        let calls = body["contents"][1]["parts"].as_array().unwrap();
        assert_eq!(calls[0]["functionCall"]["id"], "srv-1");
        assert!(calls[2]["functionCall"].get("id").is_none());
        let answers = body["contents"][2]["parts"].as_array().unwrap();
        assert_eq!(answers[0]["functionResponse"]["id"], "srv-2");
        assert_eq!(
            answers[0]["functionResponse"]["response"]["output"],
            "second"
        );
        assert_eq!(answers[1]["functionResponse"]["id"], "srv-1");
        assert!(answers[2]["functionResponse"].get("id").is_none());

        // Ids another API made (a profile switch) are not Gemini's to be given.
        let foreign = [
            Message::text(Role::User, "go"),
            assistant_calling(vec![call("toolu_01", "pwd", "{}")]),
            Message::tool("toolu_01", "r".into()),
        ];
        let body = encode_for("gemini-2.5-pro", &foreign).unwrap().to_string();
        assert!(!body.contains("toolu_01"), "{body}");
    }

    #[test]
    fn signatures_are_not_replayed_to_another_model() {
        let message = signed_message("gemini-2.5-pro");
        let messages = [
            Message::text(Role::User, "go"),
            message.clone(),
            Message::tool(&message.tool_calls[0].id, "r".into()),
            Message::tool(&message.tool_calls[1].id, "r".into()),
        ];
        let same = encode_for("gemini-2.5-pro", &messages).unwrap();
        assert!(same.to_string().contains("sig-call"));
        // After `/model`, the other model gets none of them; Gemini 3 gets
        // the documented stand-in instead of a signature it would reject.
        let other = encode_for("gemini-3-pro-preview", &messages)
            .unwrap()
            .to_string();
        assert!(
            !other.contains("sig-call") && !other.contains("sig-text"),
            "{other}"
        );
        assert!(other.contains(SKIP_SIGNATURE_VALIDATOR), "{other}");
    }

    #[test]
    fn generated_call_ids_never_repeat_across_responses() {
        let reply = |_: usize| {
            parse(
                &json!({"candidates": [{"content": {"parts": [
                    {"functionCall": {"name": "pwd", "args": {}}}
                ]}, "finishReason": "STOP"}]}),
                &mut |_| {},
            )
            .unwrap()
            .message
            .tool_calls[0]
                .id
                .clone()
        };
        let ids: std::collections::HashSet<String> = (0..50).map(reply).collect();
        assert_eq!(ids.len(), 50);
        assert!(ids.iter().all(|id| id.starts_with("call_gemini_")));
    }

    fn signed_response() -> Value {
        json!({"candidates": [{"content": {"parts": [
            {"text": "plan", "thought": true},
            {"text": "Reading.", "thoughtSignature": "sig-text"},
            {"functionCall": {"name": "read_file", "args": {"path": "a"}}, "thoughtSignature": "sig-call"},
            {"functionCall": {"name": "pwd", "args": {}}}
        ]}, "finishReason": "STOP"}]})
    }

    /// The reply to `signed_response`, as the endpoint stamps it with the
    /// model that answered.
    fn signed_message(model: &str) -> Message {
        let mut message = parse(&signed_response(), &mut |_| {}).unwrap().message;
        crate::protocol::stamp_state(&mut message, &runtime(model, None));
        message
    }

    #[test]
    fn thought_signatures_are_stored_and_replayed_on_the_parts_they_came_from() {
        let message = signed_message("gemini-2.5-pro");
        let state = message
            .provider_state_for(
                Api::Gemini,
                "gemini-2.5-pro",
                &runtime("gemini-2.5-pro", None).endpoint,
            )
            .expect("state kept");
        assert_eq!(state["text"], "sig-text");
        assert_eq!(state["calls"][&message.tool_calls[0].id], "sig-call");
        assert!(state["calls"].get(&message.tool_calls[1].id).is_none());

        let messages = [
            Message::text(Role::User, "go"),
            message.clone(),
            Message::tool(&message.tool_calls[0].id, "r".into()),
            Message::tool(&message.tool_calls[1].id, "r".into()),
        ];
        let body = encode_for("gemini-2.5-pro", &messages).unwrap();
        let parts = &body["contents"][1]["parts"];
        assert_eq!(parts[0]["thoughtSignature"], "sig-text");
        assert_eq!(parts[1]["thoughtSignature"], "sig-call");
        assert!(parts[2].get("thoughtSignature").is_none());
        // The hidden thoughts themselves are never sent back.
        assert!(!body.to_string().contains("plan"));
    }

    #[test]
    fn state_from_another_api_is_not_replayed() {
        let mut message = signed_message("gemini-2.5-pro");
        message.provider_state.as_mut().unwrap().api = Api::OpenAiResponses;
        let messages = [
            Message::text(Role::User, "go"),
            message.clone(),
            Message::tool(&message.tool_calls[0].id, "r".into()),
            Message::tool(&message.tool_calls[1].id, "r".into()),
        ];
        let body = encode_for("gemini-2.5-pro", &messages).unwrap();
        assert!(!body.to_string().contains("sig-"));
    }

    #[test]
    fn gemini_3_gets_the_documented_stand_in_for_history_with_no_signature() {
        let messages = [
            Message::text(Role::User, "go"),
            assistant_calling(vec![call("a", "pwd", "{}"), call("b", "pwd", "{}")]),
            Message::tool("a", "r".into()),
            Message::tool("b", "r".into()),
        ];
        let three = encode_for("gemini-3-pro-preview", &messages).unwrap();
        let parts = &three["contents"][1]["parts"];
        assert_eq!(parts[0]["thoughtSignature"], SKIP_SIGNATURE_VALIDATOR);
        assert!(parts[1].get("thoughtSignature").is_none());
        let older = encode_for("gemini-2.5-pro", &messages).unwrap();
        assert!(!older.to_string().contains("thoughtSignature"));
    }

    #[test]
    fn thinking_is_clamped_to_the_model_and_the_allowance_and_keeps_sampling() {
        let mut config = runtime("gemini-2.5-flash", Some(ReasoningEffort::Max));
        config.completion.temperature = Some(0.4);
        config.completion.top_p = Some(0.9);
        config.completion.top_k = Some(40);
        let messages = [Message::text(Role::User, "hi")];
        let generation = |config: &SessionRuntimeConfig, max| {
            encode(config, &messages, &[], &options(max)).unwrap().body["generationConfig"].clone()
        };
        let big = generation(&config, 65_536);
        assert_eq!(
            big["thinkingConfig"],
            json!({"thinkingBudget": 24576, "includeThoughts": true})
        );
        // Gemini's thinking models take sampling beside the thinking config.
        assert_eq!(
            (
                big["temperature"].clone(),
                big["topP"].clone(),
                big["topK"].clone()
            ),
            (json!(0.4), json!(0.9), json!(40))
        );
        // The budget never swallows the reply.
        let small = generation(&config, 8192);
        assert_eq!(small["thinkingConfig"]["thinkingBudget"], 7168);
        // Thinking off: the user's sampling goes through.
        config.reasoning_effort = Some(ReasoningEffort::None);
        let off = generation(&config, 8192);
        assert_eq!(off["thinkingConfig"], json!({"thinkingBudget": 0}));
        assert_eq!(off["temperature"], 0.4);
        assert_eq!(off["topK"], 40);
        // No level set: nothing about thinking is sent and sampling stays.
        config.reasoning_effort = None;
        let unset = generation(&config, 8192);
        assert!(unset.get("thinkingConfig").is_none());
        assert_eq!(unset["topP"], 0.9);
    }

    #[test]
    fn a_derived_request_switches_thinking_off_where_the_model_allows() {
        let messages = [Message::text(Role::User, "hi")];
        let suppressed = |model: &str| {
            let options = Options {
                suppress_thinking: true,
                ..options(4096)
            };
            encode(
                &runtime(model, Some(ReasoningEffort::High)),
                &messages,
                &[],
                &options,
            )
            .unwrap()
            .body["generationConfig"]["thinkingConfig"]
                .clone()
        };
        assert_eq!(suppressed("gemini-2.5-flash"), json!({"thinkingBudget": 0}));
        assert_eq!(suppressed("gemini-2.5-pro")["thinkingBudget"], 128);
        assert!(suppressed("gemini-2.0-flash").is_null());
    }

    #[test]
    fn extra_body_cannot_replace_the_generation_config_or_tool_config() {
        use crate::protocol::Protocol;
        for key in [
            "generationConfig",
            "toolConfig",
            "contents",
            "systemInstruction",
            "tools",
        ] {
            let mut config = runtime("gemini-2.5-pro", None);
            config.extra_body.insert(key.into(), json!({}));
            let error = Protocol::Gemini
                .encode(
                    &config,
                    &[Message::text(Role::User, "hi")],
                    &[],
                    &options(8192),
                )
                .err()
                .unwrap_or_else(|| panic!("{key} accepted"))
                .to_string();
            assert!(error.contains(key), "{error}");
        }
        let mut config = runtime("gemini-2.5-pro", None);
        config.extra_body.insert("safetySettings".into(), json!([]));
        let body = encode(
            &config,
            &[Message::text(Role::User, "hi")],
            &[],
            &options(8192),
        )
        .unwrap()
        .body;
        assert_eq!(body["safetySettings"], json!([]));
    }

    #[test]
    fn the_prompt_size_counts_the_whole_conversation_and_the_system_text() {
        let messages = [
            Message::text(Role::System, "S".repeat(100)),
            Message::text(Role::User, "u"),
        ];
        let request = encode(
            &runtime("gemini-2.5-pro", None),
            &messages,
            &[],
            &options(8192),
        )
        .unwrap();
        assert!(request.prompt_bytes >= 100 + "u".len());
    }

    #[test]
    fn a_response_judges_its_finish_reason() {
        let ended = |candidate: Value, extra: Value| {
            let mut payload = json!({"candidates": [candidate]});
            payload
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            parse(&payload, &mut |_| {}).unwrap_err()
        };
        let part = json!({"content": {"parts": [{"text": "x"}]}});
        let with = |reason: &str| {
            let mut candidate = part.clone();
            candidate["finishReason"] = json!(reason);
            candidate
        };
        assert!(ended(with("MAX_TOKENS"), json!({})).output_limit);
        assert!(ended(with("MALFORMED_FUNCTION_CALL"), json!({})).retry);
        for reason in ["SAFETY", "RECITATION", "OTHER", "MISSING_THOUGHT_SIGNATURE"] {
            let failure = ended(with(reason), json!({}));
            assert!(
                !failure.retry && failure.reason.contains(reason),
                "{}",
                failure.reason
            );
        }
        let blocked = parse(
            &json!({"promptFeedback": {"blockReason": "PROHIBITED_CONTENT"}}),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(!blocked.retry && blocked.reason.contains("PROHIBITED_CONTENT"));
        assert!(
            parse(&json!({"candidates": [part]}), &mut |_| {})
                .unwrap_err()
                .retry
        );
    }

    #[test]
    fn usage_is_reported_even_when_the_reply_hit_the_output_limit() {
        let mut usage = None;
        let failure = parse(
            &json!({
                "candidates": [{"content": {"parts": [{"text": "x"}]}, "finishReason": "MAX_TOKENS"}],
                "usageMetadata": {"promptTokenCount": 400, "candidatesTokenCount": 20, "thoughtsTokenCount": 30, "cachedContentTokenCount": 100}
            }),
            &mut |event| {
                if let Event::Usage(u) = event {
                    usage = Some(u);
                }
            },
        )
        .unwrap_err();
        assert!(failure.output_limit);
        let usage = usage.expect("usage emitted before the failure");
        assert_eq!(usage.prompt_tokens, Some(400));
        assert_eq!(usage.completion_tokens, Some(50));
        assert_eq!(usage.cached_tokens, Some(100));
    }

    #[test]
    fn a_reply_carries_thoughts_text_and_calls() {
        let reply = parse(&signed_response(), &mut |_| {}).unwrap();
        assert_eq!(reply.message.reasoning.as_deref(), Some("plan"));
        assert_eq!(reply.message.content.as_deref(), Some("Reading."));
        assert_eq!(reply.message.tool_calls.len(), 2);
        assert_eq!(
            reply.message.tool_calls[0].function.arguments,
            r#"{"path":"a"}"#
        );
    }
}
