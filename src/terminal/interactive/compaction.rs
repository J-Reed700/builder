use super::driver::poll_full_screen;
use anyhow::{Context, Result};
use builder::terminal::{tui, ui};
use builder_app::agent::{Agent, AgentEvent, SummaryStage};
use builder_config::Config;
use builder_core::domain::execution::ExecutionRepository;
use builder_provider::Endpoint;
use builder_store::Store;

/// How far the summary has got: the fields of `AgentEvent::CompactionProgress`.
#[derive(Clone, Copy, PartialEq)]
struct Progress {
    fraction: f64,
    fragment: usize,
    stage: SummaryStage,
}

/// What the worker has to say. It never writes to the terminal while the
/// composer is up: whoever owns the screen shows this.
struct CompactionState {
    progress: std::sync::Mutex<Progress>,
    notices: std::sync::Mutex<Vec<String>>,
    result: std::sync::Mutex<Option<std::result::Result<bool, String>>>,
}

pub(super) struct CompactionTask {
    state: std::sync::Arc<CompactionState>,
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    cancelled: bool,
    synced: bool,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl CompactionTask {
    /// The composer's status line.
    pub(super) fn status(&self) -> String {
        if let Ok(result) = self.state.result.lock()
            && let Some(result) = result.as_ref()
        {
            return match result {
                Ok(true) => "Compacted · type a message to continue",
                Ok(false) => "Nothing to compact · type a message to continue",
                Err(_) if self.cancelled => "Compaction cancelled · original context kept",
                Err(_) => "Compaction failed · original context kept",
            }
            .into();
        }
        if self.cancelled {
            return "Cancelling compaction…".into();
        }
        self.progress().map_or_else(
            || "Compaction status unavailable".into(),
            |progress| {
                format!(
                    "Compacting · {:.0}% · {} · ctrl+c cancel",
                    (progress.fraction.clamp(0.0, 1.0) * 100.0).round(),
                    ui::summary_stage(progress.fragment, progress.stage)
                )
            },
        )
    }

    fn progress(&self) -> Option<Progress> {
        self.state.progress.lock().ok().map(|progress| *progress)
    }

    /// The finished lines not shown yet.
    pub(super) fn take_notices(&self) -> Vec<String> {
        self.state
            .notices
            .lock()
            .map(|mut notices| std::mem::take(&mut *notices))
            .unwrap_or_default()
    }

    pub(super) fn finished(&self) -> bool {
        self.state
            .result
            .lock()
            .is_ok_and(|result| result.is_some())
    }

    /// Returns `true` once when a finished compaction succeeded and has not
    /// yet been synchronized back into the main `Agent` and `TuiState`.
    pub(super) fn take_finished_success(&mut self) -> bool {
        if self.synced {
            return false;
        }
        let succeeded = self
            .state
            .result
            .lock()
            .is_ok_and(|result| matches!(result.as_ref(), Some(Ok(true))));
        if succeeded {
            self.synced = true;
        }
        succeeded
    }

    pub(super) fn cancel(&mut self) {
        self.cancelled = true;
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
    }

    fn finish(mut self) -> Result<bool> {
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("Compaction worker stopped unexpectedly"))?;
        }
        let result = self
            .state
            .result
            .lock()
            .map_err(|_| anyhow::anyhow!("Compaction result became unavailable"))?
            .take()
            .context("Compaction worker finished without a result")?;
        result.map_err(|error| anyhow::anyhow!(error))
    }
}

impl Drop for CompactionTask {
    fn drop(&mut self) {
        self.cancel();
        if self.finished()
            && let Some(worker) = self.worker.take()
        {
            let _ = worker.join();
        }
    }
}

