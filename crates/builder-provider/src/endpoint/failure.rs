use crate::OutputLimit;
use crate::protocol::reply::{MalformedToolCall, MissingResponse, reasoning_tail};
use builder_core::domain::protocol::Message;
use builder_core::text::{ELLIPSIS, clip_marked};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;

/// Why one generation attempt failed, and whether another attempt may succeed.
/// Shared by every wire protocol so retry policy lives in one place.
#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) reason: String,
    pub(crate) retry: bool,
    pub(crate) retry_after: Option<u64>,
    pub(crate) output_limit: bool,
    /// The HTTP status of the response that failed, when there was one.
    pub(crate) status: Option<u16>,
    /// Set when the reply arrived whole but does nothing for the task. The same
    /// request tends to end the same way, so the next attempt is changed.
    pub(crate) unusable: Option<Unusable>,
    /// Set when a deadline ran out. The same deadline tends to run out again,
    /// so the next attempt gets a longer one.
    pub(crate) timed_out: Option<TimedOut>,
    /// Set when no server is listening at a local address. Asking it again is
    /// no use, but the failure stays one a fallback can take over from.
    pub(crate) not_running: bool,
}
/// A whole reply that neither answers nor acts.
#[derive(Debug)]
pub(crate) enum Unusable {
    /// No answer, no tool call and no reasoning.
    Empty,
    /// Reasoning and nothing else: the end of it, which no later request
    /// carries.
    OnlyReasoning(String),
    /// An error message written as if it were the answer, and the end of the
    /// reasoning before it.
    ErrorText { detail: String, reasoning: String },
    /// A tool call whose arguments do not read, and what is wrong with them.
    MalformedCall(String),
}
impl Unusable {
    /// What the reply was, to complete "Your last reply was ...".
    pub(crate) fn was(&self) -> String {
        match self {
            Self::Empty => "empty, with no answer and no tool call".into(),
            Self::OnlyReasoning(_) => "only reasoning, with no answer and no tool call".into(),
            Self::ErrorText { detail, .. } => format!(
                "only an error message ({detail}) even though the request succeeded, with no tool call"
            ),
            Self::MalformedCall(detail) => {
                format!("a tool call that could not run ({detail})")
            }
        }
    }
    /// The end of the reasoning the reply stopped after, `None` when thinking
    /// is not what went wrong.
    pub(crate) fn reasoning(&self) -> Option<&str> {
        match self {
            Self::OnlyReasoning(tail) => Some(tail),
            Self::ErrorText { reasoning, .. } => Some(reasoning),
            Self::Empty | Self::MalformedCall(_) => None,
        }
    }
}
/// Which part of an attempt a deadline cut off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimedOut {
    /// No connection was made: the request never reached the server.
    Connecting,
    /// The reply stalled, or was not complete in time.
    Replying,
}
impl TimedOut {
    pub(crate) fn of(error: &reqwest::Error) -> Option<Self> {
        error.is_timeout().then(|| {
            if error.is_connect() {
                Self::Connecting
            } else {
                Self::Replying
            }
        })
    }
}
/// Whether an HTTP status, or the same number inside a streamed error, is
/// worth another attempt: timeouts, rate limits, and server-side failures.
pub(crate) fn retryable_status(status: u16) -> bool {
    // 529: Anthropic overloaded.
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 529)
}

/// What servers say when the model cannot take images, lowercase, matched on
/// word boundaries. Each is a phrase that says images are refused: a bare
/// `vision` or `multimodal` also appears in errors of a model that can see
/// (an encoder out of memory, a payload too large). Each has a test with the
/// message a real server sent.
const IMAGE_REFUSALS: &[&str] = &[
    // OpenAI chat: "Invalid content type. image_url is only supported by
    // certain models."
    "image_url is only supported",
    "image_url is not supported",
    // DeepSeek (serde): "unknown variant `image_url`, expected `text`".
    "unknown variant `image_url`",
    // vLLM: "At most 0 image(s) may be provided in one request."
    "at most 0 image(s)",
    "at most 0 images",
    // llama.cpp: "image input is not supported - hint: provide the mmproj ..."
    "image input is not supported",
    "mmproj",
    // Ollama: "this model is missing data required for image input".
    "missing data required for image input",
    "does not support image input",
    "does not support images",
    "does not support vision",
    "does not support multimodal",
    "images are not supported",
    "vision is not supported",
];

