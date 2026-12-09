//! Bounded background shell daemon manager (`shell_bg`, `shell_logs`, `shell_stop`).
//!
//! Tracks spawned background processes by short job ID, captures combined
//! stdout/stderr into a secret-redacted ring buffer, supports log tailing, and
//! guarantees child process-group cleanup on stop or manager drop.

use crate::{
    redact,
    sandbox::{self, SandboxPolicy},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::io::{AsyncBufReadExt, BufReader};

const MAX_CONCURRENT_JOBS: usize = 8;
const MAX_RETAINED_JOBS: usize = 32;
const RING_BUFFER_BYTES: usize = 256 * 1024;
const DEFAULT_TAIL_LINES: usize = 100;
const MAX_TAIL_LINES: usize = 1000;
const MAX_LOG_RETURN_BYTES: usize = 12 * 1024;

/// Lifecycle state of a background shell job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BgJobStatus {
    Running,
    Exited(Option<i32>),
    Stopped,
}

impl std::fmt::Display for BgJobStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Running => write!(f, "running"),
            Self::Exited(Some(code)) => write!(f, "exited({code})"),
            Self::Exited(None) => write!(f, "exited(signal)"),
            Self::Stopped => write!(f, "stopped"),
        }
    }
}

/// Snapshot metadata for a background shell job.
#[derive(Debug, Clone)]
pub struct BgJobInfo {
    pub id: String,
    pub command: String,
    pub pid: Option<u32>,
    pub status: BgJobStatus,
    pub elapsed_secs: u64,
    pub total_lines: usize,
}

struct LogRing {
    lines: VecDeque<String>,
    bytes: usize,
    total_lines: usize,
    dropped_lines: usize,
}

impl LogRing {
    fn new() -> Self {
        Self {
            lines: VecDeque::new(),
            bytes: 0,
            total_lines: 0,
            dropped_lines: 0,
        }
    }

    fn push_line(&mut self, raw: &str) {
        let mut line = redact::redact_secrets(raw).into_owned();
        // Bound individual lines so one giant line cannot evict the whole ring.
        const MAX_SINGLE_LINE: usize = 4096;
        if line.len() > MAX_SINGLE_LINE {
            let mut cut = MAX_SINGLE_LINE;
            while !line.is_char_boundary(cut) {
                cut -= 1;
            }
            line.truncate(cut);
            line.push('…');
        }
        self.bytes += line.len() + 1;
        self.lines.push_back(line);
        self.total_lines += 1;
        while self.bytes > RING_BUFFER_BYTES && self.lines.len() > 1 {
            if let Some(old) = self.lines.pop_front() {
                self.bytes = self.bytes.saturating_sub(old.len() + 1);
                self.dropped_lines += 1;
            }
        }
    }

    fn tail(&self, count: usize) -> String {
        let take = count.clamp(1, MAX_TAIL_LINES);
        let skip = self.lines.len().saturating_sub(take);
        let mut out = String::new();
        for line in self.lines.iter().skip(skip) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line);
        }
        if out.len() <= MAX_LOG_RETURN_BYTES {
            return out;
        }
        // Keep the newest tail within the inline byte budget.
        let marker = "[... earlier log lines omitted ...]\n";
        let budget = MAX_LOG_RETURN_BYTES.saturating_sub(marker.len());
        let mut start = out.len().saturating_sub(budget);
        while start < out.len() && !out.is_char_boundary(start) {
            start += 1;
        }
        if let Some(nl) = out[start..].find('\n') {
            start = (start + nl + 1).min(out.len());
        }
        format!("{marker}{}", &out[start..])
    }
}

struct BgJob {
    id: String,
    command: String,
    pid: Option<u32>,
    started_at: Instant,
    status: Arc<Mutex<BgJobStatus>>,
    logs: Arc<Mutex<LogRing>>,
    stop_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    #[cfg(unix)]
    pgid: Option<u32>,
}

impl BgJob {
    fn info(&self) -> BgJobInfo {
        let status = *self.status.lock().unwrap_or_else(|e| e.into_inner());
        let total_lines = self
            .logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_lines;
        BgJobInfo {
            id: self.id.clone(),
            command: self.command.clone(),
            pid: self.pid,
            status,
            elapsed_secs: self.started_at.elapsed().as_secs(),
            total_lines,
        }
    }

    fn kill_sync(&self) {
        if let Some(tx) = self
            .stop_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pgid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if *status == BgJobStatus::Running {
            *status = BgJobStatus::Stopped;
        }
    }
}

/// Manages bounded background shell processes for a workspace.
pub struct BgShellManager {
    next_id: AtomicU64,
    jobs: Mutex<HashMap<String, Arc<BgJob>>>,
}

