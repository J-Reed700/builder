//! Wire protocols. Each one owns exactly three concerns for its API: how a
//! credential becomes request headers, how the conversation becomes a request
//! body, and how a response (streamed or not) becomes a validated [`Reply`].
//! Transport, retries, and capability probes stay in [`crate::Endpoint`].
mod anthropic;
pub use anthropic::refuse_subscription_token;
pub(crate) mod effort;
mod gemini;
mod openai;
mod openai_responses;
pub(crate) mod reply;
pub(crate) mod sse;

use crate::{
    Event, SseDecoder,
    endpoint::failure::{Failure, retryable_status},
    protocol::reply::Reply,
    protocol::sse::TruncatedUtf8,
};
use anyhow::{Result, ensure};
use builder_config::{
    Api, Profile, ReasoningEffort, Secret, SessionRuntimeConfig, default_api_key_envs_for_profile,
};
use builder_core::domain::protocol::{Message, Role, ToolCall};
use futures_util::StreamExt;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName};
use serde_json::Value;
use std::collections::BTreeMap;

/// Stamp the state of a test reply the way the endpoint does: the model and
/// server of the runtime that asked.
#[cfg(test)]
pub(crate) fn stamp_state(message: &mut Message, runtime: &SessionRuntimeConfig) {
    let state = message.provider_state.as_mut().expect("a reply with state");
    state.model = Some(runtime.model.clone());
    state.endpoint = Some(runtime.endpoint.clone());
}

/// An image's media type and base64 bytes, for a wire format. The agent loads
/// the bytes into the request; a reference without them is a bug upstream, so
/// it is an error here rather than a silently dropped picture.
pub(crate) fn image_payload(
    image: &builder_core::domain::image::ImageRef,
) -> Result<(&str, String)> {
    use base64::Engine;
    let data = image.data.as_deref().ok_or_else(|| {
        anyhow::anyhow!("The image {} was not loaded into the request", image.name)
    })?;
    Ok((
        image.media_type.as_str(),
        base64::engine::general_purpose::STANDARD.encode(data),
    ))
}

/// Upper bound on one response, streamed or buffered.
pub(crate) const RESPONSE_LIMIT: usize = 16 * 1024 * 1024;

/// Maximum tool calls accepted in a single assistant response across all protocols.
pub(super) const MAX_TOOL_CALLS: usize = 128;

/// Per-request choices made by the endpoint, independent of wire format.
pub(crate) struct Options {
    pub max_output_tokens: usize,
    /// Constrain the reply to one JSON object where the protocol can.
    pub json_mode: bool,
    /// Spend no output budget on hidden reasoning (memory extraction).
    pub suppress_thinking: bool,
    /// The server answered the llama.cpp `/props` probe.
    pub llama_cpp: bool,
}

/// How a protocol sends an explicit thinking budget: the field in words, or why
/// it is not sent.
type BudgetSent = fn(
    model: &str,
    budget: usize,
    max_output_tokens: usize,
    extra_body: &BTreeMap<String, Value>,
) -> Result<String, String>;

/// What the reasoning-effort tables (`effort.rs`) need to know about one
/// protocol: how it carries a level, which sampling fields it takes, and how
/// both read to the user. Each protocol file defines its own `DESCRIPTOR`, and
/// [`descriptor`] is the only place that names them all.
pub(crate) struct Descriptor {
    /// The request-body key whose presence in `extra_body` replaces the
    /// translation of a level, when the protocol has one.
    pub extra_body_replaces: Option<&'static str>,
    /// Sampling fields the API has no wire form for.
    pub unsupported_sampling: &'static [&'static str],
    /// The sampling fields the API rejects for `model`, given whether
    /// reasoning is on in the final request.
    pub rejected_sampling: fn(model: &str, reasoning_on: bool) -> &'static [&'static str],
    /// Why `rejected_sampling` fields are not sent, for the note; empty for a
    /// protocol whose `rejected_sampling` is always empty.
    pub rejection_why: fn(model: &str) -> String,
    /// Whether reasoning is on in a request, from the configuration alone.
    pub reasoning_on: fn(
        model: &str,
        effort: Option<ReasoningEffort>,
        max_output_tokens: usize,
        extra_body: &BTreeMap<String, Value>,
    ) -> bool,
    /// The note for a level the model does not take, if it does not.
    pub effort_note: fn(
        model: &str,
        effort: ReasoningEffort,
        extra_body: &BTreeMap<String, Value>,
    ) -> Option<String>,
    /// What `effort` does for `model`, in words.
    pub describe: fn(model: &str, effort: ReasoningEffort, max_output_tokens: usize) -> String,
    /// The field an explicit `reasoning_budget_tokens` sends, in words, or
    /// why it is not sent.
    pub budget: BudgetSent,
}

