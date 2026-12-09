//! What a failed connection attempt means for the next one.
//!
//! Every failure carries one closed [`Disposition`], and only the supervisor
//! acts on it. Transport, handshake, and link code classify; they never sleep,
//! retry, or exit themselves.
use anyhow::anyhow;
use std::time::Duration;
use tokio_tungstenite::tungstenite::{Error as WebSocketError, http::Response};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Disposition {
    /// The path to the gateway is briefly unavailable: DNS, refused or reset
    /// connections, a missed deadline, or a proxy 5xx while its tunnel
    /// reconnects. Retry on the fast schedule.
    Transient,
    /// Something between this computer and the gateway is configured wrongly:
    /// the proxy redirects to a login page, demands authentication, has no
    /// route, or fails TLS validation. Retrying quickly cannot help, but the
    /// fix happens elsewhere and must be picked up without a restart, so retry
    /// on the slow schedule.
    Misconfigured,
    /// The gateway refused this computer's identity. One refusal can be a race
    /// (the gateway restarting mid-handshake); repeated refusals mean the
    /// credential was revoked or replaced, which only re-pairing fixes.
    Rejected,
    /// Retrying cannot succeed: an invalid pairing code, an incompatible
    /// protocol, or a credential that cannot be saved.
    Fatal,
}

#[derive(Debug)]
pub(super) struct Failure {
    pub(super) disposition: Disposition,
    pub(super) error: anyhow::Error,
    /// A server-provided delay (`Retry-After`) that replaces the scheduled
    /// backoff, though never below the schedule's base.
    pub(super) retry_after: Option<Duration>,
}

impl Failure {
    pub(super) fn transient(error: impl Into<anyhow::Error>) -> Self {
        Self::new(Disposition::Transient, error.into())
    }

    pub(super) fn misconfigured(error: impl Into<anyhow::Error>) -> Self {
        Self::new(Disposition::Misconfigured, error.into())
    }

    pub(super) fn rejected(error: impl Into<anyhow::Error>) -> Self {
        Self::new(Disposition::Rejected, error.into())
    }

    pub(super) fn fatal(error: impl Into<anyhow::Error>) -> Self {
        Self::new(Disposition::Fatal, error.into())
    }

    fn new(disposition: Disposition, error: anyhow::Error) -> Self {
        Self {
            disposition,
            error,
            retry_after: None,
        }
    }
}

/// Classifies a failed TCP, TLS, or WebSocket upgrade step.
pub(super) fn classify_websocket_error(error: WebSocketError) -> Failure {
    match error {
        WebSocketError::Http(response) => classify_upgrade_response(&response),
        WebSocketError::Tls(error) => Failure::misconfigured(anyhow!(
            "Gateway TLS validation failed: {error}. Check the certificate and this computer's clock"
        )),
        WebSocketError::Url(error) => Failure::fatal(anyhow!("Invalid gateway URL: {error}")),
        error => Failure::transient(error),
    }
}

/// A non-101 answer to the upgrade request comes from the proxy or tunnel in
/// front of the gateway far more often than from the gateway itself, so the
/// message names what to check there.
fn classify_upgrade_response(response: &Response<Option<Vec<u8>>>) -> Failure {
    let status = response.status();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
    };
    match status.as_u16() {
        408 | 425 | 429 | 500..=599 => Failure {
            retry_after: header("retry-after").and_then(parse_retry_after),
            ..Failure::transient(anyhow!(
                "Gateway WebSocket returned HTTP {status}; the proxy or its tunnel is not reaching the gateway yet"
            ))
        },
        300..=399 => Failure::misconfigured(anyhow!(
            "Gateway WebSocket was redirected (HTTP {status}{}). The proxy is sending the connector to a login page; exempt only /api/gateway/connect from its authentication",
            header("location")
                .map(|location| format!(" to {}", location.split('?').next().unwrap_or(location)))
                .unwrap_or_default()
        )),
        401 | 403 => Failure::misconfigured(anyhow!(
            "Gateway WebSocket returned HTTP {status}. The proxy requires a login on /api/gateway/connect; exempt only that path from its authentication"
        )),
        404 => Failure::misconfigured(anyhow!(
            "Gateway WebSocket returned HTTP 404. Check that the proxy routes this hostname to Builder Gateway"
        )),
        _ => Failure::misconfigured(anyhow!(
            "Gateway WebSocket returned HTTP {status}. Check that the proxy forwards WebSocket upgrades to Builder Gateway"
        )),
    }
}

/// Accepts the delta-seconds form of `Retry-After`, capped so a misbehaving
/// proxy cannot park the connector for hours. HTTP-date values are ignored
/// and the normal backoff applies.
fn parse_retry_after(value: &str) -> Option<Duration> {
    const LONGEST: Duration = Duration::from_secs(5 * 60);
    value
        .trim()
        .parse::<u64>()
        .ok()
        .map(|seconds| Duration::from_secs(seconds).min(LONGEST))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upgrade(status: u16, headers: &[(&str, &str)]) -> Failure {
        let mut response = Response::builder().status(status);
        for (name, value) in headers {
            response = response.header(*name, *value);
        }
        classify_websocket_error(WebSocketError::Http(Box::new(response.body(None).unwrap())))
    }

    #[test]
    fn proxy_outages_are_transient_and_honour_retry_after() {
        for status in [429, 500, 502, 503, 504] {
            assert_eq!(upgrade(status, &[]).disposition, Disposition::Transient);
        }
        let throttled = upgrade(503, &[("retry-after", "7")]);
        assert_eq!(throttled.retry_after, Some(Duration::from_secs(7)));
        let excessive = upgrade(429, &[("retry-after", "86400")]);
        assert_eq!(excessive.retry_after, Some(Duration::from_secs(300)));
        let dated = upgrade(503, &[("retry-after", "Wed, 21 Oct 2026 07:28:00 GMT")]);
        assert_eq!(dated.retry_after, None);
    }

    #[test]
    fn login_redirects_and_missing_routes_are_configuration_problems() {
        let redirect = upgrade(
            302,
            &[(
                "location",
                "https://pangolin.example.com/auth?redirect=secret",
            )],
        );
        assert_eq!(redirect.disposition, Disposition::Misconfigured);
        let message = format!("{:#}", redirect.error);
        assert!(message.contains("https://pangolin.example.com/auth"));
        assert!(
            !message.contains("secret"),
            "query strings stay out of logs"
        );
        for status in [400, 401, 403, 404] {
            assert_eq!(upgrade(status, &[]).disposition, Disposition::Misconfigured);
        }
    }

    #[test]
    fn connection_level_errors_are_transient() {
        let reset = WebSocketError::Io(std::io::ErrorKind::ConnectionReset.into());
        assert_eq!(
            classify_websocket_error(reset).disposition,
            Disposition::Transient
        );
        assert_eq!(
            classify_websocket_error(WebSocketError::ConnectionClosed).disposition,
            Disposition::Transient
        );
    }
}
