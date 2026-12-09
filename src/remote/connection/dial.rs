//! Opening the WebSocket to the gateway, with every step under a deadline.
//!
//! `connect_async` has no timeout of its own: a SYN into a dead route, a TLS
//! handshake that stalls, or a proxy that accepts the upgrade request and never
//! answers all wait forever. One such attempt once held the host connector for
//! a week while systemd still reported the service as running.
use super::failure::{Failure, classify_websocket_error};
use anyhow::{Context, anyhow};
use builder_remote_protocol::MAX_WIRE_MESSAGE;
use socket2::{SockRef, TcpKeepalive};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::protocol::WebSocketConfig,
};
use url::Url;

pub(super) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Clone, Copy)]
pub(super) struct DialLimits {
    /// Name resolution plus the TCP handshake, across every resolved address.
    pub(super) connect: Duration,
    /// TLS plus the HTTP upgrade, which is where a stalled proxy hangs.
    pub(super) upgrade: Duration,
    /// How long unacknowledged bytes may sit on a dead link before the kernel
    /// fails the socket (`TCP_USER_TIMEOUT`, Linux only). Keepalive probes do
    /// not run while data is unacknowledged, so without this a write to a
    /// silently dropped peer blocks for the full retransmission budget, about
    /// fifteen minutes. Set just under the keepalive budget (30 + 3 x 10 s).
    pub(super) unacknowledged: Duration,
}

pub(super) const DIAL: DialLimits = DialLimits {
    connect: Duration::from_secs(10),
    upgrade: Duration::from_secs(15),
    unacknowledged: Duration::from_secs(55),
};

pub(super) async fn dial(websocket: &str, limits: DialLimits) -> Result<Socket, Failure> {
    let url = Url::parse(websocket)
        .context("Invalid gateway WebSocket URL")
        .map_err(Failure::fatal)?;
    let host = url
        .host_str()
        .ok_or_else(|| Failure::fatal(anyhow!("Gateway URL has no host")))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| Failure::fatal(anyhow!("Gateway URL has no port")))?;

    let stream = tokio::time::timeout(limits.connect, TcpStream::connect((host.as_str(), port)))
        .await
        .map_err(|_| {
            Failure::transient(anyhow!(
                "could not reach {host}:{port} within {}s",
                limits.connect.as_secs()
            ))
        })?
        .with_context(|| format!("could not reach {host}:{port}"))
        .map_err(Failure::transient)?;
    tune(&stream, limits);

    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_WIRE_MESSAGE))
        .max_frame_size(Some(MAX_WIRE_MESSAGE));
    let (socket, _) = tokio::time::timeout(
        limits.upgrade,
        client_async_tls_with_config(websocket, stream, Some(config), None),
    )
    .await
    .map_err(|_| {
        Failure::transient(anyhow!(
            "gateway accepted the connection but did not complete the WebSocket upgrade within {}s",
            limits.upgrade.as_secs()
        ))
    })?
    .map_err(classify_websocket_error)?;
    Ok(socket)
}

/// Kernel-level liveness under the application heartbeat. Keepalive notices a
/// vanished peer on an idle link; the user timeout bounds blocked writes. Both
/// are best effort: failing to set them only loses the second line of defence.
fn tune(stream: &TcpStream, limits: DialLimits) {
    let _ = stream.set_nodelay(true);
    let socket = SockRef::from(stream);
    let keepalive = TcpKeepalive::new().with_time(Duration::from_secs(30));
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    let keepalive = keepalive.with_interval(Duration::from_secs(10));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let keepalive = keepalive.with_retries(3);
    let _ = socket.set_tcp_keepalive(&keepalive);
    // `TCP_USER_TIMEOUT` exists only on Linux.
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
    let user_timeout = limits.unacknowledged;
    #[cfg(target_os = "linux")]
    let _ = socket.set_tcp_user_timeout(Some(user_timeout));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::connection::failure::Disposition;
    use tokio::{io::AsyncWriteExt, net::TcpListener};

    const QUICK: DialLimits = DialLimits {
        connect: Duration::from_millis(500),
        upgrade: Duration::from_millis(300),
        unacknowledged: Duration::from_secs(5),
    };

    async fn server(reply: Option<&'static str>) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "ws://{}/api/gateway/connect",
            listener.local_addr().unwrap()
        );
        let task = tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                if let Some(reply) = reply {
                    let _ = stream.write_all(reply.as_bytes()).await;
                }
                held.push(stream);
            }
        });
        (url, task)
    }

    #[tokio::test]
    async fn a_proxy_that_never_answers_the_upgrade_fails_within_the_deadline() {
        let (url, server) = server(None).await;
        let started = std::time::Instant::now();
        let failure = dial(&url, QUICK).await.unwrap_err();
        assert_eq!(failure.disposition, Disposition::Transient);
        assert!(format!("{:#}", failure.error).contains("did not complete the WebSocket upgrade"));
        assert!(started.elapsed() < Duration::from_secs(2));
        server.abort();
    }

    #[tokio::test]
    async fn a_gateway_timeout_during_the_upgrade_is_retryable() {
        let (url, server) = server(Some(
            "HTTP/1.1 504 Gateway Timeout\r\ncontent-length: 0\r\nretry-after: 3\r\n\r\n",
        ))
        .await;
        let failure = dial(&url, QUICK).await.unwrap_err();
        assert_eq!(failure.disposition, Disposition::Transient);
        assert_eq!(failure.retry_after, Some(Duration::from_secs(3)));
        server.abort();
    }

    #[tokio::test]
    async fn a_login_redirect_is_reported_as_configuration() {
        let (url, server) = server(Some(
            "HTTP/1.1 302 Found\r\nlocation: https://sso.example.com/login\r\ncontent-length: 0\r\n\r\n",
        ))
        .await;
        let failure = dial(&url, QUICK).await.unwrap_err();
        assert_eq!(failure.disposition, Disposition::Misconfigured);
        assert!(format!("{:#}", failure.error).contains("sso.example.com/login"));
        server.abort();
    }

    #[tokio::test]
    async fn a_closed_port_is_transient() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "ws://{}/api/gateway/connect",
            listener.local_addr().unwrap()
        );
        drop(listener);
        let failure = dial(&url, QUICK).await.unwrap_err();
        assert_eq!(failure.disposition, Disposition::Transient);
    }
}