/// The [`Descriptor`] of `api`'s protocol.
pub(crate) fn descriptor(api: Api) -> &'static Descriptor {
    match api {
        Api::OpenAi => &openai::DESCRIPTOR,
        Api::OpenAiResponses => &openai_responses::DESCRIPTOR,
        Api::Anthropic => &anthropic::DESCRIPTOR,
        Api::Gemini => &gemini::DESCRIPTOR,
    }
}

/// An encoded request and the size of its conversation payload.
pub(crate) struct Request {
    pub body: Value,
    pub prompt_bytes: usize,
}

/// The wire protocol a profile's endpoint speaks, with any per-connection
/// state the protocol derives from its credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protocol {
    OpenAi,
    OpenAiResponses,
    Anthropic,
    Gemini,
}

impl Protocol {
    /// Select the protocol for `profile` and add its authentication headers.
    /// Explicit `Authorization` headers already in `headers` always win.
    pub(crate) fn connect(profile: &Profile, headers: &mut HeaderMap) -> Result<Self> {
        Ok(match profile.api {
            Api::OpenAi => {
                openai::authorize(profile, headers)?;
                Self::OpenAi
            }
            Api::OpenAiResponses => {
                openai::authorize(profile, headers)?;
                Self::OpenAiResponses
            }
            Api::Anthropic => {
                anthropic::authorize(profile, headers)?;
                Self::Anthropic
            }
            Api::Gemini => {
                gemini::authorize(profile, headers)?;
                Self::Gemini
            }
        })
    }

    pub(crate) fn api(self) -> Api {
        match self {
            Self::OpenAi => Api::OpenAi,
            Self::OpenAiResponses => Api::OpenAiResponses,
            Self::Anthropic => Api::Anthropic,
            Self::Gemini => Api::Gemini,
        }
    }

    /// Generation path relative to the profile's base URL. Gemini names the
    /// model and the streaming mode in it, so it depends on the runtime.
    pub(crate) fn generate_path(self, runtime: &SessionRuntimeConfig) -> Result<String> {
        Ok(match self {
            Self::OpenAi => "chat/completions".into(),
            Self::OpenAiResponses => "responses".into(),
            Self::Anthropic => "messages".into(),
            Self::Gemini => gemini::generate_path(&runtime.model, runtime.stream)?,
        })
    }

    /// The model-list path. Gemini pages its list at 50 by default.
    pub(crate) fn models_path(self) -> &'static str {
        match self {
            Self::Gemini => "models?pageSize=1000",
            _ => "models",
        }
    }

    /// See [`Api::has_server_extensions`].
    pub(crate) fn has_server_extensions(self) -> bool {
        self.api().has_server_extensions()
    }

    pub(crate) fn encode(
        self,
        runtime: &SessionRuntimeConfig,
        messages: &[Message],
        tools: &[Value],
        options: &Options,
    ) -> Result<Request> {
        // `extra_body` is merged over the body, so it must not name a key the
        // protocol sets itself (the conversation, the token budget, the tool
        // choice). Checked here so every protocol enforces its own list.
        let reserved = self.api().reserved_body_keys();
        if let Some(key) = runtime
            .extra_body
            .keys()
            .find(|key| reserved.contains(&key.as_str()))
        {
            anyhow::bail!(
                "extra_body cannot override '{key}': a {} request sets it itself",
                self.api()
            );
        }
        match self {
            Self::OpenAi => openai::encode(runtime, messages, tools, options),
            Self::OpenAiResponses => openai_responses::encode(runtime, messages, tools, options),
            Self::Anthropic => anthropic::encode(runtime, messages, tools, options),
            Self::Gemini => gemini::encode(runtime, messages, tools, options),
        }
    }

    pub(crate) async fn decode(
        self,
        response: reqwest::Response,
        stream: bool,
        runtime: &SessionRuntimeConfig,
        emit: &mut dyn FnMut(Event),
    ) -> std::result::Result<Reply, Failure> {
        let mut reply = self.decode_reply(response, stream, emit).await?;
        // The parsers do not know where the reply came from; the state they
        // keep is only good for that model on that server.
        if let Some(state) = &mut reply.message.provider_state {
            state.model = Some(runtime.model.clone());
            state.endpoint = Some(runtime.endpoint.clone());
        }
        Ok(reply)
    }

    async fn decode_reply(
        self,
        response: reqwest::Response,
        stream: bool,
        emit: &mut dyn FnMut(Event),
    ) -> std::result::Result<Reply, Failure> {
        match (self, stream) {
            (Self::OpenAi, true) => openai::stream(response, emit).await,
            (Self::OpenAiResponses, true) => openai_responses::stream(response, emit).await,
            (Self::Anthropic, true) => anthropic::stream(response, emit).await,
            (Self::Gemini, true) => gemini::stream(response, emit).await,
            (Self::OpenAi, false) => openai::parse(&read_json(response).await?, emit),
            (Self::OpenAiResponses, false) => {
                openai_responses::parse(&read_json(response).await?, emit)
            }
            (Self::Anthropic, false) => anthropic::parse(&read_json(response).await?, emit),
            (Self::Gemini, false) => gemini::parse(&read_json(response).await?, emit),
        }
    }
}

