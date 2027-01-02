use anyhow::Result;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

const IGNORED_COMPONENTS: &[&str] = &[
    ".git",
    ".buildog",
    "target",
    "node_modules",
    "vendor",
    "dist",
    "build",
    "__pycache__",
];

/// Entry budget for the lightweight mtime fallback that backs up OS watchers
/// when platform daemons (such as macOS `fseventsd`) stall or lag. Larger
/// repositories skip this fallback and rely on the OS watcher plus periodic
/// full scans.
const FALLBACK_ENTRY_BUDGET: usize = 512;
/// Rare enough not to keep an idle computer awake for the whole chat.
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Owns the operating-system watcher for as long as background maintenance is
/// alive. The channel has capacity one on purpose: a burst means "refresh the
/// current tree", so retaining every intermediate event would only queue stale
/// work. A periodic full scan remains the recovery path for missed events.
pub struct CodeIndexWatch {
    _watcher: RecommendedWatcher,
    changed: tokio::sync::mpsc::Receiver<()>,
    root: PathBuf,
    fingerprint: Option<u64>,
}

impl CodeIndexWatch {
    pub fn new(root: &Path) -> Result<Self> {
        let (sender, changed) = tokio::sync::mpsc::channel(1);
        let root = dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let callback_root = root.clone();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if event_should_refresh(&callback_root, &event) {
                    let _ = sender.try_send(());
                }
            })?;
        watcher.watch(root.as_path(), RecursiveMode::Recursive)?;
        let fingerprint = tree_fingerprint(&root);
        Ok(Self {
            _watcher: watcher,
            changed,
            root,
            fingerprint,
        })
    }

    /// Wait for a source-tree event or the bounded fallback interval. Event
    /// bursts are debounced and drained so one save/build cycle causes one scan.
    /// If the watcher channel closes (watcher dropped or exited), waits out
    /// `refresh_secs` instead of spinning in a 0ms full-scan loop.
    pub async fn wait(&mut self, refresh_secs: u64, debounce_ms: u64) -> bool {
        wait_with_fallback(
            &mut self.changed,
            &self.root,
            &mut self.fingerprint,
            refresh_secs,
            debounce_ms,
        )
        .await
    }

    pub(super) async fn take_pending(&mut self, debounce_ms: u64) -> bool {
        let triggered = self.changed.try_recv().is_ok()
            || self
                .fingerprint
                .is_some_and(|prev| tree_fingerprint(&self.root).is_some_and(|cur| cur != prev));
        if !triggered {
            return false;
        }
        debounce_channel(&mut self.changed, debounce_ms).await;
        if self.fingerprint.is_some() {
            self.fingerprint = tree_fingerprint(&self.root);
        }
        true
    }
}

async fn wait_with_fallback(
    changed: &mut tokio::sync::mpsc::Receiver<()>,
    root: &Path,
    fingerprint: &mut Option<u64>,
    refresh_secs: u64,
    debounce_ms: u64,
) -> bool {
    let sleep = tokio::time::sleep(Duration::from_secs(refresh_secs));
    tokio::pin!(sleep);
    let mut poll = tokio::time::interval(FALLBACK_POLL_INTERVAL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // First tick fires immediately; consume it so we only inspect after one interval.
    poll.tick().await;
    loop {
        tokio::select! {
            () = &mut sleep => {
                if fingerprint.is_some() {
                    *fingerprint = tree_fingerprint(root);
                }
                return false;
            }
            event = changed.recv() => {
                if event.is_some() {
                    debounce_channel(changed, debounce_ms).await;
                    if fingerprint.is_some() {
                        *fingerprint = tree_fingerprint(root);
                    }
                    return true;
                }
                // Watcher exited: wait out the fallback interval rather than
                // spinning in a tight 0ms full-scan loop.
                sleep.await;
                return false;
            }
            _ = poll.tick(), if fingerprint.is_some() => {
                match tree_fingerprint(root) {
                    None => *fingerprint = None,
                    Some(current) if Some(current) != *fingerprint => {
                        debounce_channel(changed, debounce_ms).await;
                        *fingerprint = tree_fingerprint(root);
                        return true;
                    }
                    Some(_) => {}
                }
            }
        }
    }
}

#[cfg(test)]
async fn wait_channel(
    changed: &mut tokio::sync::mpsc::Receiver<()>,
    refresh_secs: u64,
    debounce_ms: u64,
) -> bool {
    let sleep = tokio::time::sleep(Duration::from_secs(refresh_secs));
    tokio::pin!(sleep);
    tokio::select! {
        () = &mut sleep => false,
        event = changed.recv() => {
            if event.is_some() {
                debounce_channel(changed, debounce_ms).await;
                true
            } else {
                // Watcher exited: wait out the fallback interval rather than
                // spinning in a tight 0ms full-scan loop.
                sleep.await;
                false
            }
        }
    }
}

fn is_ignored_component(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|segment| IGNORED_COMPONENTS.contains(&segment))
}

