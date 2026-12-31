//! Bounded subprocess execution, env scrubbing, optional OS sandboxing, secret
//! redaction, spill-to-disk for large outputs, and process-tree ownership.

use crate::{
    security::redact,
    security::sandbox::{self, SandboxPolicy},
    workspace::spill::{self, MAX_SPILL_FILE_BYTES, SPILL_THRESHOLD_BYTES},
};
use anyhow::{Context, Result};
use builder_core::text::excerpt;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt};

const MAX_STREAM_OUTPUT: usize = 12 * 1024;
/// Per-stream raw buffer cap used for spilling full output to disk (2 MiB each).
const MAX_FULL_STREAM_BYTES: usize = MAX_SPILL_FILE_BYTES / 2;

/// Why a shell command failed, and the bounded output captured before it did.
/// Callers can downcast the `anyhow::Error` from `Workspace::execute` to this
/// type to distinguish a launched command with an uncertain result from a
/// command that completed with a failing exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellFailureKind {
    /// The process was launched but did not finish before its deadline. Side
    /// effects may already have happened, so retrying is unsafe by default.
    Timeout,
    /// The process finished and returned a nonzero exit status.
    NonZeroExit,
    /// The process started, but waiting or reading its output failed.
    Incomplete,
}

#[derive(Debug)]
pub struct ShellFailure {
    pub kind: ShellFailureKind,
    pub exit_code: Option<i32>,
    pub output: String,
}

impl std::fmt::Display for ShellFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            ShellFailureKind::Timeout => write!(
                f,
                "Command timed out after launch. It may have produced side effects; inspect the workspace before retrying.\n{}",
                self.output
            ),
            ShellFailureKind::NonZeroExit => write!(
                f,
                "Command exited with status {}.\n{}",
                self.exit_code
                    .map_or_else(|| "unknown".into(), |code| code.to_string()),
                self.output
            ),
            ShellFailureKind::Incomplete => write!(
                f,
                "Command outcome is uncertain after launch; inspect before retrying.\n{}",
                self.output
            ),
        }
    }
}

impl std::error::Error for ShellFailure {}

/// Own the process group for exactly the lifetime of this tool. Cancellation,
/// timeout, and normal completion all clean up non-detached descendants.
///
/// Calling [`Self::release`] immediately after reaping the group leader kills
/// any remaining descendants and disarms the guard so [`Drop`] never signals a
/// recycled PGID.
#[cfg(unix)]
pub(crate) struct ProcessGroup(Option<u32>);

#[cfg(unix)]
impl ProcessGroup {
    pub(crate) fn new(pgid: u32) -> Self {
        Self(Some(pgid))
    }

    /// Kill every process still in the group and disarm the guard so [`Drop`]
    /// will not signal a recycled PGID. Call right after the leader is reaped.
    pub(crate) fn release(&mut self) {
        if let Some(pgid) = self.0.take() {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pgid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }

    /// Send `SIGKILL` to the group without disarming (used before waiting on
    /// the leader to exit so cancellation during the wait still cleans up).
    pub(crate) fn kill_now(&self) {
        if let Some(pgid) = self.0 {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pgid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }

    #[cfg(test)]
    pub(crate) fn is_armed(&self) -> bool {
        self.0.is_some()
    }
}

#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.release();
    }
}

