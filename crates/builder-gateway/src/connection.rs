//! Host WebSocket lifecycle, heartbeats, and connection generation ownership.
use super::pairing::authenticate_host;
use super::security::constant_time_equal;
use super::{
    Connection, DeviceResponse, EVENT_BROADCAST_CAPACITY, MAX_PENDING_REQUESTS,
    MAX_PREAUTH_CONNECTIONS, RelayedEvent, Shared,
};
use crate::locked;
use anyhow::{Result, ensure};
use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::Response,
};
use builder_remote_protocol::{
    GatewayMessage, HostMessage, MAX_RESPONSE_BODY, MAX_WIRE_MESSAGE, PROTOCOL_VERSION,
};
use futures_util::SinkExt;
use std::{
    collections::VecDeque,
    sync::{Arc, atomic::AtomicUsize},
    time::Duration,
};
use tokio::{
    sync::{broadcast, mpsc, oneshot},
    time::Instant,
};
use uuid::Uuid;

#[derive(Debug, Clone, Copy)]
pub(super) struct HostLimits {
    /// Gateway-to-host ping interval. Every frame from the host, including
    /// the pong, counts as proof of life.
    pub(super) heartbeat: Duration,
    /// A host silent for this long is gone even if TCP has not noticed: the
    /// connection is dropped, the host shows as offline, and its pending
    /// requests fail at once instead of waiting out their timeouts. Hosts
    /// also ping after 15 s of silence, so a healthy link is never this quiet.
    pub(super) silence: Duration,
    /// A host that stops reading would otherwise block this task, and with it
    /// the connection slot, until TCP gives up minutes later.
    pub(super) write: Duration,
}

pub(super) const HOST_LIMITS: HostLimits = HostLimits {
    heartbeat: Duration::from_secs(20),
    silence: Duration::from_secs(60),
    write: Duration::from_secs(15),
};

/// How long a new connection may take to say who it is.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// The connections that have not authenticated yet, oldest first, at most
/// [`MAX_PREAUTH_CONNECTIONS`]. Anyone who can reach the gateway can open one, so
/// a full list drops its oldest rather than refuse the newest: a host says hello
/// at once, and connections held open in silence cannot keep it out.
#[derive(Default)]
pub(super) struct Preauth {
    opened: u64,
    waiting: VecDeque<(u64, oneshot::Sender<()>)>,
}

/// A connection's place in [`Preauth`], given up when it is dropped.
struct PreauthSlot {
    shared: Arc<Shared>,
    id: u64,
    /// Resolves when a newer connection took the place.
    displaced: oneshot::Receiver<()>,
}

impl PreauthSlot {
    fn take(shared: &Arc<Shared>) -> Self {
        let (place, displaced) = oneshot::channel();
        let mut preauth = locked(&shared.preauth);
        if preauth.waiting.len() >= MAX_PREAUTH_CONNECTIONS {
            preauth.waiting.pop_front();
        }
        let id = preauth.opened;
        preauth.opened += 1;
        preauth.waiting.push_back((id, place));
        Self {
            shared: shared.clone(),
            id,
            displaced,
        }
    }

    /// Tell a connection that cannot authenticate why, while it has its place.
    async fn refuse(mut self, mut socket: WebSocket, message: &str) {
        tokio::select! {
            () = send_error(&mut socket, message) => {}
            _ = &mut self.displaced => {}
        }
    }
}

impl Drop for PreauthSlot {
    fn drop(&mut self) {
        locked(&self.shared.preauth)
            .waiting
            .retain(|(id, _)| *id != self.id);
    }
}

pub(super) async fn connect_host(
    State(shared): State<Arc<Shared>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let slot = PreauthSlot::take(&shared);
    upgrade
        .max_message_size(MAX_WIRE_MESSAGE)
        .max_frame_size(MAX_WIRE_MESSAGE)
        .on_upgrade(move |socket| host_socket(shared, socket, slot))
}

