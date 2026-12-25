//! Host WebSocket lifecycle, heartbeats, and connection generation ownership.
use super::pairing::authenticate_host;
use super::security::{constant_time_equal, problem};
use super::{Connection, DeviceResponse, MAX_PENDING_REQUESTS, Shared};
use crate::locked;
use anyhow::{Result, ensure};
use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::StatusCode,
    response::Response,
};
use builder_remote_protocol::{
    GatewayMessage, HostMessage, MAX_RESPONSE_BODY, MAX_WIRE_MESSAGE, PROTOCOL_VERSION,
};
use futures_util::SinkExt;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{OwnedSemaphorePermit, mpsc},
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

pub(super) async fn connect_host(
    State(shared): State<Arc<Shared>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Ok(permit) = shared.preauth.clone().try_acquire_owned() else {
        return problem(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many pending host connections",
        );
    };
    upgrade
        .max_message_size(MAX_WIRE_MESSAGE)
        .max_frame_size(MAX_WIRE_MESSAGE)
        .on_upgrade(move |socket| host_socket(shared, socket, permit))
}

async fn host_socket(
    shared: Arc<Shared>,
    mut socket: WebSocket,
    preauth_permit: OwnedSemaphorePermit,
) {
    let first = tokio::time::timeout(Duration::from_secs(10), socket.recv()).await;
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
        send_error(&mut socket, "Expected a Builder host hello message").await;
        return;
    };
    if protocol != PROTOCOL_VERSION
        || Uuid::parse_str(&device_id).is_err()
        || device_name.is_empty()
        || device_name.len() > 128
    {
        send_error(&mut socket, "Unsupported or invalid Builder host identity").await;
        return;
    }
    let authenticated = match authenticate_host(&shared, &device_id, &device_name, credential).await
    {
        Ok(authenticated) => authenticated,
        Err(error) => {
            send_error(&mut socket, &format!("{error:#}")).await;
            return;
        }
    };
    drop(preauth_permit);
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
    if !install_connection(
        &shared,
        Connection {
            generation: generation.clone(),
            device_id,
            owner: authenticated.owner,
            token_hash: authenticated.token_hash,
            outgoing,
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
                            Ok(HostMessage::Response { request_id, status, body }) if body.len() <= MAX_RESPONSE_BODY => {
                                let pending = {
                                    let mut pending = locked(&shared.pending);
                                    if pending.get(&request_id).is_some_and(|request| request.generation == generation) {
                                        pending.remove(&request_id)
                                    } else {
                                        None
                                    }
                                };
                                if let Some(pending) = pending {
                                    let _ = pending.reply.send(DeviceResponse { status, body });
                                }
                            }
                            _ => break,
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