/// The profile's credential: `api_key`, then `api_key_env`, then the ambient
/// variables its official vendor host may be sent (see
/// [`default_api_key_envs_for_profile`]). Profile settings override the
/// environment, and a host that is not an official vendor gets no ambient key.
pub(super) fn resolve_credential(profile: &Profile) -> Result<Option<String>> {
    resolve_credential_in(profile, |var| std::env::var(var).ok())
}

/// Whether explicit authentication headers are already present on `headers`
/// (`Authorization` or a protocol-specific API-key header), in which case
/// configured `api_key` / ambient credentials are skipped.
pub(super) fn has_explicit_auth(headers: &HeaderMap, key_header: Option<&HeaderName>) -> bool {
    headers.contains_key(AUTHORIZATION)
        || key_header.is_some_and(|header| headers.contains_key(header))
}

/// Insert a sensitive credential header value so it never appears in debug output.
pub(super) fn insert_sensitive_header(
    headers: &mut HeaderMap,
    name: HeaderName,
    value: &str,
    what: &str,
) -> Result<()> {
    headers.insert(name, sensitive(value, what)?);
    Ok(())
}

/// Overlay user-configured `extra_body` entries onto an encoded request body.
pub(super) fn merge_extra_body(body: &mut Value, extra_body: &BTreeMap<String, Value>) {
    if let Some(object) = body.as_object_mut() {
        for (key, value) in extra_body {
            object.insert(key.clone(), value.clone());
        }
    }
}

/// Fallback text for a tool result whose originating assistant call is no
/// longer in the conversation (for example after rewind or compaction).
pub(super) fn orphan_tool_result_text(output: &str) -> String {
    format!(
        "<tool-result note=\"its call is no longer in the conversation\">\n{output}\n</tool-result>"
    )
}

/// Return an error when `value` carries a non-null top-level `"error"` field.
pub(super) fn check_error_field(source: &str, value: &Value) -> std::result::Result<(), Failure> {
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Err(in_stream_error(source, error));
    }
    Ok(())
}

/// Emit a live [`Event::ToolProgress`] snapshot for indexed streaming tool calls.
pub(super) fn emit_tool_progress(calls: &BTreeMap<u64, ToolCall>, emit: &mut dyn FnMut(Event)) {
    if let Some(latest) = calls.values().next_back() {
        emit(Event::ToolProgress {
            name: latest.function.name.clone(),
            calls: calls.len(),
            bytes: calls
                .values()
                .map(|call| call.function.arguments.len())
                .sum(),
        });
    }
}