/// Compute a deterministic, bounded metadata fingerprint of non-ignored entries
/// under `root`. Returns `None` once the workspace exceeds `FALLBACK_ENTRY_BUDGET`.
fn tree_fingerprint(root: &Path) -> Option<u64> {
    let mut stack = vec![root.to_path_buf()];
    let mut entries: Vec<(PathBuf, bool, u64, u64, u32)> = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read_dir.flatten() {
            let name = entry.file_name();
            if is_ignored_component(&name) {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            entries.reserve(1);
            if entries.len() >= FALLBACK_ENTRY_BUDGET {
                return None;
            }
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            let (size, secs, nanos) = entry
                .metadata()
                .ok()
                .map(|meta| {
                    let modified = meta
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .unwrap_or_default();
                    (meta.len(), modified.as_secs(), modified.subsec_nanos())
                })
                .unwrap_or((0, 0, 0));
            let is_dir = file_type.is_dir();
            entries.push((rel, is_dir, size, secs, nanos));
            if is_dir {
                stack.push(path);
            }
        }
    }
    entries.sort_unstable();
    let mut hasher = DefaultHasher::new();
    entries.hash(&mut hasher);
    Some(hasher.finish())
}

async fn debounce_channel(changed: &mut tokio::sync::mpsc::Receiver<()>, debounce_ms: u64) {
    tokio::time::sleep(std::time::Duration::from_millis(debounce_ms)).await;
    while changed.try_recv().is_ok() {}
}

fn event_should_refresh(root: &Path, event: &notify::Result<notify::Event>) -> bool {
    let Ok(event) = event else {
        // Treat watcher errors (e.g. queue overflow) as a dirty signal so the
        // index performs a rescan instead of silently missing changes.
        return true;
    };
    if matches!(event.kind, notify::EventKind::Access(_)) {
        return false;
    }
    event.need_rescan() || event.paths.iter().any(|path| should_refresh(root, path))
}

pub(super) fn should_refresh(root: &Path, path: &Path) -> bool {
    let relative = path.strip_prefix(root).unwrap_or(path);
    !relative
        .components()
        .any(|component| is_ignored_component(component.as_os_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::{
        Event, EventKind,
        event::{AccessKind, AccessMode, CreateKind, ModifyKind},
    };
    use std::path::PathBuf;

    #[test]
    fn access_events_are_ignored_and_errors_force_rescan() {
        let root = Path::new("/repo");
        let src = PathBuf::from("/repo/src/lib.rs");

        let access = Event::new(EventKind::Access(AccessKind::Read)).add_path(src.clone());
        assert!(!event_should_refresh(root, &Ok(access)));

        let access_open =
            Event::new(EventKind::Access(AccessKind::Open(AccessMode::Read))).add_path(src.clone());
        assert!(!event_should_refresh(root, &Ok(access_open)));

        let modify = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(src);
        assert!(event_should_refresh(root, &Ok(modify)));

        let ignored_dir = Event::new(EventKind::Create(CreateKind::File))
            .add_path(PathBuf::from("/repo/target/debug/out"));
        assert!(!event_should_refresh(root, &Ok(ignored_dir)));

        let err: notify::Result<Event> = Err(notify::Error::generic("queue overflow"));
        assert!(event_should_refresh(root, &err));
    }

    #[tokio::test]
    async fn closed_watcher_channel_sleeps_instead_of_spinning() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(1);
        drop(tx);
        let start = std::time::Instant::now();
        // With 1s refresh interval, waiting on a closed channel must not return
        // immediately in 0ms.
        let woke = wait_channel(&mut rx, 1, 10).await;
        assert!(!woke);
        assert!(
            start.elapsed() >= std::time::Duration::from_millis(800),
            "closed watcher channel returned too quickly: {:?}",
            start.elapsed()
        );
    }
}