/// Whether `phrase` occurs in `text` with no letter, digit or underscore
/// touching either end.
fn has_phrase(text: &str, phrase: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(phrase).any(|(at, _)| {
        !text[..at].chars().next_back().is_some_and(word)
            && !text[at + phrase.len()..].chars().next().is_some_and(word)
    })
}

impl Failure {
    /// A complete response that failed durable validation. Missing answers and
    /// malformed tool-call JSON are retryable so a single stray token does not
    /// abort a whole turn.
    pub(crate) fn validation(error: anyhow::Error) -> Self {
        let reason = error.to_string();
        match error.downcast::<MissingResponse>() {
            Ok(MissingResponse::ReasoningOnly(tail)) => {
                Self::unusable(reason, Unusable::OnlyReasoning(tail))
            }
            Ok(MissingResponse::Empty) => Self::unusable(reason, Unusable::Empty),
            Err(error) => match error.downcast::<MalformedToolCall>() {
                Ok(MalformedToolCall(detail)) => {
                    Self::unusable(reason, Unusable::MalformedCall(detail))
                }
                Err(_) => Self::permanent(reason),
            },
        }
    }
    fn unusable(reason: String, reply: Unusable) -> Self {
        Self {
            unusable: Some(reply),
            ..Self::transient(reason)
        }
    }
    /// A reply the network cut off or a deadline ended. Never names the URL.
    pub(crate) fn interrupted(error: reqwest::Error) -> Self {
        Self {
            timed_out: TimedOut::of(&error),
            ..Self::transient(error.without_url().to_string())
        }
    }
    /// A reply whose whole text is an error message, `None` for any other. A
    /// model cut off in the middle of its reasoning can write one as if it were
    /// the server, and taken as the answer it ends the turn with the work half
    /// done.
    pub(crate) fn error_as_answer(message: &Message) -> Option<Self> {
        let detail = error_body(message)?;
        Some(Self::unusable(
            format!("Model replied with an error message instead of an answer: {detail}"),
            Unusable::ErrorText {
                detail,
                reasoning: reasoning_tail(message.reasoning.as_deref().unwrap_or_default()),
            },
        ))
    }
    /// A response whose finish/stop reason rules out using it.
    pub(crate) fn finish(error: anyhow::Error) -> Self {
        Self {
            output_limit: error.is::<OutputLimit>(),
            ..Self::permanent(error.to_string())
        }
    }
    /// A non-success HTTP status, optionally enriched with a sanitized message
    /// extracted from a structured JSON error payload.
    pub(crate) fn status(
        status: reqwest::StatusCode,
        retry_after: Option<u64>,
        detail: Option<String>,
    ) -> Self {
        let reason = match detail {
            Some(detail) => format!("Endpoint returned HTTP {status}: {detail}"),
            None => format!("Endpoint returned HTTP {status}"),
        };
        Self {
            reason,
            retry: retryable_status(status.as_u16()),
            retry_after,
            output_limit: false,
            status: Some(status.as_u16()),
            unusable: None,
            timed_out: None,
            not_running: false,
        }
    }
    /// A definitive rejection of the request itself (400 Bad Request, 422
    /// Unprocessable Entity; never retried) whose server message names
    /// `field`: the server does not accept an optional field of the request.
    /// Other statuses (credentials, a missing route, a size limit) say
    /// nothing about the field, whatever their text mentions.
    pub(crate) fn rejects_field(&self, field: &str) -> bool {
        !self.retry && matches!(self.status, Some(400 | 422)) && self.reason.contains(field)
    }
    /// A definitive rejection (400 or 422) whose message names a signature,
    /// an encrypted reasoning item or a thinking block: the server does not
    /// accept the provider state replayed with the history.
    pub(crate) fn rejects_provider_state(&self) -> bool {
        let reason = self.reason.to_ascii_lowercase();
        !self.retry
            && matches!(self.status, Some(400 | 422))
            && [
                "signature",
                "encrypted",
                "thinking block",
                "redacted_thinking",
                "reasoning item",
                "reasoning_item",
            ]
            .iter()
            .any(|marker| reason.contains(marker))
    }
    /// A refusal because the model cannot take images: a 415, or a 400, 422,
    /// 500 or 501 (or an error with no status, such as one streamed) whose
    /// message is one of the [`IMAGE_REFUSALS`]. A message that only mentions
    /// an image (too large, too many, corrupt) is an ordinary error: the
    /// model can see, and images stay on.
    pub(crate) fn rejects_images(&self) -> bool {
        match self.status {
            Some(415) => true,
            None | Some(400 | 422 | 500 | 501) => {
                let reason = self.reason.to_lowercase();
                IMAGE_REFUSALS
                    .iter()
                    .any(|phrase| has_phrase(&reason, phrase))
            }
            Some(_) => false,
        }
    }
    /// Whether another attempt may succeed, for a request that did or did not
    /// carry images. A refusal of images is definitive whatever the status: a
    /// 500 from llama.cpp is not retried with backoff, the images are dropped.
    pub(crate) fn retries(&self, request_has_images: bool) -> bool {
        self.retry && !self.not_running && !(request_has_images && self.rejects_images())
    }
    pub(crate) fn transient(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            retry: true,
            retry_after: None,
            output_limit: false,
            status: None,
            unusable: None,
            timed_out: None,
            not_running: false,
        }
    }
    pub(crate) fn permanent(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            retry: false,
            retry_after: None,
            output_limit: false,
            status: None,
            unusable: None,
            timed_out: None,
            not_running: false,
        }
    }
}

