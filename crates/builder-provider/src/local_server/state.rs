//! Private daemon state persistence, cross-process advisory locking, safe OS
//! process liveness/shutdown helpers, and bounded log tailing.

use anyhow::{Context, Result, ensure};
use builder_config::ensure_home;
use builder_config::files::{
    atomic_file::replace_file,
    lockfile::{lock_contended, private_lock_options},
};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const STATE_FILE_NAME: &str = "local-server.json";
const LOCK_FILE_NAME: &str = "local-server.lock";
const LOG_FILE_NAME: &str = "local-server.log";
const MAX_STATE_BYTES: u64 = 64 * 1024;
const MAX_LOG_TAIL_BYTES: u64 = 64 * 1024;

/// Persisted metadata for the currently managed local `llama-server` daemon.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DaemonState {
    pub(crate) pid: u32,
    pub(crate) port: u16,
    pub(crate) endpoint: String,
    pub(crate) api_token: String,
    pub(crate) spec_hash: String,
    pub(crate) model_alias: String,
    pub(crate) model_path: PathBuf,
    pub(crate) binary_path: PathBuf,
    pub(crate) started_at_unix: u64,
}

impl fmt::Debug for DaemonState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonState")
            .field("pid", &self.pid)
            .field("port", &self.port)
            .field("endpoint", &self.endpoint)
            .field("api_token", &"<redacted>")
            .field("spec_hash", &self.spec_hash)
            .field("model_alias", &self.model_alias)
            .field("model_path", &self.model_path)
            .field("binary_path", &self.binary_path)
            .field("started_at_unix", &self.started_at_unix)
            .finish()
    }
}

pub(crate) fn state_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(STATE_FILE_NAME)
}

pub(crate) fn log_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(LOG_FILE_NAME)
}

/// Acquire the cross-process advisory lock serializing local daemon start/stop.
pub(crate) fn acquire_lock(runtime_dir: &Path, timeout: Duration) -> Result<File> {
    use fs2::FileExt;
    ensure_home(runtime_dir)?;
    let lock_path = runtime_dir.join(LOCK_FILE_NAME);
    let file = private_lock_options()
        .open(&lock_path)
        .with_context(|| format!("Could not open {}", lock_path.display()))?;
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(file),
            Err(error) if lock_contended(&error) => {
                ensure!(
                    Instant::now() < deadline,
                    "Timed out waiting for another Builder process to finish starting or stopping the local server"
                );
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Read the persisted daemon state if present; returns `Ok(None)` when absent
/// or corrupted (so a stale/truncated file never wedges future starts).
pub(crate) fn load_state(runtime_dir: &Path) -> Option<DaemonState> {
    let path = state_path(runtime_dir);
    let file = File::open(&path).ok()?;
    let mut text = String::new();
    file.take(MAX_STATE_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MAX_STATE_BYTES {
        return None;
    }
    serde_json::from_str(&text).ok()
}

/// Atomically persist `state` with owner-only (`0o600`) permissions.
pub(crate) fn save_state(runtime_dir: &Path, state: &DaemonState) -> Result<()> {
    ensure_home(runtime_dir)?;
    let payload = serde_json::to_string_pretty(state)?;
    let tmp = runtime_dir.join(format!("local-server-{}.tmp", uuid::Uuid::new_v4()));
    let write_result = (|| -> Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(payload.as_bytes())?;
        file.sync_all()?;
        drop(file);
        let _ = replace_file(&tmp, &state_path(runtime_dir))?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_result
}

pub(crate) fn remove_state(runtime_dir: &Path) {
    let _ = std::fs::remove_file(state_path(runtime_dir));
}

/// Open/truncate the private daemon log file for a fresh `llama-server` launch.
pub(crate) fn open_fresh_log(runtime_dir: &Path) -> Result<File> {
    ensure_home(runtime_dir)?;
    let path = log_path(runtime_dir);
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(&path)
        .with_context(|| format!("Could not open local server log at {}", path.display()))
}

/// Read up to the last `max_lines` from the bounded tail of `local-server.log`.
pub(crate) fn read_log_tail(runtime_dir: &Path, max_lines: usize) -> String {
    let path = log_path(runtime_dir);
    let Ok(mut file) = File::open(&path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(MAX_LOG_TAIL_BYTES);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_LOG_TAIL_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let keep_from = lines.len().saturating_sub(max_lines);
    lines[keep_from..].join("\n")
}

/// Check whether OS process `pid` currently exists.
#[cfg(unix)]
pub(crate) fn process_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    if raw <= 0 {
        return false;
    }
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None) {
        Ok(()) => true,
        Err(nix::errno::Errno::EPERM) => true,
        Err(_) => false,
    }
}

#[cfg(windows)]
pub(crate) fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let filter = format!("PID eq {pid}");
    let Ok(output) = std::process::Command::new("tasklist")
        .args(["/FI", &filter, "/NH", "/FO", "CSV"])
        .output()
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    text.contains(&format!("\"{pid}\""))
}

/// Gracefully terminate `pid` (`SIGTERM`, waiting up to `grace`, then `SIGKILL`).
/// Returns `true` if a live process was signalled.
#[cfg(unix)]
pub(crate) fn stop_process(pid: u32, grace: Duration) -> bool {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;

    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    if raw <= 0 {
        return false;
    }
    let target = Pid::from_raw(raw);
    if !process_alive(pid) {
        return false;
    }
    let _ = kill(target, Signal::SIGTERM);
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if !process_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if process_alive(pid) {
        let _ = kill(target, Signal::SIGKILL);
        let kill_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < kill_deadline && process_alive(pid) {
            std::thread::sleep(Duration::from_millis(40));
        }
    }
    true
}

#[cfg(windows)]
pub(crate) fn stop_process(pid: u32, _grace: Duration) -> bool {
    if !process_alive(pid) {
        return false;
    }
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .status();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_state_round_trips_atomically_and_redacts_token_in_debug() {
        let dir = tempfile::tempdir().unwrap();
        let state = DaemonState {
            pid: 4242,
            port: 18123,
            endpoint: "http://127.0.0.1:18123/v1".into(),
            api_token: "super-secret-token-value".into(),
            spec_hash: "abc123".into(),
            model_alias: "qwen3:8b".into(),
            model_path: PathBuf::from("/models/qwen3.gguf"),
            binary_path: PathBuf::from("/usr/local/bin/llama-server"),
            started_at_unix: 1_700_000_000,
        };
        assert!(!format!("{state:?}").contains("super-secret-token-value"));
        assert!(format!("{state:?}").contains("<redacted>"));

        save_state(dir.path(), &state).unwrap();
        assert_eq!(load_state(dir.path()), Some(state));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(state_path(dir.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        remove_state(dir.path());
        assert_eq!(load_state(dir.path()), None);
    }

    #[test]
    fn log_tail_returns_only_last_n_lines() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = open_fresh_log(dir.path()).unwrap();
        writeln!(file, "line 1\nline 2\nline 3\nline 4\nline 5").unwrap();
        drop(file);
        assert_eq!(read_log_tail(dir.path(), 2), "line 4\nline 5");
    }
}
