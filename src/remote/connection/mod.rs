//! Outbound connector from the workspace-owning Builder process to a gateway.
//!
//! The connector is a supervisor over three single-purpose stages, each under
//! its own deadline:
//!
//! ```text
//!   dial ──▶ handshake ──▶ link ──▶ (ends with a Failure)
//!    │           │           │
//!    └───────────┴───────────┴──▶ supervisor: classify → back off → retry
//!                                              └─▶ or stop when only a person can fix it
//! ```
//!
//! - [`dial`] opens the socket; it never waits without a deadline.
//! - [`handshake`] authenticates and rotates the saved credential.
//! - [`link`] relays requests concurrently and detects a silent peer.
//! - [`failure`] says what each failure means; only the supervisor acts on it.
//! - [`backoff`] decides how long to wait; [`health`] tells systemd.

mod backoff;
mod credentials;
mod dial;
mod dispatch;
mod failure;
mod handshake;
mod health;
mod link;

use crate::remote::RemoteControl;
use anyhow::{Context, Result, anyhow, ensure};
use backoff::Backoff;
use builder_remote_protocol::Credential;
use credentials::{credential_path, is_hex_secret, load_credential};
use dispatch::Authority;
use failure::{Disposition, Failure};
use handshake::Identity;
use health::Health;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use url::Url;
use uuid::Uuid;

pub struct ConnectOptions {
    pub gateway: String,
    pub code: Option<String>,
    pub home: PathBuf,
    pub pair_only: bool,
}

/// The connector stopped because retrying cannot change the outcome: the
/// gateway refused this computer (an invalid pairing code, a revoked
/// credential), the two sides are incompatible, or a local fault such as an
/// unsavable credential. The process should exit with [`EXIT_REJECTED`] so a
/// service manager stops restarting it until someone re-pairs.
#[derive(Debug)]
pub struct Rejected(anyhow::Error);

impl std::fmt::Display for Rejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{:#}", self.0)
    }
}

impl std::error::Error for Rejected {}

/// `EX_CONFIG` from sysexits(3). The systemd unit lists it in
/// `RestartPreventExitStatus=`, so a rejected host stays stopped and visible
/// in `systemctl --user status` instead of restarting forever.
pub const EXIT_REJECTED: i32 = 78;

/// A link that stayed up this long has proven the path works; the next drop
/// retries on the shortest delay instead of inheriting earlier growth.
const STABLE_CONNECTION: Duration = Duration::from_secs(30);

/// One refusal right after a gateway restart can be a race; this many in a
/// row, with no successful authentication between them, is a revoked device.
const REJECTIONS_BEFORE_GIVING_UP: u32 = 3;

pub async fn serve(control: &RemoteControl, options: ConnectOptions) -> Result<()> {
    let (gateway, websocket) = gateway_urls(&options.gateway)?;
    let mut identity = identity(&options, &gateway)?;
    let router = control.router();
    let authority = Authority {
        token: control.token().to_owned(),
        origin: gateway.clone(),
    };
    let health = Health::from_environment();
    let _watchdog = health.watchdog();
    let mut backoff = Backoff::default();
    let mut rejections = 0u32;

    loop {
        health.enter(
            dial::DIAL.connect + dial::DIAL.upgrade + Duration::from_secs(20),
            &format!("Connecting to {gateway}"),
        );
        let attempt = async {
            let mut socket = dial::dial(&websocket, dial::DIAL).await?;
            handshake::authenticate(&mut socket, &mut identity).await?;
            Ok::<_, Failure>(socket)
        }
        .await;
        let (failure, connected_for) = match attempt {
            Ok(_) if options.pair_only => {
                eprintln!("Paired {} with {gateway}.", identity.device_name);
                return Ok(());
            }
            Ok(socket) => {
                rejections = 0;
                eprintln!(
                    "Connected to {gateway} as {}. Keep this process running.",
                    identity.device_name
                );
                health.enter(
                    link::LINK.silence,
                    &format!("Connected to {gateway} as {}", identity.device_name),
                );
                let connected = Instant::now();
                let failure = link::run(
                    socket,
                    router.clone(),
                    authority.clone(),
                    link::LINK,
                    &health,
                )
                .await;
                (failure, Some(connected.elapsed()))
            }
            Err(failure) => (failure, None),
        };

        if connected_for.is_some_and(|elapsed| elapsed >= STABLE_CONNECTION) {
            backoff.reset();
        }
        if failure.disposition == Disposition::Rejected {
            rejections += 1;
        }
        if failure.disposition == Disposition::Fatal
            || rejections >= REJECTIONS_BEFORE_GIVING_UP
            || (options.pair_only && failure.disposition != Disposition::Transient)
        {
            health.enter(
                Duration::from_secs(60),
                &stop_status(&failure, options.pair_only, rejections),
            );
            return Err(Rejected(failure.error).into());
        }

        let delay = backoff.after(&failure, backoff::random());
        let summary = match failure.disposition {
            Disposition::Misconfigured => "Gateway is misconfigured",
            Disposition::Rejected => "Gateway refused this computer",
            Disposition::Transient | Disposition::Fatal => "Gateway unavailable",
        };
        let seconds = delay.as_secs_f32().ceil() as u64;
        eprintln!("{summary}: {:#}. Retrying in {seconds}s.", failure.error);
        health.enter(
            delay + Duration::from_secs(5),
            &format!("{summary}; retrying in {seconds}s: {:#}", failure.error),
        );
        tokio::time::sleep(delay).await;
    }
}

