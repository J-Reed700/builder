//! Cross-process lifecycle manager for Builder's shared local `llama-server`
//! daemon: on-demand startup, lock-free reuse, replacing a server no session
//! uses, health readiness polling, and RAII cleanup on aborted startup.

use super::lease::{self, Lease};
use super::process::{is_our_server, kill_now, process_alive, stop_process};
use super::spec::{LaunchSpec, hex_encode};
use super::state::{
    DaemonState, acquire_lock, load_state, log_path, open_fresh_log, read_log_tail, remove_state,
    save_state,
};
use anyhow::{Context, Result, bail, ensure};
use builder_config::MAX_STARTUP_TIMEOUT_SECS;
use rand::{Rng, RngCore};
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// As long as another Builder may take to start its server, and a little more.
const LOCK_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(MAX_STARTUP_TIMEOUT_SECS + 30);
/// How long `stop` waits its turn before it stops a server that another
/// Builder is still starting.
const STOP_LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(120);
/// How long a running server may leave its health check unanswered before it
/// counts as hung. One that has only just started may not be listening yet.
const UNANSWERED_GRACE: Duration = Duration::from_secs(8);
const STOP_GRACE_PERIOD: Duration = Duration::from_secs(5);
const STARTUP_ERROR_LOG_LINES: usize = 25;
/// Where Builder picks the server's port when the profile names none: below the
/// ports a system hands out by itself (from 32768 on Linux, 49152 elsewhere),
/// so no other program is given it before the server listens.
const PICKED_PORTS: std::ops::Range<u16> = 20_000..32_768;

static DEFAULT_RUNTIME_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Make `dir`, the home this process was started with (`--home`), the one its
/// managed server is recorded in. Every endpoint opened without a directory of
/// its own uses it, so a whole process shares one server. The first call wins.
pub fn set_default_home(dir: PathBuf) {
    let _ = DEFAULT_RUNTIME_DIR.set(dir);
}

/// Live connection handle to the shared local `llama-server` daemon. While it,
/// or a clone of it, exists, no other Builder replaces the server.
#[derive(Clone)]
pub struct RunningServer {
    pub endpoint: String,
    pub api_token: String,
    pub pid: u32,
    pub port: u16,
    pub model_alias: String,
    pub model_path: PathBuf,
    pub binary_path: PathBuf,
    /// `true` when an already-running daemon matching the exact launch spec was reused.
    pub reused: bool,
    /// The model of the server that was stopped to make room for this one.
    pub replaced: Option<String>,
    pub(crate) lease: Lease,
}

impl fmt::Debug for RunningServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunningServer")
            .field("endpoint", &self.endpoint)
            .field("api_token", &"<redacted>")
            .field("pid", &self.pid)
            .field("port", &self.port)
            .field("model_alias", &self.model_alias)
            .field("model_path", &self.model_path)
            .field("binary_path", &self.binary_path)
            .field("reused", &self.reused)
            .field("replaced", &self.replaced)
            .finish_non_exhaustive()
    }
}

impl RunningServer {
    fn reused(state: DaemonState, lease: Lease) -> Self {
        Self {
            endpoint: state.endpoint,
            api_token: state.api_token,
            pid: state.pid,
            port: state.port,
            model_alias: state.model_alias,
            model_path: state.model_path,
            binary_path: state.binary_path,
            reused: true,
            replaced: None,
            lease,
        }
    }
}

/// Snapshot returned by [`LocalServerManager::status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonStatus {
    Stopped,
    /// The recorded server is gone: it crashed, or the machine restarted.
    Stale {
        pid: u32,
        model_alias: String,
        model_path: PathBuf,
    },
    /// Loading its model.
    Starting {
        pid: u32,
        model_alias: String,
        model_path: PathBuf,
    },
    /// Running, but its health check goes unanswered.
    Unresponsive {
        pid: u32,
        model_alias: String,
        model_path: PathBuf,
    },
    Running {
        pid: u32,
        port: u16,
        endpoint: String,
        model_alias: String,
        model_path: PathBuf,
        binary_path: PathBuf,
        started_at_unix: u64,
        context_tokens: Option<usize>,
        total_slots: Option<usize>,
        /// A Builder session is using it.
        in_use: bool,
    },
}

/// Outcome returned by [`LocalServerManager::stop`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopOutcome {
    Stopped {
        pid: u32,
        /// A Builder session was using it.
        in_use: bool,
    },
    CleanedStale {
        pid: u32,
    },
    NotRunning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Health {
    Ready,
    Loading,
    Unreachable,
    /// Something answers, but not a server that checks our token.
    Foreign,
}

/// Ends a freshly started `llama-server`, and forgets it, when readiness fails
/// or the caller stops waiting for it.
struct SpawnGuard<'a> {
    child: Option<tokio::process::Child>,
    pid: u32,
    runtime_dir: &'a Path,
}

