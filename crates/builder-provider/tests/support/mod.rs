//! A scriptable HTTP server that records every request, for tests that drive an
//! [`builder_provider::Endpoint`] over a real socket.
#![allow(dead_code)]
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Two throwaway self-signed certificates (CN builder-test-a / -b), valid for
/// a century, for tests of the `ca_cert_path` transport option.
pub const CERT_A: &str = "-----BEGIN CERTIFICATE-----
MIIBaDCCAQ6gAwIBAgIUamFW1reAY7/UAdiVmtPK7EJ8vaQwCgYIKoZIzj0EAwIw
GTEXMBUGA1UEAwwOYnVpbGRlci10ZXN0LWEwIBcNMjYxMjA5MjI1NjA4WhgPMjEy
NjExMTUyMjU2MDhaMBkxFzAVBgNVBAMMDmJ1aWxkZXItdGVzdC1hMFkwEwYHKoZI
zj0CAQYIKoZIzj0DAQcDQgAExGrxzW6GTg9tOFQptTEwm3UIW4UPTN9vsQrG+RO5
JlI889pFv1SZcaUOEaKB3DbvUyMhZVIyong+aPYnHC4Tg6MyMDAwHQYDVR0OBBYE
FP6nfc6agTiojf3QzlY+jmYxTxoiMA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0E
AwIDSAAwRQIgFtZ/Z5M76O72EI5NOZv9KIO9dIRIN4zYsHmYSl5/NAsCIQCAeBYi
DpkY5XxXgMAieRKXjZ3d3DPrmenjvZKtPFtyaw==
-----END CERTIFICATE-----
";
pub const CERT_B: &str = "-----BEGIN CERTIFICATE-----
MIIBaDCCAQ6gAwIBAgIUbpapJNpwH7BEJbsHXoK/tDGEWhgwCgYIKoZIzj0EAwIw
GTEXMBUGA1UEAwwOYnVpbGRlci10ZXN0LWIwIBcNMjYxMjA5MjI1NjA4WhgPMjEy
NjExMTUyMjU2MDhaMBkxFzAVBgNVBAMMDmJ1aWxkZXItdGVzdC1iMFkwEwYHKoZI
zj0CAQYIKoZIzj0DAQcDQgAEwPNUAGwhaWgH9mZI2hi0RiSePZAP3abKSjKHFKVc
CX4H0Qk1btD7tduhoDsGJgtsF0uC30XJQz3R+NRZ0ZwoaKMyMDAwHQYDVR0OBBYE
FP4lcUhR5sex4FeSQr3667kGqMJfMA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0E
AwIDSAAwRQIgE0xQUEqXz8T0oANWywkyBTi6gnZMUY76r97fnUI81YECIQD/KJda
ahm4plVWe4Tw1OSYEFJncpjGPfCk3PeB0aTDxQ==
-----END CERTIFICATE-----
";

#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    pub target: String,
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl Recorded {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

pub struct Reply {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
}

impl Reply {
    pub fn json(value: &Value) -> Self {
        Self {
            status: 200,
            content_type: "application/json",
            body: value.to_string(),
        }
    }

    /// A server-sent-event body of one `data:` event per value.
    pub fn sse(events: &[Value]) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream",
            body: events
                .iter()
                .map(|event| format!("data: {event}\n\n"))
                .collect(),
        }
    }

    pub fn not_found() -> Self {
        Self {
            status: 404,
            content_type: "application/json",
            body: r#"{"error":{"message":"no"}}"#.into(),
        }
    }
}

async fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
    };
    let head = std::str::from_utf8(&buf[..head_end]).ok()?;
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split_whitespace();
    let (method, target) = (
        request_line.next()?.to_owned(),
        request_line.next()?.to_owned(),
    );
    let mut headers = HashMap::new();
    let mut length = 0usize;
    for line in lines.filter(|l| !l.is_empty()) {
        if let Some((name, value)) = line.split_once(':') {
            let (name, value) = (name.trim().to_ascii_lowercase(), value.trim().to_owned());
            if name == "content-length" {
                length = value.parse().unwrap_or(0);
            }
            headers.insert(name, value);
        }
    }
    while buf.len() < head_end + length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body =
        String::from_utf8_lossy(&buf[head_end..buf.len().min(head_end + length)]).into_owned();
    Some(Recorded {
        method,
        target,
        headers,
        body,
    })
}

/// Serve `handler` on a free local port. Returns the address and every request
/// seen so far; the server stops when the returned handle is dropped.
pub struct Server {
    pub addr: std::net::SocketAddr,
    pub seen: Arc<Mutex<Vec<Recorded>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    pub async fn start(handler: impl Fn(&Recorded) -> Reply + Send + Sync + 'static) -> Self {
        Self::start_slow(move |request| (Duration::ZERO, handler(request))).await
    }

    /// [`Self::start`], where `handler` also says how long each reply takes.
    pub async fn start_slow(
        handler: impl Fn(&Recorded) -> (Duration, Reply) + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (handler, log) = (Arc::new(handler), seen.clone());
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (handler, log) = (handler.clone(), log.clone());
                tokio::spawn(async move {
                    let Some(request) = read_request(&mut stream).await else {
                        return;
                    };
                    let (delay, reply) = handler(&request);
                    log.lock().unwrap().push(request);
                    tokio::time::sleep(delay).await;
                    let raw = format!(
                        "HTTP/1.1 {} X\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        reply.status,
                        reply.content_type,
                        reply.body.len(),
                        reply.body
                    );
                    let _ = stream.write_all(raw.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self { addr, seen, task }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
