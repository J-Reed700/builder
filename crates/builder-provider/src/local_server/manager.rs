//! Cross-process lifecycle manager for Builder's shared local `llama-server`
//! daemon: on-demand startup, lock-free reuse, clean model switching, health
//! readiness polling, and RAII cleanup on aborted startup.

use super::spec::{LaunchSpec, hex_encode};
use super::state::{
    DaemonState, acquire_lock, load_state, log_path, open_fresh_log, process_alive, read_log_tail,
    remove_state, save_state, stop_process,
};
use anyhow::{Context, Result, bail};
use rand::RngCore;
use serde_json::Value;
use std::fmt;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LOCK_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(180);
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(120);
const STOP_GRACE_PERIOD: Duration = Duration::from_secs(5);
const STARTUP_ERROR_LOG_LINES: usize = 25;

/// Live connection handle to the shared local `llama-server` daemon.
#[derive(Clone, PartialEq, Eq)]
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
            .finish()
    }
}

/// Snapshot returned by [`LocalServerManager::status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonStatus {
    Stopped,
    Stale {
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
    },
}

/// Outcome returned by [`LocalServerManager::stop`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopOutcome {
    Stopped { pid: u32 },
    CleanedStale { pid: u32 },
    NotRunning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Health {
    Ready,
    Loading,
    Unreachable,
}

/// RAII guard that terminates a freshly spawned `llama-server` if readiness
/// fails or the caller future is cancelled/dropped before publication.
struct SpawnGuard {
    pid: Option<u32>,
}

impl SpawnGuard {
    fn new(pid: u32) -> Self {
        Self { pid: Some(pid) }
    }