impl SpawnGuard<'_> {
    /// How the server ended, if it has.
    fn exited(&mut self) -> Result<Option<std::process::ExitStatus>> {
        match &mut self.child {
            Some(child) => Ok(child.try_wait()?),
            None => Ok(None),
        }
    }

    /// Leave the server running.
    fn release(mut self) {
        self.child = None;
    }
}

impl Drop for SpawnGuard<'_> {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let pid = self.pid;
        remove_state(self.runtime_dir, pid);
        if matches!(child.try_wait(), Ok(None)) {
            kill_now(pid);
            let _ = child.start_kill();
            // Reap asynchronously off the Tokio worker thread so dropping a
            // cancelled startup future never blocks the executor for 2 seconds.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                });
            } else {
                std::thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                });
            }
        }
    }
}

/// Coordinates a single shared local `llama-server` daemon per Builder home directory.
#[derive(Debug, Clone)]
pub struct LocalServerManager {
    runtime_dir: PathBuf,
}

impl LocalServerManager {
    /// Manage daemon state and locks under `runtime_dir`.
    #[must_use]
    pub fn new(runtime_dir: PathBuf) -> Self {
        Self { runtime_dir }
    }

    /// The runtime directory of this process: the one [`set_default_home`]
    /// named, else `BUILDER_HOME`, else Builder's platform data home.
    pub fn for_default_home() -> Result<Self> {
        if let Some(dir) = DEFAULT_RUNTIME_DIR.get() {
            return Ok(Self::new(dir.clone()));
        }
        let override_home = std::env::var_os("BUILDER_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let home = builder_config::home(override_home)?;
        Ok(Self::new(home))
    }

    #[must_use]
    pub fn runtime_dir(&self) -> &Path {
        &self.runtime_dir
    }

    #[must_use]
    pub fn log_path(&self) -> PathBuf {
        log_path(&self.runtime_dir)
    }

    /// Return the last `max_lines` from the daemon's log file.
    #[must_use]
    pub fn tail_logs(&self, max_lines: usize) -> String {
        read_log_tail(&self.runtime_dir, max_lines)
    }

    /// Use the server running for `spec`, if there is one and it is ready.
    /// Never starts or stops anything, and waits for nobody.
    pub async fn attach(&self, spec: &LaunchSpec) -> Option<RunningServer> {
        let state = load_state(&self.runtime_dir)?;
        if state.spec_hash != spec.spec_hash || !process_alive(state.pid) {
            return None;
        }
        let client = probe_client().ok()?;
        if probe_health(&client, &state.endpoint, &state.api_token).await != Health::Ready {
            return None;
        }
        let lease = lease::hold(&self.runtime_dir, state.pid).await.ok()??;
        // Whoever replaces a server forgets it before letting go of its lease,
        // so one still recorded now cannot be replaced while we hold ours.
        if load_state(&self.runtime_dir).is_none_or(|current| current.pid != state.pid) {
            lease::remove(&self.runtime_dir, state.pid);
            return None;
        }
        Some(RunningServer::reused(state, lease))
    }

    /// Ensure a shared `llama-server` matching `spec` is running and healthy.
    /// Reuses an existing matching daemon immediately; otherwise serializes
    /// startup across processes, stops an outdated daemon that no session uses,
    /// spawns the new one with an ephemeral bearer token in `LLAMA_API_KEY`,
    /// and waits for `/health`. Dropping the future ends what it started.
    ///
    /// # Errors
    /// A Builder session is using a server with another model or other
    /// settings (it is left alone), or the new one does not become ready.
    pub async fn ensure_running(&self, spec: &LaunchSpec) -> Result<RunningServer> {
        if let Some(existing) = self.attach(spec).await {
            return Ok(existing);
        }
        let _lock = acquire_lock(&self.runtime_dir, LOCK_ACQUIRE_TIMEOUT).await?;
        // Another Builder process may have finished starting the exact same
        // spec while we waited, or left its own server loading and ended.
        if let Some(existing) = self.adopt(spec).await {
            return Ok(existing);
        }
        // Before anything is stopped, unless it is our own server that has it.
        if let Some(port) = spec.port
            && load_state(&self.runtime_dir).is_none_or(|state| state.port != port)
        {
            ensure_port_free(port).await?;
        }
        let replaced = self.make_room(spec).await?;
        self.launch(spec, replaced).await
    }

    /// Wait for the recorded server when it matches `spec` and is still coming
    /// up. `None` when there is no such server, or it has stopped answering.
    async fn adopt(&self, spec: &LaunchSpec) -> Option<RunningServer> {
        let state = load_state(&self.runtime_dir)?;
        if state.spec_hash != spec.spec_hash || !is_running_state(&state).await {
            return None;
        }
        let client = probe_client().ok()?;
        let deadline = Instant::now() + spec.startup_timeout;
        let mut answered = Instant::now();
        while process_alive(state.pid) && Instant::now() < deadline {
            match probe_health(&client, &state.endpoint, &state.api_token).await {
                Health::Ready => return self.attach(spec).await,
                Health::Loading => answered = Instant::now(),
                Health::Foreign => return None,
                Health::Unreachable if answered.elapsed() >= UNANSWERED_GRACE => return None,
                Health::Unreachable => {}
            }
            tokio::time::sleep(HEALTH_POLL_INTERVAL).await;
        }
        None
    }

    /// Stop the recorded server before the new one claims its memory, unless a
    /// session is using it. Returns the model it was running.
    async fn make_room(&self, spec: &LaunchSpec) -> Result<Option<String>> {
        let Some(state) = load_state(&self.runtime_dir) else {
            return Ok(None);
        };
        if !is_running_state(&state).await {
            remove_state(&self.runtime_dir, state.pid);
            return Ok(None);
        }
        let Some(_claimed) = lease::claim(&self.runtime_dir, state.pid).await? else {
            let has_it = if state.spec_hash == spec.spec_hash {
                format!("'{}' has stopped answering", state.model_alias)
            } else if state.model_path == spec.model_path {
                format!("it runs '{}' with other settings", state.model_alias)
            } else {
                format!(
                    "it runs '{}' ({})",
                    state.model_alias,
                    state.model_path.display()
                )
            };
            bail!(
                "The local llama-server is in use by a Buildog session that is still open, maybe this one: {has_it}. Only one local model runs at a time, so '{}' was not started. Close that session, or run `buildog local stop` to stop the server anyway, then try again",
                spec.model_alias
            );
        };
        stop_server(&state).await?;
        remove_state(&self.runtime_dir, state.pid);
        Ok(Some(state.model_alias))
    }

    async fn launch(&self, spec: &LaunchSpec, replaced: Option<String>) -> Result<RunningServer> {
        let port = match spec.port {
            Some(fixed) => {
                ensure_port_free(fixed).await?;
                fixed
            }
            None => pick_port().await?,
        };
        let api_token = generate_api_token();
        let endpoint = format!("http://127.0.0.1:{port}/v1");
        let client = probe_client()?;

        let log_stdout = open_fresh_log(&self.runtime_dir)?;
        let log_stderr = log_stdout
            .try_clone()
            .context("Could not duplicate local server log handle")?;

        let mut command = tokio::process::Command::new(&spec.binary);
        command
            .args(spec.build_args(port))
            .env("LLAMA_API_KEY", &api_token)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_stdout))
            .stderr(Stdio::from(log_stderr));
        detach_process_group(&mut command);

