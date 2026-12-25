use anyhow::Result;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::path::Path;

/// Owns the operating-system watcher for as long as background maintenance is
/// alive. The channel has capacity one on purpose: a burst means "refresh the
/// current tree", so retaining every intermediate event would only queue stale
/// work. A periodic full scan remains the recovery path for missed events.
pub struct CodeIndexWatch {
    _watcher: RecommendedWatcher,
    changed: tokio::sync::mpsc::Receiver<()>,
}

impl CodeIndexWatch {
    pub fn new(root: &Path) -> Result<Self> {
        let (sender, changed) = tokio::sync::mpsc::channel(1);
        let root = root.to_path_buf();
        let callback_root = root.clone();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if event_should_refresh(&callback_root, &event) {
                    let _ = sender.try_send(());
                }
            })?;
        watcher.watch(root.as_path(), RecursiveMode::Recursive)?;
        Ok(Self {
            _watcher: watcher,
            changed,
        })
    }

    /// Wait for a source-tree event or the bounded fallback interval. Event
    /// bursts are debounced and drained so one save/build cycle causes one scan.
    /// If the watcher channel closes (watcher dropped or exited), waits out
    /// `refresh_secs` instead of spinning in a 0ms full-scan loop.
    pub async fn wait(&mut self, refresh_secs: u64, debounce_ms: u64) -> bool {
        wait_channel(&mut self.changed, refresh_secs, debounce_ms).await
    }

    pub(super) async fn take_pending(&mut self, debounce_ms: u64) -> bool {
        if self.changed.try_recv().is_err() {
            return false;
        }
        debounce_channel(&mut self.changed, debounce_ms).await;
        true
    }
}

async fn wait_channel(
    changed: &mut tokio::sync::mpsc::Receiver<()>,
    refresh_secs: u64,
    debounce_ms: u64,
) -> bool {
    let sleep = tokio::time::sleep(std::time::Duration::from_secs(refresh_secs));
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
    !relative.components().any(|component| {
        matches!(
            component.as_os_str().to_str(),
            Some(
                ".git"
                    | ".builder"
                    | "target"
                    | "node_modules"
                    | "vendor"
                    | "dist"
                    | "build"
                    | "__pycache__"
            )
        )
    })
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
