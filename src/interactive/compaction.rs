use anyhow::{Context, Result, bail};
use builder::{
    agent::{Agent, AgentEvent, undo::UndoManager},
    ui,
};
use builder_core::{config::Config, store::Store};
use builder_provider::Endpoint;

struct CompactionState {
    status: std::sync::Mutex<String>,
    result: std::sync::Mutex<Option<std::result::Result<bool, String>>>,
}

pub(super) struct CompactionTask {
    state: std::sync::Arc<CompactionState>,
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl CompactionTask {
    pub(super) fn status(&self) -> String {
        self.state
            .status
            .lock()
            .map(|status| status.clone())
            .unwrap_or_else(|_| "Compaction status unavailable".into())
    }

    fn finished(&self) -> bool {
        self.state
            .result
            .lock()
            .is_ok_and(|result| result.is_some())
    }

    pub(super) fn cancel(&mut self) {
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

pub(super) fn start_compaction(
    agent: &Agent<Endpoint>,
    home: &std::path::Path,
    config: &Config,
) -> Result<CompactionTask> {
    let state = std::sync::Arc::new(CompactionState {
        status: std::sync::Mutex::new("Compacting context · enter a message to queue it".into()),
        result: std::sync::Mutex::new(None),
    });
    let worker_state = state.clone();
    let (cancel, cancelled) = tokio::sync::oneshot::channel();
    let home = home.to_path_buf();
    let config = config.clone();
    let profile = agent.profile.clone();
    let workspace = agent.workspace.clone();
    let session = agent.session.clone();
    let approval = agent.approval;
    let max_rounds = agent.max_rounds;
    let calibration = agent.calibration.clone();
    let worker = std::thread::Builder::new()
        .name("builder-compaction".into())
        .spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .context("Could not start the compaction runtime")?;
                let mut store = Store::open(&home)?;
                let memory = builder::memory::MemoryRuntime::from_config(&config)?;
                let provider = Endpoint::new(profile.clone())?;
                let compact_agent = Agent {
                    extensions: None,
                    provider,
                    memory,
                    profile,
                    workspace,
                    session,
                    approval,
                    max_rounds,
                    calibration,
                };
                let event_state = worker_state.clone();
                let session_for_interrupt = compact_agent.session.clone();
                let mut renderer = ui::Renderer::new(true);
                let result = runtime.block_on(async {
                    let mut emit = |event| {
                        if let Some(status) = compaction_event_status(&event)
                            && let Ok(mut current) = event_state.status.lock()
                        {
                            *current = status;
                        }
                        renderer.event(event);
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
                renderer.finish();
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
            let status = match &outcome {
                Ok(true) => {
                    "Context compacted · originals searchable · enter a message to queue it"
                        .to_owned()
                }
                Ok(false) => "No older context to compact · enter a message to queue it".to_owned(),
                Err(_) => {
                    "Compaction failed · original context intact · enter a message to queue it"
                        .to_owned()
                }
            };
            if let Ok(mut current) = worker_state.status.lock() {
                *current = status;
            }
            if let Ok(mut result) = worker_state.result.lock() {
                *result = Some(outcome.map_err(|error| error.to_string()));
            }
        })?;
    Ok(CompactionTask {
        state,
        cancel: Some(cancel),
        worker: Some(worker),
    })
}

fn compaction_event_status(event: &AgentEvent) -> Option<String> {
    match event {
        AgentEvent::Compacting { .. } => {
            Some("Compacting context · enter a message to queue it".into())
        }
        AgentEvent::CompactionProgress { fraction, .. } => Some(format!(
            "Compacting context · {:.0}% · enter a message to queue it",
            (fraction.clamp(0.0, 1.0) * 100.0).round()
        )),
        AgentEvent::SummaryRecovery { .. } => {
            Some("Tightening context summary · enter a message to queue it".into())
        }
        AgentEvent::OutputRecovery { .. } => {
            Some("Retrying context summary · enter a message to queue it".into())
        }
        AgentEvent::MemoryNotice(note) => {
            Some(format!("Compacting context · {}", one_line(note, 120)))
        }
        AgentEvent::Compacted { .. } => {
            Some("Context compacted · originals searchable · enter a message to queue it".into())
        }
        _ => None,
    }
}

fn one_line(text: &str, limit: usize) -> String {
    let mut text = text.replace(['\r', '\n'], " ");
    if text.len() > limit {
        text.truncate(text.floor_char_boundary(limit));
        text.push('…');
    }
    text
}

pub(super) async fn wait_for_compaction(task: &mut Option<CompactionTask>) -> Result<bool> {
    while task.as_ref().is_some_and(|task| !task.finished()) {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    task.take()
        .context("Compaction task disappeared before it finished")?
        .finish()
}

/// Parse `/rewind [--keep-files]`. Returns `keep_files`.
pub(super) fn parse_rewind_args(command: &str) -> Result<bool> {
    let rest = command.strip_prefix("/rewind").unwrap_or("").trim();
    match rest {
        "" => Ok(false),
        "--keep-files" => Ok(true),
        other => bail!("Unknown /rewind option {other:?}. Usage: /rewind [--keep-files]"),
    }
}

/// Parse `/undo [n]`. Defaults to 1 turn.
pub(super) fn parse_undo_args(command: &str) -> Result<usize> {
    let rest = command.strip_prefix("/undo").unwrap_or("").trim();
    if rest.is_empty() {
        return Ok(1);
    }
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 1 {
        bail!("Usage: /undo [n] (where n is a positive integer number of turns)");
    }
    let turns: usize = parts[0]
        .parse()
        .ok()
        .filter(|&n| n >= 1)
        .context("Usage: /undo [n] (where n is a positive integer number of turns)")?;
    Ok(turns)
}

/// Handle `/rewind [--keep-files]`: restores tracked workspace files by default
/// (opt out with `--keep-files`) and restores the previous prompt into the composer.
pub(super) fn handle_rewind_command(
    command: &str,
    agent: &Agent<Endpoint>,
    store: &mut Store,
    editor: &mut builder::input::Composer,
) -> Result<()> {
    let keep_files = parse_rewind_args(command)?;
    let outcome = UndoManager::new(&agent.workspace).undo_turns(
        store,
        &agent.session,
        1,
        !keep_files,
        true,
    )?;
    editor.set_draft(&outcome.prompt)?;
    if keep_files {
        println!(
            "Last turn archived; previous message restored for editing. Enter sends it. Workspace changes were kept (--keep-files). View originals with /history archived."
        );
    } else if outcome.files.is_empty() {
        println!(
            "Last turn archived; previous message restored for editing. Enter sends it. View originals with /history archived."
        );
    } else {
        println!(
            "Last turn archived; previous message restored for editing. Enter sends it. {} View originals with /history archived.",
            outcome.files.format_summary()
        );
    }
    for warning in &outcome.files.warnings {
        eprintln!("  Warning: {}", ui::safe(warning));
    }
    if outcome.uncertain > 0 {
        eprintln!(
            "An interrupted tool has an uncertain outcome. Inspect the workspace before sending the revised message."
        );
    }
    Ok(())
}

/// Handle `/undo [n]`: restores tracked workspace files from the last `n` turns
/// (default 1) and archives those conversation turns cleanly.
pub(super) fn handle_undo_command(
    command: &str,
    agent: &Agent<Endpoint>,
    store: &mut Store,
) -> Result<()> {
    let turns = parse_undo_args(command)?;
    let outcome =
        UndoManager::new(&agent.workspace).undo_turns(store, &agent.session, turns, true, false)?;
    let label = if outcome.turns_undone == 1 {
        "last turn".to_owned()
    } else {
        format!("last {} turns", outcome.turns_undone)
    };
    println!(
        "Undid {label}. {} View originals with /history archived.",
        outcome.files.format_summary()
    );
    for warning in &outcome.files.warnings {
        eprintln!("  Warning: {}", ui::safe(warning));
    }
    if outcome.uncertain > 0 {
        eprintln!(
            "An interrupted tool has an uncertain outcome. Inspect the workspace before continuing."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::post};
    use builder::agent::{ApprovalMode, SummaryStage};
    use builder_core::{
        config::Profile,
        protocol::{Message, Role},
    };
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
        let workspace = Workspace::new(home).unwrap();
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
        Agent {
            extensions: None,
            provider: Endpoint::new(profile.clone()).unwrap(),
            memory: None,
            profile,
            workspace,
            session,
            approval: ApprovalMode::Trust,
            max_rounds: None,
            calibration: Default::default(),
        }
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
        let task = start_compaction(&agent, home.path(), &Config::default()).unwrap();
        assert!(
            task.status().starts_with("Compacting context"),
            "{}",
            task.status()
        );
        settled(&task).await;
        assert_eq!(
            task.status(),
            "Context compacted · originals searchable · enter a message to queue it"
        );
        let mut slot = Some(task);
        assert!(wait_for_compaction(&mut slot).await.unwrap());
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
        let task = start_compaction(&agent, home.path(), &Config::default()).unwrap();
        settled(&task).await;
        assert_eq!(
            task.status(),
            "No older context to compact · enter a message to queue it"
        );
        let mut slot = Some(task);
        assert!(!wait_for_compaction(&mut slot).await.unwrap());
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
        let mut task = start_compaction(&agent, home.path(), &Config::default()).unwrap();
        task.cancel();
        task.cancel();
        settled(&task).await;
        assert_eq!(
            task.status(),
            "Compaction failed · original context intact · enter a message to queue it"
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
        assert!(wait_for_compaction(&mut empty).await.is_err());
        server.abort();
    }

    #[test]
    fn status_lines_follow_compaction_events() {
        let status = |event| compaction_event_status(&event);
        assert_eq!(
            status(AgentEvent::Compacting {
                before: 1,
                context_tokens: 2
            })
            .as_deref(),
            Some("Compacting context · enter a message to queue it")
        );
        assert_eq!(
            status(AgentEvent::CompactionProgress {
                fraction: 0.456,
                fragment: 1,
                stage: SummaryStage::Waiting
            })
            .as_deref(),
            Some("Compacting context · 46% · enter a message to queue it")
        );
        assert_eq!(
            status(AgentEvent::CompactionProgress {
                fraction: 2.0,
                fragment: 1,
                stage: SummaryStage::Waiting
            })
            .as_deref(),
            Some("Compacting context · 100% · enter a message to queue it")
        );
        assert_eq!(
            status(AgentEvent::SummaryRecovery { size: 2, limit: 1 }).as_deref(),
            Some("Tightening context summary · enter a message to queue it")
        );
        assert_eq!(
            status(AgentEvent::OutputRecovery { budget: 1 }).as_deref(),
            Some("Retrying context summary · enter a message to queue it")
        );
        assert_eq!(
            status(AgentEvent::MemoryNotice("line one\nline two".into())).as_deref(),
            Some("Compacting context · line one line two")
        );
        let long = status(AgentEvent::MemoryNotice("x".repeat(200))).unwrap();
        assert!(long.ends_with('…'), "{long}");
        assert!(long.len() <= "Compacting context · ".len() + 120 + '…'.len_utf8());
        assert_eq!(
            status(AgentEvent::Compacted {
                before: 2,
                after: 1,
                context_tokens: 4
            })
            .as_deref(),
            Some("Context compacted · originals searchable · enter a message to queue it")
        );
        assert_eq!(
            status(AgentEvent::ToolStarted {
                name: "shell".into(),
                detail: "ls".into()
            }),
            None
        );
    }

    #[test]
    fn one_line_flattens_and_truncates_on_char_boundaries() {
        assert_eq!(one_line("a\r\nb", 10), "a  b");
        assert_eq!(one_line("short", 5), "short");
        assert_eq!(one_line(&"é".repeat(10), 7), format!("{}…", "é".repeat(3)));
    }

    #[test]
    fn parse_rewind_and_undo_args_validate_flags_and_counts() {
        assert!(!parse_rewind_args("/rewind").unwrap());
        assert!(parse_rewind_args("/rewind --keep-files").unwrap());
        assert!(parse_rewind_args("/rewind --unknown").is_err());

        assert_eq!(parse_undo_args("/undo").unwrap(), 1);
        assert_eq!(parse_undo_args("/undo 3").unwrap(), 3);
        assert!(parse_undo_args("/undo 0").is_err());
        assert!(parse_undo_args("/undo -1").is_err());
        assert!(parse_undo_args("/undo abc").is_err());
        assert!(parse_undo_args("/undo 1 2").is_err());
    }

    #[tokio::test]
    async fn rewind_restores_files_by_default_and_keep_files_preserves_disk() {
        use builder_core::store::TurnFileCheckpointInput;
        use builder_tools::Action;

        let home = tempfile::tempdir().unwrap();
        let workspace_dir = tempfile::tempdir().unwrap();
        std::fs::write(workspace_dir.path().join("note.txt"), "original\n").unwrap();

        let workspace = Workspace::new(workspace_dir.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("rewind-cmd", "local", workspace_dir.path(), "system")
            .unwrap();
        let profile = Profile {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "test".into(),
            ..Profile::default()
        };
        let agent = Agent {
            calibration: Default::default(),
            extensions: None,
            provider: Endpoint::new(profile.clone()).unwrap(),
            memory: None,
            profile,
            workspace: workspace.clone(),
            session: session.clone(),
            approval: ApprovalMode::Trust,
            max_rounds: None,
        };

        // Turn 1: edit note.txt
        store
            .append(&session, &Message::text(Role::User, "first edit"))
            .unwrap();
        let t1 = store.latest_user_seq(&session).unwrap();
        workspace
            .inspect(&Action::ReadFile {
                path: "note.txt".into(),
                start_line: None,
                end_line: None,
            })
            .unwrap();
        workspace
            .execute(&Action::EditFile {
                path: "note.txt".into(),
                old: "original".into(),
                new: "turn1".into(),
            })
            .await
            .unwrap();
        for rec in workspace.take_mutations() {
            store
                .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                    session_id: &session,
                    turn_id: t1,
                    path: &rec.relative_path,
                    existed: rec.existed,
                    backup_path: rec.backup_path.as_deref(),
                    before_sha256: rec.before_sha256.as_deref(),
                    after_sha256: Some(&rec.after_sha256),
                })
                .unwrap();
        }
        store
            .append(&session, &Message::text(Role::Assistant, "ok 1"))
            .unwrap();

        // Turn 2: edit note.txt again
        store
            .append(&session, &Message::text(Role::User, "second edit"))
            .unwrap();
        let t2 = store.latest_user_seq(&session).unwrap();
        workspace
            .execute(&Action::EditFile {
                path: "note.txt".into(),
                old: "turn1".into(),
                new: "turn2".into(),
            })
            .await
            .unwrap();
        for rec in workspace.take_mutations() {
            store
                .record_turn_file_checkpoint(&TurnFileCheckpointInput {
                    session_id: &session,
                    turn_id: t2,
                    path: &rec.relative_path,
                    existed: rec.existed,
                    backup_path: rec.backup_path.as_deref(),
                    before_sha256: rec.before_sha256.as_deref(),
                    after_sha256: Some(&rec.after_sha256),
                })
                .unwrap();
        }
        store
            .append(&session, &Message::text(Role::Assistant, "ok 2"))
            .unwrap();

        // `/rewind --keep-files` archives turn 2, restores draft, leaves disk at "turn2\n".
        let mut editor = builder::input::Composer::default();
        handle_rewind_command("/rewind --keep-files", &agent, &mut store, &mut editor).unwrap();
        assert_eq!(
            store.composer_draft(&session).unwrap().as_deref(),
            Some("second edit")
        );
        assert_eq!(
            std::fs::read_to_string(workspace_dir.path().join("note.txt")).unwrap(),
            "turn2\n"
        );

        // Default `/rewind` archives turn 1 and restores note.txt back to "original\n".
        handle_rewind_command("/rewind", &agent, &mut store, &mut editor).unwrap();
        assert_eq!(
            store.composer_draft(&session).unwrap().as_deref(),
            Some("first edit")
        );
        assert_eq!(
            std::fs::read_to_string(workspace_dir.path().join("note.txt")).unwrap(),
            "original\n"
        );
    }
}