/// Format a transport failure with its underlying OS/network cause while never
/// embedding the endpoint URL (which may carry credentials or internal hosts
/// visible to remote browser clients).
pub(crate) fn describe_transport_error(
    error: reqwest::Error,
    base_url: &str,
    managed_local: bool,
) -> String {
    let is_status = error.is_status();
    let is_refused = connection_refused(&error);
    let cause = (!is_status).then(|| root_error_cause(&error)).flatten();
    let summary = error.without_url().to_string();
    let base = match cause.as_deref() {
        Some(cause) if !summary.contains(cause) => format!("{summary}: {cause}"),
        _ => summary,
    };
    if is_refused && !managed_local && builder_config::host::is_local_url(base_url) {
        format!(
            "{base} — no local model server is listening; start one, run `buildog local setup`, or connect a hosted API with `buildog config connect <preset> --default`"
        )
    } else {
        base
    }
}

/// Whether `error` is a connection refusal to a local endpoint URL.
pub(crate) fn is_local_connection_refused(error: &reqwest::Error, base_url: &str) -> bool {
    connection_refused(error) && builder_config::host::is_local_url(base_url)
}

/// Asks for the kind of error, since its text differs between systems.
fn connection_refused(error: &reqwest::Error) -> bool {
    use std::error::Error;
    std::iter::successors(error.source(), |&source| source.source())
        .filter_map(|source| source.downcast_ref::<std::io::Error>())
        .any(|io| io.kind() == std::io::ErrorKind::ConnectionRefused)
}

fn root_error_cause(error: &reqwest::Error) -> Option<String> {
    use std::error::Error;
    let mut deepest: Option<String> = None;
    let mut current = error.source();
    while let Some(source) = current {
        let text = source.to_string();
        if !text.trim().is_empty() {
            deepest = Some(text);
        }
        current = source.source();
    }
    deepest
}

#[cfg(test)]
mod transport_error_tests {
    use super::*;

    #[tokio::test]
    async fn local_connection_refused_surfaces_cause_and_setup_hint_without_leaking_url() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let url = format!("http://127.0.0.1:{port}/v1/chat/completions?secret=never");
        let err = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap_err();
        let described = describe_transport_error(err, &url, false);
        // Every system words the refusal its own way, and gives its number.
        assert!(described.contains("(os error "), "{described}");
        assert!(described.contains("buildog local setup"), "{described}");
        assert!(
            described.contains("buildog config connect <preset> --default"),
            "{described}"
        );
        assert!(!described.contains(&port.to_string()), "{described}");
        assert!(!described.contains("never"), "{described}");
    }
}