        let child = command.spawn().with_context(|| {
            format!(
                "Failed to launch local llama-server at {}",
                spec.binary.display()
            )
        })?;
        let pid = child
            .id()
            .context("Launched llama-server exited before reporting a PID")?;
        let mut guard = SpawnGuard {
            child: Some(child),
            pid,
            runtime_dir: &self.runtime_dir,
        };
        // Recorded before it is ready: if this Builder is killed while the
        // model loads, the next one still finds the server.
        let state = DaemonState {
            pid,
            port,
            endpoint,
            api_token,
            spec_hash: spec.spec_hash.clone(),
            model_alias: spec.model_alias.clone(),
            model_path: spec.model_path.clone(),
            binary_path: spec.binary.clone(),
            started_at_unix: unix_now(),
        };
        save_state(&self.runtime_dir, &state)?;
        let lease = lease::hold(&self.runtime_dir, pid)
            .await?
            .context("Another Buildog process took the local server while it was starting")?;

        let deadline = Instant::now() + spec.startup_timeout;
        loop {
            let health = probe_health(&client, &state.endpoint, &state.api_token).await;
            // Asked after the probe: with a fixed port, the answer may be
            // another program's while our server is ending for want of it.
            if let Some(exit) = guard.exited()? {
                bail!(
                    "Local llama-server exited during startup ({exit}) for model '{}'{}",
                    spec.model_alias,
                    self.startup_log()
                );
            }
            ensure!(
                health != Health::Foreign,
                "Port {port} answers, but not as the llama-server Buildog started for '{}'; another program may be using it{}",
                spec.model_alias,
                self.startup_log()
            );
            if health == Health::Ready {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "Local llama-server did not become ready within {}s for model '{}'. A large model may need more: raise local_server.startup_timeout_secs{}",
                spec.startup_timeout.as_secs(),
                spec.model_alias,
                self.startup_log()
            );
            tokio::time::sleep(HEALTH_POLL_INTERVAL).await;
        }
        guard.release();
        Ok(RunningServer {
            reused: false,
            replaced,
            ..RunningServer::reused(state, lease)
        })
    }

    /// The end of the server's log, to follow an error about starting it.
    fn startup_log(&self) -> String {
        match read_log_tail(&self.runtime_dir, STARTUP_ERROR_LOG_LINES) {
            tail if tail.is_empty() => String::new(),
            tail => format!("\n--- llama-server log ---\n{tail}"),
        }
    }

    /// Inspect the current state of the managed local daemon without starting it.
    pub async fn status(&self) -> Result<DaemonStatus> {
        let Some(state) = load_state(&self.runtime_dir) else {
            return Ok(DaemonStatus::Stopped);
        };
        let (pid, model_alias, model_path) = (state.pid, state.model_alias, state.model_path);
        if !is_running(pid, state.port, &state.binary_path).await {
            return Ok(DaemonStatus::Stale {
                pid,
                model_alias,
                model_path,
            });
        }
        let client = probe_client()?;
        let started = Duration::from_secs(unix_now().saturating_sub(state.started_at_unix));
        match probe_health(&client, &state.endpoint, &state.api_token).await {
            Health::Ready => {}
            Health::Loading => {
                return Ok(DaemonStatus::Starting {
                    pid,
                    model_alias,
                    model_path,
                });
            }
            Health::Unreachable if started <= UNANSWERED_GRACE => {
                return Ok(DaemonStatus::Starting {
                    pid,
                    model_alias,
                    model_path,
                });
            }
            Health::Unreachable | Health::Foreign => {
                return Ok(DaemonStatus::Unresponsive {
                    pid,
                    model_alias,
                    model_path,
                });
            }
        }
        let (context_tokens, total_slots) =
            probe_props(&client, &state.endpoint, &state.api_token).await;
        Ok(DaemonStatus::Running {
            pid,
            port: state.port,
            endpoint: state.endpoint,
            model_alias,
            model_path,
            binary_path: state.binary_path,
            started_at_unix: state.started_at_unix,
            context_tokens,
            total_slots,
            in_use: lease::in_use(&self.runtime_dir, pid),
        })
    }

    /// Stop the managed local daemon, whether or not a session uses it or it
    /// still answers, and forget it.
    ///
    /// # Errors
    /// The server is still running after it was killed; it stays recorded.
    pub async fn stop(&self) -> Result<StopOutcome> {
        // Held by a Builder that is starting a server, maybe for minutes. That
        // server is recorded, and its starter notices that it ended.
        let lock = acquire_lock(&self.runtime_dir, STOP_LOCK_TIMEOUT).await;
        let Some(state) = load_state(&self.runtime_dir) else {
            return lock.map(|_| StopOutcome::NotRunning);
        };
        let pid = state.pid;
        if !is_running_state(&state).await {
            remove_state(&self.runtime_dir, pid);
            return Ok(StopOutcome::CleanedStale { pid });
        }
        let in_use = lease::in_use(&self.runtime_dir, pid);
        stop_server(&state).await?;
        remove_state(&self.runtime_dir, pid);
        Ok(StopOutcome::Stopped { pid, in_use })
    }
}

