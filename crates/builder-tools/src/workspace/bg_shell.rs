//! Bounded background shell daemon manager (`shell_bg`, `shell_logs`, `shell_stop`).
//!
//! Tracks spawned background processes by short job ID, captures combined
//! stdout/stderr into a secret-redacted ring buffer, supports log tailing, and
//! cleans up each job's process group on stop, on the job's own exit, and when
//! the manager is dropped (normal builder exit). Nothing watches for builder
//! itself being killed: a hard kill leaves running jobs running.

use crate::{
    security::redact,
    security::sandbox::{self, SandboxPolicy},
};
use anyhow::{Context, Result, bail, ensure};
use builder_core::text::{ELLIPSIS, clip_marked};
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
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::watch,
};

const MAX_CONCURRENT_JOBS: usize = 8;
const MAX_RETAINED_JOBS: usize = 32;
const RING_BUFFER_BYTES: usize = 256 * 1024;
const DEFAULT_TAIL_LINES: usize = 100;
const MAX_TAIL_LINES: usize = 1000;
const MAX_LOG_RETURN_BYTES: usize = 12 * 1024;
/// Longest one `shell_logs` call waits for its job, so a job that hangs is
/// looked at now and then.
pub(crate) const MAX_WAIT_SECS: u64 = 600;
/// Bytes of one line retained in the ring after redaction.
const MAX_SINGLE_LINE: usize = 4096;
/// Most bytes buffered for a line still awaiting its newline. A child that never
/// prints one has the pending text flushed as a line at this size instead of
/// growing memory without bound. Larger than `MAX_SINGLE_LINE` so redaction
/// sees whole secrets before the ring truncates.
const MAX_PENDING_LINE: usize = 64 * 1024;
/// How long `stop` waits for a job's supervisor before killing its group itself.
const STOP_WAIT: Duration = Duration::from_secs(1);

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

    fn push_line(&mut self, raw: &str, redactor: &mut redact::LineRedactor) {
        let mut line = redactor.redact_line(raw).into_owned();
        // Bound individual lines so one giant line cannot evict the whole ring.
        if line.len() > MAX_SINGLE_LINE {
            line = clip_marked(&line, MAX_SINGLE_LINE, ELLIPSIS).into_owned();
        }
        self.bytes += line_cost(&line);
        self.lines.push_back(line);
        self.total_lines += 1;
        while self.bytes > RING_BUFFER_BYTES && self.lines.len() > 1 {
            if let Some(old) = self.lines.pop_front() {
                self.bytes = self.bytes.saturating_sub(line_cost(&old));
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
        let mut start = out.ceil_char_boundary(out.len().saturating_sub(budget));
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
    status: watch::Sender<BgJobStatus>,
    logs: Arc<Mutex<LogRing>>,
    stop_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    /// The job's process group id, held until the job is released. While any
    /// member of the group lives its id cannot be recycled, so the id stays
    /// valid for as long as there is anything to signal. When the leader is
    /// reaped, [`BgJob::release_group`] kills the survivors and clears it, so
    /// nothing signals a group id that may since have been reused. Every signal
    /// is sent under this lock.
    #[cfg(unix)]
    group: Mutex<Option<u32>>,
}

impl BgJob {
    fn status(&self) -> BgJobStatus {
        *self.status.borrow()
    }

    /// Record how the job ended. The first ending recorded stands.
    fn settle(&self, ended: BgJobStatus) {
        self.status.send_if_modified(|status| {
            let running = *status == BgJobStatus::Running;
            if running {
                *status = ended;
            }
            running
        });
    }

    /// Wait until the job has ended, for at most `limit`.
    async fn wait(&self, limit: Duration) {
        let mut status = self.status.subscribe();
        let ended = status.wait_for(|status| *status != BgJobStatus::Running);
        let _ = tokio::time::timeout(limit, ended).await;
    }

    fn info(&self) -> BgJobInfo {
        let total_lines = self
            .logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_lines;
        BgJobInfo {
            id: self.id.clone(),
            command: self.command.clone(),
            pid: self.pid,
            status: self.status(),
            elapsed_secs: self.started_at.elapsed().as_secs(),
            total_lines,
        }
    }

    /// Ask the supervisor to stop the job: SIGTERM to its group, SIGKILL after a
    /// grace period. A job that already finished ignores the request.
    fn request_stop(&self) {
        if let Some(tx) = self
            .stop_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
    }

    /// Signal the job's process group, if it has not been released.
    #[cfg(unix)]
    fn signal_group(&self, signal: nix::sys::signal::Signal) {
        let group = self.group.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pgid) = *group {
            let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid as i32), signal);
        }
    }

    /// Kill every process still in the job's group and forget the group, so a
    /// leader that exited cannot leave orphans behind and nothing signals the
    /// id afterwards. SIGKILL rather than a TERM grace period: the leader is
    /// gone, nobody is waiting on these processes, and keeping the id around
    /// for a grace period would only widen the window in which it could be
    /// reused. Idempotent.
    #[cfg(unix)]
    fn release_group(&self) {
        let mut group = self.group.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pgid) = group.take() {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pgid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }

    /// Stop the job without waiting on its supervisor: kill the whole group now
    /// and record the job as stopped. Used by `Drop`, where no runtime may be
    /// left to run the supervisor, and as `stop`'s backstop.
    fn kill_sync(&self) {
        self.request_stop();
        #[cfg(unix)]
        self.release_group();
        self.settle(BgJobStatus::Stopped);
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

        // Held through spawn and insert so concurrent starts cannot both pass the cap.
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        {
            let running = jobs
                .values()
                .filter(|j| j.status() == BgJobStatus::Running)
                .count();
            ensure!(
                running < MAX_CONCURRENT_JOBS,
                "Maximum of {MAX_CONCURRENT_JOBS} concurrent background jobs reached; stop one with shell_stop first"
            );
            prune_finished(&mut jobs);
        }

        let (mut process, _sandboxed) = sandbox::wrap_shell_command(root, command, sandbox)?;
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
        let logs = Arc::new(Mutex::new(LogRing::new()));
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();

        let job = Arc::new(BgJob {
            id: id.clone(),
            command: command.to_owned(),
            pid,
            started_at: Instant::now(),
            status: watch::Sender::new(BgJobStatus::Running),
            logs: Arc::clone(&logs),
            stop_tx: Mutex::new(Some(stop_tx)),
            #[cfg(unix)]
            group: Mutex::new(pid),
        });

        let info = job.info();
        jobs.insert(id, Arc::clone(&job));
        drop(jobs);

        // Pump stdout and stderr concurrently into the redacted ring buffer.
        let logs_out = Arc::clone(&logs);
        let out_task = tokio::spawn(pump_lines(stdout, logs_out));

        let logs_err = Arc::clone(&logs);
        let err_task = tokio::spawn(pump_lines(stderr, logs_err));

        // Supervise child lifecycle and tear down process group on stop.
        let supervised = Arc::clone(&job);
        tokio::spawn(async move {
            tokio::select! {
                wait_res = child.wait() => {
                    // The leader is reaped: kill whatever it left in the group.
                    #[cfg(unix)]
                    supervised.release_group();
                    let _ = tokio::time::timeout(Duration::from_millis(250), async {
                        let _ = out_task.await;
                        let _ = err_task.await;
                    }).await;
                    let code = wait_res.ok().and_then(|s| s.code());
                    supervised.settle(BgJobStatus::Exited(code));
                }
                _ = &mut stop_rx => {
                    #[cfg(unix)]
                    supervised.signal_group(nix::sys::signal::Signal::SIGTERM);
                    if tokio::time::timeout(Duration::from_millis(250), child.wait()).await.is_err() {
                        let _ = child.start_kill();
                        let _ = tokio::time::timeout(Duration::from_millis(250), child.wait()).await;
                    }
                    #[cfg(unix)]
                    supervised.release_group();
                    out_task.abort();
                    err_task.abort();
                    supervised.settle(BgJobStatus::Stopped);
                }
            }
        });

        Ok(info)
    }

    /// Return status and tailed, secret-redacted logs for background job `id`,
    /// after waiting up to `wait_secs` for it to finish.
    pub async fn logs(
        &self,
        id: &str,
        tail_lines: Option<usize>,
        wait_secs: Option<u64>,
    ) -> Result<String> {
        let job = self.get_job(id)?;
        if let Some(secs) = wait_secs {
            job.wait(Duration::from_secs(secs.min(MAX_WAIT_SECS))).await;
        }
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
        let hint = if info.status == BgJobStatus::Running && wait_secs.is_none() {
            "\n[Still running. If you need it to finish, call shell_logs with wait_secs instead of checking again.]"
        } else {
            ""
        };
        Ok(format!(
            "Job: {} · pid {} · status: {} · elapsed: {}s · total_lines: {}{}\n{}{hint}",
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
    ///
    /// The job's supervisor does the stopping (SIGTERM, then SIGKILL after a
    /// grace period); this waits for it, and kills the group outright if the
    /// supervisor has not finished within a second.
    pub async fn stop(&self, id: &str) -> Result<String> {
        let job = self.get_job(id)?;
        job.request_stop();
        job.wait(STOP_WAIT).await;
        job.kill_sync();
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

/// Feed `reader` into `logs` one line at a time, never buffering more than
/// `MAX_PENDING_LINE` bytes of an unterminated line.
///
/// A line that reaches the cap is flushed as it is, but never in the middle of a
/// multibyte character: an incomplete trailing sequence waits in `pending` for
/// the next chunk. A newline that arrives right after a cap flush ends that
/// line rather than starting an empty one.
async fn pump_lines(mut reader: impl AsyncRead + Unpin, logs: Arc<Mutex<LogRing>>) {
    // One LineRedactor per stream so multi-line PEM blocks and dangling-key
    // secrets stay tracked across lines without interleaving with the other stream.
    let mut redactor = redact::LineRedactor::default();
    // `at_cap` flushes only the complete characters; otherwise all of `pending`.
    let mut flush = |pending: &mut Vec<u8>, at_cap: bool| {
        let len = if at_cap {
            complete_prefix_len(pending)
        } else {
            pending.len()
        };
        let text = String::from_utf8_lossy(&pending[..len]);
        logs.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_line(text.strip_suffix('\r').unwrap_or(&text), &mut redactor);
        pending.drain(..len);
    };
    let mut chunk = [0u8; 8192];
    let mut pending: Vec<u8> = Vec::new();
    // The last flush was forced by the size cap and nothing has been added since.
    let mut capped = false;
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for mut segment in chunk[..n].split_inclusive(|b| *b == b'\n') {
            let terminated = segment.last() == Some(&b'\n');
            if terminated {
                segment = &segment[..segment.len() - 1];
            }
            while !segment.is_empty() {
                let room = MAX_PENDING_LINE - pending.len();
                let (take, rest) = segment.split_at(segment.len().min(room));
                pending.extend_from_slice(take);
                segment = rest;
                capped = false;
                if pending.len() == MAX_PENDING_LINE {
                    flush(&mut pending, true);
                    capped = true;
                }
            }
            if terminated {
                if !(capped && pending.is_empty()) {
                    flush(&mut pending, false);
                }
                capped = false;
            }
        }
    }
    if !pending.is_empty() {
        flush(&mut pending, false);
    }
}

/// Length of the longest prefix of `bytes` that does not end partway through a
/// UTF-8 character. Only the last three bytes can belong to a character that is
/// still arriving; invalid bytes elsewhere decode lossily whatever follows them.
fn complete_prefix_len(bytes: &[u8]) -> usize {
    for start in (bytes.len().saturating_sub(3)..bytes.len()).rev() {
        let width = match bytes[start] {
            0x80..=0xBF => continue,
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => break,
        };
        if bytes.len() - start < width {
            return start;
        }
        break;
    }
    bytes.len()
}

/// What a kept line costs the ring: its text and the `String` holding it, so
/// a flood of empty lines is bounded like one of long ones.
fn line_cost(line: &str) -> usize {
    line.len() + std::mem::size_of::<String>()
}

fn prune_finished(jobs: &mut HashMap<String, Arc<BgJob>>) {
    if jobs.len() < MAX_RETAINED_JOBS {
        return;
    }
    let mut finished: Vec<(String, Instant)> = jobs
        .iter()
        .filter_map(|(id, job)| {
            if job.status() != BgJobStatus::Running {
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
            logs = manager.logs(&info.id, Some(10), None).await.unwrap();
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

    #[tokio::test]
    async fn bg_shell_surfaces_output_from_a_child_that_never_prints_a_newline() {
        let dir = tempfile::tempdir().unwrap();
        let manager = BgShellManager::new();
        let info = manager
            .start(
                dir.path(),
                "head -c 300000 /dev/zero | tr '\\0' a; sleep 30",
                &SandboxPolicy::default(),
            )
            .unwrap();
        let mut logs = String::new();
        for _ in 0..100 {
            logs = manager.logs(&info.id, Some(10), None).await.unwrap();
            if logs.contains("total_lines: 4") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        manager.stop(&info.id).await.unwrap();
        // 300000 bytes flush as four bounded lines, each truncated in the ring.
        assert!(logs.contains("total_lines: 4"), "{logs}");
        assert!(logs.len() < 3 * MAX_SINGLE_LINE, "{}", logs.len());
    }

    #[tokio::test]
    async fn pump_lines_bounds_pending_line_and_strips_carriage_returns() {
        let logs = Arc::new(Mutex::new(LogRing::new()));
        let data = b"a\r\nb\n"
            .iter()
            .copied()
            .chain(std::iter::repeat_n(b'x', 200_000));
        pump_lines(
            std::io::Cursor::new(data.collect::<Vec<u8>>()),
            Arc::clone(&logs),
        )
        .await;
        let ring = logs.lock().unwrap();
        assert_eq!(ring.lines[0], "a");
        assert_eq!(ring.lines[1], "b");
        // 200000 bytes: three full 64 KiB flushes plus the remainder.
        assert_eq!(ring.total_lines, 2 + 4);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_starts_cannot_exceed_the_job_cap() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(BgShellManager::new());
        let handles: Vec<_> = (0..MAX_CONCURRENT_JOBS * 3)
            .map(|_| {
                let manager = Arc::clone(&manager);
                let root = dir.path().to_path_buf();
                tokio::task::spawn_blocking(move || {
                    manager.start(&root, "sleep 30", &SandboxPolicy::default())
                })
            })
            .collect();
        let mut started = 0;
        for handle in handles {
            started += usize::from(handle.await.unwrap().is_ok());
        }
        manager.stop_all_sync();
        assert_eq!(started, MAX_CONCURRENT_JOBS);
    }

    #[tokio::test]
    async fn reaped_job_group_is_never_signalled() {
        let dir = tempfile::tempdir().unwrap();
        let manager = BgShellManager::new();
        let info = manager
            .start(dir.path(), "true", &SandboxPolicy::default())
            .unwrap();
        let job = manager.get_job(&info.id).unwrap();
        for _ in 0..100 {
            if job.group.lock().unwrap().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(job.group.lock().unwrap().is_none(), "pgid kept after reap");
        // Stopping a finished job must not signal anything or change its status.
        manager.stop(&info.id).await.unwrap();
        assert!(matches!(manager.list()[0].status, BgJobStatus::Exited(_)));
    }

    #[tokio::test]
    async fn logs_can_wait_for_the_job_to_finish() {
        let dir = tempfile::tempdir().unwrap();
        let manager = BgShellManager::new();
        let start = |command| {
            manager
                .start(dir.path(), command, &SandboxPolicy::default())
                .unwrap()
                .id
        };
        let short = start("sleep 0.3; echo finished");
        let waited = Instant::now();
        let logs = manager.logs(&short, None, Some(60)).await.unwrap();
        assert!(waited.elapsed() < Duration::from_secs(30));
        assert!(
            logs.contains("exited") && logs.contains("finished"),
            "{logs}"
        );

        // A job that outlasts the wait is reported as still running.
        let long = start("sleep 300");
        let logs = manager.logs(&long, None, Some(1)).await.unwrap();
        assert!(logs.contains("status: running"), "{logs}");
        assert!(!logs.contains("wait_secs"), "{logs}");
        // Only a look that did not wait is told how to.
        let logs = manager.logs(&long, None, None).await.unwrap();
        assert!(logs.contains("wait_secs"), "{logs}");
        manager.stop(&long).await.unwrap();
    }

    #[tokio::test]
    async fn a_line_of_exactly_the_pending_cap_ends_at_its_newline() {
        let logs = Arc::new(Mutex::new(LogRing::new()));
        let mut data = vec![b'a'; MAX_PENDING_LINE];
        data.extend_from_slice(b"\nnext\n\nlast\n");
        pump_lines(std::io::Cursor::new(data), Arc::clone(&logs)).await;
        let ring = logs.lock().unwrap();
        let lines: Vec<&str> = ring.lines.iter().skip(1).map(String::as_str).collect();
        // The empty line is the child's own; the cap flush must not add another.
        assert_eq!(lines, ["next", "", "last"]);
        assert_eq!(ring.total_lines, 4);
    }

    #[tokio::test]
    async fn a_forced_flush_never_splits_a_multibyte_character() {
        let logs = Arc::new(Mutex::new(LogRing::new()));
        // The two bytes of 'é' straddle the cap, and a read boundary.
        let mut data = vec![b'a'; MAX_PENDING_LINE - 1];
        data.extend_from_slice("étail\n".as_bytes());
        pump_lines(std::io::Cursor::new(data), Arc::clone(&logs)).await;
        let ring = logs.lock().unwrap();
        assert_eq!(ring.lines.len(), 2);
        assert_eq!(ring.lines[1], "étail");
        assert!(ring.lines.iter().all(|l| !l.contains('\u{FFFD}')));
    }

    #[test]
    fn complete_prefix_stops_before_an_unfinished_character() {
        assert_eq!(complete_prefix_len(b""), 0);
        assert_eq!(complete_prefix_len(b"abc"), 3);
        assert_eq!(complete_prefix_len("aé".as_bytes()), 3);
        assert_eq!(complete_prefix_len(&"aé".as_bytes()[..2]), 1);
        assert_eq!(complete_prefix_len(&"a€".as_bytes()[..3]), 1);
        assert_eq!(complete_prefix_len(&"a😀".as_bytes()[..4]), 1);
        assert_eq!(complete_prefix_len("a😀".as_bytes()), 5);
        // Invalid bytes are not a character in progress.
        assert_eq!(complete_prefix_len(&[b'a', 0xFF]), 2);
        assert_eq!(complete_prefix_len(&[0xE2, b'a']), 2);
    }

    #[tokio::test]
    async fn processes_a_job_leaves_behind_are_killed_when_its_leader_exits() {
        use nix::{errno::Errno, sys::signal, unistd::Pid};
        let dir = tempfile::tempdir().unwrap();
        let manager = BgShellManager::new();
        let info = manager
            .start(dir.path(), "sleep 300 & echo $!", &SandboxPolicy::default())
            .unwrap();
        let mut orphan = None;
        for _ in 0..200 {
            let logs = manager.logs(&info.id, Some(1), None).await.unwrap();
            orphan = logs
                .lines()
                .last()
                .and_then(|line| line.parse::<i32>().ok())
                .map(Pid::from_raw);
            if orphan.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let orphan = orphan.expect("the job prints the orphan's pid");
        for _ in 0..200 {
            if matches!(manager.list()[0].status, BgJobStatus::Exited(_)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(matches!(manager.list()[0].status, BgJobStatus::Exited(_)));
        let mut gone = false;
        for _ in 0..200 {
            if signal::kill(orphan, None) == Err(Errno::ESRCH) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = signal::kill(orphan, signal::Signal::SIGKILL);
        assert!(gone, "orphan {orphan} outlived its job's leader");
    }

    #[tokio::test]
    async fn pump_lines_uses_per_stream_line_redactor_for_pem_and_dangling_keys() {
        let logs = Arc::new(Mutex::new(LogRing::new()));
        let pem_stream = concat!(
            "before\n",
            "-----BEGIN RSA PRIVATE KEY-----\n",
            "MIIEpAIBAAKCAQEA1234567890secretbody\n",
            "-----END RSA PRIVATE KEY-----\n",
            "db:\n",
            "  password:\n",
            "    hunter2hunter2\n",
            "after\n",
        );
        let other_stream = "unrelated stderr line 1\nunrelated stderr line 2\n";
        tokio::join!(
            pump_lines(
                std::io::Cursor::new(pem_stream.as_bytes().to_vec()),
                Arc::clone(&logs)
            ),
            pump_lines(
                std::io::Cursor::new(other_stream.as_bytes().to_vec()),
                Arc::clone(&logs)
            ),
        );
        let tail = logs.lock().unwrap().tail(50);
        assert!(tail.contains("[REDACTED:PEM_PRIVATE_KEY]"), "{tail}");
        assert!(!tail.contains("MIIEpAIBAAKCAQEA"), "{tail}");
        assert!(!tail.contains("hunter2hunter2"), "{tail}");
        assert!(tail.contains("[REDACTED:SECRET]"), "{tail}");
        assert!(tail.contains("after"), "{tail}");
    }
}
