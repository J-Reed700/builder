//! Service-manager integration: readiness, a one-line status, and a watchdog
//! that only pets systemd while the connector keeps its own promises.
//!
//! Every phase of the connector (dialing, waiting to retry, an established
//! link) is entered with a deadline by which it will either make progress or
//! fail. The watchdog task pings systemd while the current deadline holds.
//! If a phase overruns, which can only happen through a missing timeout or a
//! blocked runtime, the pings stop and systemd restarts the process. That
//! turns any future hang of the kind that once lasted a week into a restart
//! within `WatchdogSec`.
//!
//! Outside systemd (no `NOTIFY_SOCKET`) all of this is inert.
use crate::remote::locked;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Grace beyond a phase deadline before the watchdog gives up on it, covering
/// timer granularity and the time to classify and log a failure.
const GRACE: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub(super) struct Health {
    notifier: Option<Arc<Notifier>>,
    state: Arc<Mutex<Phase>>,
}

struct Phase {
    deadline: Instant,
    ready_sent: bool,
}

impl Health {
    pub(super) fn from_environment() -> Self {
        Self {
            notifier: Notifier::from_environment().map(Arc::new),
            state: Arc::new(Mutex::new(Phase {
                deadline: Instant::now() + GRACE,
                ready_sent: false,
            })),
        }
    }

    /// Enters a phase that will end, one way or another, within `within`.
    /// The first call also reports readiness: the process is up and managing
    /// its connection, whether or not the gateway is reachable yet.
    pub(super) fn enter(&self, within: Duration, status: &str) {
        let ready = {
            let mut phase = locked(&self.state);
            phase.deadline = Instant::now() + within;
            !std::mem::replace(&mut phase.ready_sent, true)
        };
        if let Some(notifier) = &self.notifier {
            let status = status.replace('\n', " ");
            if ready {
                notifier.send(&format!("READY=1\nSTATUS={status}"));
            } else {
                notifier.send(&format!("STATUS={status}"));
            }
        }
    }

    /// Moves the current deadline forward without changing the status line;
    /// called for every frame on an established link.
    pub(super) fn extend(&self, within: Duration) {
        locked(&self.state).deadline = Instant::now() + within;
    }

    /// Runs until dropped. Inert unless systemd asked for a watchdog.
    pub(super) fn watchdog(&self) -> Option<WatchdogTask> {
        let notifier = self.notifier.clone()?;
        let interval = notifier.watchdog?;
        let state = self.state.clone();
        Some(WatchdogTask(tokio::spawn(async move {
            let mut ticks = tokio::time::interval(interval);
            let mut overran = false;
            loop {
                ticks.tick().await;
                let deadline = locked(&state).deadline;
                if Instant::now() <= deadline + GRACE {
                    overran = false;
                    notifier.send("WATCHDOG=1");
                } else if !overran {
                    overran = true;
                    eprintln!(
                        "Gateway connector missed its own deadline by {}s; letting the service manager restart it.",
                        (Instant::now() - deadline).as_secs()
                    );
                }
            }
        })))
    }
}

/// Aborts the watchdog when the connector stops, so a finished connector can
/// never keep petting systemd.
pub(super) struct WatchdogTask(tokio::task::JoinHandle<()>);

impl Drop for WatchdogTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Notifier {
    socket: String,
    /// Half of `WATCHDOG_USEC`, as sd_watchdog_enabled(3) recommends.
    watchdog: Option<Duration>,
}

impl Notifier {
    fn from_environment() -> Option<Self> {
        let socket = std::env::var("NOTIFY_SOCKET").ok()?;
        if socket.is_empty() {
            return None;
        }
        Some(Self {
            socket,
            watchdog: watchdog_interval(
                std::env::var("WATCHDOG_USEC").ok().as_deref(),
                std::env::var("WATCHDOG_PID").ok().as_deref(),
                std::process::id(),
            ),
        })
    }

    /// Best effort by design: a notification that cannot be delivered must
    /// never take the connector down with it.
    fn send(&self, state: &str) {
        #[cfg(unix)]
        {
            let _ = send_datagram(&self.socket, state);
        }
        #[cfg(not(unix))]
        {
            let _ = (&self.socket, state);
        }
    }
}

fn watchdog_interval(usec: Option<&str>, pid: Option<&str>, own_pid: u32) -> Option<Duration> {
    if let Some(pid) = pid
        && pid.parse::<u32>().ok() != Some(own_pid)
    {
        return None;
    }
    let usec = usec?.parse::<u64>().ok().filter(|usec| *usec > 0)?;
    Some(Duration::from_micros(usec / 2))
}

#[cfg(unix)]
fn send_datagram(socket: &str, state: &str) -> std::io::Result<()> {
    use std::os::unix::net::UnixDatagram;
    let sender = UnixDatagram::unbound()?;
    if let Some(name) = socket.strip_prefix('@') {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            #[cfg(target_os = "android")]
            use std::os::android::net::SocketAddrExt;
            #[cfg(target_os = "linux")]
            use std::os::linux::net::SocketAddrExt;
            let address = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
            sender.send_to_addr(state.as_bytes(), &address)?;
            return Ok(());
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let _ = name;
            return Err(std::io::ErrorKind::Unsupported.into());
        }
    }
    sender.send_to(state.as_bytes(), socket)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_interval_is_half_the_timeout_and_only_for_this_process() {
        assert_eq!(
            watchdog_interval(Some("90000000"), None, 7),
            Some(Duration::from_secs(45))
        );
        assert_eq!(
            watchdog_interval(Some("90000000"), Some("7"), 7),
            Some(Duration::from_secs(45))
        );
        assert_eq!(watchdog_interval(Some("90000000"), Some("8"), 7), None);
        assert_eq!(watchdog_interval(Some("0"), None, 7), None);
        assert_eq!(watchdog_interval(None, None, 7), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn notifications_reach_the_socket_and_stop_when_a_phase_overruns() {
        use std::os::unix::net::UnixDatagram;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("notify");
        let receiver = UnixDatagram::bind(&path).unwrap();
        receiver.set_nonblocking(true).unwrap();
        let health = Health {
            notifier: Some(Arc::new(Notifier {
                socket: path.to_string_lossy().into_owned(),
                watchdog: Some(Duration::from_millis(20)),
            })),
            state: Arc::new(Mutex::new(Phase {
                deadline: Instant::now(),
                ready_sent: false,
            })),
        };
        let drain = || {
            let mut messages = Vec::new();
            let mut buffer = [0u8; 512];
            while let Ok(size) = receiver.recv(&mut buffer) {
                messages.push(String::from_utf8_lossy(&buffer[..size]).into_owned());
            }
            messages
        };

        health.enter(Duration::from_secs(60), "Connecting");
        health.enter(Duration::from_secs(60), "Connected");
        let messages = drain();
        assert_eq!(messages, ["READY=1\nSTATUS=Connecting", "STATUS=Connected"]);

        let watchdog = health.watchdog().unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(drain().iter().any(|message| message == "WATCHDOG=1"));

        health.state.lock().unwrap().deadline = Instant::now() - GRACE - Duration::from_secs(1);
        tokio::time::sleep(Duration::from_millis(60)).await;
        drain();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(drain().is_empty(), "an overrun phase must stop the pings");

        drop(watchdog);
    }
}