    fn disarm(&mut self) {
        self.pid = None;
    }
}

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            stop_process(pid, Duration::from_secs(2));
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

    /// Resolve the default runtime directory (`BUILDER_HOME` if set, otherwise
    /// Builder's platform data home).
    pub fn for_default_home() -> Result<Self> {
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

    /// Lock-free check for an already-running healthy daemon matching `spec`.
    /// Never spawns a process, so callers like model listing stay side-effect free.
    pub async fn running_for_spec(&self, spec: &LaunchSpec) -> Option<RunningServer> {
        let state = load_state(&self.runtime_dir)?;
        if state.spec_hash != spec.spec_hash || !process_alive(state.pid) {
            return None;
        }
        let client = probe_client().ok()?;
        if probe_health(&client, &state.endpoint, &state.api_token).await == Health::Ready {
            return Some(RunningServer {
                endpoint: state.endpoint,
                api_token: state.api_token,
                pid: state.pid,
                port: state.port,
                model_alias: state.model_alias,
                model_path: state.model_path,
                binary_path: state.binary_path,
                reused: true,
            });
        }
        None
    }

    /// Ensure a shared `llama-server` matching `spec` is running and healthy.
    /// Reuses an existing matching daemon immediately; otherwise serializes
    /// startup across processes, stops any outdated managed daemon, spawns the
    /// new one with an ephemeral bearer token in `LLAMA_API_KEY`, waits for
    /// `/health`, and publishes its state atomically.
    pub async fn ensure_running(&self, spec: &LaunchSpec) -> Result<RunningServer> {
        if let Some(existing) = self.running_for_spec(spec).await {
            return Ok(existing);
        }

        let dir = self.runtime_dir.clone();
        let _lock = tokio::task::spawn_blocking(move || acquire_lock(&dir, LOCK_ACQUIRE_TIMEOUT))
            .await
            .context("Local server lock task panicked")??;

        // Double-check after acquiring the cross-process lock: another Builder
        // process may have finished starting the exact same spec while we waited.
        if let Some(existing) = self.running_for_spec(spec).await {
            return Ok(existing);
        }

        // Stop any older managed daemon before claiming RAM/VRAM for the new spec.
        if let Some(previous) = load_state(&self.runtime_dir) {
            self.stop_recorded(&previous).await;
            remove_state(&self.runtime_dir);
        }

        let port = match spec.port {
            Some(fixed) => fixed,
            None => allocate_ephemeral_port()?,
        };
        let api_token = generate_api_token();
        let endpoint = format!("http://127.0.0.1:{port}/v1");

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

        let mut child = command.spawn().with_context(|| {
            format!(
                "Failed to launch local llama-server at {}",
                spec.binary.display()
            )
        })?;
        let pid = child
            .id()
            .context("Launched llama-server exited before reporting a PID")?;
        let mut guard = SpawnGuard::new(pid);

        let client = probe_client()?;
        let deadline = Instant::now() + spec.startup_timeout;
        loop {
            if let Some(exit) = child.try_wait()? {
                let tail = read_log_tail(&self.runtime_dir, STARTUP_ERROR_LOG_LINES);
                let detail = if tail.is_empty() {
                    String::new()
                } else {
                    format!("\n--- llama-server log ---\n{tail}")
                };
                bail!(
                    "Local llama-server exited during startup ({exit}) for model '{}'{}",
                    spec.model_alias,
                    detail
                );
            }
            if probe_health(&client, &endpoint, &api_token).await == Health::Ready {
                break;
            }
            if Instant::now() >= deadline {
                let tail = read_log_tail(&self.runtime_dir, STARTUP_ERROR_LOG_LINES);
                let detail = if tail.is_empty() {
                    String::new()
                } else {
                    format!("\n--- llama-server log ---\n{tail}")
                };
                bail!(
                    "Local llama-server did not become ready within {}s for model '{}'{}",
                    spec.startup_timeout.as_secs(),
                    spec.model_alias,
                    detail
                );
            }
            tokio::time::sleep(HEALTH_POLL_INTERVAL).await;
        }

        let started_at_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let state = DaemonState {
            pid,
            port,
            endpoint: endpoint.clone(),
            api_token: api_token.clone(),
            spec_hash: spec.spec_hash.clone(),
            model_alias: spec.model_alias.clone(),
            model_path: spec.model_path.clone(),
            binary_path: spec.binary.clone(),
            started_at_unix,
        };
        save_state(&self.runtime_dir, &state)?;
        guard.disarm();

        Ok(RunningServer {
            endpoint,
            api_token,
            pid,
            port,
            model_alias: spec.model_alias.clone(),
            model_path: spec.model_path.clone(),
            binary_path: spec.binary.clone(),
            reused: false,
        })
    }

    /// Inspect the current state of the managed local daemon without starting it.
    pub async fn status(&self) -> Result<DaemonStatus> {
        let Some(state) = load_state(&self.runtime_dir) else {
            return Ok(DaemonStatus::Stopped);
        };
        if !process_alive(state.pid) {
            return Ok(DaemonStatus::Stale {
                pid: state.pid,
                model_alias: state.model_alias,
                model_path: state.model_path,
            });
        }
        let client = probe_client()?;
        if probe_health(&client, &state.endpoint, &state.api_token).await == Health::Unreachable {
            return Ok(DaemonStatus::Stale {
                pid: state.pid,
                model_alias: state.model_alias,
                model_path: state.model_path,
            });
        }
        let (context_tokens, total_slots) =
            probe_props(&client, &state.endpoint, &state.api_token).await;
        Ok(DaemonStatus::Running {
            pid: state.pid,
            port: state.port,
            endpoint: state.endpoint,
            model_alias: state.model_alias,
            model_path: state.model_path,
            binary_path: state.binary_path,
            started_at_unix: state.started_at_unix,
            context_tokens,
            total_slots,
        })
    }

    /// Gracefully stop the managed local daemon if running and clean up its state file.
    pub async fn stop(&self) -> Result<StopOutcome> {
        let dir = self.runtime_dir.clone();
        let _lock =
            tokio::task::spawn_blocking(move || acquire_lock(&dir, Duration::from_secs(15)))
                .await
                .context("Local server lock task panicked")??;
        let Some(state) = load_state(&self.runtime_dir) else {
            return Ok(StopOutcome::NotRunning);
        };
        let pid = state.pid;
        let was_stopped = self.stop_recorded(&state).await;
        remove_state(&self.runtime_dir);
        if was_stopped {
            Ok(StopOutcome::Stopped { pid })
        } else {
            Ok(StopOutcome::CleanedStale { pid })
        }
    }

    async fn stop_recorded(&self, state: &DaemonState) -> bool {
        if !process_alive(state.pid) {
            return false;
        }
        // Guard against PID reuse: only signal the PID if our authenticated
        // loopback endpoint is still answered by this daemon (or is mid-load).
        let is_ours = match probe_client() {
            Ok(client) => {
                probe_health(&client, &state.endpoint, &state.api_token).await
                    != Health::Unreachable
            }
            Err(_) => false,
        };
        if !is_ours {
            return false;
        }
        let pid = state.pid;
        tokio::task::spawn_blocking(move || stop_process(pid, STOP_GRACE_PERIOD))
            .await
            .unwrap_or(false)
    }
}

fn allocate_ephemeral_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .context("Could not bind an ephemeral loopback port on 127.0.0.1")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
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
        200 => Health::Ready,
        503 => Health::Loading,
        _ => Health::Unreachable,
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
    let Ok(value) = response.json::<Value>().await else {
        return (None, None);
    };
    let context = value
        .pointer("/default_generation_settings/n_ctx")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0);
    let slots = value
        .get("total_slots")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0);
    (context, slots)
}

#[cfg(all(test, unix))]
mod tests {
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
import sys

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

    #[tokio::test]
    async fn lifecycle_starts_reuses_switches_reports_status_and_stops_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let bin = write_mock_llama_server(dir.path(), false);
        let model = dir.path().join("qwen3-8b.gguf");
        std::fs::write(&model, b"fake-gguf-bytes").unwrap();