/// Compact `agent`'s session on a worker thread. A `plain` prompt cannot be
/// redrawn, so there the worker prints its finished lines itself.
pub(super) fn start_compaction(
    agent: &Agent<Endpoint>,
    home: &std::path::Path,
    config: &Config,
    plain: bool,
) -> Result<CompactionTask> {
    let state = std::sync::Arc::new(CompactionState {
        progress: std::sync::Mutex::new(Progress {
            fraction: 0.0,
            fragment: 1,
            stage: SummaryStage::Waiting,
        }),
        notices: std::sync::Mutex::default(),
        result: std::sync::Mutex::new(None),
    });
    let worker_state = state.clone();
    let (cancel, cancelled) = tokio::sync::oneshot::channel();
    let home = home.to_path_buf();
    let config = config.clone();
    let profile = agent.profile.clone();
    let utility = agent
        .utility
        .as_ref()
        .map(|utility| utility.profile.clone());
    let workspace = agent.workspace.clone();
    let session = agent.session.clone();
    let approval = agent.approval;
    let max_rounds = agent.max_rounds;
    let worker = std::thread::Builder::new()
        .name("builder-compaction".into())
        .spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .context("Could not start the compaction runtime")?;
                let mut store = Store::open(&home)?;
                let memory = builder_app::memory::MemoryRuntime::from_config(&config)?;
                let provider = Endpoint::new(profile.clone())?;
                let mut compact_agent =
                    Agent::new(provider, profile, workspace, session, approval, max_rounds)
                        .with_memory(memory);
                compact_agent.route_utility_to(utility)?;
                let event_state = worker_state.clone();
                let session_for_interrupt = compact_agent.session.clone();
                let result = runtime.block_on(async {
                    let mut emit = |event| {
                        if let Some(notice) = ui::compaction_notice(&event) {
                            if plain {
                                eprintln!("\n  {}", ui::theme::muted(&ui::safe(&notice)));
                            } else if let Ok(mut notices) = event_state.notices.lock() {
                                notices.push(notice);
                            }
                        }
                        if let AgentEvent::CompactionProgress {
                            fraction,
                            fragment,
                            stage,
                        } = event
                            && let Ok(mut progress) = event_state.progress.lock()
                        {
                            *progress = Progress {
                                fraction,
                                fragment,
                                stage,
                            };
                        }
                    };
                    let compact = compact_agent.compact(&mut store, &mut emit);
                    tokio::pin!(compact);
                    tokio::select! {
                        result = &mut compact => result,
                        _ = cancelled => Err(anyhow::anyhow!(
                            "Compaction interrupted; original context is intact"
                        )),
                    }
                });
                runtime.shutdown_background();
                if result.is_err() {
                    let _ = store.interrupt_attempts(&session_for_interrupt);
                }
                result
            }));
            let outcome = match outcome {
                Ok(result) => result,
                Err(_) => Err(anyhow::anyhow!(
                    "Compaction worker panicked; original context is intact"
                )),
            };
            if let Ok(mut result) = worker_state.result.lock() {
                *result = Some(outcome.map_err(|error| error.to_string()));
            }
        })?;
    Ok(CompactionTask {
        state,
        cancel: Some(cancel),
        cancelled: false,
        synced: false,
        worker: Some(worker),
    })
}

/// Wait for a compaction with the composer gone, so its progress bar has the
/// terminal to itself. Ctrl+C stops the compaction, as the bar says.
pub(super) async fn wait_for_compaction(
    task: &mut Option<CompactionTask>,
    plain: bool,
) -> Result<bool> {
    let mut task = task
        .take()
        .context("Compaction task disappeared before it finished")?;
    if tui::is_active() {
        wait_full_screen(&mut task).await;
    } else if !task.finished() {
        let mut renderer = (!plain).then(|| ui::Renderer::new(true));
        let mut shown = None;
        let interrupt = tokio::signal::ctrl_c();
        tokio::pin!(interrupt);
        let mut listening = true;
        while !task.finished() {
            if let Some(renderer) = renderer.as_mut() {
                let notices = task.take_notices();
                if !notices.is_empty() {
                    for notice in notices {
                        renderer.notice(&notice);
                    }
                    shown = None;
                }
                let progress = task.progress();
                if progress != shown
                    && let Some(Progress {
                        fraction,
                        fragment,
                        stage,
                    }) = progress
                {
                    renderer.event(AgentEvent::CompactionProgress {
                        fraction,
                        fragment,
                        stage,
                    });
                    shown = progress;
                }
            }
            tokio::select! {
                () = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
                signal = &mut interrupt, if listening => {
                    listening = false;
                    if signal.is_ok() {
                        task.cancel();
                    }
                }
            }
        }
        if let Some(renderer) = renderer.as_mut() {
            renderer.finish();
        }
    }
    for notice in task.take_notices() {
        if tui::is_active() {
            tui::out::notice(ui::safe(&notice));
        } else {
            eprintln!("\n  {}", ui::theme::muted(&ui::safe(&notice)));
        }
    }
    task.finish()
}