/// Parse an HTTP `Retry-After` header value in either delta-seconds (`"5"`) or
/// HTTP-date format (IMF-fixdate / RFC 2822 / RFC 850 / asctime) relative to `now`.
pub(crate) fn parse_retry_after_at(raw: &str, now: DateTime<Utc>) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(seconds) = trimmed.parse::<u64>() {
        return Some(seconds);
    }
    let target = DateTime::parse_from_rfc2822(trimmed)
        .map(|dt| dt.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            [
                "%a, %d %b %Y %H:%M:%S GMT",
                "%A, %d-%b-%y %H:%M:%S GMT",
                "%a %b %e %H:%M:%S %Y",
            ]
            .iter()
            .find_map(|fmt| {
                NaiveDateTime::parse_from_str(trimmed, fmt)
                    .ok()
                    .map(|naive| naive.and_utc())
            })
        })?;
    let delta = target.signed_duration_since(now).num_seconds();
    Some(delta.max(0) as u64)
}

pub(crate) fn parse_retry_after(raw: &str) -> Option<u64> {
    parse_retry_after_at(raw, Utc::now())
}

/// How long to wait for a server that asked for `seconds`, capped at `most`
/// seconds plus one second. `Retry-After` is in whole seconds, and a server
/// that rounds 29.9 down to 29 refuses a request sent at 29.0, so the wait
/// runs a second longer. Zero means now.
pub(crate) fn retry_after_delay_ms(seconds: u64, most: u64) -> u64 {
    match seconds {
        0 => 0,
        seconds => seconds.min(most).saturating_mul(1000).saturating_add(1000),
    }
}

/// What the error says when the whole text of `message` is an API error body
/// (`{"message": "..."}`, `{"detail": "..."}`, `{"error": {...}}`) and it calls
/// no tool. An answer that shows such a body among prose or in a code block is
/// not one.
fn error_body(message: &Message) -> Option<String> {
    const FIELDS: [&str; 8] = [
        "error",
        "message",
        "detail",
        "code",
        "type",
        "status",
        "param",
        "request_id",
    ];
    if !message.tool_calls.is_empty() {
        return None;
    }
    let text = message.content.as_deref()?.trim();
    let value: Value = serde_json::from_str(text).ok()?;
    let body = value.as_object()?;
    if !body.keys().all(|key| FIELDS.contains(&key.as_str())) {
        return None;
    }
    extract_error_detail(&value)
}

/// Extract a sanitized diagnostic message from a structured JSON error payload
/// without leaking raw proxy bodies or headers.
pub(crate) fn extract_http_error_detail(bytes: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    extract_error_detail(&value)
}

fn split_token_punctuation(word: &str) -> (&str, &str, &str) {
    let is_trim = |c: char| {
        matches!(
            c,
            '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';' | '.'
        )
    };
    let start = word.find(|c: char| !is_trim(c)).unwrap_or(word.len());
    let rest = &word[start..];
    let end = rest.rfind(|c: char| !is_trim(c)).map_or(0, |idx| {
        idx + rest[idx..].chars().next().map_or(0, char::len_utf8)
    });
    (&word[..start], &rest[..end], &rest[end..])
}