async fn is_running_state(state: &DaemonState) -> bool {
    is_running(state.pid, state.port, &state.binary_path).await
}

/// Whether `pid` is still the server Builder recorded. A pid that now belongs
/// to another program is not, and is never signalled. Where the system cannot
/// tell, whoever answers on the server's port does.
async fn is_running(pid: u32, port: u16, binary: &Path) -> bool {
    let binary = binary.to_path_buf();
    let probe = tokio::task::spawn_blocking(move || {
        if !process_alive(pid) {
            return Some(false);
        }
        is_our_server(pid, port, &binary)
    })
    .await
    .ok()
    .flatten();
    match probe {
        Some(matched) => matched,
        None => port_answers(port).await,
    }
}

async fn stop_server(state: &DaemonState) -> Result<()> {
    let pid = state.pid;
    let stopped = tokio::task::spawn_blocking(move || stop_process(pid, STOP_GRACE_PERIOD))
        .await
        .context("Local server stop task panicked")?;
    ensure!(
        stopped,
        "The local llama-server (pid {pid}) is still running after it was told to stop. End that process yourself, then try again"
    );
    Ok(())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// Whether a program answers on `port`. Binding does not show it everywhere: a
/// program listening on every address leaves the loopback address free to bind
/// on macOS.
async fn port_answers(port: u16) -> bool {
    tokio::time::timeout(
        Duration::from_millis(500),
        tokio::net::TcpStream::connect(loopback(port)),
    )
    .await
    .is_ok_and(|res| res.is_ok())
}

/// Refuse a configured port that another program has.
async fn ensure_port_free(port: u16) -> Result<()> {
    let taken = port_answers(port).await
        || tokio::net::TcpListener::bind(loopback(port))
            .await
            .is_err_and(|error| error.kind() == std::io::ErrorKind::AddrInUse);
    ensure!(
        !taken,
        "Port {port} is already in use by another program, so the local llama-server cannot use it. Free that port, or remove local_server.port so Buildog picks a free one"
    );
    Ok(())
}

async fn pick_port() -> Result<u16> {
    let candidates: Vec<u16> = {
        let mut rng = rand::rng();
        (0..100).map(|_| rng.random_range(PICKED_PORTS)).collect()
    };
    for port in candidates {
        // Some systems keep blocks of ports back, which only binding shows.
        if let Ok(listener) = tokio::net::TcpListener::bind(loopback(port)).await {
            drop(listener);
            if !port_answers(port).await {
                return Ok(port);
            }
        }
    }
    bail!(
        "Could not find a free port for the local llama-server between {} and {}. Set local_server.port to one that is free",
        PICKED_PORTS.start,
        PICKED_PORTS.end - 1
    )
}

fn generate_api_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    hex_encode(&bytes)
}