impl Default for BgShellManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BgShellManager {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            jobs: Mutex::new(HashMap::new()),
        }
    }

    /// Start a new background shell command in `root` with scrubbed env and
    /// optional sandbox policy.
    pub fn start(&self, root: &Path, command: &str, sandbox: &SandboxPolicy) -> Result<BgJobInfo> {
        ensure!(
            !command.trim().is_empty(),
            "Background shell command cannot be empty"
        );

        {
            let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let running = jobs
                .values()
                .filter(|j| {
                    *j.status.lock().unwrap_or_else(|e| e.into_inner()) == BgJobStatus::Running
                })
                .count();
            ensure!(
                running < MAX_CONCURRENT_JOBS,
                "Maximum of {MAX_CONCURRENT_JOBS} concurrent background jobs reached; stop one with shell_stop first"
            );
            prune_finished(&mut jobs);
        }

        let (mut process, _sandboxed) = sandbox::wrap_shell_command(root, command, sandbox);
        #[cfg(unix)]
        process.process_group(0);
        let mut child = process
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("Failed to start background shell command")?;

        let pid = child.id();
        let stdout = child.stdout.take().context("Missing child stdout")?;
        let stderr = child.stderr.take().context("Missing child stderr")?;

        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("bg-{seq}");
        let status = Arc::new(Mutex::new(BgJobStatus::Running));
        let logs = Arc::new(Mutex::new(LogRing::new()));
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();

        let job = Arc::new(BgJob {
            id: id.clone(),
            command: command.to_owned(),
            pid,
            started_at: Instant::now(),
            status: Arc::clone(&status),
            logs: Arc::clone(&logs),
            stop_tx: Mutex::new(Some(stop_tx)),
            #[cfg(unix)]
            pgid: pid,
        });

        let info = job.info();
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, Arc::clone(&job));

        // Pump stdout and stderr concurrently into the redacted ring buffer.
        let logs_out = Arc::clone(&logs);
        let out_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                logs_out
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_line(&line);
            }
        });

        let logs_err = Arc::clone(&logs);
        let err_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                logs_err
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_line(&line);
            }
        });

        // Supervise child lifecycle and tear down process group on stop.
        tokio::spawn(async move {
            tokio::select! {
                wait_res = child.wait() => {
                    let _ = tokio::time::timeout(Duration::from_millis(250), async {
                        let _ = out_task.await;
                        let _ = err_task.await;
                    }).await;
                    let code = wait_res.ok().and_then(|s| s.code());
                    let mut st = status.lock().unwrap_or_else(|e| e.into_inner());
                    if *st == BgJobStatus::Running {
                        *st = BgJobStatus::Exited(code);
                    }
                }
                _ = &mut stop_rx => {
                    #[cfg(unix)]
                    if let Some(pgid) = pid {
                        let _ = nix::sys::signal::killpg(
                            nix::unistd::Pid::from_raw(pgid as i32),
                            nix::sys::signal::Signal::SIGTERM,
                        );
                    }
                    if tokio::time::timeout(Duration::from_millis(250), child.wait()).await.is_err() {
                        let _ = child.start_kill();
                        #[cfg(unix)]
                        if let Some(pgid) = pid {
                            let _ = nix::sys::signal::killpg(
                                nix::unistd::Pid::from_raw(pgid as i32),
                                nix::sys::signal::Signal::SIGKILL,
                            );
                        }
                        let _ = tokio::time::timeout(Duration::from_millis(250), child.wait()).await;
                    }
                    out_task.abort();
                    err_task.abort();
                    *status.lock().unwrap_or_else(|e| e.into_inner()) = BgJobStatus::Stopped;
                }
            }
        });

        Ok(info)
    }

    /// Return status and tailed, secret-redacted logs for background job `id`.
    pub fn logs(&self, id: &str, tail_lines: Option<usize>) -> Result<String> {
        let job = self.get_job(id)?;
        let info = job.info();
        let requested = tail_lines
            .unwrap_or(DEFAULT_TAIL_LINES)
            .clamp(1, MAX_TAIL_LINES);
        let (body, dropped) = {
            let ring = job.logs.lock().unwrap_or_else(|e| e.into_inner());
            (ring.tail(requested), ring.dropped_lines)
        };
        let pid_str = info.pid.map_or_else(|| "unknown".into(), |p| p.to_string());
        let dropped_note = if dropped > 0 {
            format!(" ({dropped} oldest lines evicted from ring buffer)")
        } else {
            String::new()
        };
        Ok(format!(
            "Job: {} · pid {} · status: {} · elapsed: {}s · total_lines: {}{}\n{}",
            info.id,
            pid_str,
            info.status,
            info.elapsed_secs,
            info.total_lines,
            dropped_note,
            if body.is_empty() {
                "[no output yet]".to_owned()
            } else {
                body
            }
        ))
    }

    /// Stop background job `id` and its entire process group.
    pub async fn stop(&self, id: &str) -> Result<String> {
        let job = self.get_job(id)?;
        if let Some(tx) = job.stop_tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(());
        }
        #[cfg(unix)]
        if let Some(pgid) = job.pgid {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pgid as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
        // Wait briefly for graceful termination before escalating to SIGKILL.
        let deadline = Instant::now() + Duration::from_millis(400);
        while Instant::now() < deadline {
            if *job.status.lock().unwrap_or_else(|e| e.into_inner()) != BgJobStatus::Running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        #[cfg(unix)]
        if *job.status.lock().unwrap_or_else(|e| e.into_inner()) == BgJobStatus::Running
            && let Some(pgid) = job.pgid
        {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pgid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        {
            let mut st = job.status.lock().unwrap_or_else(|e| e.into_inner());
            if *st == BgJobStatus::Running {
                *st = BgJobStatus::Stopped;
            }
        }
        let info = job.info();
        let tail = job.logs.lock().unwrap_or_else(|e| e.into_inner()).tail(20);
        Ok(format!(
            "Stopped job {} (status: {}, elapsed: {}s).\n{}",
            info.id,
            info.status,
            info.elapsed_secs,
            if tail.is_empty() {
                "[no output]".to_owned()
            } else {
                format!("Last output:\n{tail}")
            }
        ))
    }

    /// List all tracked jobs (running and recently finished).
    pub fn list(&self) -> Vec<BgJobInfo> {
        let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let mut list: Vec<BgJobInfo> = jobs.values().map(|j| j.info()).collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    /// Synchronously kill all running background job process groups.
    pub fn stop_all_sync(&self) {
        let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        for job in jobs.values() {
            job.kill_sync();
        }
    }

    fn get_job(&self, id: &str) -> Result<Arc<BgJob>> {
        let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = jobs.get(id) {
            return Ok(Arc::clone(job));
        }
        let known: Vec<&str> = jobs.keys().map(String::as_str).collect();
        if known.is_empty() {
            bail!("Unknown background job '{id}' (no background jobs have been started)");
        }
        bail!(
            "Unknown background job '{id}'. Known jobs: {}",
            known.join(", ")
        );
    }
}

impl Drop for BgShellManager {
    fn drop(&mut self) {
        self.stop_all_sync();
    }
}

fn prune_finished(jobs: &mut HashMap<String, Arc<BgJob>>) {
    if jobs.len() < MAX_RETAINED_JOBS {
        return;
    }
    let mut finished: Vec<(String, Instant)> = jobs
        .iter()
        .filter_map(|(id, job)| {
            let status = *job.status.lock().unwrap_or_else(|e| e.into_inner());
            if status != BgJobStatus::Running {
                Some((id.clone(), job.started_at))
            } else {
                None
            }
        })
        .collect();
    finished.sort_by_key(|(_, started)| *started);
    for (id, _) in finished {
        if jobs.len() < MAX_RETAINED_JOBS {
            break;
        }
        jobs.remove(&id);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bg_shell_captures_redacted_logs_and_cleans_up_on_stop() {
        let dir = tempfile::tempdir().unwrap();
        let manager = BgShellManager::new();
        let info = manager
            .start(
                dir.path(),
                "printf 'line1\\nTOKEN=sk-ant-api03-abcdefghijklmnop1234567890\\nline3\\n'; sleep 30",
                &SandboxPolicy::default(),
            )
            .unwrap();
        assert_eq!(info.id, "bg-1");
        assert!(info.pid.is_some());

        // Poll briefly for log lines to flush.
        let mut logs = String::new();
        for _ in 0..25 {
            logs = manager.logs(&info.id, Some(10)).unwrap();
            if logs.contains("line3") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(logs.contains("line1"), "{logs}");
        assert!(logs.contains("line3"), "{logs}");
        assert!(logs.contains("[REDACTED:ANTHROPIC_KEY]"), "{logs}");
        assert!(!logs.contains("sk-ant-api03"), "{logs}");

        let stopped = manager.stop(&info.id).await.unwrap();
        assert!(stopped.contains("Stopped job bg-1"), "{stopped}");
    }

    #[tokio::test]
    async fn bg_shell_drop_kills_child_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("escaped_after_drop");
        {
            let manager = BgShellManager::new();
            let _ = manager
                .start(
                    dir.path(),
                    &format!("sleep 0.4 && touch '{}'", marker.display()),
                    &SandboxPolicy::default(),
                )
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(550)).await;
        assert!(!marker.exists(), "background process survived manager drop");
    }
}
