//! Shared subprocess process-group ownership and bounded kill-and-reap helpers.
//!
//! Reused across foreground shells (`workspace::shell`), background shells
//! (`workspace::bg_shell`), hooks (`extensions::hooks`), LSP sessions
//! (`code::semantic::session`), and stdio MCP clients (`extensions::mcp::client`).

#[cfg(unix)]
use anyhow::Context;
use anyhow::Result;
use std::{process::ExitStatus, time::Duration};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

/// Own a Unix process group for the lifetime of a spawned subprocess.
///
/// Calling [`Self::release`] immediately after reaping the leader kills any
/// remaining descendants and disarms the guard so [`Drop`] never signals a
/// recycled PGID.
#[cfg(unix)]
pub(crate) struct ProcessGroup(Option<u32>);

#[cfg(unix)]
impl ProcessGroup {
    pub(crate) fn new(pgid: u32) -> Self {
        Self(Some(pgid))
    }

    /// Send an arbitrary Unix signal to the process group if still armed.
    pub(crate) fn signal(&self, signal: nix::sys::signal::Signal) {
        if let Some(pgid) = self.0 {
            let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid as i32), signal);
        }
    }

    /// Send `SIGKILL` to the group without disarming (used before waiting on
    /// the leader to exit so cancellation during the wait still cleans up).
    pub(crate) fn kill_now(&self) {
        self.signal(nix::sys::signal::Signal::SIGKILL);
    }

    /// Kill every process still in the group and disarm the guard so [`Drop`]
    /// will not signal a recycled PGID. Call right after the leader is reaped.
    /// Returns whether there was a process left to kill.
    pub(crate) fn release(&mut self) -> bool {
        self.0.take().is_some_and(|pgid| {
            nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pgid as i32),
                nix::sys::signal::Signal::SIGKILL,
            )
            .is_ok()
        })
    }

    /// Force-kill `child` and its entire process group, wait up to `grace` to
    /// reap the leader, and disarm the guard once reaped.
    pub(crate) async fn kill_and_reap(&mut self, child: &mut Child, grace: Duration) -> bool {
        let _ = child.start_kill();
        self.kill_now();
        let reaped = matches!(tokio::time::timeout(grace, child.wait()).await, Ok(Ok(_)));
        if reaped {
            self.release();
        }
        reaped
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

/// Kill `child` (and on Unix its process group) and wait up to `grace` to reap it.
#[cfg(not(unix))]
pub(crate) async fn kill_and_reap_child(child: &mut Child, grace: Duration) -> bool {
    let _ = child.start_kill();
    matches!(tokio::time::timeout(grace, child.wait()).await, Ok(Ok(_)))
}

/// A spawned `tokio::process::Child` paired with its Unix [`ProcessGroup`]
/// guard so cancellation, timeout, or drop always tears down the full process
/// tree without signalling recycled PGIDs.
pub(crate) struct ManagedChild {
    child: Child,
    #[cfg(unix)]
    group: ProcessGroup,
}

impl ManagedChild {
    /// Configure process-group isolation + `kill_on_drop(true)` and spawn `command`.
    pub(crate) fn spawn(command: &mut Command, label: &str) -> Result<Self> {
        Self::spawn_in(command, None, label)
    }

    /// Same as [`Self::spawn`], optionally entering `runtime` while spawning so
    /// the child and its pipes belong to that Tokio runtime.
    pub(crate) fn spawn_in(
        command: &mut Command,
        runtime: Option<&tokio::runtime::Handle>,
        label: &str,
    ) -> Result<Self> {
        command.kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let child = {
            let _owner = runtime.map(tokio::runtime::Handle::enter);
            command.spawn()?
        };
        #[cfg(unix)]
        let group = ProcessGroup::new(
            child
                .id()
                .with_context(|| format!("Missing process ID for {label}"))?,
        );
        #[cfg(not(unix))]
        let _ = label;
        Ok(Self {
            child,
            #[cfg(unix)]
            group,
        })
    }

    pub(crate) fn id(&self) -> Option<u32> {
        self.child.id()
    }

    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub(crate) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    /// Whether the leader process has not exited yet; disarms the process group
    /// automatically if it has already been reaped.
    pub(crate) fn is_alive(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) => {
                #[cfg(unix)]
                self.group.release();
                false
            }
            Err(_) => false,
        }
    }

    /// Wait for the leader process to exit without releasing the process group
    /// yet. Use with [`Self::release_group`] when concurrent pipe captures
    /// should observe descendants holding inherited handles until a deadline.
    pub(crate) async fn wait_leader(&mut self) -> std::io::Result<ExitStatus> {
        self.child.wait().await
    }

    /// Kill any remaining descendants in the process group and disarm the
    /// guard. Returns whether there were any.
    pub(crate) fn release_group(&mut self) -> bool {
        #[cfg(unix)]
        {
            self.group.release()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Wait for the leader process to exit, releasing the process group once reaped.
    pub(crate) async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        let status = self.wait_leader().await?;
        self.release_group();
        Ok(status)
    }

    /// Kill the child and its process group, wait up to `grace` to reap the
    /// leader, and disarm the guard once reaped.
    pub(crate) async fn kill_and_reap(&mut self, grace: Duration) -> bool {
        #[cfg(unix)]
        {
            self.group.kill_and_reap(&mut self.child, grace).await
        }
        #[cfg(not(unix))]
        {
            kill_and_reap_child(&mut self.child, grace).await
        }
    }
}