/// What the service manager's status line says when the connector stops for
/// good: only a revoked device calls for re-pairing, so every other cause
/// names itself.
fn stop_status(failure: &Failure, pair_only: bool, rejections: u32) -> String {
    let error = &failure.error;
    if failure.disposition == Disposition::Rejected && rejections >= REJECTIONS_BEFORE_GIVING_UP {
        format!("Rejected by the gateway; re-pair this computer: {error:#}")
    } else if pair_only {
        format!("Pairing did not complete: {error:#}")
    } else {
        format!("Stopped, retrying cannot help: {error:#}")
    }
}

fn identity(options: &ConnectOptions, gateway: &str) -> Result<Identity> {
    let credential_path = credential_path(&options.home, gateway);
    let saved = load_credential(&credential_path)?;
    ensure!(
        saved.as_ref().is_none_or(|saved| saved.gateway == gateway),
        "Saved gateway credential belongs to another origin"
    );
    let credential = match (&options.code, saved.as_ref()) {
        (Some(code), _) => {
            ensure!(
                is_hex_secret(code),
                "Pairing code must be the complete code shown by the gateway"
            );
            Credential::Enroll { code: code.clone() }
        }
        (None, Some(saved)) => Credential::Device {
            token: saved.token.clone(),
        },
        (None, None) => anyhow::bail!(
            "This computer is not paired with {gateway}. Open the gateway dashboard and run its connect command."
        ),
    };
    Ok(Identity {
        gateway: gateway.to_owned(),
        device_id: saved
            .as_ref()
            .map(|saved| saved.device_id.clone())
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        device_name: saved
            .as_ref()
            .map(|saved| saved.device_name.clone())
            .unwrap_or_else(device_name),
        credential,
        credential_path,
    })
}

fn gateway_urls(value: &str) -> Result<(String, String)> {
    let parsed = Url::parse(value).context("Gateway must be a complete http:// or https:// URL")?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "Gateway URL must use HTTP or HTTPS"
    );
    ensure!(
        parsed.host_str().is_some(),
        "Gateway URL must include a host"
    );
    ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "Gateway URL cannot contain credentials"
    );
    ensure!(
        parsed.path() == "/" && parsed.query().is_none() && parsed.fragment().is_none(),
        "Gateway URL must be an exact origin without a path, query, or fragment"
    );
    let gateway = parsed.origin().ascii_serialization();
    let mut websocket = parsed;
    websocket
        .set_scheme(if websocket.scheme() == "https" {
            "wss"
        } else {
            "ws"
        })
        .map_err(|_| anyhow!("Could not build the gateway WebSocket URL"))?;
    websocket.set_path("/api/gateway/connect");
    Ok((gateway, websocket.into()))
}

fn device_name() -> String {
    ["COMPUTERNAME", "HOSTNAME"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.trim().is_empty() && value.len() <= 128)
        .unwrap_or_else(|| "Builder computer".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stop_status_names_the_actual_cause() {
        let failure = |disposition, text: &str| Failure {
            disposition,
            error: anyhow!("{text}"),
            retry_after: None,
        };
        let revoked = failure(Disposition::Rejected, "Device credential was rejected");
        assert!(stop_status(&revoked, false, 3).contains("re-pair this computer"));
        let saving = failure(Disposition::Fatal, "Could not save the device credential");
        let status = stop_status(&saving, false, 0);
        assert!(!status.contains("re-pair"), "{status}");
        assert!(status.contains("Could not save the device credential"));
        let pairing = failure(Disposition::Misconfigured, "proxy login page");
        assert!(stop_status(&pairing, true, 0).starts_with("Pairing did not complete"));
    }

    #[test]
    fn gateway_url_is_restricted_to_an_origin() {
        let (origin, socket) = gateway_urls("https://builder.example.com").unwrap();
        assert_eq!(origin, "https://builder.example.com");
        assert_eq!(socket, "wss://builder.example.com/api/gateway/connect");
        assert!(gateway_urls("https://builder.example.com/path").is_err());
        assert!(gateway_urls("file:///tmp/socket").is_err());
    }

    #[test]
    fn gateway_url_rejects_credentials_queries_fragments_and_missing_hosts() {
        let (origin, socket) = gateway_urls("http://localhost:8080").unwrap();
        assert_eq!(origin, "http://localhost:8080");
        assert_eq!(socket, "ws://localhost:8080/api/gateway/connect");
        assert_eq!(
            gateway_urls("https://builder.example.com/").unwrap().0,
            "https://builder.example.com",
            "a bare trailing slash is the same origin"
        );
        for bad in [
            "https://user:pw@builder.example.com",
            "https://builder.example.com/?x=1",
            "https://builder.example.com/#frag",
            "ws://builder.example.com",
            "https://",
            "builder.example.com",
            "",
        ] {
            assert!(gateway_urls(bad).is_err(), "{bad:?} must be rejected");
        }
    }
}
