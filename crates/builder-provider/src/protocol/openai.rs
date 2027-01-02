//! OpenAI-compatible `/chat/completions` (llama.cpp, Strata, Ollama, vLLM, gateways).
use super::{
    Descriptor, MAX_TOOL_CALLS, Options, Progress, Request, check_error_field, emit_tool_progress,
    has_explicit_auth, insert_sensitive_header, merge_extra_body, normalize_tool_calls,
    orphan_tool_result_text, read_events, resolve_credential,
};
use crate::{
    Activity, Event, OutputLimit,
    endpoint::failure::Failure,
    protocol::effort,
    protocol::reply::{Reply, validate},
};
use anyhow::{Result, ensure};
use builder_config::{
    Api, Profile, ReasoningEffort, ReasoningHistory, SessionRuntimeConfig, ToolChoice,
};
use builder_core::domain::protocol::{Function, Message, Role, Timings, ToolCall, Usage};
use reqwest::header::{AUTHORIZATION, HeaderMap};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

const OPEN_THINK: &str = "<think>";
const CLOSE_THINK: &str = "</think>";

/// Bearer auth from `api_key`, `api_key_env`, or the ambient variable of the
/// vendor host (see `resolve_credential`); shared by the Responses API.
/// Explicit proxy auth wins, and a shadowed API-key env var need not exist.
pub(super) fn authorize(profile: &Profile, headers: &mut HeaderMap) -> Result<()> {
    if has_explicit_auth(headers, None) {
        return Ok(());
    }
    if let Some(key) = resolve_credential(profile)? {
        insert_sensitive_header(
            headers,
            AUTHORIZATION,
            &format!("Bearer {}", key.trim()),
            "API key",
        )?;
    } else if let Some(var) = builder_config::default_api_key_envs_for_profile(profile).first() {
        // A vendor's own host always wants a key; any other may not.
        anyhow::bail!(
            "No API key for {}. Set {var}, or configure api_key / api_key_env on the profile",
            profile.base_url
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
    // Replay reasoning according to `builder_config::ReasoningHistory`:
    // - `Send`: every assistant message
    // - `CurrentTurn`: assistant messages after the latest real user turn
    //   (ignoring trailing ephemeral runtime packets) so interleaved thinking
    //   survives mid-tool-loop without bloating completed prior turns
    // - `Strip`: never replay reasoning_content
    let current_turn_start = outbound
        .iter()
        .rposition(|m| m.role == Role::User && !is_ephemeral_runtime_user_message(m))
        .map_or(0, |idx| idx + 1);
    let mut wire = Vec::with_capacity(outbound.len());
    let mut seen_call_ids: HashSet<&str> = HashSet::new();
    for (idx, message) in outbound.iter().enumerate() {
        if message.role == Role::Assistant {
            for call in &message.tool_calls {
                seen_call_ids.insert(call.id.as_str());
            }
        }
        if message.role == Role::Tool
            && !message
                .tool_call_id
                .as_deref()
                .is_some_and(|id| !id.is_empty() && seen_call_ids.contains(id))
        {
            wire.push(json!({
                "role": "user",
                "content": orphan_tool_result_text(message.content.as_deref().unwrap_or("")),
            }));
            continue;
        }
        let mut value = serde_json::to_value(message)?;
        let object = value
            .as_object_mut()
            .expect("a message serializes as an object");
        object.remove("reasoning");
        object.remove("images");
        object.remove("provider_state");
        if message.role == Role::User && !message.images.is_empty() {
            // Text, then the pictures as data URLs: the form llama.cpp,
            // Ollama and vLLM accept on their OpenAI-compatible endpoints.
            let mut parts =
                vec![json!({"type": "text", "text": message.content.as_deref().unwrap_or("")})];
            for image in &message.images {
                let (media_type, data) = super::image_payload(image)?;
                parts.push(json!({
                    "type": "image_url",
                    "image_url": {"url": format!("data:{media_type};base64,{data}")},
                }));
            }
            object.insert("content".into(), Value::Array(parts));
        }
        let replay_reasoning = match runtime.reasoning_history {
            ReasoningHistory::Send => true,
            ReasoningHistory::CurrentTurn => idx >= current_turn_start,
            ReasoningHistory::Strip => false,
        };
        if replay_reasoning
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
    let prompt_bytes = builder_core::text::json_byte_len(&wire)?;
    let max_tokens_key = if effort::is_reasoning_family(&runtime.model) {
        "max_completion_tokens"
    } else {
        "max_tokens"
    };
    let mut body = json!({
        "model": runtime.model,
        "messages": wire,
        "stream": runtime.stream,
        max_tokens_key: options.max_output_tokens,
    });
    if runtime.stream && runtime.stream_usage {
        // Streams carry usage only on request; it calibrates the context budget.
        body["stream_options"] = json!({"include_usage": true});
    }
    if runtime.tools && !tools.is_empty() {
        body["tools"] = json!(tools);
        // Only with tools: a server rejects a choice among none.
        if runtime.tool_choice == ToolChoice::None {
            body["tool_choice"] = json!("none");
        }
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
    // The user's explicit level, translated once for this API; nothing is sent
    // unless one was set, because most servers speaking this API do not know
    // the field. An `extra_body` entry for the same key replaces it.
    if !options.suppress_thinking
        && let Some(level) = runtime.reasoning_effort
    {
        match effort::chat(&runtime.model, level, options.llama_cpp) {
            effort::Chat::Field(wire) => body["reasoning_effort"] = json!(wire),
            effort::Chat::TemplateOff => switch_thinking_off(&mut body),
        }
    }
    // OpenAI refuses a request with a field it does not know, so its own
    // reasoning models are not sent this one.
    if let Some(budget) = effort::explicit_budget(runtime, options.suppress_thinking)
        && !effort::is_reasoning_family(&runtime.model)
    {
        body["reasoning_budget_tokens"] = json!(budget);
    }
    if runtime.stream && options.llama_cpp {
        // Prompt processing can take minutes on a local model with nothing
        // else on the stream; its progress shows the request is being worked
        // on, and keeps a deadline on silence from cutting it off. An
        // `extra_body` entry for it replaces this.
        body["return_progress"] = json!(true);
    }
    merge_extra_body(&mut body, &runtime.extra_body);
    if options.suppress_thinking {
        if let Some(object) = body.as_object_mut() {
            object.remove("reasoning_effort");
            object.remove("reasoning_budget_tokens");
        }
        if runtime.extra_body.contains_key("chat_template_kwargs") || options.llama_cpp {
            // Only where the switch is understood: an explicit extra_body entry
            // or a server that answered the llama.cpp probe.
            switch_thinking_off(&mut body);
        }
    }
    // OpenAI's reasoning families reject sampling; every other model behind
    // this API keeps what the user configured, `reasoning_effort` or not.
    let reasoning_on = if options.suppress_thinking {
        let template_off = body["chat_template_kwargs"]["enable_thinking"] == json!(false);
        !template_off && effort::openai_reasoning_on(&runtime.model, None)
    } else if body["chat_template_kwargs"]["enable_thinking"] == json!(false) {
        false
    } else {
        effective_reasoning_on(
            &runtime.model,
            runtime.reasoning_effort,
            &runtime.extra_body,
        )
    };
    effort::enforce_sampling(&mut body, Api::OpenAi, &runtime.model, reasoning_on);
    Ok(Request { body, prompt_bytes })
}

/// Whether reasoning is effectively on for Chat Completions given `model`,
/// configured `effort`, and `extra_body`. Shared by `encode()` and
/// `DESCRIPTOR.reasoning_on` so request notes and wire encoding never disagree.
fn effective_reasoning_on(
    model: &str,
    effort: Option<ReasoningEffort>,
    extra_body: &std::collections::BTreeMap<String, Value>,
) -> bool {
    let template_off = extra_body
        .get("chat_template_kwargs")
        .and_then(|kwargs| kwargs.get("enable_thinking"))
        == Some(&json!(false));
    if template_off {
        return false;
    }
    let wire_level = match extra_body.get("reasoning_effort") {
        Some(val) => val.as_str(),
        None => effort.map(|level| effort::openai_level(model, level)),
    };
    effort::openai_reasoning_on(model, wire_level)
}

/// Runtime-injected user-role messages (ephemeral runtime packets, memory
/// snapshots, and attachment headers) do not begin a new user turn; scheduled
/// task prompts do.
fn is_ephemeral_runtime_user_message(message: &Message) -> bool {
    use builder_core::domain::markers::{WORKFLOW_HANDOFF_PREFIX, is_non_turn_user_marker};
    message.role == Role::User
        && message.content.as_deref().is_some_and(|text| {
            is_non_turn_user_marker(text) && !text.starts_with(WORKFLOW_HANDOFF_PREFIX)
        })
}

/// The llama.cpp chat-template switch for thinking.
fn switch_thinking_off(body: &mut Value) {
    if !body["chat_template_kwargs"].is_object() {
        body["chat_template_kwargs"] = json!({});
    }
    body["chat_template_kwargs"]["enable_thinking"] = json!(false);
}

/// Extract OpenAI `usage` and llama.cpp/Strata `timings` from a response or SSE chunk.
fn parse_usage_and_timings(value: &Value) -> Option<Usage> {
    let mut usage = Usage::default();
    if let Some(u) = value.get("usage").filter(|v| v.is_object()) {
        usage.prompt_tokens = u.get("prompt_tokens").and_then(Value::as_u64);
        usage.completion_tokens = u.get("completion_tokens").and_then(Value::as_u64);
        usage.reasoning_tokens = u
            .pointer("/completion_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64);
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

/// One classified span of assistant content.
#[derive(Debug, PartialEq)]
enum Piece {
    Visible(String),
    Think(String),
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Mode {
    /// Only whitespace so far: the next text decides whether `<think>` opens.
    #[default]
    Start,
    /// Inside an opened `<think>` block.
    Thinking,
    /// Content began without `<think>` and no visible text has gone out yet,
    /// so a `</think>` still means the chat template opened the thinking.
    Answer,
    /// After closing at least one real `<think>...</think>` block: another
    /// `<think>` immediately after `</think>` or at the start of a new line
    /// opens a subsequent thinking block, while literal inline `<think>`
    /// mid-line stays visible.
    BetweenBlocks,
    /// Everything from here on is answer text, `<think>` and `</think>` included.
    Passthrough,
}

/// Incremental splitter of inline `<think>` reasoning from answer text, for
/// servers that leave it in `content`. It is correct at arbitrary chunk
/// boundaries, and it is used two ways:
///
/// - Fed the whole content at once ([`split_content`]) it is exact. That is
///   how a buffered reply is split and how a streamed reply's persisted
///   message is split, so both agree.
/// - Fed chunk by chunk it classifies what a stream shows as it arrives. Text
///   already shown cannot be retracted, so this *display* can differ from the
///   persisted result. See the template-opened case below.
///
/// - `<think>` opens reasoning at the start of the content (after optional
///   whitespace), and for immediately consecutive blocks separated purely by
///   whitespace after `</think>` when the response carries no structured
///   reasoning field. The moment any non-whitespace answer prose appears
///   outside `<think>...</think>`, the splitter enters `Mode::Passthrough`
///   permanently so an answer quoting or discussing `<think>` tags is never
///   swallowed into reasoning.
/// - A `</think>` with no opening tag means the template opened the thinking:
///   the text before it is reasoning, provided no visible text has been
///   emitted yet.
/// - Newlines directly after a closing tag are dropped; other leading
///   whitespace of real content is kept.
#[derive(Default)]
struct ThinkSplitter {
    mode: Mode,
    pending: String,
    trim_newlines: bool,
    emitted_think: bool,
    last_think_ended_newline: bool,
}

impl ThinkSplitter {
    /// Classify `chunk` and pass each emitted [`Piece`] to `on_piece` without
    /// allocating an intermediate `Vec`. `reasoning_field` is whether the
    /// response has a structured reasoning field (`reasoning_content`,
    /// `reasoning`), in which case inline tags are never interpreted.
    fn push_with(&mut self, chunk: &str, reasoning_field: bool, mut on_piece: impl FnMut(Piece)) {
        if reasoning_field && matches!(self.mode, Mode::Start | Mode::Answer | Mode::BetweenBlocks)
        {
            self.mode = Mode::Passthrough;
        }
        if self.mode == Mode::Passthrough && self.pending.is_empty() {
            self.visible(chunk, &mut on_piece);
            return;
        }
        self.pending.push_str(chunk);
        loop {
            match self.mode {
                Mode::Passthrough => {
                    let text = std::mem::take(&mut self.pending);
                    self.visible_owned(text, &mut on_piece);
                    return;
                }
                Mode::Start => {
                    let body = self.pending.trim_start();
                    if let Some(rest) = body.strip_prefix(OPEN_THINK) {
                        self.pending = rest.to_owned();
                        self.mode = Mode::Thinking;
                    } else if body.is_empty() || OPEN_THINK.starts_with(body) {
                        return;
                    } else {
                        self.mode = Mode::Answer;
                    }
                }
                Mode::Thinking | Mode::Answer => {
                    if let Some(pos) = self.pending.find(CLOSE_THINK) {
                        if self.mode == Mode::Answer && self.pending[..pos].contains(OPEN_THINK) {
                            // The text discusses the tag pair; it is not reasoning.
                            self.mode = Mode::Passthrough;
                            continue;
                        }
                        let before = self.pending[..pos].to_owned();
                        self.pending.drain(..pos + CLOSE_THINK.len());
                        self.push_think_chunk(before, &mut on_piece);
                        self.mode = Mode::BetweenBlocks;
                        self.trim_newlines = true;
                        continue;
                    }
                    // Hold back only a suffix that may become the closing tag.
                    let keep = partial_tag_suffix_len(&self.pending, CLOSE_THINK);
                    let flush = if keep == 0 {
                        std::mem::take(&mut self.pending)
                    } else {
                        let split = self.pending.len() - keep;
                        let head = self.pending[..split].to_owned();
                        self.pending.drain(..split);
                        head
                    };
                    if self.mode == Mode::Thinking {
                        self.push_think_chunk(flush, &mut on_piece);
                        return;
                    }
                    self.visible_owned(flush, &mut on_piece);
                    if self.mode == Mode::Answer {
                        return;
                    }
                }
                Mode::BetweenBlocks => {
                    if self.pending.is_empty() {
                        return;
                    }
                    // Only consecutive `<think>...</think>` blocks separated
                    // purely by whitespace are parsed as reasoning. The instant
                    // any non-whitespace answer prose appears, switch permanently
                    // to `Mode::Passthrough` so an answer quoting or explaining
                    // `<think>` chat templates is never swallowed into reasoning.
                    let ws_len = self.pending.len() - self.pending.trim_start().len();
                    let rest = &self.pending[ws_len..];
                    if rest.is_empty() || OPEN_THINK.starts_with(rest) {
                        // Hold whitespace or a partial `<think` until the next chunk clarifies.
                        return;
                    }
                    if let Some(after_open) = rest.strip_prefix(OPEN_THINK) {
                        let tail = after_open.to_owned();
                        self.pending = tail;
                        self.trim_newlines = false;
                        if self.emitted_think && !self.last_think_ended_newline {
                            self.push_think_chunk("\n".to_owned(), &mut on_piece);
                        }
                        self.mode = Mode::Thinking;
                        continue;
                    }
                    let text = std::mem::take(&mut self.pending);
                    self.mode = Mode::Passthrough;
                    self.visible_owned(text, &mut on_piece);
                    return;
                }
            }
        }
    }

    /// Flush whatever is held back when the content ends.
    fn finish_with(&mut self, mut on_piece: impl FnMut(Piece)) {
        let rest = std::mem::take(&mut self.pending);
        if self.mode == Mode::Thinking {
            self.push_think_chunk(rest, &mut on_piece);
        } else {
            self.visible_owned(rest, &mut on_piece);
        }
    }

    fn push_think_chunk(&mut self, text: String, on_piece: &mut impl FnMut(Piece)) {
        if !text.is_empty() {
            self.emitted_think = true;
            self.last_think_ended_newline = text.ends_with('\n');
            on_piece(Piece::Think(text));
        }
    }

    fn visible(&mut self, text: &str, on_piece: &mut impl FnMut(Piece)) {
        let text = if self.trim_newlines {
            text.trim_start_matches(['\r', '\n'])
        } else {
            text
        };
        if text.is_empty() {
            return;
        }
        self.trim_newlines = false;
        if self.mode == Mode::Answer && !text.trim().is_empty() {
            // Visible text is out: a later `</think>` is no longer a template tag.
            self.mode = Mode::Passthrough;
        }
        on_piece(Piece::Visible(text.to_owned()));
    }

    fn visible_owned(&mut self, mut text: String, on_piece: &mut impl FnMut(Piece)) {
        if self.trim_newlines {
            let trimmed_len = text.len() - text.trim_start_matches(['\r', '\n']).len();
            if trimmed_len > 0 {
                text.drain(..trimmed_len);
            }
        }
        if text.is_empty() {
            return;
        }
        self.trim_newlines = false;
        if self.mode == Mode::Answer && !text.trim().is_empty() {
            // Visible text is out: a later `</think>` is no longer a template tag.
            self.mode = Mode::Passthrough;
        }
        on_piece(Piece::Visible(text));
    }
}

/// Split complete `content` into its answer and reasoning, the way a buffered
/// reply is and the way a streamed reply is persisted. `structured` is the
/// reasoning the response carried in its own field, if any; inline reasoning
/// is appended to it. Reasoning is `None` when there is none.
fn split_content(content: &str, structured: Option<String>) -> (String, Option<String>) {
    let mut splitter = ThinkSplitter::default();
    let mut visible = String::new();
    let has_structured = structured.is_some();
    let mut reasoning = structured;
    let mut collect = |piece: Piece| match piece {
        Piece::Visible(text) => visible.push_str(&text),
        Piece::Think(text) => reasoning.get_or_insert_with(String::new).push_str(&text),
    };
    splitter.push_with(content, has_structured, &mut collect);
    splitter.finish_with(&mut collect);
    (visible, reasoning)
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

/// Merge a streaming tool-call `id` or `function.name` delta.
///
/// The OpenAI format sends both whole in the first delta that carries them,
/// but servers differ in what they send afterwards, and the wire gives no way
/// to tell the cases apart, so this picks the reading that is right for each
/// shape that can occur:
/// - the first value is taken as is, and a later identical value is a resend;
/// - a later value that extends the current one (`"e"` then `"edit"`) is a
///   cumulative resend and replaces it;
/// - anything else is an incremental fragment and is appended.
///
/// The rule is ambiguous exactly when a fragment equals the text so far or
/// begins with all of it, because that reads as a resend or a cumulative
/// value and the overlap is dropped instead of appended:
/// - `"a"`, `"a"` for a true name `aa` gives `a`;
/// - `"x"`, `"x_y"` for `xx_y` gives `x_y`;
/// - `"ab"`, `"abc"` for `ababc` gives `abc`.
///
/// Servers that fragment identifiers split real tool names at token
/// boundaries, and a name whose second fragment starts with its whole first
/// fragment is not a name any tool has, so the rule stays as is.
fn merge_stream_identifier(target: &mut String, incoming: &str) {
    if target.is_empty() {
        target.push_str(incoming);
    } else if incoming == target || incoming.is_empty() {
        // A resend of what is already known.
    } else if incoming.starts_with(target.as_str()) {
        incoming.clone_into(target);
    } else {
        target.push_str(incoming);
    }
}

/// Decode a buffered (non-streaming) completion.
pub(super) fn parse(
    value: &Value,
    emit: &mut dyn FnMut(Event),
) -> std::result::Result<Reply, Failure> {
    check_error_field("Endpoint", value)?;
    // Reported even when the reply is then rejected: the agent sizes the retry
    // of a response cut off at the output limit from this prompt size.
    let usage = parse_usage_and_timings(value);
    if let Some(u) = &usage {
        emit(Event::Usage(u.clone()));
    }
    let choice = &value["choices"][0];
    check_finish(choice["finish_reason"].as_str())?;
    let mut message: Message = serde_json::from_value(choice["message"].clone())
        .map_err(|e| Failure::permanent(e.to_string()))?;
    if message.tool_calls.len() > MAX_TOOL_CALLS {
        return Err(Failure::permanent("Too many tool calls"));
    }
    normalize_tool_calls(&mut message.tool_calls);

    let mut reasoning = reasoning_text(&choice["message"]).map(str::to_owned);
    if let Some(raw_content) = message.content.take() {
        let (content, split) = split_content(&raw_content, reasoning.take());
        message.content = Some(content);
        reasoning = split;
    }

    let has_reasoning = reasoning.as_deref().is_some_and(|s| !s.trim().is_empty());
    message.reasoning = reasoning;
    validate(&message, has_reasoning).map_err(Failure::validation)?;
    if let Some(text) = &message.reasoning {
        emit(Event::Reasoning(text.clone()));
    }
    if let Some(content) = &message.content
        && !content.is_empty()
    {
        emit(Event::Delta(content.clone()));
    }
    Ok(Reply { message, usage })
}

/// Accumulates a streamed completion. What it emits is a live display of the
/// chunks as they arrive; the message it finally returns is built from the
/// complete content, so it equals what [`parse`] makes of the same reply.
struct StreamAccumulator {
    /// Carries the structured reasoning field; content and tool calls are
    /// filled in by [`Self::finalize`].
    message: Message,
    /// Every `content` delta, unsplit.
    content: String,
    calls: BTreeMap<u64, ToolCall>,
    finish: Option<String>,
    thinking_shown: bool,
    preparing_tools: bool,
    /// Classifies content chunks for display only.
    display: ThinkSplitter,
    /// A structured reasoning field was seen, so inline tags are plain text.
    reasoning_field: bool,
    usage: Usage,
}

impl StreamAccumulator {
    fn new() -> Self {
        Self {
            message: Message::text(Role::Assistant, ""),
            content: String::new(),
            calls: BTreeMap::new(),
            finish: None,
            thinking_shown: false,
            preparing_tools: false,
            display: ThinkSplitter::default(),
            reasoning_field: false,
            usage: Usage::default(),
        }
    }

    fn emit_piece(thinking_shown: &mut bool, piece: Piece, emit: &mut dyn FnMut(Event)) {
        match piece {
            Piece::Think(text) => {
                if !*thinking_shown {
                    *thinking_shown = true;
                    emit(Event::Activity(Activity::Thinking));
                }
                emit(Event::Reasoning(text));
            }
            Piece::Visible(text) => emit(Event::Delta(text)),
        }
    }

    fn show_reasoning(&mut self, text: &str, emit: &mut dyn FnMut(Event)) {
        Self::emit_piece(
            &mut self.thinking_shown,
            Piece::Think(text.to_owned()),
            emit,
        );
    }

    /// Process one decoded SSE event string and report how far the reply got.
    fn process_event(
        &mut self,
        event: &str,
        emit: &mut dyn FnMut(Event),
    ) -> std::result::Result<Progress, Failure> {
        if event == "[DONE]" {
            return if self.finish.is_some() {
                Ok(Progress::Terminal)
            } else {
                Err(Failure::transient("Stream ended without a finish reason"))
            };
        }
        let value: Value = serde_json::from_str(event)
            .map_err(|e| Failure::permanent(format!("Invalid SSE JSON: {e}")))?;
        check_error_field("Endpoint", &value)?;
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
            self.reasoning_field = true;
            self.message
                .reasoning
                .get_or_insert_with(String::new)
                .push_str(text);
            self.show_reasoning(text, emit);
        }
        if let Some(content) = delta["content"].as_str().filter(|s| !s.is_empty()) {
            self.content.push_str(content);
            let thinking_shown = &mut self.thinking_shown;
            self.display
                .push_with(content, self.reasoning_field, |piece| {
                    Self::emit_piece(thinking_shown, piece, emit);
                });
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
                if !self.calls.contains_key(&index) && self.calls.len() >= MAX_TOOL_CALLS {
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
            emit_tool_progress(&self.calls, emit);
        }
        Ok(if self.finish.is_some() {
            Progress::Finished
        } else {
            Progress::Streaming
        })
    }

    fn finalize(mut self, emit: &mut dyn FnMut(Event)) -> std::result::Result<Reply, Failure> {
        let thinking_shown = &mut self.thinking_shown;
        self.display.finish_with(|piece| {
            Self::emit_piece(thinking_shown, piece, emit);
        });

        let (content, reasoning) = split_content(&self.content, self.message.reasoning.take());
        self.message.content = Some(content);
        self.message.reasoning = reasoning;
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
            has_reasoning,
            usage,
        )
    }
}

/// Decode a streamed completion.
pub(super) async fn stream(
    response: reqwest::Response,
    emit: &mut dyn FnMut(Event),
) -> std::result::Result<Reply, Failure> {
    let mut acc = StreamAccumulator::new();
    let progress = read_events(response, |event| acc.process_event(event, emit)).await?;
    // Some compatible servers use a finish_reason plus EOF instead of [DONE],
    // and a cut inside the trailing usage chunk loses only the usage.
    if progress >= Progress::Finished {
        acc.finalize(emit)
    } else {
        Err(Failure::transient(
            "Connection ended before the generation completed",
        ))
    }
}

/// A reply ended for a reason that rules out using it. A missing reason is a
/// cut-off response, retried as every protocol retries one.
fn check_finish(reason: Option<&str>) -> std::result::Result<(), Failure> {
    match reason {
        Some("stop" | "tool_calls") => Ok(()),
        Some("length") => Err(Failure::finish(OutputLimit.into())),
        Some(other) => Err(Failure::permanent(format!(
            "Unsupported finish reason: {other}"
        ))),
        None => Err(Failure::transient("Response ended without a finish reason")),
    }
}

fn assemble(
    mut message: Message,
    calls: BTreeMap<u64, ToolCall>,
    reason: Option<&str>,
    thinking: bool,
    usage: Option<Usage>,
) -> std::result::Result<Reply, Failure> {
    check_finish(reason)?;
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

/// How Chat Completions carries a reasoning level and which sampling fields it
/// takes: everything but reasoning families takes them all.
pub(super) const DESCRIPTOR: Descriptor = Descriptor {
    extra_body_replaces: Some("reasoning_effort"),
    unsupported_sampling: &[],
    rejected_sampling: effort::rejected_by_reasoning_family,
    rejection_why: |model| format!("{model} reasons and rejects them"),
    reasoning_on: |model, effort, _, extra_body| effective_reasoning_on(model, effort, extra_body),
    effort_note: |_, _, _| None,
    describe: describe_effort,
    budget: |model, budget, _, extra_body| {
        if extra_body.contains_key("reasoning_budget_tokens") {
            Err("extra_body.reasoning_budget_tokens is sent instead".into())
        } else if effort::is_reasoning_family(model) {
            Err("OpenAI's models take an effort, not a token budget".into())
        } else {
            Ok(format!("reasoning_budget_tokens={budget}"))
        }
    },
};

fn describe_effort(model: &str, effort: ReasoningEffort, _max_output_tokens: usize) -> String {
    match effort::chat(model, effort, false) {
        effort::Chat::Field("none") => "sends reasoning_effort=\"none\", or sets chat_template_kwargs.enable_thinking=false on llama.cpp".into(),
        effort::Chat::Field(level) => format!(
            "sends reasoning_effort=\"{level}\"{}; servers that do not know the field may reject it",
            effort::clamped(effort, level)
        ),
        effort::Chat::TemplateOff => "sets chat_template_kwargs.enable_thinking=false".into(),
    }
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
    fn tool_choice_none_keeps_the_definitions_and_declines_their_use() {
        let tools = vec![
            json!({"type":"function","function":{"name":"read","parameters":{"type":"object"}}}),
        ];
        let options = Options {
            max_output_tokens: 1024,
            json_mode: false,
            suppress_thinking: false,
            llama_cpp: false,
        };
        let messages = [Message::text(Role::User, "hi")];
        let mut runtime = SessionRuntimeConfig::from(&Profile::default());
        let auto = encode(&runtime, &messages, &tools, &options).unwrap().body;
        assert!(auto.get("tool_choice").is_none());
        runtime.tool_choice = ToolChoice::None;
        let none = encode(&runtime, &messages, &tools, &options).unwrap().body;
        assert_eq!(none["tool_choice"], "none");
        assert_eq!(none["tools"], auto["tools"], "the cached prefix is kept");
        // A choice among no tools is a request error on strict servers.
        let bare = encode(&runtime, &messages, &[], &options).unwrap().body;
        assert!(bare.get("tool_choice").is_none() && bare.get("tools").is_none());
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
            assert_ne!(
                acc.process_event(&chunk.to_string(), &mut emit).unwrap(),
                Progress::Terminal
            );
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
    fn merge_stream_identifier_reads_resends_cumulative_values_and_fragments_correctly() {
        for (chunks, expected) in [
            (vec!["edit", "_fil", "e"], "edit_file"),
            (vec!["read", "_", "r", "ange"], "read_range"),
            (vec!["list", "_fi", "l", "es"], "list_files"),
            (vec!["call_1", "call_1"], "call_1"),
            (vec!["list_files", "list_files"], "list_files"),
            (vec!["list", "list_files"], "list_files"),
            (vec!["e", "edit"], "edit"),
            // A resend of the whole value after fragments.
            (vec!["edit", "_file", "edit_file"], "edit_file"),
            (vec!["te", "test_x"], "test_x"),
            (vec!["a", "a"], "a"),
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

    /// (content, reasoning) of a stream of `content` deltas, after an optional
    /// structured reasoning delta.
    fn streamed(chunks: &[&str], reasoning_field: Option<&str>) -> (String, String) {
        let mut acc = StreamAccumulator::new();
        let mut emit = |_| {};
        let mut deltas = vec![];
        if let Some(r) = reasoning_field {
            deltas.push(json!({"reasoning_content": r}));
        }
        deltas.extend(chunks.iter().map(|c| json!({"content": c})));
        for delta in deltas {
            let chunk = json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]});
            acc.process_event(&chunk.to_string(), &mut emit).unwrap();
        }
        let fin = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
        acc.process_event(&fin.to_string(), &mut emit).unwrap();
        let reply = acc.finalize(&mut emit).unwrap();
        (
            reply.message.content.unwrap_or_default(),
            reply.message.reasoning.unwrap_or_default(),
        )
    }

    fn buffered(content: &str, reasoning_field: Option<&str>) -> (String, String) {
        let mut message = json!({"role": "assistant", "content": content});
        if let Some(r) = reasoning_field {
            message["reasoning_content"] = json!(r);
        }
        let value = json!({"choices":[{"finish_reason":"stop","message":message}]});
        let reply = parse(&value, &mut |_| {}).unwrap();
        (
            reply.message.content.unwrap_or_default(),
            reply.message.reasoning.unwrap_or_default(),
        )
    }

    #[test]
    fn think_tags_are_honored_only_where_they_can_mean_reasoning() {
        // (chunks, structured reasoning, expected content, expected reasoning)
        let cases: [(&[&str], Option<&str>, &str, &str); 9] = [
            // A literal tag in the middle of an answer stays visible.
            (
                &["Wrap it in ", "<think>", "x</think> tags."],
                None,
                "Wrap it in <think>x</think> tags.",
                "",
            ),
            // Whitespace before the opening tag is not content.
            (
                &["\n <thi", "nk>plan</think>\nanswer"],
                None,
                "answer",
                "plan",
            ),
            // Real content keeps its own leading newlines.
            (&["\n\nanswer"], None, "\n\nanswer", ""),
            // The template opened the thinking: only `</think>` appears.
            (&["plan</think>\n\nanswer"], None, "answer", "plan"),
            (&["  plan</think>answer"], None, "answer", "  plan"),
            // ... also when the reasoning arrives in several chunks.
            (&["plan", " more", "</th", "ink>x"], None, "x", "plan more"),
            // An inline block with the tags themselves split across chunks.
            (
                &["<thi", "nk>step", "</th", "ink>done"],
                None,
                "done",
                "step",
            ),
            (
                &["<think>plan</think>done ", "</think> <think>x</think>"],
                None,
                "done </think> <think>x</think>",
                "plan",
            ),
            // A structured reasoning field means inline tags are plain text.
            (
                &["<think>x</think>y"],
                Some("because"),
                "<think>x</think>y",
                "because",
            ),
        ];
        for (chunks, field, content, reasoning) in cases {
            let expected = (content.to_owned(), reasoning.to_owned());
            assert_eq!(streamed(chunks, field), expected, "stream {chunks:?}");
            assert_eq!(
                buffered(&chunks.concat(), field),
                expected,
                "buffered {chunks:?}"
            );
        }
    }

    #[test]
    fn template_opened_thinking_may_be_displayed_as_text_but_is_persisted_split() {
        let mut acc = StreamAccumulator::new();
        let mut shown = vec![];
        let mut emit = |event: Event| {
            if let Event::Delta(text) = event {
                shown.push(text);
            }
        };
        for delta in ["plan", "</think>answer"] {
            let chunk = json!({"choices":[{"index":0,"delta":{"content":delta}}]});
            acc.process_event(&chunk.to_string(), &mut emit).unwrap();
        }
        let fin = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
        acc.process_event(&fin.to_string(), &mut emit).unwrap();
        let reply = acc.finalize(&mut emit).unwrap();
        // "plan" was already on screen when `</think>` arrived, and a stream
        // cannot take it back.
        assert_eq!(shown.concat(), "plan</think>answer");
        // The message that is persisted and replayed is split as buffered.
        assert_eq!(reply.message.content.as_deref(), Some("answer"));
        assert_eq!(reply.message.reasoning.as_deref(), Some("plan"));
        assert_eq!(
            buffered("plan</think>answer", None),
            ("answer".into(), "plan".into())
        );
    }

    #[test]
    fn a_reply_without_a_finish_reason_is_retried_and_an_unknown_one_is_not() {
        let reply = |finish: Value| json!({"choices":[{"message":{"role":"assistant","content":"x"},"finish_reason":finish}]});
        let missing = parse(&reply(Value::Null), &mut |_| {}).unwrap_err();
        assert!(missing.retry, "{}", missing.reason);
        assert!(!missing.output_limit);
        let unknown = parse(&reply(json!("content_filter")), &mut |_| {}).unwrap_err();
        assert!(!unknown.retry, "{}", unknown.reason);
        assert!(unknown.reason.contains("content_filter"));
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

    fn effort_options(llama_cpp: bool) -> Options {
        Options {
            max_output_tokens: 1024,
            json_mode: false,
            suppress_thinking: false,
            llama_cpp,
        }
    }

    #[test]
    fn a_llama_cpp_stream_asks_for_prompt_progress() {
        let body = |stream: bool, llama_cpp: bool, extra: Option<Value>| {
            effort_body("qwen", None, llama_cpp, |runtime| {
                runtime.stream = stream;
                if let Some(extra) = extra {
                    runtime.extra_body.insert("return_progress".into(), extra);
                }
            })
        };
        assert_eq!(body(true, true, None)["return_progress"], json!(true));
        // Only a stream carries it, and only llama.cpp knows the field.
        assert!(body(false, true, None).get("return_progress").is_none());
        assert!(body(true, false, None).get("return_progress").is_none());
        // The user's own setting wins.
        assert_eq!(
            body(true, true, Some(json!(false)))["return_progress"],
            json!(false)
        );
    }

    fn effort_body(
        model: &str,
        effort: Option<builder_config::ReasoningEffort>,
        llama_cpp: bool,
        customize: impl FnOnce(&mut SessionRuntimeConfig),
    ) -> Value {
        let mut runtime = SessionRuntimeConfig::from(&Profile {
            model: model.into(),
            reasoning_effort: effort,
            ..Profile::default()
        });
        runtime.completion.temperature = Some(0.6);
        runtime.completion.top_p = Some(0.9);
        customize(&mut runtime);
        encode(
            &runtime,
            &[Message::text(Role::User, "hi")],
            &[],
            &effort_options(llama_cpp),
        )
        .unwrap()
        .body
    }

    #[test]
    fn reasoning_effort_is_sent_only_when_the_user_set_one() {
        use builder_config::ReasoningEffort::{High, Max, None as Off};
        assert!(
            effort_body("gpt-5.1", None, false, |_| {})
                .get("reasoning_effort")
                .is_none()
        );
        assert_eq!(
            effort_body("gpt-5.1", Some(High), false, |_| {})["reasoning_effort"],
            "high"
        );
        assert_eq!(
            effort_body("gpt-5.2", Some(Max), false, |_| {})["reasoning_effort"],
            "xhigh"
        );
        // `gpt-5.1` has no `xhigh` and no `minimal`; the codex and pro models
        // take fewer levels still.
        assert_eq!(
            effort_body("gpt-5.1", Some(Max), false, |_| {})["reasoning_effort"],
            "high"
        );
        assert_eq!(
            effort_body("gpt-5-codex", Some(Off), false, |_| {})["reasoning_effort"],
            "low"
        );
        assert_eq!(
            effort_body("gpt-5.1", Some(Off), false, |_| {})["reasoning_effort"],
            "none"
        );
        // The levels an o-series model does not take clamp to ones it does.
        assert_eq!(
            effort_body("o3", Some(Off), false, |_| {})["reasoning_effort"],
            "low"
        );
    }

    #[test]
    fn none_on_llama_cpp_flips_the_chat_template_instead() {
        use builder_config::ReasoningEffort::None as Off;
        let body = effort_body("qwen3", Some(Off), true, |_| {});
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
        assert!(body.get("reasoning_effort").is_none());
        // Sampling is untouched: thinking is off.
        assert_eq!(body["temperature"], 0.6);
    }

    #[test]
    fn reasoning_budget_tokens_is_sent_and_respects_suppression_and_extra_body() {
        use builder_config::ReasoningEffort::{High, None as Off};
        let body = effort_body("mistral-5-nano", Some(High), true, |rt| {
            rt.reasoning_budget_tokens = Some(3072);
        });
        assert_eq!(body["reasoning_budget_tokens"], 3072);

        // Disabled reasoning suppresses the numeric budget.
        let off = effort_body("mistral-5-nano", Some(Off), true, |rt| {
            rt.reasoning_budget_tokens = Some(3072);
        });
        assert!(off.get("reasoning_budget_tokens").is_none());

        // An explicit extra_body entry still wins.
        let overridden = effort_body("mistral-5-nano", Some(High), true, |rt| {
            rt.reasoning_budget_tokens = Some(3072);
            rt.extra_body
                .insert("reasoning_budget_tokens".into(), json!(1024));
        });
        assert_eq!(overridden["reasoning_budget_tokens"], 1024);

        // OpenAI's own reasoning models have no such field.
        let hosted = effort_body("o3", Some(High), true, |rt| {
            rt.reasoning_budget_tokens = Some(3072);
        });
        assert!(hosted.get("reasoning_budget_tokens").is_none());
    }

    #[test]
    fn sampling_is_dropped_for_openai_reasoning_families_and_kept_for_every_other_model() {
        use builder_config::ReasoningEffort::{High, None as Off};
        let loaded = |runtime: &mut SessionRuntimeConfig| {
            runtime.completion.min_p = Some(0.05);
            runtime.completion.presence_penalty = Some(0.5);
            runtime.completion.frequency_penalty = Some(0.5);
            runtime.completion.top_k = Some(20);
        };
        // A reasoning family rejects them, with or without an effort set.
        for effort in [Some(High), None] {
            let body = effort_body("o3", effort, false, loaded);
            for key in [
                "temperature",
                "top_p",
                "min_p",
                "presence_penalty",
                "frequency_penalty",
            ] {
                assert!(body.get(key).is_none(), "{key} sent to o3");
            }
            assert_eq!(body["top_k"], 20);
        }
        // `none` on a model that takes it is reasoning off: sampling returns.
        assert_eq!(
            effort_body("gpt-5.1", Some(Off), false, loaded)["temperature"],
            0.6
        );
        // Qwen3, DeepSeek and the like expect sampling beside the effort.
        for model in [
            "qwen3-32b",
            "deepseek-reasoner",
            "gpt-4.1",
            "gpt-5-chat-latest",
        ] {
            let body = effort_body(model, Some(High), false, loaded);
            assert_eq!(body["reasoning_effort"], "high", "{model}");
            for (key, value) in [("temperature", 0.6), ("top_p", 0.9), ("min_p", 0.05)] {
                assert_eq!(body[key], value, "{model} {key}");
            }
        }
        // The encoder reports what it removed, for the one-time notice.
        let mut runtime = SessionRuntimeConfig::from(&Profile {
            model: "o3".into(),
            ..Profile::default()
        });
        runtime.completion.temperature = Some(0.6);
        let request = encode(
            &runtime,
            &[Message::text(Role::User, "hi")],
            &[],
            &effort_options(false),
        )
        .unwrap();
        assert!(request.body.get("temperature").is_none());
    }

    #[test]
    fn a_derived_request_never_sends_reasoning_effort() {
        use builder_config::ReasoningEffort::High;
        let runtime = SessionRuntimeConfig::from(&Profile {
            reasoning_effort: Some(High),
            ..Profile::default()
        });
        let options = Options {
            suppress_thinking: true,
            ..effort_options(true)
        };
        let body = encode(&runtime, &[Message::text(Role::User, "hi")], &[], &options)
            .unwrap()
            .body;
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
    }

    #[test]
    fn current_turn_replays_active_turn_reasoning_and_strips_prior_turns() {
        let mut prior_assistant = Message::text(Role::Assistant, "Prior done.");
        prior_assistant.reasoning = Some("prior turn reasoning".into());
        let mut active_step = Message::text(Role::Assistant, "");
        active_step.reasoning = Some("active tool reasoning".into());
        active_step.tool_calls.push(ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: Function {
                name: "read_file".into(),
                arguments: r#"{"path":"a.rs"}"#.into(),
            },
        });
        let runtime_packet = Message::text(
            Role::User,
            format!(
                "{} context, not a user request] todo packet",
                builder_core::domain::markers::RUNTIME_PREFIX
            ),
        );
        let messages = [
            Message::text(Role::System, "You are Buildog."),
            Message::text(Role::User, "Turn 1"),
            prior_assistant,
            Message::text(Role::User, "Turn 2"),
            active_step,
            Message::tool("c1", "file body".into()),
            runtime_packet,
        ];
        let mut runtime = SessionRuntimeConfig::from(&Profile::default());
        assert_eq!(runtime.reasoning_history, ReasoningHistory::CurrentTurn);

        let body = encode(&runtime, &messages, &[], &effort_options(false))
            .unwrap()
            .body;
        let wire = body["messages"].as_array().unwrap();
        assert!(
            wire[2].get("reasoning_content").is_none(),
            "prior completed turn reasoning must be stripped"
        );
        assert_eq!(
            wire[4]["reasoning_content"], "active tool reasoning",
            "active turn reasoning must be replayed even with trailing runtime packet"
        );

        runtime.reasoning_history = ReasoningHistory::Strip;
        let stripped = encode(&runtime, &messages, &[], &effort_options(false))
            .unwrap()
            .body;
        assert!(stripped["messages"][4].get("reasoning_content").is_none());

        runtime.reasoning_history = ReasoningHistory::Send;
        let sent_all = encode(&runtime, &messages, &[], &effort_options(false))
            .unwrap()
            .body;
        assert_eq!(
            sent_all["messages"][2]["reasoning_content"],
            "prior turn reasoning"
        );
        assert_eq!(
            sent_all["messages"][4]["reasoning_content"],
            "active tool reasoning"
        );
    }

    #[test]
    fn think_splitter_handles_multiple_consecutive_blocks_without_swallowing_mid_answer_tags() {
        let cases: [(&[&str], &str, &str); 4] = [
            (
                &["<think>part 1</think>\n", "<think>part 2</think>\nFinal."],
                "Final.",
                "part 1\npart 2",
            ),
            (
                &[
                    "<think>part 1</think>\n  <thi",
                    "nk>part 2</th",
                    "ink>\nFinal.",
                ],
                "Final.",
                "part 1\npart 2",
            ),
            (&["<think>a</think><think>b</think>done"], "done", "a\nb"),
            // Regression: once non-whitespace answer prose begins after `</think>`,
            // any later `<think>...</think>` in the answer (even at line start)
            // MUST remain visible prose and never be swallowed into reasoning.
            (
                &[
                    "<think>plan</think>\nUse <think>tags</think> in templates.\n",
                    "<thi",
                    "nk>quoted example</th",
                    "ink>\nDone.",
                ],
                "Use <think>tags</think> in templates.\n<think>quoted example</think>\nDone.",
                "plan",
            ),
        ];
        for (chunks, expected_visible, expected_reasoning) in cases {
            let expected = (expected_visible.to_owned(), expected_reasoning.to_owned());
            assert_eq!(streamed(chunks, None), expected, "stream {chunks:?}");
            assert_eq!(
                buffered(&chunks.concat(), None),
                expected,
                "buffered {chunks:?}"
            );
        }
    }

    #[test]
    fn current_turn_skips_non_turn_markers_and_keeps_scheduled_prompts_as_turns() {
        use builder_core::domain::markers::{
            ATTACHMENT_HEADER, MEMORY_SNAPSHOT_HEADER, RUNTIME_PREFIX, SCHEDULED_PROMPT_HEADER,
        };

        let mut runtime = SessionRuntimeConfig::from(&Profile::default());
        runtime.reasoning_history = ReasoningHistory::CurrentTurn;

        // Non-turn user markers (runtime, memory snapshot, attachment) after an
        // active assistant message do NOT start a new turn, so reasoning replays.
        for marker in [RUNTIME_PREFIX, MEMORY_SNAPSHOT_HEADER, ATTACHMENT_HEADER] {
            let mut active = Message::text(Role::Assistant, "working");
            active.reasoning = Some("active thought".into());
            let messages = vec![
                Message::text(Role::User, "real task"),
                active,
                Message::text(Role::User, format!("{marker}payload")),
            ];
            let body = encode(&runtime, &messages, &[], &effort_options(false))
                .unwrap()
                .body;
            assert_eq!(
                body["messages"][1]["reasoning_content"], "active thought",
                "marker {marker:?} should not terminate active turn"
            );
        }

        // Scheduled task prompts DO start a new real turn, so prior reasoning strips.
        let mut prior = Message::text(Role::Assistant, "prior");
        prior.reasoning = Some("old thought".into());
        let scheduled = vec![
            Message::text(Role::User, "turn 1"),
            prior,
            Message::text(Role::User, format!("{SCHEDULED_PROMPT_HEADER}run nightly")),
        ];
        let body = encode(&runtime, &scheduled, &[], &effort_options(false))
            .unwrap()
            .body;
        assert!(
            body["messages"][1].get("reasoning_content").is_none(),
            "scheduled prompt starts a new turn and must strip prior reasoning"
        );
    }

    #[test]
    fn encode_strips_foreign_provider_state_and_parse_checks_error_bodies() {
        use builder_core::domain::protocol::ProviderState;
        let runtime = SessionRuntimeConfig::from(&Profile::default());
        let mut assistant = Message::text(Role::Assistant, "ok");
        assistant.provider_state = Some(ProviderState {
            api: Api::Anthropic,
            model: Some("claude-sonnet-4-5".into()),
            endpoint: Some("anthropic https://api.anthropic.com/v1".into()),
            data: json!({"blocks": [{"type": "thinking", "signature": "sig"}]}),
        });
        let body = encode(
            &runtime,
            &[Message::text(Role::User, "hi"), assistant],
            &[],
            &effort_options(false),
        )
        .unwrap()
        .body;
        assert!(
            body["messages"][1].get("provider_state").is_none(),
            "provider_state must never leak on the OpenAI Chat Completions wire"
        );

        let transient = parse(
            &json!({"error": {"code": 503, "message": "upstream overloaded"}}),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(transient.retry, "{transient:?}");
        let permanent = parse(
            &json!({"error": {"type": "invalid_request_error", "message": "bad model"}}),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(!permanent.retry, "{permanent:?}");
    }

    #[test]
    fn stream_ignores_null_error_field_and_encode_handles_suppressed_extra_body_and_orphan_tools() {
        let mut acc = StreamAccumulator::new();
        let progress = acc
            .process_event(
                r#"{"error":null,"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(progress, Progress::Finished);
        let reply = acc.finalize(&mut |_| {}).unwrap();
        assert_eq!(reply.message.content.as_deref(), Some("ok"));

        // suppress_thinking must strip extra_body reasoning fields instead of letting them leak back in.
        let mut runtime = SessionRuntimeConfig::from(&Profile::default());
        runtime
            .extra_body
            .insert("reasoning_effort".into(), json!("high"));
        runtime
            .extra_body
            .insert("reasoning_budget_tokens".into(), json!(4096));
        let suppressed = encode(
            &runtime,
            &[Message::text(Role::User, "hi")],
            &[],
            &Options {
                suppress_thinking: true,
                ..effort_options(true)
            },
        )
        .unwrap()
        .body;
        assert!(suppressed.get("reasoning_effort").is_none(), "{suppressed}");
        assert!(
            suppressed.get("reasoning_budget_tokens").is_none(),
            "{suppressed}"
        );
        assert_eq!(suppressed["chat_template_kwargs"]["enable_thinking"], false);

        // Orphan tool results degrade to user text rather than emitting an invalid tool role turn.
        let orphan_body = encode(
            &SessionRuntimeConfig::from(&Profile::default()),
            &[
                Message::text(Role::User, "go"),
                Message::tool("ghost", "orphan-output".into()),
            ],
            &[],
            &effort_options(false),
        )
        .unwrap()
        .body;
        assert_eq!(orphan_body["messages"][1]["role"], "user");
        let content = orphan_body["messages"][1]["content"].as_str().unwrap();
        assert!(content.contains("orphan-output"), "{content}");
        assert!(
            content.contains("no longer in the conversation"),
            "{content}"
        );
    }

    #[test]
    fn reasoning_family_models_emit_max_completion_tokens_while_others_emit_max_tokens() {
        let user = [Message::text(Role::User, "hi")];
        for model in [
            "o1",
            "o3",
            "o4-mini",
            "gpt-5",
            "gpt-5.1",
            "codex-mini-latest",
        ] {
            let profile = Profile {
                model: model.into(),
                ..Default::default()
            };
            let rt = SessionRuntimeConfig::from(&profile);
            let body = encode(&rt, &user, &[], &effort_options(false))
                .unwrap()
                .body;
            assert_eq!(body["max_completion_tokens"], 1024, "{model}: {body}");
            assert!(
                body.get("max_tokens").is_none(),
                "{model} must not emit max_tokens: {body}"
            );
        }

        for model in ["gpt-4o", "gpt-4.1", "gpt-5-chat-latest", "qwen3-32b"] {
            let profile = Profile {
                model: model.into(),
                ..Default::default()
            };
            let rt = SessionRuntimeConfig::from(&profile);
            let body = encode(&rt, &user, &[], &effort_options(false))
                .unwrap()
                .body;
            assert_eq!(body["max_tokens"], 1024, "{model}: {body}");
            assert!(
                body.get("max_completion_tokens").is_none(),
                "{model} must not emit max_completion_tokens: {body}"
            );
        }
    }

    #[test]
    fn descriptor_reasoning_on_matches_encode_with_extra_body_overrides() {
        let user = [Message::text(Role::User, "hi")];

        // 1. gpt-5.1 defaults to reasoning off, but extra_body.reasoning_effort = "high" turns it ON:
        //    both encode() (drops temperature) and DESCRIPTOR.reasoning_on (true) must agree.
        let mut p_on = Profile {
            model: "gpt-5.1".into(),
            ..Default::default()
        };
        p_on.completion.temperature = Some(0.7);
        p_on.extra_body
            .insert("reasoning_effort".into(), json!("high"));
        let rt_on = SessionRuntimeConfig::from(&p_on);
        let body_on = encode(&rt_on, &user, &[], &effort_options(false))
            .unwrap()
            .body;
        assert!(body_on.get("temperature").is_none(), "{body_on}");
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
            "request_notes must report dropped temperature when extra_body turns reasoning on"
        );

        // 2. gpt-5.1 with effort = High, but extra_body.reasoning_effort = "none" turns it OFF:
        //    both encode() (keeps temperature) and DESCRIPTOR.reasoning_on (false) must agree.
        let mut p_off = Profile {
            model: "gpt-5.1".into(),
            reasoning_effort: Some(ReasoningEffort::High),
            ..Default::default()
        };
        p_off.completion.temperature = Some(0.7);
        p_off
            .extra_body
            .insert("reasoning_effort".into(), json!("none"));
        let rt_off = SessionRuntimeConfig::from(&p_off);
        let body_off = encode(&rt_off, &user, &[], &effort_options(false))
            .unwrap()
            .body;
        assert_eq!(body_off["temperature"], json!(0.7));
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
            "request_notes must not claim temperature was dropped when extra_body sets effort=none"
        );

        // 3. extra_body.chat_template_kwargs.enable_thinking = false turns reasoning OFF.
        let mut p_tpl = Profile {
            model: "o3".into(),
            ..Default::default()
        };
        p_tpl.completion.temperature = Some(0.5);
        p_tpl.extra_body.insert(
            "chat_template_kwargs".into(),
            json!({"enable_thinking": false}),
        );
        let rt_tpl = SessionRuntimeConfig::from(&p_tpl);
        let body_tpl = encode(&rt_tpl, &user, &[], &effort_options(false))
            .unwrap()
            .body;
        assert_eq!(body_tpl["temperature"], json!(0.5));
        assert!(!(DESCRIPTOR.reasoning_on)(
            "o3",
            None,
            4096,
            &p_tpl.extra_body
        ));
        assert!(
            effort::request_notes(
                p_tpl.api,
                &p_tpl.model,
                p_tpl.reasoning_effort,
                p_tpl.reasoning_budget_tokens,
                4096,
                &p_tpl.completion,
                &p_tpl.extra_body,
            )
            .is_empty()
        );
    }
}