async fn host_socket(shared: Arc<Shared>, mut socket: WebSocket, mut slot: PreauthSlot) {
    let first = tokio::select! {
        first = tokio::time::timeout(HELLO_TIMEOUT, socket.recv()) => first,
        _ = &mut slot.displaced => return,
    };
    let hello = match first {
        Ok(Some(Ok(Message::Text(text)))) if text.len() <= MAX_WIRE_MESSAGE => {
            serde_json::from_str::<HostMessage>(&text).ok()
        }
        _ => None,
    };
    let Some(HostMessage::Hello {
        protocol,
        device_id,
        device_name,
        credential,
    }) = hello
    else {
        return slot
            .refuse(socket, "Expected a Buildog host hello message")
            .await;
    };
    if protocol != PROTOCOL_VERSION
        || Uuid::parse_str(&device_id).is_err()
        || device_name.is_empty()
        || device_name.len() > 128
    {
        return slot
            .refuse(socket, "Unsupported or invalid Buildog host identity")
            .await;
    }
    let authenticated = match authenticate_host(&shared, &device_id, &device_name, credential).await
    {
        Ok(authenticated) => authenticated,
        Err(error) => {
            return slot.refuse(socket, &format!("{error:#}")).await;
        }
    };
    drop(slot);
    let ready = GatewayMessage::Ready {
        protocol: PROTOCOL_VERSION,
        device_id: device_id.clone(),
        device_token: authenticated.new_token,
    };
    if send_json(&mut socket, &ready, shared.host_limits.write)
        .await
        .is_err()
    {
        return;
    }

    let generation = Uuid::new_v4().to_string();
    let (outgoing, mut requests) = mpsc::channel(MAX_PENDING_REQUESTS);
    let (events, _) = broadcast::channel(EVENT_BROADCAST_CAPACITY);
    let sse_subscribers = Arc::new(AtomicUsize::new(0));
    if !install_connection(
        &shared,
        Connection {
            generation: generation.clone(),
            device_id,
            owner: authenticated.owner,
            token_hash: authenticated.token_hash,
            outgoing,
            events: events.clone(),
            sse_subscribers,
        },
    ) {
        return;
    }
    let limits = shared.host_limits;
    let mut heartbeat = tokio::time::interval(limits.heartbeat);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await;
    let mut last_frame = Instant::now();

    loop {
        tokio::select! {
            () = tokio::time::sleep_until(last_frame + limits.silence) => break,
            _ = heartbeat.tick() => {
                let ping = Message::Ping(Vec::new().into());
                if send_message(&mut socket, ping, limits.write).await.is_err() { break; }
            }
            request = requests.recv() => {
                let Some(request) = request else { break };
                if send_json(&mut socket, &request, limits.write).await.is_err() { break; }
            }
            incoming = socket.recv() => {
                last_frame = Instant::now();
                match incoming {
                    Some(Ok(Message::Text(text))) if text.len() <= MAX_WIRE_MESSAGE => {
                        match serde_json::from_str::<HostMessage>(&text) {
                            Ok(HostMessage::Response {
                                request_id,
                                status,
                                body,
                                content_type,
                            }) if body.len() <= MAX_RESPONSE_BODY => {
                                let pending = take_pending(&shared, &generation, &request_id);
                                if let Some(pending) = pending {
                                    let _ = pending.reply.send(DeviceResponse {
                                        status,
                                        body,
                                        content_type,
                                    });
                                }
                            }
                            Ok(HostMessage::Event { id, event, data })
                                if event.len() <= 64
                                    && data.len() <= MAX_RESPONSE_BODY
                                    && id.as_ref().is_none_or(|val| val.len() <= 64) =>
                            {
                                let _ = events.send(RelayedEvent { id, event, data });
                            }
                            Ok(
                                HostMessage::Response { .. }
                                | HostMessage::Hello { .. }
                                | HostMessage::Event { .. },
                            ) => break,
                            // Ignore additive wire frames introduced by newer hosts while still
                            // rejecting malformed or non-JSON frames. A response this gateway
                            // cannot read ends its request now rather than at the timeout.
                            Err(error) if error.is_data() => {
                                if let Some(request_id) = unread_response(&text) {
                                    drop(take_pending(&shared, &generation, &request_id));
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    Some(Ok(Message::Ping(value))) => {
                        if send_message(&mut socket, Message::Pong(value), limits.write).await.is_err() { break; }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
    remove_connection(&shared, &generation);
}

/// The waiting request `request_id` names, if it was sent on this connection.
fn take_pending(
    shared: &Shared,
    generation: &str,
    request_id: &str,
) -> Option<crate::PendingRequest> {
    let mut pending = locked(&shared.pending);
    pending
        .get(request_id)
        .is_some_and(|request| request.generation == generation)
        .then(|| pending.remove(request_id))
        .flatten()
}

/// The request a `response` frame of an unknown shape answers.
fn unread_response(text: &str) -> Option<String> {
    let frame: serde_json::Value = serde_json::from_str(text).ok()?;
    (frame["type"] == "response").then(|| frame["request_id"].as_str().map(str::to_owned))?
}

async fn send_error(socket: &mut WebSocket, message: &str) {
    let deadline = HOST_LIMITS.write;
    let _ = send_json(
        socket,
        &GatewayMessage::Error {
            message: message.into(),
        },
        deadline,
    )
    .await;
    let _ = tokio::time::timeout(deadline, socket.close()).await;
}

async fn send_json(
    socket: &mut WebSocket,
    message: &GatewayMessage,
    deadline: Duration,
) -> Result<()> {
    let text = serde_json::to_string(message)?;
    ensure!(
        text.len() <= MAX_WIRE_MESSAGE,
        "Gateway message exceeds the wire limit"
    );
    send_message(socket, Message::Text(text.into()), deadline).await
}

async fn send_message(socket: &mut WebSocket, message: Message, deadline: Duration) -> Result<()> {
    tokio::time::timeout(deadline, socket.send(message))
        .await
        .map_err(|_| anyhow::anyhow!("host did not accept data in time"))??;
    Ok(())
}

/// Replace the active host connection and fail requests belonging to any other
/// generation atomically under `shared.device -> shared.connection -> shared.pending`,
/// refusing stale connections whose device or token hash no longer matches the
/// currently enrolled device.
pub(super) fn install_connection(shared: &Shared, next: Connection) -> bool {
    let device = locked(&shared.device);
    let matches = device.as_ref().is_some_and(|device| {
        device.id == next.device_id
            && device.owner == next.owner
            && constant_time_equal(&device.token_hash, &next.token_hash)
    });
    if !matches {
        return false;
    }
    let mut connection = locked(&shared.connection);
    let active_generation = next.generation.clone();
    *connection = Some(next);
    locked(&shared.pending).retain(|_, pending| pending.generation == active_generation);
    true
}

fn remove_connection(shared: &Shared, generation: &str) {
    let mut connection = locked(&shared.connection);
    if connection
        .as_ref()
        .is_some_and(|current| current.generation == generation)
    {
        connection.take();
        locked(&shared.pending).retain(|_, pending| pending.generation != generation);
    }
}