/// The full screen has the keyboard, so Ctrl+C arrives as a key there. What is
/// typed meanwhile is kept, as it is during a turn.
async fn wait_full_screen(task: &mut CompactionTask) {
    while !task.finished() {
        for notice in task.take_notices() {
            tui::out::notice(ui::safe(&notice));
        }
        tui::set_compaction(task.progress().map(|progress| {
            let stage = ui::summary_stage(progress.fragment, progress.stage);
            (stage, progress.fraction)
        }));
        if poll_full_screen() {
            task.cancel();
        }
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    }
    tui::set_compaction(None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::post};
    use builder_app::agent::ApprovalMode;
    use builder_config::Profile;
    use builder_core::domain::protocol::{Message, Role};
    use builder_core::domain::session::JournalRepository;
    use builder_core::domain::session::SessionRepository;
    use builder_tools::Workspace;
    use serde_json::{Value, json};
    use std::time::Duration;

    async fn summary_server(delay: Duration) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(_body): Json<Value>| async move {
                tokio::time::sleep(delay).await;
                Json(json!({"choices":[{"index":0,"message":{"role":"assistant",
                    "content":"Handoff: the user asked for a parser refactor; a.rs and b.rs were read."},
                    "finish_reason":"stop"}]}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, task)
    }

    /// A session with `findings` large assistant turns; a follow-up user
    /// message makes the earlier turns "older" context that can be summarized.
    fn agent(home: &std::path::Path, url: &str, findings: usize) -> Agent<Endpoint> {
        let workspace = Workspace::unenforced(home).unwrap();
        let mut store = Store::open(home).unwrap();
        let session = store.create("compaction", "local", home, "system").unwrap();
        store
            .append(&session, &Message::text(Role::User, "Refactor the parser"))
            .unwrap();
        for index in 0..findings {
            store
                .append(
                    &session,
                    &Message::text(
                        Role::Assistant,
                        format!("Finding {index}: {}", "detail ".repeat(400)),
                    ),
                )
                .unwrap();
        }
        if findings > 0 {
            store
                .append(&session, &Message::text(Role::User, "continue"))
                .unwrap();
        }
        let profile = Profile {
            base_url: url.into(),
            model: "test-model".into(),
            stream: false,
            ..Profile::default()
        };
        Agent::new(
            Endpoint::new(profile.clone()).unwrap(),
            profile,
            workspace,
            session,
            ApprovalMode::Trust,
            None,
        )
    }

    async fn settled(task: &CompactionTask) {
        while !task.finished() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn compaction_runs_on_a_worker_thread_and_reports_its_status() {
        let (url, server) = summary_server(Duration::ZERO).await;
        let home = tempfile::tempdir().unwrap();
        let agent = agent(home.path(), &url, 6);
        let before = Store::open(home.path())
            .unwrap()
            .messages(&agent.session)
            .unwrap()
            .len();
        let task = start_compaction(&agent, home.path(), &Config::default(), false).unwrap();
        assert!(task.status().starts_with("Compacting"), "{}", task.status());
        settled(&task).await;
        assert_eq!(task.status(), "Compacted · type a message to continue");
        let mut slot = Some(task);
        assert!(wait_for_compaction(&mut slot, false).await.unwrap());
        assert!(slot.is_none());
        let messages = Store::open(home.path())
            .unwrap()
            .messages(&agent.session)
            .unwrap();
        assert!(messages.len() < before, "{} -> {}", before, messages.len());
        assert!(
            messages
                .iter()
                .any(|m| m.content.as_deref().is_some_and(|t| t.contains("Handoff:"))),
            "the model's handoff is in the active context"
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_short_conversation_has_nothing_to_compact() {
        let (url, server) = summary_server(Duration::ZERO).await;
        let home = tempfile::tempdir().unwrap();
        let agent = agent(home.path(), &url, 0);
        let task = start_compaction(&agent, home.path(), &Config::default(), false).unwrap();
        settled(&task).await;
        assert_eq!(
            task.status(),
            "Nothing to compact · type a message to continue"
        );
        let mut slot = Some(task);
        assert!(!wait_for_compaction(&mut slot, false).await.unwrap());
        server.abort();
    }

    #[tokio::test]
    async fn cancelling_leaves_the_original_context_intact() {
        let (url, server) = summary_server(Duration::from_secs(30)).await;
        let home = tempfile::tempdir().unwrap();
        let agent = agent(home.path(), &url, 6);
        let before = Store::open(home.path())
            .unwrap()
            .messages(&agent.session)
            .unwrap();
        let mut task = start_compaction(&agent, home.path(), &Config::default(), false).unwrap();
        task.cancel();
        task.cancel();
        settled(&task).await;
        assert_eq!(
            task.status(),
            "Compaction cancelled · original context kept"
        );
        let error = task.finish().unwrap_err().to_string();
        assert!(error.contains("Compaction interrupted"), "{error}");
        let after = Store::open(home.path())
            .unwrap()
            .messages(&agent.session)
            .unwrap();
        assert_eq!(
            serde_json::to_value(&after).unwrap(),
            serde_json::to_value(&before).unwrap()
        );
        let mut empty = None;
        assert!(wait_for_compaction(&mut empty, false).await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn dropping_an_active_compaction_task_cancels_promptly_and_worker_exits() {
        let (url, server) = summary_server(Duration::from_secs(30)).await;
        let home = tempfile::tempdir().unwrap();
        let agent = agent(home.path(), &url, 6);
        let task = start_compaction(&agent, home.path(), &Config::default(), false).unwrap();
        let state = std::sync::Arc::clone(&task.state);
        assert!(!task.finished());
        let drop_start = std::time::Instant::now();
        drop(task);
        assert!(
            drop_start.elapsed() < Duration::from_secs(1),
            "Drop must signal cancellation without blocking synchronously"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while state.result.lock().unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "cancelled compaction worker must exit promptly instead of waiting 30s"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        server.abort();
    }

    #[test]
    fn the_status_line_shows_the_detail_and_finished_lines_are_given_once() {
        let task = CompactionTask {
            state: std::sync::Arc::new(CompactionState {
                progress: std::sync::Mutex::new(Progress {
                    fraction: 0.456,
                    fragment: 2,
                    stage: SummaryStage::Reading {
                        processed: 26_900,
                        total: 93_700,
                    },
                }),
                notices: std::sync::Mutex::new(vec![
                    "Compacted · 94.0k tokens → 12.0k tokens".into(),
                ]),
                result: std::sync::Mutex::new(None),
            }),
            cancel: None,
            cancelled: false,
            synced: false,
            worker: None,
        };
        assert_eq!(
            task.status(),
            "Compacting · 46% · part 2 · reading 26.9k of 93.7k prompt tokens · ctrl+c cancel"
        );
        assert_eq!(task.take_notices().len(), 1);
        assert!(task.take_notices().is_empty());
    }

    #[test]
    fn a_compaction_leaves_lines_for_what_happened_and_none_for_progress() {
        let notice = |event| ui::compaction_notice(&event);
        assert_eq!(
            notice(AgentEvent::Compacted {
                before: 94_000,
                after: 12_000,
                context_tokens: 200_000
            })
            .as_deref(),
            Some("Compacted · 94.0k tokens → 12.0k tokens")
        );
        assert_eq!(
            notice(AgentEvent::SummaryRecovery {
                size: 2_000,
                limit: 1_000
            })
            .as_deref(),
            Some("Summary over target (2.0k tokens > 1.0k tokens) · tightening")
        );
        assert_eq!(
            notice(AgentEvent::OutputRecovery {
                budget: 8_000,
                compacting: true,
            })
            .as_deref(),
            Some("Summary hit output limit · retrying with 8.0k tokens")
        );
        assert_eq!(
            notice(AgentEvent::OutputRecovery {
                budget: 8_000,
                compacting: false,
            })
            .as_deref(),
            Some("Response hit output limit · retrying with 8.0k tokens")
        );
        assert_eq!(
            notice(AgentEvent::MemoryNotice("kept".into())).as_deref(),
            Some("kept")
        );
        assert_eq!(
            notice(AgentEvent::Model(builder_provider::Event::Retry {
                delay_ms: 1500,
                reason: "overloaded".into()
            }))
            .as_deref(),
            Some("Retrying (overloaded) in 1.5s")
        );
        assert_eq!(
            notice(AgentEvent::CompactionProgress {
                fraction: 0.5,
                fragment: 1,
                stage: SummaryStage::Waiting
            }),
            None
        );
    }
}
