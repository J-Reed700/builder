//! Host WebSocket lifecycle, heartbeats, and connection generation ownership.
use super::pairing::authenticate_host;
use super::{Connection, DeviceResponse, MAX_PENDING_REQUESTS, Shared};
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
use std::{sync::Arc, time::Duration};
use tokio::{sync::mpsc, time::Instant};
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
    upgrade
        .max_message_size(MAX_WIRE_MESSAGE)
        .max_frame_size(MAX_WIRE_MESSAGE)
        .on_upgrade(move |socket| host_socket(shared, socket))
}

async fn host_socket(shared: Arc<Shared>, mut socket: WebSocket) {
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
    let authenticated = match authenticate_host(&shared, &device_id, &device_name, credential) {
        Ok(authenticated) => authenticated,
        Err(error) => {
            send_error(&mut socket, &format!("{error:#}")).await;
            return;
        }
    };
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
    {
        let mut connection = shared.connection.lock().unwrap();
        *connection = Some(Connection {
            generation: generation.clone(),
            device_id,
            owner: authenticated.owner,
            outgoing,
        });
    }
    fail_other_generations(&shared, &generation);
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
                                    let mut pending = shared.pending.lock().unwrap();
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
    let removed = {
        let mut connection = shared.connection.lock().unwrap();
        if connection
            .as_ref()
            .is_some_and(|current| current.generation == generation)
        {
            connection.take();
            true
        } else {
            false
        }
    };
    if removed {
        fail_generation(&shared, &generation);
    }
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

fn fail_generation(shared: &Shared, generation: &str) {
    shared
        .pending
        .lock()
        .unwrap()
        .retain(|_, pending| pending.generation != generation);
}

fn fail_other_generations(shared: &Shared, generation: &str) {
    shared
        .pending
        .lock()
        .unwrap()
        .retain(|_, pending| pending.generation == generation);
}