        let local = LocalServerConfig {
            model_path: model.clone(),
            binary: Some(bin.clone()),
            ctx_size: Some(32_768),
            startup_timeout_secs: 15,
            ..LocalServerConfig::default()
        };
        let profile = Profile {
            model: "qwen3:8b".into(),
            local_server: Some(local.clone()),
            ..Profile::default()
        };
        let spec = LaunchSpec::from_profile(&profile, &local, None).unwrap();
        let manager = LocalServerManager::new(runtime);

        assert_eq!(manager.status().await.unwrap(), DaemonStatus::Stopped);

        // Cold start waits through initial 503 loading -> 200 ready.
        let started = manager.ensure_running(&spec).await.unwrap();
        assert!(!started.reused);
        assert!(process_alive(started.pid));

        // Second call reuses the exact same daemon.
        let reused = manager.ensure_running(&spec).await.unwrap();
        assert!(reused.reused);
        assert_eq!(reused.pid, started.pid);
        assert_eq!(reused.port, started.port);

        // Status reports live props from `/props`.
        match manager.status().await.unwrap() {
            DaemonStatus::Running {
                pid,
                context_tokens,
                total_slots,
                ..
            } => {
                assert_eq!(pid, started.pid);
                assert_eq!(context_tokens, Some(32_768));
                assert_eq!(total_slots, Some(2));
            }
            other => panic!("expected Running, got {other:?}"),
        }

        // Changing ctx_size replaces the old daemon with a fresh one.
        let mut updated_local = local.clone();
        updated_local.ctx_size = Some(65_536);
        let updated_spec = LaunchSpec::from_profile(&profile, &updated_local, None).unwrap();
        let switched = manager.ensure_running(&updated_spec).await.unwrap();
        assert!(!switched.reused);
        assert_ne!(switched.pid, started.pid);
        assert!(!process_alive(started.pid));
        assert!(process_alive(switched.pid));

        // Explicit stop terminates the daemon and clears state.
        assert_eq!(
            manager.stop().await.unwrap(),
            StopOutcome::Stopped { pid: switched.pid }
        );
        assert!(!process_alive(switched.pid));
        assert_eq!(manager.status().await.unwrap(), DaemonStatus::Stopped);
        assert_eq!(manager.stop().await.unwrap(), StopOutcome::NotRunning);
    }

    #[tokio::test]
    async fn concurrent_starts_serialize_and_share_one_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let bin = write_mock_llama_server(dir.path(), false);
        let model = dir.path().join("qwen3-8b.gguf");
        std::fs::write(&model, b"fake-gguf-bytes").unwrap();

        let local = LocalServerConfig {
            model_path: model,
            binary: Some(bin),
            ctx_size: Some(32_768),
            startup_timeout_secs: 15,
            ..LocalServerConfig::default()
        };
        let profile = Profile {
            model: "qwen3:8b".into(),
            local_server: Some(local.clone()),
            ..Profile::default()
        };
        let spec = LaunchSpec::from_profile(&profile, &local, None).unwrap();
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
        let runtime = dir.path().join("runtime");
        let bin = write_mock_llama_server(dir.path(), true);
        let model = dir.path().join("broken.gguf");
        std::fs::write(&model, b"bad").unwrap();

        let local = LocalServerConfig {
            model_path: model,
            binary: Some(bin),
            startup_timeout_secs: 10,
            ..LocalServerConfig::default()
        };
        let profile = Profile {
            model: "broken".into(),
            local_server: Some(local.clone()),
            ..Profile::default()
        };
        let spec = LaunchSpec::from_profile(&profile, &local, None).unwrap();
        let manager = LocalServerManager::new(runtime);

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
        let bin = write_mock_llama_server(dir.path(), false);
        let model = dir.path().join("qwen3-8b.gguf");
        std::fs::write(&model, b"fake-gguf-bytes").unwrap();

        let local = LocalServerConfig {
            model_path: model,
            binary: Some(bin),
            ctx_size: Some(24_576),
            startup_timeout_secs: 15,
            ..LocalServerConfig::default()
        };
        let profile = Profile {
            model: "qwen3:8b".into(),
            stream: false,
            local_server: Some(local),
            ..Profile::default()
        };
        let endpoint = Endpoint::new(profile)
            .unwrap()
            .with_local_runtime_dir(runtime.clone());
        assert!(endpoint.is_managed_local());

        // Endpoint::complete lazily boots the managed daemon and answers via Bearer auth.
        let mut events = Vec::new();
        let reply = endpoint
            .complete(&[Message::text(Role::User, "hi")], &[], &mut |ev| {
                events.push(ev);
            })
            .await
            .unwrap();
        assert_eq!(reply.content.as_deref(), Some("hello from qwen3:8b"));

        // `/props` and `/v1/models` automatically hit the live daemon with Bearer auth.
        assert_eq!(endpoint.context_capacity().await, Some(24_576));
        assert_eq!(endpoint.parallel_capacity().await, Some(2));
        let catalog = endpoint.discover_models().await.unwrap();
        assert!(catalog.models.iter().any(|m| m.id == "qwen3:8b"));

        let manager = LocalServerManager::new(runtime);
        let _ = manager.stop().await;
    }
}