/// [`resolve_credential`] over any source of variables.
fn resolve_credential_in(
    profile: &Profile,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<String>> {
    if let Some(secret) = &profile.api_key {
        return secret.resolve().map(Some);
    }
    if let Some(env) = &profile.api_key_env {
        return Secret::Environment { env: env.clone() }.resolve().map(Some);
    }
    Ok(default_api_key_envs_for_profile(profile)
        .iter()
        .find_map(|env| lookup(env).filter(|v| !v.trim().is_empty())))
}

/// Empty tool-call arguments mean "no arguments": a zero-argument tool then
/// validates the same whichever protocol produced the call. When arguments fail
/// strict JSON parsing, attempt lightweight deterministic repair (escaping raw
/// unescaped newlines/tabs inside JSON strings and stripping trailing commas)
/// before validation rejects the call.
pub(super) fn normalize_tool_calls(calls: &mut [ToolCall]) {
    for call in calls {
        if call.function.arguments.trim().is_empty() {
            call.function.arguments = "{}".into();
            continue;
        }
        if serde_json::from_str::<Value>(&call.function.arguments).is_err()
            && let Some(repaired) = repair_json_arguments(&call.function.arguments)
        {
            call.function.arguments = repaired;
        }
    }
}

/// Deterministic, zero-guessing JSON repair for common local-model tool-call
/// formatting slips: raw unescaped `\n`/`\r`/`\t` inside JSON string literals
/// and trailing commas before `}` or `]`. Returns `Some(repaired)` only when
/// the repaired text parses as a valid JSON object.
pub(crate) fn repair_json_arguments(raw: &str) -> Option<String> {
    let escaped = escape_raw_string_controls(raw);
    let cleaned = strip_trailing_commas(&escaped);
    let parsed: Value = serde_json::from_str(&cleaned).ok()?;
    parsed.is_object().then_some(cleaned)
}

fn escape_raw_string_controls(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    let mut in_string = false;
    let mut escaped = false;
    for ch in input.chars() {
        if !in_string {
            if ch == '"' {
                in_string = true;
            }
            out.push(ch);
            continue;
        }
        if escaped {
            escaped = false;
            out.push(ch);
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                out.push(ch);
            }
            '"' => {
                in_string = false;
                out.push(ch);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out
}

fn strip_trailing_commas(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut in_string = false;
    let mut escaped = false;
    for (idx, &ch) in chars.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            out.push(ch);
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            continue;
        }
        if ch == ',' {
            let next_non_ws = chars[idx + 1..].iter().find(|c| !c.is_whitespace());
            if matches!(next_non_ws, Some('}' | ']')) {
                continue;
            }
        }
        out.push(ch);
    }
    out
}

/// Split off the text of the leading system messages, which Anthropic, the
/// Responses API and Gemini carry in a field of their own, from the rest of
/// the conversation.
pub(super) fn split_system(messages: &[Message]) -> Result<(Vec<&str>, &[Message])> {
    let leading = messages
        .iter()
        .take_while(|m| m.role == Role::System)
        .count();
    let mut texts = Vec::new();
    for message in &messages[..leading] {
        ensure!(
            message.tool_calls.is_empty() && message.tool_call_id.is_none(),
            "Leading system messages must not contain tool metadata"
        );
        texts.extend(message.content.as_deref().filter(|t| !t.trim().is_empty()));
    }
    Ok((texts, &messages[leading..]))
}

/// The name, description and parameter schema of an OpenAI-style tool
/// definition, with the defaults every protocol applies.
pub(super) fn tool_parts(tool: &Value) -> (&Value, Value, Value) {
    let function = tool.get("function").unwrap_or(tool);
    (
        &function["name"],
        function
            .get("description")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
        function
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}})),
    )
}

/// How far a streamed reply has got, as judged by the protocol after each
/// event. Ordered: later states imply the earlier ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Progress {
    /// No finish or stop reason yet: the content may still be incomplete.
    Streaming,
    /// The finish or stop reason has arrived, so the content is complete. Only
    /// trailing bookkeeping (usage, the stop event) can still follow.
    Finished,
    /// The protocol's terminal event (`[DONE]`, `message_stop`) arrived.
    Terminal,
}

/// Feed every SSE event of a streamed response to `on_event` until it reports
/// [`Progress::Terminal`] or the connection closes. Returns the last progress
/// reported.
///
/// A connection that closes mid-event is a transient failure, never a
/// permanent one: the server did not send garbage, the network cut it off. At
/// EOF an unterminated trailing event is only dispatched when it is complete,
/// meaning `[DONE]` or a whole JSON document. The one exception is a cut after
/// [`Progress::Finished`]: the reply is already complete, so the incomplete
/// trailing event (usage, the stop event) is dropped instead of discarding the
/// generation and retrying it.
async fn read_events(
    response: reqwest::Response,
    mut on_event: impl FnMut(&str) -> std::result::Result<Progress, Failure>,
) -> std::result::Result<Progress, Failure> {
    let mut stream = response.bytes_stream();
    let mut decoder = SseDecoder::default();
    let mut events = Vec::new();
    let mut received = 0usize;
    let mut progress = Progress::Streaming;
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(Failure::interrupted)?;
        received += bytes.len();
        if received > RESPONSE_LIMIT {
            return Err(Failure::permanent("Response exceeds 16 MiB"));
        }
        events.clear();
        decoder
            .push_into(&bytes, &mut events)
            .map_err(|e| Failure::permanent(e.to_string()))?;
        for event in &events {
            progress = on_event(event)?;
            if progress == Progress::Terminal {
                return Ok(progress);
            }
        }
    }
    // A cut inside an event is fatal only while the reply may be incomplete.
    let cut = |progress| {
        if progress >= Progress::Finished {
            Ok(progress)
        } else {
            Err(Failure::transient("Connection ended mid-event"))
        }
    };
    events.clear();
    match decoder.finish_into(&mut events) {
        Ok(()) => {}
        Err(error) if error.is::<TruncatedUtf8>() => return cut(progress),
        Err(error) => return Err(Failure::permanent(error.to_string())),
    }
    for event in &events {
        if event != "[DONE]" && serde_json::from_str::<Value>(event).is_err() {
            return cut(progress);
        }
        progress = on_event(event)?;
        if progress == Progress::Terminal {
            break;
        }
    }
    Ok(progress)
}