fn is_api_key_token(token: &str) -> bool {
    // AWS access key IDs (`AKIA...`, `ASIA...`) and Google API/OAuth keys
    // (`AIza...`, `ya29.`) are matched case-sensitively so cloud region names
    // like `asia-southeast1-a` are never mistaken for credentials.
    if (token.starts_with("AKIA") || token.starts_with("ASIA"))
        && token.len() == 20
        && token[4..]
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return true;
    }
    if token.starts_with("AIza")
        && token.len() >= 16
        && token[4..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return true;
    }
    if token.starts_with("ya29.") && token.len() >= 12 {
        return true;
    }
    let lower = token.to_ascii_lowercase();
    const PREFIXES: &[(&str, usize)] = &[
        ("sk-", 8),
        ("sk_live_", 12),
        ("sk_test_", 12),
        ("rk_live_", 12),
        ("rk_test_", 12),
        ("xai-", 8),
        ("gsk_", 8),
        ("hf_", 8),
        ("ghp_", 12),
        ("gho_", 12),
        ("ghs_", 12),
        ("ghu_", 12),
        ("ghr_", 12),
        ("github_pat_", 16),
        ("glpat-", 12),
        ("xoxb-", 12),
        ("xoxp-", 12),
        ("xoxa-", 12),
        ("xoxs-", 12),
    ];
    PREFIXES
        .iter()
        .any(|(prefix, min_len)| lower.starts_with(prefix) && token.len() >= *min_len)
}

/// Whether `word`, found where a credential would be, is an ordinary word or a
/// `realm="..."` parameter of the scheme.
fn is_auth_stop_word(word: &str) -> bool {
    let word = word.split_once('=').map_or(word, |(name, _)| name);
    matches!(
        word.to_ascii_lowercase().as_str(),
        "token"
            | "tokens"
            | "realm"
            | "error"
            | "scope"
            | "scopes"
            | "headers"
            | "credential"
            | "not"
            | "are"
            | "in"
            | "or"
            | "and"
            | "for"
            | "with"
            | "must"
            | "cannot"
            | "auth"
            | "authentication"
            | "authorization"
            | "header"
            | "credentials"
            | "missing"
            | "required"
            | "invalid"
            | "is"
            | "was"
            | "scheme"
            | "prefix"
            | "format"
            | "value"
            | "key"
    )
}

fn looks_like_basic_credential(token: &str, after_auth_header: bool) -> bool {
    if token.is_empty() || is_auth_stop_word(token) {
        return false;
    }
    if after_auth_header {
        return true;
    }
    if let Some((user, pass)) = token.split_once(':')
        && !user.is_empty()
        && !pass.is_empty()
    {
        return true;
    }
    if token.len() < 8 {
        return false;
    }
    let valid_b64 = token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'));
    if !valid_b64 {
        return false;
    }
    // Reject plain lowercase or Title-Case English words (e.g. "Basic authentication", "Basic Subscription").
    let all_lower = token.bytes().all(|b| b.is_ascii_lowercase());
    let title_word = token.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
        && token.as_bytes()[1..].iter().all(u8::is_ascii_lowercase);
    !(all_lower || title_word)
}

fn scrub_inline_secret(core: &str) -> String {
    if is_api_key_token(core) {
        return "[redacted]".to_owned();
    }
    for sep in ['=', ':'] {
        if let Some((lhs, rhs)) = core.split_once(sep) {
            let (lead, rhs_core, trail) = split_token_punctuation(rhs);
            if is_api_key_token(rhs_core) {
                return format!("{lhs}{sep}{lead}[redacted]{trail}");
            }
        }
    }
    core.to_owned()
}

/// `core` split where the value of a header `is_header` names begins, when it
/// names one with its `:` or `=`: `x-api-key":"abc` is `x-api-key":"` and `abc`,
/// and the value is empty when it is the next word.
fn header_value(core: &str, is_header: fn(&str) -> bool) -> Option<(&str, &str)> {
    let quotes = ['"', '\''];
    core.match_indices([':', '=']).find_map(|(at, _)| {
        let name = core[..at]
            .trim_end_matches(quotes)
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .next()?;
        let value = core[at + 1..].trim_start_matches(quotes);
        is_header(name).then(|| core.split_at(core.len() - value.len()))
    })
}

fn is_auth_header(name: &str) -> bool {
    ["authorization", "proxy-authorization"]
        .iter()
        .any(|header| name.eq_ignore_ascii_case(header))
}

/// A header whose whole value is a key, with no scheme before it.
fn is_key_header(name: &str) -> bool {
    ["x-api-key", "api-key", "x-goog-api-key"]
        .iter()
        .any(|header| name.eq_ignore_ascii_case(header))
}

