//! The server's operating-system process: whether it is alive, whether a
//! recorded pid is still the server Builder started, and stopping it.

use std::time::{Duration, Instant};

/// The part of the command line that ties a process to the server Builder
/// started on `port`. `LaunchSpec::build_args` writes these arguments together.
#[cfg(unix)]
fn launch_marker(port: u16) -> String {
    format!("--host 127.0.0.1 --port {port} ")
}

/// Whether process `pid` is the server Builder started on `port`, so a pid the
/// system has since given to another program is never signalled. Read from its
/// command line, which a server that no longer answers still has. `None` when
/// the system does not say.
#[cfg(unix)]
pub(crate) fn is_our_server(pid: u32, port: u16, _binary: &std::path::Path) -> Option<bool> {
    Some(command_line(pid)?.contains(&launch_marker(port)))
}

#[cfg(target_os = "linux")]
fn command_line(pid: u32) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(String::from_utf8_lossy(&raw).replace('\0', " "))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn command_line(pid: u32) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Windows shows no command line without elevated queries; the image name
/// settles it when it is the server's own, and a wrapper script leaves it open.
#[cfg(windows)]
pub(crate) fn is_our_server(pid: u32, _port: u16, binary: &std::path::Path) -> Option<bool> {
    let image = binary.file_name()?.to_str()?.to_ascii_lowercase();
    task(pid)?
        .to_ascii_lowercase()
        .contains(&format!("\"{image}\""))
        .then_some(true)
}

/// Check whether OS process `pid` currently exists.
#[cfg(unix)]
pub(crate) fn process_alive(pid: u32) -> bool {
    let Some(target) = target(pid) else {
        return false;
    };
    match nix::sys::signal::kill(target, None) {
        Ok(()) => true,
        Err(nix::errno::Errno::EPERM) => true,
        Err(_) => false,
    }
}

#[cfg(unix)]
fn target(pid: u32) -> Option<nix::unistd::Pid> {
    let raw = i32::try_from(pid).ok().filter(|raw| *raw > 0)?;
    Some(nix::unistd::Pid::from_raw(raw))
}

#[cfg(windows)]
pub(crate) fn process_alive(pid: u32) -> bool {
    pid != 0 && task(pid).is_some_and(|line| line.contains(&format!("\"{pid}\"")))
}

/// What `tasklist` prints for `pid`.
#[cfg(windows)]
fn task(pid: u32) -> Option<String> {
    let output = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Send `signal` to the server and whatever it started: Builder launches it as
/// the leader of its own process group, so a wrapper script's child goes too.
#[cfg(unix)]
fn signal_group(pid: u32, signal: nix::sys::signal::Signal) {
    use nix::sys::signal::{kill, killpg};
    if let Some(target) = target(pid)
        && killpg(target, signal).is_err()
    {
        let _ = kill(target, signal);
    }
}

/// Stop `pid` gracefully: `SIGTERM`, then `SIGKILL` once `grace` has passed.
/// Waits for the process to end and returns whether it did.
#[cfg(unix)]
pub(crate) fn stop_process(pid: u32, grace: Duration) -> bool {
    signal_group(pid, nix::sys::signal::Signal::SIGTERM);
    if ended_within(pid, grace) {
        return true;
    }
    kill_now(pid);
    ended_within(pid, Duration::from_secs(3))
}

#[cfg(windows)]
pub(crate) fn stop_process(pid: u32, grace: Duration) -> bool {
    kill_now(pid);
    ended_within(pid, grace)
}

/// End `pid` without giving it a chance to finish.
#[cfg(unix)]
pub(crate) fn kill_now(pid: u32) {
    signal_group(pid, nix::sys::signal::Signal::SIGKILL);
}

#[cfg(windows)]
pub(crate) fn kill_now(pid: u32) {
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .output();
}

fn ended_within(pid: u32, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        if has_ended(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Whether `pid` runs no more, collected or not.
pub(crate) fn has_ended(pid: u32) -> bool {
    !process_alive(pid) || is_zombie(pid)
}

/// Whether `pid` has ended and only waits for the Builder that started it to
/// collect it: it holds no memory and no port any more.
#[cfg(target_os = "linux")]
fn is_zombie(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn is_zombie(pid: u32) -> bool {
    std::process::Command::new("ps")
        .args(["-o", "state=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|output| output.stdout.trim_ascii_start().starts_with(b"Z"))
}

#[cfg(windows)]
fn is_zombie(_pid: u32) -> bool {
    false
}