/// Run until the command exits, or until `timeout_secs` when one is given.
/// Cancelling the future kills the process group.
///
/// Child processes run with a scrubbed environment (never inheriting host
/// secrets), optionally inside a `bwrap` sandbox when `sandbox` is enabled,
/// with secret redaction applied to all outputs and automatic spill-to-disk
/// when output exceeds 12 KiB.
pub(super) async fn run(
    root: &Path,
    command: &str,
    timeout_secs: Option<u64>,
    sandbox: &SandboxPolicy,
) -> Result<String> {
    let mut prepared = sandbox::wrap_shell_command_async(root, command, sandbox).await?;
    let process = &mut prepared.command;
    #[cfg(unix)]
    process.process_group(0);
    let mut child = process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    #[cfg(unix)]
    let mut group = ProcessGroup::new(child.id().context("Missing child process ID")?);
    let stdout = child.stdout.take().context("Missing child stdout")?;
    let stderr = child.stderr.take().context("Missing child stderr")?;
    let mut out = Capture::default();
    let mut err = Capture::default();

    let work = async {
        let (status, out_result, err_result) = tokio::join!(
            child.wait(),
            capture(stdout, &mut out),
            capture(stderr, &mut err)
        );
        out_result?;
        err_result?;
        Ok::<_, anyhow::Error>(status?)
    };
    let completed = match timeout_secs {
        Some(secs) => tokio::time::timeout(Duration::from_secs(secs.max(1)), work).await,
        None => Ok(work.await),
    };
    let (status, failure, diagnostic) = match completed {
        Ok(Ok(status)) => {
            #[cfg(unix)]
            group.release();
            (Some(status), None, String::new())
        }
        failure => {
            let _ = child.start_kill();
            #[cfg(unix)]
            {
                // Kill descendants now so inherited pipe handles close and
                // their already captured output remains available.
                group.kill_now();
            }
            // Do not await inherited pipe handles after the deadline. Detached
            // descendants may keep them open, including on non-Unix systems.
            let reaped = matches!(
                tokio::time::timeout(Duration::from_secs(1), child.wait()).await,
                Ok(Ok(_))
            );
            #[cfg(unix)]
            if reaped {
                group.release();
            }
            #[cfg(not(unix))]
            let _ = reaped;
            match failure {
                Err(_) => (None, Some(ShellFailureKind::Timeout), String::new()),
                Ok(Err(error)) => (
                    None,
                    Some(ShellFailureKind::Incomplete),
                    format!("\nCapture/wait error: {error:#}"),
                ),
                Ok(Ok(_)) => unreachable!(),
            }
        }
    };

    let raw_full = format!(
        "stdout:\n{}\nstderr:\n{}{diagnostic}",
        out.full_text(),
        err.full_text()
    );
    let mut inline_output = redact::redact_secrets(&format!(
        "stdout:\n{}\nstderr:\n{}{diagnostic}",
        out.text(),
        err.text()
    ))
    .into_owned();

    // If full output exceeded 12 KiB, spill the complete redacted transcript to
    // `.buildog/tool-outputs/` and attach its artifact path + line count so
    // the model can inspect specific ranges with `read_file`. Note that we
    // keep per-stream bounded head/tail (`out.text()` + `err.text()`) so noisy
    // stdout can never hide stderr tails!
    if raw_full.len() > SPILL_THRESHOLD_BYTES
        && let Ok(Some(spilled)) = spill::maybe_spill(
            root,
            "shell",
            &redact::redact_secrets(&raw_full),
            SPILL_THRESHOLD_BYTES,
            SPILL_THRESHOLD_BYTES,
        )
    {
        if !inline_output.contains("middle truncated") {
            inline_output = spilled.excerpt;
        } else {
            inline_output.push_str(&format!(
                "\n[full output ({} lines, {} bytes) saved to {}; use read_file with start_line/end_line to inspect]",
                spilled.total_lines, spilled.total_bytes, spilled.relative_path
            ));
        }
    }

    if let Some(status) = status {
        if !status.success() {
            return Err(ShellFailure {
                kind: ShellFailureKind::NonZeroExit,
                exit_code: status.code(),
                output: inline_output,
            }
            .into());
        }
        Ok(format!("exit: {status}\n{inline_output}"))
    } else {
        Err(ShellFailure {
            kind: failure.unwrap_or(ShellFailureKind::Incomplete),
            exit_code: None,
            output: inline_output,
        }
        .into())
    }
}

#[derive(Default)]
struct Capture {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    truncated: bool,
    full: Vec<u8>,
    full_truncated: bool,
}

impl Capture {
    fn push(&mut self, bytes: &[u8]) {
        let head_limit = MAX_STREAM_OUTPUT / 2;
        let tail_limit = MAX_STREAM_OUTPUT - head_limit;
        for byte in bytes {
            if self.head.len() < head_limit {
                self.head.push(*byte);
            } else {
                if self.tail.len() == tail_limit {
                    self.truncated = true;
                    self.tail.pop_front();
                }
                self.tail.push_back(*byte);
            }
        }
        if self.full.len() < MAX_FULL_STREAM_BYTES {
            let room = MAX_FULL_STREAM_BYTES - self.full.len();
            let take = room.min(bytes.len());
            self.full.extend_from_slice(&bytes[..take]);
            if take < bytes.len() {
                self.full_truncated = true;
            }
        } else if !bytes.is_empty() {
            self.full_truncated = true;
        }
    }

