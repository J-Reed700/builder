//! An authenticated connection: relay requests until the link fails.
//!
//! Three independent parts share one socket:
//!
//! - the **writer** task owns the sending half; everything outbound (pongs,
//!   heartbeats, responses) goes through one bounded queue, and every write has
//!   a deadline;
//! - the **reader** loop owns the receiving half and treats any frame as proof
//!   of life; silence longer than the limit ends the link;
//! - each **request** runs in its own task, bounded by a semaphore, so a slow
//!   API call neither delays other requests nor starves the heartbeat.
//!
//! When the link ends, the writer is aborted and in-flight requests keep
//! running to completion; their responses are discarded. The gateway has
//! already failed those requests, and nothing is ever replayed.
use super::{
    dial::Socket,
    dispatch::{Authority, Relayed, dispatch, encode, refusal},
    failure::Failure,
    handshake::parse_live_message,
    health::Health,
};
use anyhow::anyhow;
use axum::{body::Body, http::Request as HttpRequest};
use builder_remote_protocol::{GatewayMessage, HostMessage, MAX_WIRE_MESSAGE};
use futures_util::{SinkExt, StreamExt, stream::SplitSink};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{Semaphore, mpsc},
    time::Instant,
};
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

#[derive(Debug, Clone, Copy)]
pub(super) struct LinkLimits {
    /// Send a ping after this much inbound silence.
    pub(super) heartbeat: Duration,
    /// Declare the link dead after this much inbound silence. The gateway
    /// pings every 20 s and answers pings, so a healthy link is never quiet
    /// this long.
    pub(super) silence: Duration,
    /// Upper bound on one outbound frame, including an 8 MiB response.
    pub(super) write: Duration,
    /// Requests running at once; matches the gateway's pending-request cap.
    pub(super) concurrent_requests: usize,
}

pub(super) const LINK: LinkLimits = LinkLimits {
    heartbeat: Duration::from_secs(15),
    silence: Duration::from_secs(50),
    write: Duration::from_secs(30),
    concurrent_requests: 32,
};

/// Runs the link and returns why it ended. It never ends without a reason.
pub(super) async fn run(
    socket: Socket,
    router: axum::Router,
    authority: Authority,
    limits: LinkLimits,
    health: &Health,
) -> Failure {
    let (sink, mut stream) = socket.split();
    let (outbound, queue) = mpsc::channel(limits.concurrent_requests + 64);
    let mut writer = WriterTask(tokio::spawn(write(sink, queue, limits.write)));
    let mut event_forwarder: Option<EventForwarderTask> = None;
    let requests = Arc::new(Semaphore::new(limits.concurrent_requests));
    let mut last_frame = Instant::now();
    let mut heartbeat = tokio::time::interval_at(last_frame + limits.heartbeat, limits.heartbeat);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    health.extend(limits.silence);

    loop {
        tokio::select! {
            biased;
            result = &mut writer.0 => {
                return Failure::transient(match result {
                    Ok(error) => error,
                    Err(error) => anyhow!("gateway writer stopped: {error}"),
                });
            }
            () = tokio::time::sleep_until(last_frame + limits.silence) => {
                return Failure::transient(anyhow!(
                    "gateway sent nothing for {}s; treating the link as dead",
                    limits.silence.as_secs()
                ));
            }
            _ = heartbeat.tick() => {
                if last_frame.elapsed() >= limits.heartbeat {
                    // A full queue already proves the writer is busy sending.
                    let _ = outbound.try_send(Message::Ping(Vec::new().into()));
                }
            }
            frame = stream.next() => {
                last_frame = Instant::now();
                health.extend(limits.silence);
                let message = match frame {
                    Some(Ok(Message::Text(text))) if text.len() <= MAX_WIRE_MESSAGE => {
                        match parse_live_message(&text) {
                            Ok(Some(message)) => message,
                            Ok(None) => continue,
                            Err(failure) => return failure,
                        }
                    }
                    Some(Ok(Message::Text(_))) => {
                        return Failure::fatal(anyhow!("Gateway message exceeds the wire limit"));
                    }
                    Some(Ok(Message::Ping(value))) => {
                        let _ = outbound.try_send(Message::Pong(value));
                        continue;
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        return Failure::transient(anyhow!("gateway closed the connection"));
                    }
                    Some(Err(error)) => return Failure::transient(error),
                    Some(Ok(_)) => continue,
                };
                match message {
                    GatewayMessage::Request { request_id, method, path, body } => {
                        let request = Relayed { request_id, method, path, body };
                        start(&requests, &outbound, &router, &authority, request);
                    }
                    GatewayMessage::EventSubscribe { last_event_id } => {
                        event_forwarder = Some(EventForwarderTask(tokio::spawn(forward_events(
                            router.clone(),
                            authority.clone(),
                            outbound.clone(),
                            last_event_id,
                        ))));
                    }
                    GatewayMessage::EventUnsubscribe => {
                        event_forwarder.take();
                    }
                    GatewayMessage::Error { message } => {
                        return Failure::rejected(anyhow!("Gateway closed the connection: {message}"));
                    }
                    GatewayMessage::Ready { .. } => {
                        return Failure::fatal(anyhow!("Gateway repeated its authentication response"));
                    }
                }
            }
        }
    }
}