/// Buffer a whole non-streaming response under [`RESPONSE_LIMIT`].
async fn read_json(response: reqwest::Response) -> std::result::Result<Value, Failure> {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(Failure::interrupted)?;
        if bytes.len().saturating_add(chunk.len()) > RESPONSE_LIMIT {
            return Err(Failure::permanent("Response exceeds 16 MiB"));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| Failure::transient("Endpoint returned incomplete or invalid JSON"))
}

/// Classify the `error` object of an in-stream error event, for every
/// protocol: `source` names who sent it ("Claude", "Endpoint", "Gemini").
///
/// Only server, overload, and rate-limit errors are worth another attempt;
/// anything else (invalid request, quota, auth, unknown) would fail the same
/// way again. The kind comes from `type`, `code`, `status`, or all of them,
/// which servers send as a string (`overloaded_error`, `rate_limit_exceeded`,
/// Gemini's `UNAVAILABLE`), an HTTP-style number (`503`), or a numeric string
/// (`"503"`).
pub(crate) fn in_stream_error(source: &str, error: &Value) -> Failure {
    const TRANSIENT_KINDS: [&str; 8] = [
        "server_error",
        "api_error",
        "overloaded",
        "rate_limit",
        // Gemini's canonical statuses.
        "unavailable",
        "resource_exhausted",
        "internal",
        "deadline_exceeded",
    ];
    let text = |key: &str| error.get(key).and_then(Value::as_str).unwrap_or_default();
    let labels = [text("type"), text("code"), text("status")];
    let status = error.get("code").and_then(|code| {
        code.as_u64()
            .or_else(|| code.as_str().and_then(|s| s.parse().ok()))
    });
    let transient = labels.iter().any(|label| {
        let label = label.to_ascii_lowercase();
        TRANSIENT_KINDS.iter().any(|marker| label.contains(marker))
    }) || status
        .and_then(|status| u16::try_from(status).ok())
        .is_some_and(retryable_status);
    let label = labels
        .into_iter()
        .find(|label| !label.is_empty())
        .map_or_else(
            || status.map_or_else(|| "error".to_owned(), |status| status.to_string()),
            str::to_owned,
        );
    // The server's own words help more than its label, but one line of them:
    // an error body can be long and is not ours to print whole.
    let detail: String = text("message")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let detail = crate::endpoint::failure::scrub_error_secrets(detail.trim());
    let detail: String = detail.chars().take(200).collect();
    let detail = detail.trim();
    let reason = if detail.is_empty() {
        format!("{source} returned an in-stream {label}")
    } else {
        format!("{source} returned an in-stream {label}: {detail}")
    };
    if transient {
        Failure::transient(reason)
    } else {
        Failure::permanent(reason)
    }
}

