//! Idle maintenance between a session's turns, on a thread of its own: memory
//! extraction and embedding ([`MemoryRuntime::idle_pass`]), and keeping the
//! code index current. A frontend starts it when a turn ends, stops it before
//! the next one, and hands in how to open its store.

use crate::agent::Agent;
use crate::memory::{IdleExtraction, MemoryRuntime};
use anyhow::Result;
use builder_config::{Config, Profile};
use builder_core::domain::{
    code_index::CodeIndexRepository, memory::MemoryRepository, usage::UsageRepository,
};
use builder_provider::Endpoint;
use builder_tools::Workspace;

/// Idle maintenance running for one session.
pub struct IdleWorker {
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    stopped: tokio::sync::oneshot::Receiver<()>,
    index_updates: std::sync::Arc<std::sync::Mutex<IndexUpdateState>>,
    memory_status: std::sync::Arc<std::sync::Mutex<String>>,
}

#[derive(Debug, Clone)]
enum IndexUpdateState {
    Starting,
    Watching,
    PeriodicOnly,
    WatchUnavailable(String),
}

impl IdleWorker {
    pub fn memory_status(&self) -> Option<String> {
        self.memory_status.lock().ok().map(|status| status.clone())
    }

    pub fn index_update_description(&self) -> String {
        let state = self
            .index_updates
            .lock()
            .map(|state| state.clone())
            .unwrap_or_else(|_| {
                IndexUpdateState::WatchUnavailable("worker state unavailable".into())
            });
        match state {
            IndexUpdateState::Starting => "background index worker starting".into(),
            IndexUpdateState::Watching => {
                "live filesystem watch + periodic full-scan fallback".into()
            }
            IndexUpdateState::PeriodicOnly => "periodic full scans (watch disabled)".into(),
            IndexUpdateState::WatchUnavailable(error) => {
                format!("periodic full-scan fallback (watch unavailable: {error})")
            }
        }
    }
}

pub fn configured_index_update_mode(profile: &Profile) -> String {
    if !profile.pipeline.code_index_background {
        return "foreground search refresh only".into();
    }
    if profile.pipeline.code_index_watch {
        format!(
            "watch configured at {}ms + full scan {}s; worker idle or paused",
            profile.pipeline.code_index_debounce_ms, profile.pipeline.code_index_refresh_secs
        )
    } else {
        format!(
            "full scan configured every {}s; worker idle or paused",
            profile.pipeline.code_index_refresh_secs
        )
    }
}

fn start_code_watch(
    root: &std::path::Path,
    state: &std::sync::Arc<std::sync::Mutex<IndexUpdateState>>,
) -> Option<crate::code_index::CodeIndexWatch> {
    match crate::code_index::CodeIndexWatch::new(root) {
        Ok(watch) => {
            if let Ok(mut state) = state.lock() {
                *state = IndexUpdateState::Watching;
            }
            Some(watch)
        }
        Err(error) => {
            let text = builder_core::text::one_line(&error.to_string(), 160);
            if let Ok(mut state) = state.lock() {
                *state = IndexUpdateState::WatchUnavailable(text);
            }
            None
        }
    }
}

/// Stop `task` before a turn starts. A worker still inside synchronous work
/// stays owned, so a new one cannot overlap it, until [`reap`] sees it end.
pub async fn stop(task: &mut Option<IdleWorker>) {
    if let Some(mut running) = task.take() {
        if let Some(cancel) = running.cancel.take() {
            let _ = cancel.send(());
        }
        // Cancellation is normally immediate because network and embedding
        // work is awaited. If synchronous capture or SQLite work is still in
        // flight, retain ownership so a replacement worker cannot overlap it.
        if tokio::time::timeout(std::time::Duration::from_millis(100), &mut running.stopped)
            .await
            .is_err()
        {
            *task = Some(running);
        }
    }
}

/// Forget `task` once its thread has ended.
pub fn reap(task: &mut Option<IdleWorker>) {
    let finished = task.as_mut().is_some_and(|running| {
        !matches!(
            running.stopped.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        )
    });
    if finished {
        task.take();
    }
}

