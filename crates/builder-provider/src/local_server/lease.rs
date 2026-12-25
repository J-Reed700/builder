//! Which running server a session is using. Each session that talks to a
//! managed server holds a shared lock on that server's lease file; only a
//! caller that can lock it exclusively, so when no session does, may replace
//! the server. The operating system drops the lock with the process, however
//! it ends, so a crashed session never keeps a server reserved.

use anyhow::{Context, Result};
use builder_config::files::lockfile::{lock_contended, private_lock_options};
use fs2::FileExt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a caller that wants to replace a server waits for its lease: a
/// model listing or a session on its way out holds it only for a moment.
const RELEASE_WAIT: Duration = Duration::from_secs(1);

/// A session's hold on the server it uses, released when the last clone drops.
#[derive(Debug, Clone)]
pub(crate) struct Lease(#[allow(dead_code)] Arc<File>);

/// The lease file of the server running as `pid`: one file per server, so a
/// session still holding a stopped one never counts against its successor.
fn path(runtime_dir: &Path, pid: u32) -> PathBuf {
    runtime_dir.join(format!("local-server.{pid}.inuse"))
}

fn open(runtime_dir: &Path, pid: u32) -> Result<File> {
    let path = path(runtime_dir, pid);
    private_lock_options()
        .open(&path)
        .with_context(|| format!("Could not open {}", path.display()))
}

/// Hold the server `pid` for a session. `None` while someone is replacing it;
/// one that only looks whether it is in use is done in a moment.
pub(crate) async fn hold(runtime_dir: &Path, pid: u32) -> Result<Option<Lease>> {
    let file = open(runtime_dir, pid)?;
    for _ in 0..5 {
        match FileExt::try_lock_shared(&file) {
            Ok(()) => return Ok(Some(Lease(Arc::new(file)))),
            Err(error) if lock_contended(&error) => {}
            Err(error) => return Err(error.into()),
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    Ok(None)
}

/// Take the server `pid` away from every session, so none can start using it
/// while it is replaced. `None` when a session is using it.
pub(crate) async fn claim(runtime_dir: &Path, pid: u32) -> Result<Option<File>> {
    let deadline = Instant::now() + RELEASE_WAIT;
    loop {
        if let Some(claimed) = try_claim(runtime_dir, pid)? {
            return Ok(Some(claimed));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn try_claim(runtime_dir: &Path, pid: u32) -> Result<Option<File>> {
    let file = open(runtime_dir, pid)?;
    match FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(file)),
        Err(error) if lock_contended(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Whether a session is using the server `pid`.
pub(crate) fn in_use(runtime_dir: &Path, pid: u32) -> bool {
    path(runtime_dir, pid).exists() && matches!(try_claim(runtime_dir, pid), Ok(None))
}

pub(crate) fn remove(runtime_dir: &Path, pid: u32) {
    let _ = std::fs::remove_file(path(runtime_dir, pid));
}
