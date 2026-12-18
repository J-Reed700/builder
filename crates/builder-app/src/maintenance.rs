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
                let setup = (|| -> Result<_> {
                    Ok((
                        MemoryRuntime::from_config(&config)?,
                        IdleExtraction::new(extraction?.as_ref(), &profile, &utility)?,
                        Workspace::read_only(&workspace)?,
                        open_store()?,
                    ))
                })();
                let (memory, extraction, workspace, mut store) = match setup {
                    Ok(setup) => setup,
                    Err(error) => {
                        if let Ok(mut status) = worker_memory_status.lock() {
                            *status = format!("maintenance could not start: {error}");
                        }
                        return;
                    }
                };
                let maintenance = async {
                    let mut code_watch = if profile.pipeline.code_index
                        && profile.pipeline.code_index_background
                        && profile.pipeline.code_index_watch
                    {
                        start_code_watch(workspace.root(), &worker_index_updates)
                    } else {
                        if let Ok(mut state) = worker_index_updates.lock() {
                            *state = IndexUpdateState::PeriodicOnly;
                        }
                        None
                    };
                    // Separate connections let extraction retry
                    // while a large code-vector queue is still being drained.
                    let memory_work = async {
                        let Some(memory) = &memory else {
                            if let Ok(mut status) = worker_memory_status.lock() {
                                *status = "disabled".into();
                            }
                            return;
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
                        loop {
                            let _ = crate::code_index::maintain(
                                &mut code_store,
                                &workspace,
                                memory.as_ref().map(|memory| memory.embeddings()),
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
}