/// Scrub echoed `Bearer`/`Basic` tokens, key headers and API-key-like secrets from provider
/// error strings before they reach logs, transcripts, or remote clients.
pub(crate) fn scrub_error_secrets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut redact_next = false;
    let mut prev_auth_header = false;
    while !rest.is_empty() {
        let ws_end = rest
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(rest.len());
        if ws_end > 0 {
            out.push_str(&rest[..ws_end]);
            rest = &rest[ws_end..];
            continue;
        }
        let tok_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let word = &rest[..tok_end];
        rest = &rest[tok_end..];
        let (lead, core, trail) = split_token_punctuation(word);
        if redact_next {
            redact_next = false;
            prev_auth_header = false;
            out.push_str(lead);
            if !core.is_empty() {
                out.push_str("[redacted]");
            }
            out.push_str(trail);
            continue;
        }
        let next_core = rest
            .split_whitespace()
            .next()
            .map_or("", |w| split_token_punctuation(w).1);
        let next_is_secret = !next_core.is_empty() && !is_auth_stop_word(next_core);
        if let Some((head, value)) = header_value(core, is_key_header) {
            out.push_str(lead);
            out.push_str(head);
            if value.is_empty() || is_auth_stop_word(value) {
                out.push_str(value);
                redact_next = value.is_empty() && next_is_secret;
            } else {
                out.push_str("[redacted]");
            }
            out.push_str(trail);
            prev_auth_header = false;
            continue;
        }
        // `Authorization:Bearer` and `"authorization":"Bearer` name the header
        // and the scheme in one word.
        let (header, scheme) = header_value(core, is_auth_header).unwrap_or(("", core));
        let after_auth_header = prev_auth_header || !header.is_empty();
        if scheme.eq_ignore_ascii_case("bearer") {
            out.push_str(word);
            redact_next = next_is_secret;
            prev_auth_header = false;
            continue;
        }
        if scheme.eq_ignore_ascii_case("basic") {
            out.push_str(word);
            redact_next = looks_like_basic_credential(next_core, after_auth_header);
            prev_auth_header = false;
            continue;
        }
        prev_auth_header = is_auth_header(core) || (!header.is_empty() && scheme.is_empty());
        out.push_str(lead);
        out.push_str(&scrub_inline_secret(core));
        out.push_str(trail);
    }
    out
}