#[cfg(unix)]
fn detach_process_group(command: &mut tokio::process::Command) {
    // 100% safe std method: places llama-server in its own process group so
    // Ctrl+C in one Builder terminal does not kill the shared daemon.
    command.process_group(0);
}

#[cfg(windows)]
fn detach_process_group(command: &mut tokio::process::Command) {
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    command.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
}

fn probe_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(HEALTH_PROBE_TIMEOUT)
        .timeout(HEALTH_PROBE_TIMEOUT)
        .no_proxy()
        .build()
        .context("Could not build local health probe HTTP client")
}

fn root_from_endpoint(endpoint: &str) -> &str {
    endpoint
        .trim_end_matches('/')
        .strip_suffix("/v1")
        .unwrap_or_else(|| endpoint.trim_end_matches('/'))
}

async fn probe_health(client: &reqwest::Client, endpoint: &str, api_token: &str) -> Health {
    let url = format!("{}/health", root_from_endpoint(endpoint));
    let Ok(response) = client.get(&url).bearer_auth(api_token).send().await else {
        return Health::Unreachable;
    };
    match response.status().as_u16() {
        200 => token_check(client, endpoint, api_token).await,
        503 => Health::Loading,
        _ => Health::Foreign,
    }
}

/// Whether a server that says it is healthy is ours: it lets our token in and
/// nobody without one. `/health` is open to everyone, so any `llama-server`
/// answers it; `/props` is not.
async fn token_check(client: &reqwest::Client, endpoint: &str, api_token: &str) -> Health {
    let url = format!("{}/props", root_from_endpoint(endpoint));
    let (Ok(ours), Ok(anyone)) = tokio::join!(
        client.get(&url).bearer_auth(api_token).send(),
        client.get(&url).send()
    ) else {
        return Health::Unreachable;
    };
    let refused = |status: reqwest::StatusCode| matches!(status.as_u16(), 401 | 403);
    if !refused(ours.status()) && refused(anyone.status()) {
        Health::Ready
    } else {
        Health::Foreign
    }
}