    fn full_text(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.full).into_owned();
        if self.full_truncated {
            text.push_str("\n[... stream exceeded 2 MiB spill cap ...]");
        }
        text
    }

    fn text(&self) -> String {
        let mut saved = self.head.clone();
        if self.truncated {
            saved.extend_from_slice(b"\n[... middle truncated ...]\n");
        }
        saved.extend(&self.tail);
        // Invalid UTF-8 expands to replacement characters. Bound the rendered
        // text too, so one binary stream cannot consume the other's budget.
        excerpt(
            &String::from_utf8_lossy(&saved),
            MAX_STREAM_OUTPUT,
            "\n[... middle truncated ...]\n",
        )
        .into_owned()
    }
}

async fn capture(mut stream: impl AsyncRead + Unpin, saved: &mut Capture) -> Result<()> {
    let mut buffer = [0; 8192];
    loop {
        let n = stream.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        saved.push(&buffer[..n]);
    }
    Ok(())
}

// Every scenario here drives a POSIX shell, so the module is Unix-only;
// otherwise its helpers are dead code on Windows.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{Action, Workspace};

    fn workspace() -> (tempfile::TempDir, Workspace) {
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(temp.path()).unwrap();
        (temp, workspace)
    }

    fn shell(command: &str, timeout_secs: u64) -> Action {
        Action::Shell {
            command: command.into(),
            timeout_secs: Some(timeout_secs),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn noisy_stdout_does_not_discard_stderr_tail() {
        let (_temp, workspace) = workspace();
        let error = workspace
            .execute(&shell(
                "head -c 40000 /dev/zero | tr '\\000' x; printf CRITICAL_ERROR >&2; exit 7",
                10,
            ))
            .await
            .unwrap_err();
        let failure = error.downcast_ref::<ShellFailure>().unwrap();
        assert_eq!(failure.kind, ShellFailureKind::NonZeroExit);
        assert_eq!(failure.exit_code, Some(7));
        assert!(failure.output.contains("CRITICAL_ERROR"));
        assert!(failure.output.contains("middle truncated"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_is_typed_and_retains_output_from_both_streams() {
        let (_temp, workspace) = workspace();
        let error = workspace
            // The shell exits promptly, while its background process keeps
            // inherited pipes open. Capture remains inside the deadline.
            .execute(&shell(
                "sleep 4 & printf before-timeout; printf diagnostic >&2",
                1,
            ))
            .await
            .unwrap_err();
        let failure = error.downcast_ref::<ShellFailure>().unwrap();
        assert_eq!(failure.kind, ShellFailureKind::Timeout);
        assert_eq!(failure.exit_code, None);
        assert!(failure.output.contains("before-timeout"));
        assert!(failure.output.contains("diagnostic"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nonzero_exit_is_reported_as_failure_with_status() {
        let (_temp, workspace) = workspace();
        let error = workspace
            .execute(&shell("printf failed; exit 7", 10))
            .await
            .unwrap_err();
        let failure = error.downcast_ref::<ShellFailure>().unwrap();
        assert_eq!(failure.kind, ShellFailureKind::NonZeroExit);
        assert_eq!(failure.exit_code, Some(7));
        assert!(failure.output.contains("failed"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_after_one_pipe_closes_does_not_repoll_completed_capture() {
        let (_temp, workspace) = workspace();
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            workspace.execute(&shell(
                "printf saved; exec 1>&-; printf diagnostic >&2; sleep 5",
                1,
            )),
        )
        .await
        .expect("shell deadline must remain bounded")
        .unwrap_err();
        let failure = result.downcast_ref::<ShellFailure>().unwrap();
        assert_eq!(failure.kind, ShellFailureKind::Timeout);
        assert!(failure.output.contains("saved"));
        assert!(failure.output.contains("diagnostic"));
    }

    #[test]
    fn binary_capture_is_bounded_after_utf8_expansion() {
        let mut capture = Capture::default();
        capture.push(&vec![255; MAX_STREAM_OUTPUT * 3]);
        let text = capture.text();
        assert!(text.len() <= MAX_STREAM_OUTPUT);
        assert!(text.contains("middle truncated"));
        let mut small = Capture::default();
        small.push(&vec![b'x'; MAX_STREAM_OUTPUT - 1]);
        assert_eq!(small.text().len(), MAX_STREAM_OUTPUT - 1);
        assert!(!small.text().contains("truncated"));
    }

    #[cfg(unix)]
    #[test]
    fn process_group_release_disarms_guard_idempotently() {
        // Use a harmless nonexistent high PGID so killpg is an ESRCH no-op,
        // verifying that `release` disarms the guard before Drop runs.
        let mut group = ProcessGroup::new(999_999);
        assert!(group.is_armed());
        group.release();
        assert!(!group.is_armed());
        // Calling release a second time and dropping are both safe no-ops.
        group.release();
        assert!(!group.is_armed());
    }
}