fn extract_error_detail(value: &Value) -> Option<String> {
    let raw = value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| value.get("error").and_then(Value::as_str))
        .or_else(|| value.get("message").and_then(Value::as_str))
        .or_else(|| value.get("detail").and_then(Value::as_str))
        .or_else(|| value.pointer("/error/type").and_then(Value::as_str))?;
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let scrubbed = scrub_error_secrets(&collapsed);
    const MAX_LEN: usize = 240;
    if scrubbed.len() <= MAX_LEN {
        Some(scrubbed)
    } else {
        Some(clip_marked(&scrubbed, MAX_LEN, ELLIPSIS).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::protocol::Role;
    use chrono::TimeZone;

    fn status(code: u16, detail: &str) -> Failure {
        Failure::status(
            reqwest::StatusCode::from_u16(code).unwrap(),
            None,
            Some(detail.into()),
        )
    }

    #[test]
    fn only_a_bare_error_body_is_an_error_as_the_answer() {
        let detail = |text: &str| error_body(&Message::text(Role::Assistant, text));
        for body in [
            r#"{"message":"too large"}"#,
            r#"{"detail":"too large"}"#,
            r#" {"error":{"message":"too large","type":"invalid"}} "#,
            r#"{"error":"too large","code":413}"#,
        ] {
            assert_eq!(detail(body).as_deref(), Some("too large"), "{body}");
        }
        for answer in [
            "The server said {\"message\":\"too large\"}",
            "```json\n{\"message\":\"too large\"}\n```",
            r#"{"message":"hi","name":"Ada"}"#,
            r#"{"code":413}"#,
            r#"["message"]"#,
            "Done.",
            "",
        ] {
            assert_eq!(detail(answer), None, "{answer}");
        }
    }

    #[test]
    fn what_each_server_says_when_the_model_cannot_see_is_a_refusal() {
        for (code, message) in [
            (
                400,
                "Invalid content type. image_url is only supported by certain models.",
            ),
            (400, "unknown variant `image_url`, expected `text`"),
            (400, "At most 0 image(s) may be provided in one request."),
            (
                500,
                "image input is not supported - hint: if this is unexpected, you may need to provide the mmproj",
            ),
            (501, "image input is not supported"),
            (500, "this model is missing data required for image input"),
            (422, "model does not support vision"),
            (400, "this model does not support images"),
            (415, "unsupported media"),
        ] {
            assert!(status(code, message).rejects_images(), "{code} {message}");
        }
        // A stream error has no status.
        assert!(Failure::permanent("At most 0 image(s) may be provided").rejects_images());
    }

    #[test]
    fn an_ordinary_image_error_is_not_a_refusal() {
        for (code, message) in [
            (400, "image exceeds 5 MB maximum: 7340032 bytes"),
            (400, "Could not process image"),
            (400, "Invalid content part: image_url"),
            (400, "At most 20 images may be provided in one request"),
            (400, "Too many images in request"),
            (413, "request_too_large"),
            (413, "image input is not supported"),
            (400, "temperature is not supported with this model"),
            (400, "max_tokens is too large"),
            (401, "bad image key"),
            (503, "image decoder busy"),
            (500, "internal error decoding image"),
        ] {
            assert!(!status(code, message).rejects_images(), "{code} {message}");
        }
    }

    #[test]
    fn division_and_revision_are_not_vision() {
        assert!(!status(400, "ZeroDivisionError: division by zero").rejects_images());
        assert!(!status(400, "Invalid revision for model").rejects_images());
        assert!(!status(400, "supervisions and televisions").rejects_images());
    }

    #[test]
    fn a_failure_that_only_mentions_vision_or_multimodal_input_is_an_ordinary_error() {
        for (code, message) in [
            (500, "vision encoder OOM"),
            (400, "multimodal payload too large"),
            (400, "multi-modal input could not be decoded"),
            (500, "CUDA out of memory in the vision tower"),
        ] {
            let failure = status(code, message);
            assert!(!failure.rejects_images(), "{code} {message}");
            assert_eq!(failure.retry, code == 500, "{code} {message}");
            assert!(failure.retries(true) == failure.retry, "{code} {message}");
        }
        assert!(!Failure::permanent("unexpected multimodal content").rejects_images());
    }

    #[test]
    fn a_refusal_of_images_is_never_retried_when_the_request_had_images() {
        let busy = status(500, "image input is not supported - mmproj");
        assert!(busy.retry, "a 500 is retryable by status");
        assert!(!busy.retries(true));
        assert!(busy.retries(false), "no pictures sent: nothing to drop");
        assert!(status(503, "overloaded").retries(true));
    }

    #[test]
    fn a_requested_wait_outlasts_the_part_second_the_header_drops() {
        assert_eq!(retry_after_delay_ms(0, 300), 0);
        assert_eq!(retry_after_delay_ms(29, 300), 30_000);
        assert_eq!(retry_after_delay_ms(9_000, 300), 301_000);
    }

    #[test]
    fn parses_retry_after_seconds_and_http_dates() {
        let now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        assert_eq!(parse_retry_after_at("0", now), Some(0));
        assert_eq!(parse_retry_after_at(" 42 ", now), Some(42));
        assert_eq!(
            parse_retry_after_at("Mon, 01 Jun 2026 12:00:35 GMT", now),
            Some(35)
        );
        // Past HTTP-date clamps to 0 seconds.
        assert_eq!(
            parse_retry_after_at("Mon, 01 Jun 2026 11:59:00 GMT", now),
            Some(0)
        );
        assert_eq!(parse_retry_after_at("not-a-date", now), None);
        assert_eq!(parse_retry_after_at("", now), None);
    }

    #[test]
    fn extracts_sanitized_json_error_detail() {
        let body =
            br#"{"error":{"message":"context\nlength\texceeded","type":"invalid_request_error"}}"#;
        assert_eq!(
            extract_http_error_detail(body).as_deref(),
            Some("context length exceeded")
        );
        assert_eq!(extract_http_error_detail(b"plain html proxy echo"), None);
    }

    #[test]
    fn error_detail_scrubs_echoed_bearer_and_api_key_secrets() {
        let bearer =
            br#"{"error":{"message":"Unauthorized header: Bearer super-secret-token-xyz"}}"#;
        let detail = extract_http_error_detail(bearer).unwrap();
        assert!(!detail.contains("super-secret-token-xyz"), "{detail}");
        assert!(detail.contains("Bearer [redacted]"), "{detail}");

        let sk = br#"{"error":{"message":"Incorrect API key provided: sk-proj-abc1234567890."}}"#;
        let detail = extract_http_error_detail(sk).unwrap();
        assert!(!detail.contains("abc1234567890"), "{detail}");
        assert!(detail.contains("[redacted]."), "{detail}");

        let key_param = br#"{"error":{"message":"bad key=AIzaSyA1B2C3D4E5F6G7H8I9"}}"#;
        let detail = extract_http_error_detail(key_param).unwrap();
        assert!(!detail.contains("AIzaSy"), "{detail}");
        assert!(detail.contains("key=[redacted]"), "{detail}");

        // Written without a space, as JSON, or in a header that holds only a key.
        for echoed in [
            "Authorization:Bearer hunter2secret",
            r#"sent {"authorization":"Bearer hunter2secret","accept":"*/*"}"#,
            r#"sent {"authorization": "Bearer hunter2secret"}"#,
            "Proxy-Authorization:Basic hunter2secret",
            "x-api-key: hunter2secret",
            "x-api-key:hunter2secret==",
            r#"sent {"X-Api-Key":"hunter2secret"}"#,
            r#"sent {"api-key": "hunter2secret"}"#,
        ] {
            let scrubbed = scrub_error_secrets(echoed);
            assert!(!scrubbed.contains("hunter2"), "{echoed}: {scrubbed}");
            assert!(scrubbed.contains("[redacted]"), "{echoed}: {scrubbed}");
        }

        // Benign wording and cloud region names without secrets are preserved.
        for benign in [
            "Missing Bearer token in Authorization header",
            "Bearer tokens are not accepted here",
            "Expected a Bearer realm=\"api\" challenge",
            "x-api-key: header required",
            "invalid x-api-key",
            "Basic tier limit exceeded",
            "Basic plan does not support tool calls",
            "Capacity exhausted in asia-southeast1-a (asia-northeast1.googleapis.com)",
        ] {
            let body = serde_json::json!({"error": {"message": benign}}).to_string();
            assert_eq!(
                extract_http_error_detail(body.as_bytes()).as_deref(),
                Some(benign),
                "{benign}"
            );
        }

        // Actual Basic credentials and uppercase AWS keys are still redacted.
        let basic_auth = br#"{"error":{"message":"Authorization: Basic dXNlcjpwYXNz"}}"#;
        let detail = extract_http_error_detail(basic_auth).unwrap();
        assert!(!detail.contains("dXNlcjpwYXNz"), "{detail}");
        assert!(detail.contains("Basic [redacted]"), "{detail}");

        let aws = br#"{"error":{"message":"Invalid key AKIAIOSFODNN7EXAMPLE in request"}}"#;
        let detail = extract_http_error_detail(aws).unwrap();
        assert!(!detail.contains("AKIAIOSFODNN7EXAMPLE"), "{detail}");
        assert!(detail.contains("[redacted]"), "{detail}");
    }

    #[test]
    fn malformed_and_empty_replies_are_retried_with_what_was_wrong() {
        for (error, was) in [
            (
                anyhow::Error::from(MalformedToolCall("bad json".into())),
                "a tool call that could not run (bad json)",
            ),
            (
                MissingResponse::Empty.into(),
                "empty, with no answer and no tool call",
            ),
        ] {
            let failure = Failure::validation(error);
            assert!(failure.retry, "{failure:?}");
            let reply = failure.unusable.unwrap();
            assert_eq!(reply.was(), was);
            assert_eq!(reply.reasoning(), None, "thinking is not at fault");
        }
    }
}