async fn probe_props(
    client: &reqwest::Client,
    endpoint: &str,
    api_token: &str,
) -> (Option<usize>, Option<usize>) {
    let url = format!("{}/props", root_from_endpoint(endpoint));
    let Ok(response) = client.get(&url).bearer_auth(api_token).send().await else {
        return (None, None);
    };
    if !response.status().is_success() {
        return (None, None);
    }
    let Ok(bytes) = crate::Endpoint::read_bounded_bytes(
        response,
        crate::endpoint::probes::PROBE_BODY_LIMIT,
        "local server /props response",
    )
    .await
    else {
        return (None, None);
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return (None, None);
    };
    match crate::endpoint::probes::parse_props_json(&value) {
        Some(props) => (props.context, props.slots),
        None => (None, None),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::process::has_ended;
    use super::*;
    use builder_config::{LocalServerConfig, Profile};
    use std::os::unix::fs::PermissionsExt;

    fn write_mock_llama_server(dir: &Path, fail_immediately: bool) -> PathBuf {
        let script = dir.join("mock-llama-server.py");
        let body = if fail_immediately {
            r#"#!/usr/bin/env python3
import sys
sys.stderr.write("fatal: failed to load model tensor\n")
sys.stderr.flush()
sys.exit(2)
"#
        } else {
            r#"#!/usr/bin/env python3
import http.server
import json
import os
import signal
import socket
import sys

# Python looks the host's name up before it listens, for half a minute on some Macs.
socket.getfqdn = lambda host="": host

# Security invariant: API key must arrive via env var, never argv.
assert "--api-key" not in sys.argv, "api-key leaked in argv"
token = os.environ.get("LLAMA_API_KEY", "")
assert len(token) == 64, f"expected 64-char hex token, got {len(token)}"
assert "--no-webui" in sys.argv
assert "--jinja" in sys.argv

args = sys.argv[1:]
port = int(args[args.index("--port") + 1])
alias = args[args.index("--alias") + 1]
ctx = int(args[args.index("--ctx-size") + 1])

health_calls = 0

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *a):
        pass

    def check_auth(self):
        return self.headers.get("Authorization") == f"Bearer {token}"

    def do_GET(self):
        global health_calls
        if not self.check_auth():
            self.send_response(401)
            self.end_headers()
            return
        route = self.path.split("?", 1)[0]
        if route == "/health":
            health_calls += 1
            code = 503 if health_calls == 1 else 200
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps({"status": "ok" if code == 200 else "loading"}).encode())
        elif route == "/props":
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps({
                "default_generation_settings": {"n_ctx": ctx},
                "total_slots": 2,
            }).encode())
        elif route == "/v1/models":
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps({"data": [{"id": alias}]}).encode())
        else:
            self.send_response(404)
            self.end_headers()

    def do_POST(self):
        if not self.check_auth():
            self.send_response(401)
            self.end_headers()
            return
        length = int(self.headers.get("Content-Length", "0"))
        _ = self.rfile.read(length)
        if self.path == "/v1/chat/completions":
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps({
                "choices": [{
                    "index": 0,
                    "finish_reason": "stop",
                    "message": {"role": "assistant", "content": f"hello from {alias}"}
                }]
            }).encode())
        else:
            self.send_response(404)
            self.end_headers()

server = http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler)

def handle_term(_sig, _frame):
    os._exit(0)