/// Mark a header value sensitive so it never appears in debug output.
fn sensitive(value: &str, what: &str) -> Result<reqwest::header::HeaderValue> {
    let mut value = reqwest::header::HeaderValue::from_str(value)
        .map_err(|_| anyhow::anyhow!("Invalid {what} header value"))?;
    value.set_sensitive(true);
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stamp() -> SessionRuntimeConfig {
        SessionRuntimeConfig {
            model: "m".into(),
            ..SessionRuntimeConfig::from_profile(&Profile::default())
        }
    }

    fn picture() -> builder_core::domain::image::ImageRef {
        let mut image = builder_core::domain::image::ImageRef::describe(
            "shot.png",
            b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x04\0\0\0\x03\x08\x06\0\0\0",
        )
        .unwrap();
        image.data = Some(std::sync::Arc::new(vec![1, 2, 3]));
        image
    }

    fn encoded(protocol: Protocol, message: Message) -> Value {
        let options = Options {
            max_output_tokens: 64,
            json_mode: false,
            suppress_thinking: false,
            llama_cpp: false,
        };
        protocol
            .encode(&stamp(), &[message], &[], &options)
            .unwrap()
            .body
    }

    #[test]
    fn a_user_image_is_encoded_per_protocol() {
        let with = Message::text(Role::User, "what is this?").with_images(vec![picture()]);
        let data = "AQID";
        assert_eq!(
            encoded(Protocol::Anthropic, with.clone())["messages"][0],
            json!({"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data}},
                {"type": "text", "text": "what is this?", "cache_control": {"type": "ephemeral"}}]})
        );
        assert_eq!(
            encoded(Protocol::OpenAi, with.clone())["messages"][0],
            json!({"role": "user", "content": [
                {"type": "text", "text": "what is this?"},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{data}")}}]})
        );
        assert_eq!(
            encoded(Protocol::OpenAiResponses, with.clone())["input"][0],
            json!({"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "what is this?"},
                {"type": "input_image", "image_url": format!("data:image/png;base64,{data}")}]})
        );
        assert_eq!(
            encoded(Protocol::Gemini, with.clone())["contents"][0],
            json!({"role": "user", "parts": [
                {"inline_data": {"mime_type": "image/png", "data": data}},
                {"text": "what is this?"}]})
        );
    }

    #[test]
    fn a_message_without_images_keeps_its_plain_text_form() {
        let plain = Message::text(Role::User, "hi");
        assert_eq!(
            encoded(Protocol::OpenAi, plain.clone())["messages"][0],
            json!({"role": "user", "content": "hi"})
        );
        assert!(encoded(Protocol::Anthropic, plain)["messages"][0]["content"][1].is_null());
    }

    #[test]
    fn an_image_that_was_not_loaded_is_an_error_not_a_dropped_picture() {
        let mut image = picture();
        image.data = None;
        let message = Message::text(Role::User, "x").with_images(vec![image]);
        let options = Options {
            max_output_tokens: 64,
            json_mode: false,
            suppress_thinking: false,
            llama_cpp: false,
        };
        assert!(
            Protocol::OpenAi
                .encode(&stamp(), &[message], &[], &options)
                .is_err()
        );
    }

    async fn decode(protocol: Protocol, body: &[u8]) -> std::result::Result<Reply, Failure> {
        let response = reqwest::Response::from(http::Response::new(body.to_vec()));
        protocol.decode(response, true, &stamp(), &mut |_| {}).await
    }

    const ANTHROPIC: Protocol = Protocol::Anthropic;

    fn responses_stream(tail: &str) -> Vec<u8> {
        format!(
            "data: {{\"type\":\"response.output_text.delta\",\"output_index\":0,\"item_id\":\"m\",\"delta\":\"hi\"}}\n\n{tail}"
        )
        .into_bytes()
    }

    fn gemini_stream(tail: &str) -> Vec<u8> {
        format!(
            "data: {{\"candidates\":[{{\"content\":{{\"parts\":[{{\"text\":\"hi\"}}]}}}}]}}\n\n{tail}"
        )
        .into_bytes()
    }

    const GEMINI_FINISH: &str =
        "data: {\"candidates\":[{\"content\":{\"parts\":[]},\"finishReason\":\"STOP\"}]}\n\n";

    fn openai_stream(tail: &str) -> Vec<u8> {
        format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"hi\"}}}}]}}\n\n{tail}")
            .into_bytes()
    }

    fn anthropic_stream(tail: &str) -> Vec<u8> {
        format!(
            "data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"hi\"}}}}\n\n{tail}"
        )
        .into_bytes()
    }

    /// What `config connect` makes of each preset reads the vendor's own
    /// variables, so a Google key works as it does
    /// for a profile written by hand.
    #[test]
    fn a_connected_preset_reads_every_ambient_variable_of_its_vendor() {
        use builder_config::find_preset;
        let only =
            |var: &'static str| move |name: &str| (name == var).then(|| "the-key".to_owned());
        for (preset, var) in [
            ("anthropic", "ANTHROPIC_API_KEY"),
            ("gemini", "GOOGLE_API_KEY"),
            ("gemini", "GEMINI_API_KEY"),
            ("openai", "OPENAI_API_KEY"),
        ] {
            let profile = find_preset(preset).unwrap().to_profile();
            assert_eq!(
                resolve_credential_in(&profile, only(var))
                    .unwrap()
                    .as_deref(),
                Some("the-key"),
                "{preset} with only {var}"
            );
            assert_eq!(resolve_credential_in(&profile, |_| None).unwrap(), None);
        }
        // An explicit variable still wins over the ambient table.
        let mut profile = find_preset("anthropic").unwrap().to_profile();
        profile.api_key_env = Some("MY_KEY".into());
        let lookup = |name: &str| Some(format!("value-of-{name}"));
        let error = resolve_credential_in(&profile, lookup).unwrap_err();
        assert!(error.to_string().contains("MY_KEY"), "{error}");
    }

    #[tokio::test]
    async fn the_provider_state_of_a_reply_records_the_model_that_made_it() {
        let body = b"data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs\",\"encrypted_content\":\"ENC\",\"summary\":[]}}\n\n\
            data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"item_id\":\"m\",\"delta\":\"hi\"}\n\n\
            data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n";
        let response = reqwest::Response::from(http::Response::new(body.to_vec()));
        let reply = Protocol::OpenAiResponses
            .decode(
                response,
                true,
                &SessionRuntimeConfig {
                    model: "gpt-5".into(),
                    ..stamp()
                },
                &mut |_| {},
            )
            .await
            .unwrap();
        let state = reply.message.provider_state.expect("reasoning kept");
        assert_eq!(state.model.as_deref(), Some("gpt-5"));
        assert_eq!(state.endpoint, Some(stamp().endpoint));
    }

    #[tokio::test]
    async fn a_stream_cut_mid_event_is_transient_for_every_protocol() {
        let cut_in_json_openai = openai_stream("data: {\"choices\":[{\"delta\":{\"con");
        let cut_in_json_anthropic = anthropic_stream("data: {\"type\":\"message_de");
        let mut cut_in_char_openai =
            openai_stream("data: {\"choices\":[{\"delta\":{\"content\":\"");
        cut_in_char_openai.extend_from_slice(&"🦀".as_bytes()[..2]);
        let mut cut_in_char_anthropic = anthropic_stream("data: {\"type\":\"ping\",\"x\":\"");
        cut_in_char_anthropic.extend_from_slice(&"🦀".as_bytes()[..2]);
        let mut cut_in_char_responses =
            responses_stream("data: {\"type\":\"response.output_text.delta\",\"delta\":\"");
        cut_in_char_responses.extend_from_slice(&"🦀".as_bytes()[..2]);
        let mut cut_in_char_gemini = gemini_stream("data: {\"candidates\":[{\"x\":\"");
        cut_in_char_gemini.extend_from_slice(&"🦀".as_bytes()[..2]);
        for (protocol, body) in [
            (Protocol::OpenAi, cut_in_json_openai),
            (ANTHROPIC, cut_in_json_anthropic),
            (Protocol::OpenAi, cut_in_char_openai),
            (ANTHROPIC, cut_in_char_anthropic),
            (
                Protocol::OpenAiResponses,
                responses_stream("data: {\"type\":\"response.output_te"),
            ),
            (Protocol::OpenAiResponses, cut_in_char_responses),
            (
                Protocol::Gemini,
                gemini_stream("data: {\"candidates\":[{\"con"),
            ),
            (Protocol::Gemini, cut_in_char_gemini),
        ] {
            let failure = decode(protocol, &body).await.unwrap_err();
            assert!(failure.retry, "{protocol:?}: {}", failure.reason);
            assert!(failure.reason.contains("mid-event"), "{}", failure.reason);
        }
    }

    #[tokio::test]
    async fn in_stream_errors_are_transient_only_for_server_overload_and_rate_errors() {
        // (error object, whether another attempt may succeed), sent through
        // both protocols' stream decoders.
        let cases = [
            (json!({"type": "server_error", "message": "boom"}), true),
            (json!({"type": "overloaded_error"}), true),
            (json!({"type": "rate_limit_error"}), true),
            (json!({"type": "api_error"}), true),
            (json!({"code": "rate_limit_exceeded"}), true),
            (json!({"code": 503, "type": "unavailable_error"}), true),
            (json!({"code": 429}), true),
            (json!({"code": "503"}), true),
            (json!({"code": "429", "type": "x"}), true),
            (
                json!({"type": "invalid_request_error", "code": "context_length_exceeded"}),
                false,
            ),
            (json!({"type": "authentication_error"}), false),
            (
                json!({"type": "insufficient_quota", "code": "insufficient_quota"}),
                false,
            ),
            (json!({"code": 401, "message": "bad key"}), false),
            (json!({"code": "401"}), false),
            (json!({"code": 400}), false),
            (json!({"code": "soon"}), false),
            // Gemini's canonical statuses, with and without a numeric code.
            (json!({"code": 503, "status": "UNAVAILABLE"}), true),
            (json!({"status": "UNAVAILABLE"}), true),
            (json!({"status": "RESOURCE_EXHAUSTED"}), true),
            (json!({"status": "INTERNAL"}), true),
            (json!({"status": "DEADLINE_EXCEEDED"}), true),
            (json!({"code": 400, "status": "INVALID_ARGUMENT"}), false),
            (json!({"code": 403, "status": "PERMISSION_DENIED"}), false),
            (json!({}), false),
            (json!("something went wrong"), false),
        ];
        for (error, retry) in cases {
            for (protocol, event) in [
                (Protocol::OpenAi, json!({"error": error})),
                (ANTHROPIC, json!({"type": "error", "error": error})),
                (Protocol::Gemini, json!({"error": error})),
                (
                    Protocol::OpenAiResponses,
                    json!({"type": "response.failed", "response": {"error": error}}),
                ),
            ] {
                let body = format!("data: {event}\n\n");
                let failure = decode(protocol, body.as_bytes()).await.unwrap_err();
                assert_eq!(
                    failure.retry, retry,
                    "{protocol:?} {error}: {}",
                    failure.reason
                );
            }
        }
    }

    #[tokio::test]
    async fn a_cut_after_the_finish_reason_keeps_the_complete_reply_for_the_protocols_that_have_one()
     {
        let openai_finish = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
        let anthropic_finish =
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n";
        let mut openai_char =
            openai_stream(&format!("{openai_finish}data: {{\"usage\":{{\"x\":\""));
        openai_char.extend_from_slice(&"🦀".as_bytes()[..2]);
        let mut anthropic_char = anthropic_stream(&format!(
            "{anthropic_finish}data: {{\"type\":\"ping\",\"x\":\""
        ));
        anthropic_char.extend_from_slice(&"🦀".as_bytes()[..2]);
        let mut gemini_char = gemini_stream(&format!(
            "{GEMINI_FINISH}data: {{\"usageMetadata\":{{\"x\":\""
        ));
        gemini_char.extend_from_slice(&"🦀".as_bytes()[..2]);
        for (protocol, body) in [
            (
                Protocol::Gemini,
                gemini_stream(&format!("{GEMINI_FINISH}data: {{\"usageMeta")),
            ),
            (Protocol::Gemini, gemini_char),
            (
                Protocol::OpenAi,
                openai_stream(&format!("{openai_finish}data: {{\"usage\":{{\"prompt_tok")),
            ),
            (Protocol::OpenAi, openai_char),
            (
                ANTHROPIC,
                anthropic_stream(&format!("{anthropic_finish}data: {{\"type\":\"message_st")),
            ),
            (ANTHROPIC, anthropic_char),
        ] {
            let reply = decode(protocol, &body).await.unwrap_or_else(|failure| {
                panic!("{protocol:?}: {}", failure.reason);
            });
            assert_eq!(reply.message.content.as_deref(), Some("hi"), "{protocol:?}");
            assert!(reply.usage.is_none(), "{protocol:?}");
        }
    }

    #[tokio::test]
    async fn a_complete_unterminated_final_event_is_still_dispatched() {
        let openai =
            openai_stream("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}");
        let reply = decode(Protocol::OpenAi, &openai).await.unwrap();
        assert_eq!(reply.message.content.as_deref(), Some("hi"));
        let anthropic = anthropic_stream(
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}",
        );
        let reply = decode(ANTHROPIC, &anthropic).await.unwrap();
        assert_eq!(reply.message.content.as_deref(), Some("hi"));
    }

    #[test]
    fn repair_json_arguments_fixes_trailing_commas_and_raw_newlines() {
        let trailing = r#"{"path": "src/lib.rs", "lines": [1, 2,],}"#;
        let fixed = repair_json_arguments(trailing).expect("trailing commas repaired");
        let parsed: Value = serde_json::from_str(&fixed).unwrap();
        assert_eq!(parsed["path"], "src/lib.rs");
        assert_eq!(parsed["lines"], json!([1, 2]));

        let raw_newline = "{\"path\":\"a.rs\",\"new\":\"line1\nline2\tindent\"}";
        let fixed = repair_json_arguments(raw_newline).expect("raw newline repaired");
        let parsed: Value = serde_json::from_str(&fixed).unwrap();
        assert_eq!(parsed["new"], "line1\nline2\tindent");

        // Non-object JSON and truly broken JSON stay rejected.
        assert!(repair_json_arguments("[1, 2,]").is_none());
        assert!(repair_json_arguments("{\"path\": \"unterminated").is_none());
    }

    #[test]
    fn in_stream_error_scrubs_echoed_credentials() {
        let failure = in_stream_error(
            "Endpoint",
            &json!({
                "type": "invalid_api_key",
                "message": "Rejected Bearer my-secret-999 and sk-ant-api03-secretvalue123"
            }),
        );
        assert!(
            !failure.reason.contains("my-secret-999"),
            "{}",
            failure.reason
        );
        assert!(
            !failure.reason.contains("secretvalue123"),
            "{}",
            failure.reason
        );
        assert!(failure.reason.contains("[redacted]"), "{}", failure.reason);
    }
}
