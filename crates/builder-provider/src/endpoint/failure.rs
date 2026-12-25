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
}
/// A whole reply that neither answers nor acts.
#[derive(Debug)]
pub(crate) struct Unusable {
    /// What the reply was, to complete "Your last reply was ...".
    pub(crate) was: String,
    /// The end of its reasoning, which no later request carries.
    pub(crate) reasoning: String,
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
            Ok(MissingResponse::ReasoningOnly(tail)) => Self {
                unusable: Some(Unusable {
                    was: "only reasoning, with no answer and no tool call".into(),
                    reasoning: tail,
                }),
                ..Self::transient(reason)
            },
            Ok(MissingResponse::Empty) => Self::transient(reason),
            Err(error) if error.is::<MalformedToolCall>() => Self::transient(reason),
            Err(_) => Self::permanent(reason),
        }
    }
    /// A reply whose whole text is an error message, `None` for any other. A
    /// model cut off in the middle of its reasoning can write one as if it were
    /// the server, and taken as the answer it ends the turn with the work half
    /// done.
    pub(crate) fn error_as_answer(message: &Message) -> Option<Self> {
        let detail = error_body(message)?;
        Some(Self {
            unusable: Some(Unusable {
                was: format!(
                    "only an error message ({detail}) even though the request succeeded, with no tool call"
                ),
                reasoning: reasoning_tail(message.reasoning.as_deref().unwrap_or_default()),
            }),
            ..Self::transient(format!(
                "Model replied with an error message instead of an answer: {detail}"
            ))
        })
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
        self.retry && !(request_has_images && self.rejects_images())
    }
    pub(crate) fn transient(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            retry: true,
            retry_after: None,
            output_limit: false,
            status: None,
            unusable: None,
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
            "{base} — no local model server is listening; start one or run `builder local setup`"
        )
    } else {
        base
    }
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
        assert!(described.contains("builder local setup"), "{described}");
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
    const MAX_LEN: usize = 240;
    if collapsed.len() <= MAX_LEN {
        Some(collapsed)
    } else {
        Some(clip_marked(&collapsed, MAX_LEN, ELLIPSIS).into_owned())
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
    fn malformed_tool_call_is_retryable() {
        let err: anyhow::Error = MalformedToolCall("bad json".into()).into();
        assert!(Failure::validation(err).retry);
    }
}
