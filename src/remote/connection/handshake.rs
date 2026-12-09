//! Authenticating an open socket: hello, ready, and credential rotation.
use super::{
    credentials::{SavedCredential, is_hex_secret, save_credential},
    dial::Socket,
    failure::Failure,
};
use anyhow::{Context, anyhow, ensure};
use builder_remote_protocol::{
    Credential, GatewayMessage, HostMessage, MAX_WIRE_MESSAGE, PROTOCOL_VERSION,
};
use futures_util::{SinkExt, StreamExt};
use std::{path::PathBuf, time::Duration};
use tokio_tungstenite::tungstenite::Message;

/// Who this computer is to one gateway. The credential changes exactly once,
/// when an enrollment code is exchanged for a saved device token.
pub(super) struct Identity {
    pub(super) gateway: String,
    pub(super) device_id: String,
    pub(super) device_name: String,
    pub(super) credential: Credential,
    pub(super) credential_path: PathBuf,
}

impl Identity {
    pub(super) fn is_enrolling(&self) -> bool {
        matches!(self.credential, Credential::Enroll { .. })
    }
}

/// The gateway closes a host that has not said hello within ten seconds, so
/// the host must give up on a stalled send before that happens.
const HELLO: Duration = Duration::from_secs(8);
const READY: Duration = Duration::from_secs(10);

pub(super) async fn authenticate(
    socket: &mut Socket,
    identity: &mut Identity,
) -> Result<(), Failure> {
    let hello = HostMessage::Hello {
        protocol: PROTOCOL_VERSION,
        device_id: identity.device_id.clone(),
        device_name: identity.device_name.clone(),
        credential: match &identity.credential {
            Credential::Enroll { code } => Credential::Enroll { code: code.clone() },
            Credential::Device { token } => Credential::Device {
                token: token.clone(),
            },
        },
    };
    let text = serde_json::to_string(&hello)
        .context("Could not encode the host hello")
        .map_err(Failure::fatal)?;
    tokio::time::timeout(HELLO, socket.send(Message::Text(text.into())))
        .await
        .map_err(|_| Failure::transient(anyhow!("gateway did not accept the hello in time")))?
        .map_err(Failure::transient)?;

    let ready = tokio::time::timeout(READY, next_message(socket))
        .await
        .map_err(|_| Failure::transient(anyhow!("gateway handshake timed out")))??;
    match ready {
        GatewayMessage::Ready {
            protocol,
            device_id,
            device_token,
        } => {
            if protocol != PROTOCOL_VERSION || device_id != identity.device_id {
                return Err(Failure::fatal(anyhow!(
                    "Gateway returned an incompatible host identity"
                )));
            }
            if let Some(token) = device_token {
                rotate(identity, token).map_err(Failure::fatal)?;
            }
            Ok(())
        }
        // A pairing code is single-use and short-lived; retrying it cannot help.
        GatewayMessage::Error { message } if identity.is_enrolling() => Err(Failure::fatal(
            anyhow!("Gateway rejected this computer: {message}"),
        )),
        GatewayMessage::Error { message } => Err(Failure::rejected(anyhow!(
            "Gateway rejected this computer: {message}"
        ))),
        GatewayMessage::Request { .. } => Err(Failure::fatal(anyhow!(
            "Gateway sent a request before completing authentication"
        ))),
    }
}

/// Persists the device token before using it, so a crash between the two can
/// never leave this computer holding a credential it did not save.
fn rotate(identity: &mut Identity, token: String) -> anyhow::Result<()> {
    ensure!(
        is_hex_secret(&token),
        "Gateway returned an invalid device credential"
    );
    save_credential(
        &identity.credential_path,
        &SavedCredential {
            version: 1,
            gateway: identity.gateway.clone(),
            device_id: identity.device_id.clone(),
            device_name: identity.device_name.clone(),
            token: token.clone(),
        },
    )?;
    identity.credential = Credential::Device { token };
    Ok(())
}

/// The next protocol message, answering keepalive traffic on the way.
async fn next_message(socket: &mut Socket) -> Result<GatewayMessage, Failure> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                if text.len() > MAX_WIRE_MESSAGE {
                    return Err(Failure::fatal(anyhow!(
                        "Gateway message exceeds the wire limit"
                    )));
                }
                return serde_json::from_str(&text)
                    .context("Invalid gateway message")
                    .map_err(Failure::fatal);
            }
            Some(Ok(Message::Ping(value))) => {
                socket
                    .send(Message::Pong(value))
                    .await
                    .map_err(Failure::transient)?;
            }
            Some(Ok(Message::Close(_))) | None => {
                return Err(Failure::transient(anyhow!(
                    "gateway closed the connection during the handshake"
                )));
            }
            Some(Err(error)) => return Err(Failure::transient(error)),
            Some(Ok(_)) => {}
        }
    }
}