/// Runs one request in its own task, or refuses it at once when every slot is
/// taken. A refusal is a definite answer the browser can act on, unlike a
/// request that silently waits behind others until the gateway times it out.
fn start(
    requests: &Arc<Semaphore>,
    outbound: &mpsc::Sender<Message>,
    router: &axum::Router,
    authority: &Authority,
    request: Relayed,
) {
    let Ok(permit) = requests.clone().try_acquire_owned() else {
        let response = refusal(request.request_id, 503, "Buildog host is busy; try again");
        let _ = outbound.try_send(Message::Text(encode(&response).into()));
        return;
    };
    let outbound = outbound.clone();
    let router = router.clone();
    let authority = authority.clone();
    tokio::spawn(async move {
        let response = dispatch(router, &authority, request).await;
        // The link may be gone by now; the response then has nowhere to go.
        let _ = outbound.send(Message::Text(encode(&response).into())).await;
        drop(permit);
    });
}

async fn write(
    mut sink: SplitSink<Socket, Message>,
    mut queue: mpsc::Receiver<Message>,
    deadline: Duration,
) -> anyhow::Error {
    while let Some(message) = queue.recv().await {
        match tokio::time::timeout(deadline, sink.send(message)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return anyhow!("gateway write failed: {error}"),
            Err(_) => {
                return anyhow!(
                    "gateway did not accept data for {}s; treating the link as dead",
                    deadline.as_secs()
                );
            }
        }
    }
    anyhow!("gateway writer queue closed")
}

/// Owns the writer task; dropping the link drops the socket's sending half.
struct WriterTask(tokio::task::JoinHandle<anyhow::Error>);

impl Drop for WriterTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Owns the active local `/api/events` SSE-to-WebSocket forwarder task.
struct EventForwarderTask(tokio::task::JoinHandle<()>);

impl Drop for EventForwarderTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Forward local `/api/events` SSE frames as `HostMessage::Event` over the
/// gateway WebSocket. Uses `try_send` so event bursts never block RPC answers;
/// if the outbound queue is momentarily full, re-opens `/api/events` without
/// `last-event-id` so listeners receive a clean full `event: status` resync
/// instead of silently losing delta frames.
async fn forward_events(
    router: axum::Router,
    authority: Authority,
    outbound: mpsc::Sender<Message>,
    mut last_event_id: Option<String>,
) {
    loop {
        if outbound.is_closed() {
            return;
        }
        let mut builder = HttpRequest::builder()
            .method("GET")
            .uri("/api/events")
            .header("x-buildog-token", &authority.token);
        if let Some(id) =
            last_event_id.take().as_deref().map(str::trim).filter(|id| {
                !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_digit())
            })
        {
            builder = builder.header("last-event-id", id);
        }
        let Ok(request) = builder.body(Body::empty()) else {
            return;
        };
        let response = router
            .clone()
            .oneshot(request)
            .await
            .expect("infallible router response");
        if !response.status().is_success() {
            return;
        }
        let mut stream = response.into_body().into_data_stream();
        let mut buffer = String::new();
        let mut resync = false;
        while let Some(Ok(chunk)) = stream.next().await {
            let Ok(text) = std::str::from_utf8(&chunk) else {
                return;
            };
            buffer.push_str(&text.replace("\r\n", "\n"));
            while let Some(boundary) = buffer.find("\n\n") {
                let block = buffer[..boundary].to_owned();
                buffer.drain(..boundary + 2);
                if let Some(message) = parse_sse_block(&block) {
                    let encoded = encode(&message);
                    if !encoded.is_empty() {
                        match outbound.try_send(Message::Text(encoded.into())) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Closed(_)) => return,
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                tokio::time::sleep(Duration::from_millis(25)).await;
                                if outbound.is_closed() {
                                    return;
                                }
                                resync = true;
                                break;
                            }
                        }
                    }
                }
            }
            if resync {
                break;
            }
            if buffer.len() > MAX_WIRE_MESSAGE {
                return;
            }
        }
        if !resync {
            return;
        }
    }
}