/// Start idle maintenance for `agent`'s session, when it has memory or a
/// background code index to keep: extraction on the profile `extraction`
/// names ([`IdleExtraction`]), with stores `open_store` opens on the worker's
/// thread.
pub fn start<S>(
    agent: &Agent<Endpoint>,
    config: &Config,
    extraction: Result<Option<Profile>>,
    open_store: impl Fn() -> Result<S> + Send + 'static,
) -> Option<IdleWorker>
where
    S: MemoryRepository + UsageRepository + CodeIndexRepository + 'static,
{
    if agent.memory.is_none()
        && !(agent.profile.pipeline.code_index && agent.profile.pipeline.code_index_background)
    {
        return None;
    }
    let config = config.clone();
    let profile = agent.profile.clone();
    let utility = agent.utility_profile().clone();
    let workspace = agent.workspace.root().to_path_buf();
    let session = agent.session.clone();
    let (cancel, cancelled) = tokio::sync::oneshot::channel();
    let (stopped, stopped_rx) = tokio::sync::oneshot::channel();
    let index_updates = std::sync::Arc::new(std::sync::Mutex::new(
        if profile.pipeline.code_index && profile.pipeline.code_index_background {
            IndexUpdateState::Starting
        } else {
            IndexUpdateState::PeriodicOnly
        },
    ));
    let worker_index_updates = index_updates.clone();
    let memory_status = std::sync::Arc::new(std::sync::Mutex::new(
        "waiting for idle maintenance".to_string(),
    ));
    let worker_memory_status = memory_status.clone();
    std::thread::Builder::new()
        .name("builder-memory".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                let _ = stopped.send(());
                return;
            };
            runtime.block_on(async move {
                let workspace = match Workspace::read_only(&workspace) {
                    Ok(ws) => ws,
                    Err(error) => {
                        if let Ok(mut status) = worker_memory_status.lock() {
                            *status = format!("maintenance could not start: {error}");
                        }
                        return;
                    }
                };
                // Initialize memory and code-index subsystems independently so
                // a broken/missing extraction profile or disabled memory never
                // prevents background code indexing from running.
                let memory_runtime = MemoryRuntime::from_config(&config);
                let embeddings = memory_runtime
                    .as_ref()
                    .ok()
                    .and_then(|runtime| runtime.as_ref().map(|m| m.embeddings()));
                let maintenance = async {
                    // Separate connections let extraction retry
                    // while a large code-vector queue is still being drained.
                    let memory_work = async {
                        let memory = match &memory_runtime {
                            Ok(Some(memory)) => memory,
                            Ok(None) => {
                                if let Ok(mut status) = worker_memory_status.lock() {
                                    *status = "disabled".into();
                                }
                                return;
                            }
                            Err(error) => {
                                if let Ok(mut status) = worker_memory_status.lock() {
                                    *status = format!("memory unavailable: {error}");
                                }
                                return;
                            }
                        };
                        let extraction = match extraction.and_then(|target| {
                            IdleExtraction::new(target.as_ref(), &profile, &utility)
                        }) {
                            Ok(extraction) => extraction,
                            Err(error) => {
                                if let Ok(mut status) = worker_memory_status.lock() {
                                    *status = format!("memory extraction unavailable: {error}");
                                }
                                return;
                            }
                        };
                        let mut store = match open_store() {
                            Ok(store) => store,
                            Err(error) => {
                                if let Ok(mut status) = worker_memory_status.lock() {
                                    *status = format!("memory store unavailable: {error}");
                                }
                                return;
                            }
                        };
                        loop {
                            let pass = memory
                                .idle_pass(&extraction, &mut store, &session, &workspace)
                                .await;
                            if let Ok(mut status) = worker_memory_status.lock() {
                                *status = pass.to_string();
                            }
                            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                        }
                    };
                    let code_work = async {
                        if !profile.pipeline.code_index || !profile.pipeline.code_index_background {
                            return;
                        }
                        let Ok(mut code_store) = open_store() else {
                            return;
                        };
                        // The system can take seconds to start a watch on a
                        // busy machine, and this thread also runs the memory
                        // work and hears the cancellation.
                        let mut code_watch = if profile.pipeline.code_index_watch {
                            let root = workspace.root().to_path_buf();
                            tokio::task::spawn_blocking(move || {
                                start_code_watch(&root, &worker_index_updates)
                            })
                            .await
                            .ok()
                            .flatten()
                        } else {
                            if let Ok(mut state) = worker_index_updates.lock() {
                                *state = IndexUpdateState::PeriodicOnly;
                            }
                            None
                        };
                        loop {
                            let _ = crate::code_index::maintain(
                                &mut code_store,
                                &workspace,
                                embeddings,
                                &profile.pipeline,
                                code_watch.as_mut(),
                            )
                            .await;
                            if let Some(watch) = &mut code_watch {
                                let _ = watch
                                    .wait(
                                        profile.pipeline.code_index_refresh_secs,
                                        profile.pipeline.code_index_debounce_ms,
                                    )
                                    .await;
                            } else {
                                tokio::time::sleep(std::time::Duration::from_secs(
                                    profile.pipeline.code_index_refresh_secs,
                                ))
                                .await;
                            }
                        }
                    };
                    tokio::join!(biased; memory_work, code_work);
                };
                tokio::select! { _ = cancelled => {}, _ = maintenance => {} }
            });
            runtime.shutdown_background();
            let _ = stopped.send(());
        })
        .ok()?;
    Some(IdleWorker {
        cancel: Some(cancel),
        stopped: stopped_rx,
        index_updates,
        memory_status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_filesystem_watch_is_reported_as_periodic_fallback() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("removed");
        let state = std::sync::Arc::new(std::sync::Mutex::new(IndexUpdateState::Starting));
        assert!(start_code_watch(&missing, &state).is_none());
        let state = state.lock().unwrap().clone();
        assert!(matches!(state, IndexUpdateState::WatchUnavailable(_)));

        let (_cancel, stopped) = tokio::sync::oneshot::channel();
        let task = IdleWorker {
            memory_status: Default::default(),
            cancel: None,
            stopped,
            index_updates: std::sync::Arc::new(std::sync::Mutex::new(state)),
        };
        let description = task.index_update_description();
        assert!(description.contains("periodic full-scan fallback"));
        assert!(description.contains("watch unavailable"));
    }

    #[tokio::test]
    async fn timed_out_maintenance_remains_owned_until_it_stops() {
        let (cancel, mut cancelled) = tokio::sync::oneshot::channel();
        let (stopped_tx, stopped) = tokio::sync::oneshot::channel();
        let mut task = Some(IdleWorker {
            cancel: Some(cancel),
            stopped,
            index_updates: std::sync::Arc::new(std::sync::Mutex::new(IndexUpdateState::Starting)),
            memory_status: Default::default(),
        });

        stop(&mut task).await;
        assert!(task.is_some(), "a live worker must not be detached");
        assert_eq!(cancelled.try_recv(), Ok(()));

        stopped_tx.send(()).unwrap();
        reap(&mut task);
        assert!(task.is_none());
    }

    #[tokio::test]
    async fn broken_extraction_profile_does_not_prevent_background_code_indexing() {
        use crate::agent::ApprovalMode;
        use builder_core::domain::code_index::CodeIndexRepository;
        use builder_store::Store;

        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            "pub fn isolated_maintenance_marker() -> usize { 42 }\n",
        )
        .unwrap();

        let mut profile = Profile::default();
        profile.pipeline.code_index = true;
        profile.pipeline.code_index_background = true;
        profile.pipeline.code_index_watch = false;
        profile.pipeline.code_index_refresh_secs = 60;

        let agent = Agent::new(
            Endpoint::new(profile.clone()).unwrap(),
            profile,
            Workspace::unenforced(dir.path()).unwrap(),
            "maint-session".into(),
            ApprovalMode::Trust,
            None,
        );
        let config = Config::default();
        let home_path = home.path().to_path_buf();
        let worker = start(
            &agent,
            &config,
            Err(anyhow::anyhow!("broken extraction profile")),
            move || Store::open(&home_path),
        )
        .expect("maintenance worker must start when background code_index is enabled");

        let store = Store::open(home.path()).unwrap();
        let ws_key = builder_tools::Workspace::read_only(dir.path())
            .unwrap()
            .root()
            .to_string_lossy()
            .into_owned();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut indexed = false;
        while std::time::Instant::now() < deadline {
            if store
                .code_index_status(&ws_key)
                .ok()
                .flatten()
                .is_some_and(|s| s.files > 0)
            {
                indexed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let mut slot = Some(worker);
        stop(&mut slot).await;
        if let Some(w) = slot.take() {
            let _ = w.stopped.await;
        }
        assert!(
            indexed,
            "background code indexing must succeed even when extraction profile setup fails"
        );
    }
}
