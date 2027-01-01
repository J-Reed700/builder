//! Invitation lifecycle and authenticated device enrollment.
use super::security::{
    check_optional_origin, constant_time_equal, hash, identity, is_hex_secret, peer_ip, problem,
    require_origin, secret,
};
use super::storage::{DeviceRecord, save_device};
use super::{CompletedEnrollment, INVITATION_LIFETIME, Invitation, MAX_INVITATIONS, Shared};
use crate::locked;
use anyhow::{Context, Result, ensure};
use axum::{
    Json,
    extract::State,
    http::{Extensions, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use builder_remote_protocol::Credential;
use serde_json::json;
use std::{sync::Arc, time::Instant};

pub(super) async fn gateway_status(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    extensions: Extensions,
) -> Response {
    let owner = match identity(&headers, peer_ip(&extensions), &shared) {
        Ok(owner) => owner,
        Err(response) => return *response,
    };
    if let Err(response) = check_optional_origin(&headers, &shared) {
        return *response;
    }
    let device = locked(&shared.device).clone();
    if device.as_ref().is_some_and(|device| device.owner != owner) {
        return problem(
            StatusCode::FORBIDDEN,
            "This gateway belongs to another user",
        );
    }
    let connection = locked(&shared.connection).clone();
    let connected = match (&device, &connection) {
        (Some(device), Some(connection)) => {
            device.id == connection.device_id
                && connection.owner == owner
                && constant_time_equal(&device.token_hash, &connection.token_hash)
        }
        _ => false,
    };
    Json(json!({
        "mode": "gateway",
        "connected": connected,
        "paired": device.is_some(),
        "device": device.map(|device| json!({"id":device.id,"name":device.name})),
        "invitation_lifetime_seconds": INVITATION_LIFETIME.as_secs(),
    }))
    .into_response()
}

pub(super) async fn create_invitation(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    extensions: Extensions,
) -> Response {
    let owner = match identity(&headers, peer_ip(&extensions), &shared) {
        Ok(owner) => owner,
        Err(response) => return *response,
    };
    if let Err(response) = check_optional_origin(&headers, &shared) {
        return *response;
    }
    if let Err(response) = require_origin(&headers, &shared) {
        return *response;
    }
    if locked(&shared.device)
        .as_ref()
        .is_some_and(|device| device.owner != owner)
    {
        return problem(
            StatusCode::FORBIDDEN,
            "This gateway belongs to another user",
        );
    }
    let code = secret();
    let now = Instant::now();
    let mut invitations = locked(&shared.invitations);
    invitations.retain(|_, invitation| invitation.expires > now);
    if invitations.len() >= MAX_INVITATIONS {
        return problem(StatusCode::TOO_MANY_REQUESTS, "Too many open invitations");
    }
    invitations.insert(
        hash(&code),
        Invitation {
            owner,
            expires: now + INVITATION_LIFETIME,
            enrollment: None,
        },
    );
    let command = format!(
        "buildog remote connect \"{}\" --code {}",
        shared.origin, code
    );
    Json(json!({
        "command": command,
        "expires_in_seconds": INVITATION_LIFETIME.as_secs(),
    }))
    .into_response()
}

pub(super) struct AuthenticatedHost {
    pub(super) owner: String,
    pub(super) token_hash: String,
    pub(super) new_token: Option<String>,
}

pub(super) async fn authenticate_host(
    shared: &Arc<Shared>,
    device_id: &str,
    device_name: &str,
    credential: Credential,
) -> Result<AuthenticatedHost> {
    match credential {
        Credential::Enroll { code } => {
            ensure!(is_hex_secret(&code), "Pairing code is invalid or expired");
            let code_hash = hash(&code);
            let _enroll_guard = shared.enroll_lock.lock().await;
            let owner = {
                let invitations = locked(&shared.invitations);
                let invitation = invitations
                    .get(&code_hash)
                    .filter(|invitation| invitation.expires > Instant::now())
                    .context("Pairing code is invalid or expired")?;
                let current_device = locked(&shared.device);
                ensure!(
                    current_device
                        .as_ref()
                        .is_none_or(|device| device.owner == invitation.owner),
                    "This gateway belongs to another user"
                );
                if let Some(enrollment) = &invitation.enrollment {
                    ensure!(
                        enrollment.device_id == device_id,
                        "Pairing code was already used by another computer"
                    );
                    let enrollment_hash = hash(&enrollment.token);
                    let current_matches = current_device.as_ref().is_some_and(|device| {
                        device.id == device_id
                            && device.owner == invitation.owner
                            && constant_time_equal(&device.token_hash, &enrollment_hash)
                    });
                    ensure!(current_matches, "Pairing code is invalid or expired");
                    return Ok(AuthenticatedHost {
                        owner: invitation.owner.clone(),
                        token_hash: enrollment_hash,
                        new_token: Some(enrollment.token.clone()),
                    });
                }
                invitation.owner.clone()
            };
            let token = secret();
            let token_hash = hash(&token);
            let device = DeviceRecord {
                version: 1,
                id: device_id.into(),
                name: device_name.into(),
                owner: owner.clone(),
                token_hash: token_hash.clone(),
            };
            let device_path = shared.device_path.clone();
            let device_to_save = device.clone();
            tokio::task::spawn_blocking(move || save_device(&device_path, &device_to_save))
                .await
                .context("Device persistence worker failed")??;
            // Strict acyclic lock order: invitations -> device -> connection -> pending.
            {
                let mut invitations = locked(&shared.invitations);
                let mut current_device = locked(&shared.device);
                *current_device = Some(device);
                // Re-pairing revokes any prior device's completed enrollment and
                // any pre-pairing invitations minted by other owners.
                invitations.retain(|key, invitation| {
                    key == &code_hash
                        || (invitation.enrollment.is_none() && invitation.owner == owner)
                });
                if let Some(invitation) = invitations.get_mut(&code_hash) {
                    invitation.enrollment = Some(CompletedEnrollment {
                        device_id: device_id.into(),
                        token: token.clone(),
                    });
                }
                let mut connection = locked(&shared.connection);
                if connection.as_ref().is_some_and(|current| {
                    current.device_id != device_id
                        || !constant_time_equal(&current.token_hash, &token_hash)
                }) && let Some(old) = connection.take()
                {
                    locked(&shared.pending)
                        .retain(|_, pending| pending.generation != old.generation);
                }
            }
            Ok(AuthenticatedHost {
                owner,
                token_hash,
                new_token: Some(token),
            })
        }
        Credential::Device { token } => {
            ensure!(is_hex_secret(&token), "Device credential was rejected");
            let device = locked(&shared.device)
                .clone()
                .context("Pair this computer from the Buildog dashboard")?;
            ensure!(device.id == device_id, "Device credential was rejected");
            ensure!(
                constant_time_equal(&device.token_hash, &hash(&token)),
                "Device credential was rejected"
            );
            Ok(AuthenticatedHost {
                owner: device.owner,
                token_hash: device.token_hash,
                new_token: None,
            })
        }
    }
}