fn parse_sse_block(block: &str) -> Option<HostMessage> {
    let mut id: Option<String> = None;
    let mut event: Option<String> = None;
    let mut data_lines: Vec<&str> = Vec::new();
    let mut saw_comment = false;
    for line in block.split('\n') {
        if line.starts_with(':') {
            saw_comment = true;
        } else if let Some(val) = line.strip_prefix("id:") {
            id = Some(val.trim_start().to_owned());
        } else if let Some(val) = line.strip_prefix("event:") {
            event = Some(val.trim_start().to_owned());
        } else if let Some(val) = line.strip_prefix("data:") {
            data_lines.push(val.trim_start());
        }
    }
    if data_lines.is_empty() {
        return saw_comment.then(|| HostMessage::Event {
            id: None,
            event: "ping".into(),
            data: String::new(),
        });
    }
    Some(HostMessage::Event {
        id,
        event: event.unwrap_or_else(|| "status".into()),
        data: data_lines.join("\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::connection::failure::Disposition;
    use axum::routing::get;
    use builder_remote_protocol::HostMessage;
    use std::collections::HashMap;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, connect_async};
    use uuid::Uuid;

    const QUICK: LinkLimits = LinkLimits {
        heartbeat: Duration::from_millis(100),
        silence: Duration::from_millis(400),
        write: Duration::from_secs(2),
        concurrent_requests: 2,
    };

    /// A connected pair: the host side as the link sees it, and a raw
    /// gateway side the test drives by hand.
    async fn pair() -> (
        Socket,
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        let accept = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            accept_async(stream).await.unwrap()
        });
        let (host, _) = connect_async(url).await.unwrap();
        (host, accept.await.unwrap())
    }

    fn router() -> axum::Router {
        axum::Router::new()
            .route(
                "/api/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    "slow"
                }),
            )
            .route("/api/fast", get(|| async { "fast" }))
    }

    fn authority() -> Authority {
        Authority {
            token: "token".into(),
            origin: "https://buildog.example.com".into(),
        }
    }

    fn request(path: &str) -> (String, Message) {
        let request_id = Uuid::new_v4().to_string();
        let message = GatewayMessage::Request {
            request_id: request_id.clone(),
            method: "GET".into(),
            path: path.into(),
            body: String::new(),
        };
        (
            request_id,
            Message::Text(serde_json::to_string(&message).unwrap().into()),
        )
    }

    #[tokio::test]
    async fn a_silent_gateway_ends_the_link_within_the_silence_limit() {
        let (host, gateway) = pair().await;
        let started = std::time::Instant::now();
        // The gateway side is held open but never read, so pings go unanswered.
        let failure = run(
            host,
            router(),
            authority(),
            QUICK,
            &Health::from_environment(),
        )
        .await;
        assert_eq!(failure.disposition, Disposition::Transient);
        assert!(format!("{:#}", failure.error).contains("sent nothing"));
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(gateway);
    }

    #[tokio::test]
    async fn an_unknown_message_on_an_established_link_is_ignored() {
        let (host, mut gateway) = pair().await;
        let link = tokio::spawn(async move {
            run(
                host,
                router(),
                authority(),
                QUICK,
                &Health::from_environment(),
            )
            .await
        });
        // Valid JSON of a kind this version does not know: an additive
        // message from a newer gateway, which must not cost the link.
        for unknown in [
            r#"{"type":"from_the_future","detail":1}"#,
            r#"{"unrelated":true}"#,
        ] {
            gateway.send(Message::Text(unknown.into())).await.unwrap();
        }
        let (fast, message) = request("/api/fast");
        gateway.send(message).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let frame = tokio::time::timeout_at(deadline, gateway.next())
                .await
                .expect("the request is still answered")
                .unwrap()
                .unwrap();
            if let Message::Text(text) = frame {
                let HostMessage::Response {
                    request_id, body, ..
                } = serde_json::from_str(&text).unwrap()
                else {
                    panic!("unexpected host message");
                };
                assert_eq!((request_id, body), (fast, "fast".to_owned()));
                break;
            }
        }
        assert!(!link.is_finished(), "an unknown message keeps the link up");
        link.abort();
    }

    #[tokio::test]
    async fn a_frame_that_is_not_json_still_ends_an_established_link() {
        let (host, mut gateway) = pair().await;
        let link = tokio::spawn(async move {
            run(
                host,
                router(),
                authority(),
                QUICK,
                &Health::from_environment(),
            )
            .await
        });
        gateway
            .send(Message::Text("<html>502 Bad Gateway</html>".into()))
            .await
            .unwrap();
        let failure = tokio::time::timeout(Duration::from_secs(2), link)
            .await
            .expect("a failing proxy ends the link")
            .unwrap();
        assert_eq!(failure.disposition, Disposition::Transient);
        assert!(format!("{:#}", failure.error).contains("malformed"));
    }

    #[tokio::test]
    async fn a_slow_request_does_not_hold_up_others_or_the_heartbeat() {
        let (host, mut gateway) = pair().await;
        let link = tokio::spawn(async move {
            run(
                host,
                router(),
                authority(),
                QUICK,
                &Health::from_environment(),
            )
            .await
        });
        let (slow, message) = request("/api/slow");
        gateway.send(message).await.unwrap();
        let (fast, message) = request("/api/fast");
        gateway.send(message).await.unwrap();

        let mut order = Vec::new();
        let mut bodies = HashMap::new();
        let mut pings = 0;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while order.len() < 2 {
            let frame = tokio::time::timeout_at(deadline, gateway.next())
                .await
                .expect("responses arrive")
                .unwrap()
                .unwrap();
            match frame {
                Message::Text(text) => {
                    let HostMessage::Response {
                        request_id,
                        status,
                        body,
                        ..
                    } = serde_json::from_str(&text).unwrap()
                    else {
                        panic!("unexpected host message");
                    };
                    assert_eq!(status, 200);
                    order.push(request_id.clone());
                    bodies.insert(request_id, body);
                }
                Message::Ping(_) => pings += 1,
                _ => {}
            }
        }
        assert_eq!(
            order,
            [fast.clone(), slow.clone()],
            "the fast request finishes first"
        );
        assert_eq!(bodies[&fast], "fast");
        assert_eq!(bodies[&slow], "slow");
        assert!(pings > 0, "heartbeats continue while a request runs");
        assert!(!link.is_finished(), "an answered gateway keeps the link up");
        link.abort();
    }

    #[tokio::test]
    async fn requests_over_the_limit_are_refused_immediately() {
        let (host, mut gateway) = pair().await;
        let link = tokio::spawn(async move {
            run(
                host,
                router(),
                authority(),
                QUICK,
                &Health::from_environment(),
            )
            .await
        });
        let mut ids = Vec::new();
        for _ in 0..3 {
            let (id, message) = request("/api/slow");
            gateway.send(message).await.unwrap();
            ids.push(id);
        }
        let first = loop {
            if let Message::Text(text) = gateway.next().await.unwrap().unwrap() {
                break serde_json::from_str::<HostMessage>(&text).unwrap();
            }
        };
        let HostMessage::Response {
            request_id, status, ..
        } = first
        else {
            panic!("unexpected host message");
        };
        assert_eq!((request_id.as_str(), status), (ids[2].as_str(), 503));
        link.abort();
    }

    #[tokio::test]
    async fn a_gateway_error_after_authentication_is_a_rejection() {
        let (host, mut gateway) = pair().await;
        let message = GatewayMessage::Error {
            message: "replaced by a newer connection".into(),
        };
        gateway
            .send(Message::Text(
                serde_json::to_string(&message).unwrap().into(),
            ))
            .await
            .unwrap();
        let failure = run(
            host,
            router(),
            authority(),
            QUICK,
            &Health::from_environment(),
        )
        .await;
        assert_eq!(failure.disposition, Disposition::Rejected);
    }

    #[tokio::test]
    async fn event_subscribe_forwards_sse_frames_and_unsubscribe_stops_forwarding() {
        use axum::response::sse::{Event as SseEvent, Sse};
        use futures_util::stream;
        use std::convert::Infallible;

        let sse_router = axum::Router::new().route(
            "/api/events",
            get(|headers: axum::http::HeaderMap| async move {
                let resumed = headers
                    .get("last-event-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("none")
                    .to_owned();
                let items = vec![Ok::<SseEvent, Infallible>(
                    SseEvent::default()
                        .id("12")
                        .event("delta")
                        .data(format!(r#"{{"resumed":"{resumed}"}}"#)),
                )];
                Sse::new(stream::iter(items).chain(stream::pending()))
            }),
        );
        let (host, mut gateway) = pair().await;
        let link = tokio::spawn(async move {
            run(
                host,
                sse_router,
                authority(),
                QUICK,
                &Health::from_environment(),
            )
            .await
        });

        let sub = serde_json::to_string(&GatewayMessage::EventSubscribe {
            last_event_id: Some("11".into()),
        })
        .unwrap();
        gateway.send(Message::Text(sub.into())).await.unwrap();

        let forwarded = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(Ok(Message::Text(text))) = gateway.next().await {
                    break serde_json::from_str::<HostMessage>(&text).unwrap();
                }
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            forwarded,
            HostMessage::Event {
                id: Some(ref id),
                ref event,
                ref data,
            } if id == "12" && event == "delta" && data == r#"{"resumed":"11"}"#
        ));

        let unsub = serde_json::to_string(&GatewayMessage::EventUnsubscribe).unwrap();
        gateway.send(Message::Text(unsub.into())).await.unwrap();
        assert!(!link.is_finished());
        link.abort();
    }

    #[tokio::test]
    async fn full_outbound_queue_triggers_clean_full_status_resync_instead_of_silent_gap() {
        use axum::response::sse::{Event as SseEvent, Sse};
        use futures_util::stream;
        use std::{
            convert::Infallible,
            sync::atomic::{AtomicUsize, Ordering},
        };

        let opens = Arc::new(AtomicUsize::new(0));
        let opens_route = Arc::clone(&opens);
        let sse_router = axum::Router::new().route(
            "/api/events",
            get(move |headers: axum::http::HeaderMap| {
                let attempt = opens_route.fetch_add(1, Ordering::SeqCst);
                let has_last_id = headers.contains_key("last-event-id");
                async move {
                    let frame = if attempt == 0 {
                        assert!(has_last_id, "initial open should pass last-event-id");
                        SseEvent::default()
                            .id("12")
                            .event("delta")
                            .data(r#"{"seq":12,"append":"dropped"}"#)
                    } else {
                        assert!(
                            !has_last_id,
                            "resync after queue congestion must omit last-event-id"
                        );
                        SseEvent::default()
                            .id("12")
                            .event("status")
                            .data(r#"{"resynced":true}"#)
                    };
                    Sse::new(
                        stream::iter(vec![Ok::<SseEvent, Infallible>(frame)])
                            .chain(stream::pending()),
                    )
                }
            }),
        );

        let (outbound, mut queue) = mpsc::channel(1);
        // Pre-fill the 1-slot outbound queue so the first delta hits TrySendError::Full.
        outbound.try_send(Message::Ping(Vec::new().into())).unwrap();

        let task = tokio::spawn(forward_events(
            sse_router,
            authority(),
            outbound,
            Some("11".into()),
        ));

        // Give the forwarder a moment to hit TrySendError::Full, then drain the placeholder.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let _ = queue.recv().await.unwrap();

        let resynced = tokio::time::timeout(Duration::from_secs(2), async {
            let Message::Text(text) = queue.recv().await.unwrap() else {
                panic!("expected text frame");
            };
            serde_json::from_str::<HostMessage>(&text).unwrap()
        })
        .await
        .unwrap();
        assert!(matches!(
            resynced,
            HostMessage::Event {
                id: Some(ref id),
                ref event,
                ref data,
            } if id == "12" && event == "status" && data == r#"{"resynced":true}"#
        ));
        assert!(opens.load(Ordering::SeqCst) >= 2);
        task.abort();
    }
}