signal.signal(signal.SIGTERM, handle_term)
server.serve_forever()
"#
        };
        std::fs::write(&script, body).unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        script
    }

    /// A profile served by the mock server, with nothing set but its window.
    fn mock_profile(dir: &Path, model: &str, ctx_size: usize) -> Profile {
        let binary = dir.join("mock-llama-server.py");
        if !binary.exists() {
            write_mock_llama_server(dir, false);
        }
        let model_path = dir.join(format!("{model}.gguf"));
        std::fs::write(&model_path, b"fake-gguf-bytes").unwrap();
        Profile {
            model: model.into(),
            stream: false,
            local_server: Some(LocalServerConfig {
                model_path,
                binary: Some(binary),
                ctx_size: Some(ctx_size),
                startup_timeout_secs: 15,
                ..LocalServerConfig::default()
            }),
            ..Profile::default()
        }
    }

    fn spec(profile: &Profile) -> LaunchSpec {
        LaunchSpec::from_profile(profile, None).unwrap()
    }

    #[tokio::test]
    async fn lifecycle_starts_reuses_switches_reports_status_and_stops_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let small = spec(&mock_profile(dir.path(), "qwen3-8b", 32_768));
        let manager = LocalServerManager::new(dir.path().join("runtime"));
        assert_eq!(manager.status().await.unwrap(), DaemonStatus::Stopped);

        // Cold start waits through initial 503 loading -> 200 ready.
        let started = manager.ensure_running(&small).await.unwrap();
        assert!(!started.reused);
        assert!(process_alive(started.pid));
        assert!(PICKED_PORTS.contains(&started.port));

        // Second call reuses the exact same daemon.
        let reused = manager.ensure_running(&small).await.unwrap();
        assert!(reused.reused);
        assert_eq!((reused.pid, reused.port), (started.pid, started.port));

        // Status reports live props from `/props`, and who is using it.
        let running = |status| match status {
            DaemonStatus::Running {
                pid,
                context_tokens,
                total_slots,
                in_use,
                ..
            } => (pid, context_tokens, total_slots, in_use),
            other => panic!("expected Running, got {other:?}"),
        };
        assert_eq!(
            running(manager.status().await.unwrap()),
            (started.pid, Some(32_768), Some(2), true)
        );
        let first = started.pid;
        drop((started, reused));
        assert!(!running(manager.status().await.unwrap()).3);

        // Nobody uses it any more, so other settings replace it.
        let large = spec(&mock_profile(dir.path(), "qwen3-8b", 65_536));
        let switched = manager.ensure_running(&large).await.unwrap();
        assert!(!switched.reused);
        assert_eq!(switched.replaced.as_deref(), Some("qwen3-8b"));
        assert_ne!(switched.pid, first);
        assert!(has_ended(first));
        assert!(process_alive(switched.pid));

        // Explicit stop terminates the daemon, used or not, and clears state.
        assert_eq!(
            manager.stop().await.unwrap(),
            StopOutcome::Stopped {
                pid: switched.pid,
                in_use: true
            }
        );
        assert!(has_ended(switched.pid));
        assert_eq!(manager.status().await.unwrap(), DaemonStatus::Stopped);
        assert_eq!(manager.stop().await.unwrap(), StopOutcome::NotRunning);
    }

    #[tokio::test]
    async fn a_server_in_use_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let manager = LocalServerManager::new(dir.path().join("runtime"));
        let ours = spec(&mock_profile(dir.path(), "ours", 32_768));
        let theirs = spec(&mock_profile(dir.path(), "theirs", 32_768));
        let in_use = manager.ensure_running(&ours).await.unwrap();

        let refused = manager.ensure_running(&theirs).await.unwrap_err();
        let said = format!("{refused:#}");
        assert!(said.contains("it runs 'ours'"), "{said}");
        assert!(said.contains("`buildog local stop`"), "{said}");
        assert!(process_alive(in_use.pid));
        assert_eq!(
            manager.attach(&ours).await.map(|server| server.pid),
            Some(in_use.pid)
        );

        // What the message offers works while the other session is still open.
        manager.stop().await.unwrap();
        let started = manager.ensure_running(&theirs).await.unwrap();
        assert_eq!(started.model_alias, "theirs");
        let _ = manager.stop().await;
    }

    #[tokio::test]
    async fn giving_up_on_a_start_leaves_no_server_behind() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let manager = LocalServerManager::new(runtime.clone());
        // Never ready: it runs until it is stopped.
        let mut profile = mock_profile(dir.path(), "slow", 32_768);
        let slow = dir.path().join("slow.sh");
        std::fs::write(&slow, "#!/bin/sh\nsleep 600\n").unwrap();
        std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
        profile.local_server.as_mut().unwrap().binary = Some(slow);
        let spec = spec(&profile);

        let mut start = Box::pin(manager.ensure_running(&spec));
        let pid = loop {
            tokio::select! {
                result = &mut start => panic!("it cannot become ready: {result:?}"),
                () = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
            // Recorded at once, for whoever comes after a Builder that is killed.
            if let Some(state) = load_state(&runtime) {
                break state.pid;
            }
        };
        assert!(matches!(
            manager.status().await.unwrap(),
            DaemonStatus::Starting { .. }
        ));
        drop(start);
        // The SpawnGuard kills immediately and reaps asynchronously off the
        // worker thread; wait briefly for the reaper task to collect the child.
        let reap_deadline = Instant::now() + Duration::from_secs(2);
        while process_alive(pid) && Instant::now() < reap_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!process_alive(pid));
        assert_eq!(manager.status().await.unwrap(), DaemonStatus::Stopped);
        assert!(!lease::in_use(&runtime, pid));
    }

    #[tokio::test]
    async fn a_hung_server_is_stopped_rather_than_forgotten() {
        use nix::sys::signal::{Signal, kill};
        let dir = tempfile::tempdir().unwrap();
        let manager = LocalServerManager::new(dir.path().join("runtime"));
        let spec = spec(&mock_profile(dir.path(), "hung", 32_768));
        let pid = manager.ensure_running(&spec).await.unwrap().pid;
        let raw = nix::unistd::Pid::from_raw(i32::try_from(pid).unwrap());
        kill(raw, Signal::SIGSTOP).unwrap();
        assert!(manager.attach(&spec).await.is_none());
        assert_eq!(
            manager.stop().await.unwrap(),
            StopOutcome::Stopped { pid, in_use: false }
        );
        assert!(has_ended(pid));
    }

    #[tokio::test]
    async fn a_recorded_pid_that_is_another_program_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let manager = LocalServerManager::new(runtime.clone());
        let mut other = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let spec = spec(&mock_profile(dir.path(), "gone", 32_768));
        save_state(
            &runtime,
            &DaemonState {
                pid: other.id(),
                port: 9,
                endpoint: "http://127.0.0.1:9/v1".into(),
                api_token: "t".into(),
                spec_hash: spec.spec_hash.clone(),
                model_alias: "gone".into(),
                model_path: spec.model_path.clone(),
                binary_path: spec.binary.clone(),
                started_at_unix: 0,
            },
        )
        .unwrap();
        assert!(matches!(
            manager.status().await.unwrap(),
            DaemonStatus::Stale { .. }
        ));
        assert_eq!(
            manager.stop().await.unwrap(),
            StopOutcome::CleanedStale { pid: other.id() }
        );
        assert!(other.try_wait().unwrap().is_none(), "it still runs");
        other.kill().unwrap();
        other.wait().unwrap();
    }

    #[tokio::test]
    async fn a_port_another_program_has_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let manager = LocalServerManager::new(dir.path().join("runtime"));
        for address in ["127.0.0.1:0", "0.0.0.0:0"] {
            let taken = std::net::TcpListener::bind(address).unwrap();
            let port = taken.local_addr().unwrap().port();
            let mut profile = mock_profile(dir.path(), "fixed", 32_768);
            profile.local_server.as_mut().unwrap().port = Some(port);
            let error = manager.ensure_running(&spec(&profile)).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("Port {port} is already in use")),
                "{error:#}"
            );
            assert_eq!(manager.status().await.unwrap(), DaemonStatus::Stopped);
        }
    }

    #[tokio::test]
    async fn concurrent_starts_serialize_and_share_one_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let spec = spec(&mock_profile(dir.path(), "qwen3-8b", 32_768));
        let m1 = LocalServerManager::new(runtime.clone());
        let m2 = LocalServerManager::new(runtime);

        let (r1, r2) = tokio::join!(m1.ensure_running(&spec), m2.ensure_running(&spec));
        let s1 = r1.unwrap();
        let s2 = r2.unwrap();
        assert_eq!(s1.pid, s2.pid);
        assert_eq!(s1.port, s2.port);
        assert_ne!(s1.reused, s2.reused);

        let _ = m1.stop().await;
    }

    #[tokio::test]
    async fn early_exit_surfaces_stderr_tail_and_leaves_no_state() {
        let dir = tempfile::tempdir().unwrap();
        write_mock_llama_server(dir.path(), true);
        let spec = spec(&mock_profile(dir.path(), "broken", 32_768));
        let manager = LocalServerManager::new(dir.path().join("runtime"));

        let err = manager.ensure_running(&spec).await.unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("failed to load model tensor"),
            "expected stderr tail in error, got: {text}"
        );
        assert_eq!(manager.status().await.unwrap(), DaemonStatus::Stopped);
    }

    #[tokio::test]
    async fn endpoint_transparently_starts_and_serves_chat_props_and_models() {
        use crate::{Endpoint, Provider};
        use builder_core::domain::protocol::{Message, Role};

        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let profile = Profile {
            // Where the profile pointed before: no message may go there.
            base_url: "http://192.0.2.1:9/v1".into(),
            ..mock_profile(dir.path(), "qwen3-8b", 24_576)
        };
        let small = spec(&profile);
        let mut endpoint = Endpoint::new(profile)
            .unwrap()
            .with_local_runtime_dir(runtime.clone());
        let manager = LocalServerManager::new(runtime);
        assert!(endpoint.is_managed_local());

        // Listing the model does not load it.
        let catalog = endpoint.discover_models().await.unwrap();
        assert_eq!(catalog.models[0].id, "qwen3-8b");
        assert_eq!(catalog.models[0].context_tokens, Some(24_576));
        assert!(endpoint.models().await.is_err());
        assert_eq!(manager.status().await.unwrap(), DaemonStatus::Stopped);
        assert_eq!(endpoint.effective_base_url_str(), "http://127.0.0.1:1/v1");

        // Endpoint::complete lazily boots the managed daemon and answers via Bearer auth.
        let hi = [Message::text(Role::User, "hi")];
        let reply = endpoint.complete(&hi, &[], &mut |_| {}).await.unwrap();
        assert_eq!(reply.content.as_deref(), Some("hello from qwen3-8b"));

        // `/props` and `/v1/models` automatically hit the live daemon with Bearer auth.
        assert_eq!(endpoint.context_capacity().await, Some(24_576));
        assert_eq!(endpoint.parallel_capacity().await, Some(2));
        let catalog = endpoint.discover_models().await.unwrap();
        assert!(catalog.models.iter().any(|m| m.id == "qwen3-8b"));

        // It answers for one model only, whatever name a request gives.
        assert!(endpoint.switch_model("another").await.is_err());
        let mut renamed = endpoint.runtime();
        renamed.model = "another".into();
        let error = endpoint
            .complete_with_runtime(&renamed, &hi, &[], 64, &mut |_| {})
            .await
            .unwrap_err();
        assert!(error.to_string().contains("one local model"), "{error:#}");

        // The endpoint holds the server for as long as it is on that profile.
        let other = mock_profile(dir.path(), "other", 24_576);
        assert!(manager.ensure_running(&spec(&other)).await.is_err());
        endpoint.switch_profile(&other).await.unwrap();
        let reply = endpoint.complete(&hi, &[], &mut |_| {}).await.unwrap();
        assert_eq!(reply.content.as_deref(), Some("hello from other"));
        assert!(manager.ensure_running(&small).await.is_err());
        drop(endpoint);
        assert!(manager.ensure_running(&small).await.is_ok());
        let _ = manager.stop().await;
    }
}
