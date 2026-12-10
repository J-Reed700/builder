use crate::OutputLimit;
use crate::reply::{MalformedToolCall, MissingResponse};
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
}
/// Whether an HTTP status, or the same number inside a streamed error, is
/// worth another attempt: timeouts, rate limits, and server-side failures.
pub(crate) fn retryable_status(status: u16) -> bool {
    // 529: Anthropic overloaded.
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 529)
}

impl Failure {
    /// A complete response that failed durable validation. Missing answers and
    /// malformed tool-call JSON are retryable so a single stray token does not
    /// abort a whole turn.
    pub(crate) fn validation(error: anyhow::Error) -> Self {
        if error.is::<MissingResponse>() || error.is::<MalformedToolCall>() {
            Self::transient(error.to_string())
        } else {
            Self::permanent(error.to_string())
        }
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
    pub(crate) fn transient(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            retry: true,
            retry_after: None,
            output_limit: false,
            status: None,
        }
    }
    pub(crate) fn permanent(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            retry: false,
            retry_after: None,
            output_limit: false,
            status: None,
        }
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

/// Extract a sanitized diagnostic message from a structured JSON error payload
/// without leaking raw proxy bodies or headers.
pub(crate) fn extract_http_error_detail(bytes: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let raw = value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| value.get("error").and_then(Value::as_str))
        .or_else(|| value.get("message").and_then(Value::as_str))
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
        let end = collapsed.floor_char_boundary(MAX_LEN);
        Some(format!("{}…", &collapsed[..end]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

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
