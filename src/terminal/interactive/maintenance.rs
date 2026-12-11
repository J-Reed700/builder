use anyhow::Result;
use builder_app::agent::Agent;
use builder_config::{Config, Profile};
use builder_provider::Endpoint;
use builder_store::Store;
use builder_tools::Workspace;

pub(super) struct MemoryTask {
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

impl MemoryTask {
    pub(super) fn memory_status(&self) -> Option<String> {
        self.memory_status.lock().ok().map(|status| status.clone())
    }

    pub(super) fn index_update_description(&self) -> String {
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

pub(super) fn configured_index_update_mode(profile: &Profile) -> String {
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
) -> Option<builder_app::code_index::CodeIndexWatch> {
    match builder_app::code_index::CodeIndexWatch::new(root) {
        Ok(watch) => {
            if let Ok(mut state) = state.lock() {
                *state = IndexUpdateState::Watching;
            }
            Some(watch)
        }
        Err(error) => {
            let mut text = error.to_string().replace(['\r', '\n'], " ");
            text.truncate(text.floor_char_boundary(160));
            if let Ok(mut state) = state.lock() {
                *state = IndexUpdateState::WatchUnavailable(text);
            }
            None
        }
    }
}

pub(super) async fn stop_memory_task(task: &mut Option<MemoryTask>) {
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

pub(super) fn reap_memory_task(task: &mut Option<MemoryTask>) {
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

pub(super) fn start_memory_task(
    agent: &Agent<Endpoint>,
    home: &std::path::Path,
    config: &Config,
    extraction: Result<Option<Profile>>,
) -> Option<MemoryTask> {
    if agent.memory.is_none()
        && !(agent.profile.pipeline.code_index && agent.profile.pipeline.code_index_background)
    {
        return None;
    }
    let home = home.to_path_buf();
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
                    let named = extraction?;
                    let (extraction_profile, separate_endpoint) =
                        builder_app::memory::resolve_extraction_profile(
                            named.as_ref(),
                            &profile,
                            &utility,
                        )?;
                    let extraction_profile = extraction_profile.clone();
                    Ok((
                        builder_app::memory::MemoryRuntime::from_config(&config)?,
                        builder_app::memory::MemoryRuntime::extraction_provider(&extraction_profile)?,
                        extraction_profile,
                        separate_endpoint,
                        Workspace::read_only(&workspace)?,
                        Store::open(&home)?,
                    ))
                })();
                let (
                    memory,
                    provider,
                    extraction_profile,
                    separate_endpoint,
                    workspace,
                    mut store,
                ) = match setup {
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
                            let guard = builder_app::memory::check_idle_extraction_guard(
                                &provider,
                                &extraction_profile,
                                separate_endpoint,
                            )
                            .await;
                            let next_status = if guard.should_extract() {
                                match memory
                                    .maintain(
                                        &provider,
                                        &mut store,
                                        &session,
                                        &workspace,
                                        &extraction_profile,
                                    )
                                    .await
                                {
                                    Ok(()) => "idle pass complete; no extraction error".into(),
                                    Err(error) => {
                                        format!("maintenance failed; will retry: {error}")
                                    }
                                }
                            } else {
                                memory.maintain_index(&mut store, &workspace).await;
                                format!(
                                    "idle LLM extraction deferred ({}); indexing complete",
                                    guard.reason()
                                )
                            };
                            if let Ok(mut status) = worker_memory_status.lock() {
                                *status = next_status;
                            }
                            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                        }
                    };
                    let code_work = async {
                        if !profile.pipeline.code_index || !profile.pipeline.code_index_background {
                            return;
                        }
                        let Ok(mut code_store) = Store::open(&home) else {
                            return;
                        };
                        loop {
                            let _ = builder_app::code_index::maintain(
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
    Some(MemoryTask {
        cancel: Some(cancel),
        stopped: stopped_rx,
        index_updates,
        memory_status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_app::agent::{ApprovalMode, SYSTEM};
    use builder_core::domain::execution::ExecutionRepository;
    use builder_core::domain::memory::MemoryRepository;
    use builder_core::domain::protocol::{Message, Role};
    use builder_core::domain::session::JournalRepository;
    use builder_core::domain::session::SessionRepository;

    #[test]
    fn unavailable_filesystem_watch_is_reported_as_periodic_fallback() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("removed");
        let state = std::sync::Arc::new(std::sync::Mutex::new(IndexUpdateState::Starting));
        assert!(start_code_watch(&missing, &state).is_none());
        let state = state.lock().unwrap().clone();
        assert!(matches!(state, IndexUpdateState::WatchUnavailable(_)));

        let (_cancel, stopped) = tokio::sync::oneshot::channel();
        let task = MemoryTask {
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
    async fn idle_worker_extracts_while_code_embeddings_are_stalled() {
        use axum::{Json, Router, routing::post};
        use builder_config::{EmbeddingBackend, ModelRole};
        use builder_core::domain::protocol::{Function, ToolCall};
        use serde_json::json;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let profile = Profile {
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            stream: false,
            extra_body: std::collections::BTreeMap::from([(
                "chat_template_kwargs".into(),
                json!({"enable_thinking":true}),
            )]),
            roles: vec![ModelRole::Chat, ModelRole::Embed],
            ..Default::default()
        };
        let app = Router::new()
            .route("/v1/chat/completions", post(|Json(request): Json<serde_json::Value>| async move {
                assert_eq!(request["chat_template_kwargs"]["enable_thinking"], false);
                Json(json!({"choices":[{"message":{"role":"assistant","content":json!({
                    "findings":[{"key":"shield", "text":"Shield rate is 0.025", "evidence_call_ids":["read"]}],
                    "next_action":"no remaining action observed", "questions":[]
                }).to_string()},"finish_reason":"stop"}]}))
            }))
            .route("/v1/embeddings", post(|| async {
                std::future::pending::<Json<serde_json::Value>>().await
            }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("shield.rs"),
            "pub fn shield() -> f32 { 0.025 }\n",
        )
        .unwrap();
        let workspace = Workspace::unenforced(root.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("idle worker", "test", root.path(), SYSTEM)
            .unwrap();
        let mut call = Message::text(Role::Assistant, "");
        call.tool_calls.push(ToolCall {
            id: "read".into(),
            kind: "function".into(),
            function: Function {
                name: "read_file".into(),
                arguments: json!({"path":"shield.rs"}).to_string(),
            },
        });
        store.append(&session, &call).unwrap();
        store.claim_tool(&session, "read").unwrap();
        let result = workspace
            .execute(&builder_tools::Action::ReadFile {
                path: "shield.rs".into(),
                start_line: None,
                end_line: None,
            })
            .await
            .unwrap();
        store.complete_tool(&session, "read", &result).unwrap();
        store
            .append(&session, &Message::text(Role::Assistant, "Done."))
            .unwrap();
        let mut config = Config::default();
        config.memory.enabled = true;
        config.memory.embedding_backend = EmbeddingBackend::Remote;
        config.memory.embedding_profile = Some("test".into());
        config.profiles.insert("test".into(), profile.clone());
        let agent = Agent::new(
            Endpoint::new(profile.clone()).unwrap(),
            profile,
            workspace,
            session,
            ApprovalMode::ReadOnly,
            Some(2),
        )
        .with_memory(builder_app::memory::MemoryRuntime::from_config(&config).unwrap());
        let mut task = start_memory_task(&agent, home.path(), &config, Ok(None));
        assert_eq!(
            agent.profile.extra_body["chat_template_kwargs"]["enable_thinking"],
            true
        );
        let scope = builder_app::memory::MemoryRuntime::scope(&agent.workspace);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while store.memory_list(&scope).unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        stop_memory_task(&mut task).await;
        server.abort();
        assert!(
            outcome.is_ok(),
            "a blocked embedding queue must not starve extraction"
        );
        // Cancellation is immediate in practice; an instrumented or loaded
        // runner may need longer than the foreground grace period to join the
        // worker thread, and ownership is retained until it does.
        let stopped = std::time::Instant::now();
        while task.is_some() && stopped.elapsed() < std::time::Duration::from_secs(5) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            reap_memory_task(&mut task);
        }
        assert!(
            task.is_none(),
            "idle work must cancel before foreground work"
        );
    }

    #[tokio::test]
    async fn timed_out_maintenance_remains_owned_until_it_stops() {
        let (cancel, mut cancelled) = tokio::sync::oneshot::channel();
        let (stopped_tx, stopped) = tokio::sync::oneshot::channel();
        let mut task = Some(MemoryTask {
            cancel: Some(cancel),
            stopped,
            index_updates: std::sync::Arc::new(std::sync::Mutex::new(IndexUpdateState::Starting)),
            memory_status: Default::default(),
        });

        stop_memory_task(&mut task).await;
        assert!(task.is_some(), "a live worker must not be detached");
        assert_eq!(cancelled.try_recv(), Ok(()));

        stopped_tx.send(()).unwrap();
        reap_memory_task(&mut task);
        assert!(task.is_none());
    }

    /// What an idle memory worker did against a `/props` server.
    struct IdleRun {
        status: String,
        chat_calls: usize,
        /// The keys of the notes after the idle pass.
        notes: Vec<String>,
        /// The keys left once the user asks for `memory consolidate`.
        consolidated: Vec<String>,
    }

    /// Run the idle memory worker, with an unextracted read, two near-duplicate
    /// notes and a long-unverified one, against a server that advertises
    /// `total_slots`.
    /// Returns once it either deferred extraction or called the model.
    async fn idle_worker_against_props_server(total_slots: usize) -> IdleRun {
        use axum::{
            Json, Router,
            routing::{get, post},
        };
        use builder_config::EmbeddingBackend;
        use builder_core::domain::{
            memory::{Evidence, EvidenceKind, Memory, MemoryKind},
            protocol::{Function, ToolCall},
        };
        use serde_json::json;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let chat_calls = Arc::new(AtomicUsize::new(0));
        let chat_calls_handler = chat_calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let profile = Profile {
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            model: "qwen4-27b".into(),
            stream: false,
            ..Default::default()
        };
        let app = Router::new()
            .route(
                "/props",
                get(move || async move { Json(json!({"total_slots": total_slots, "default_generation_settings": {"n_ctx": 65536}})) }),
            )
            .route(
                "/v1/chat/completions",
                post(move || {
                    let calls = chat_calls_handler.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(json!({"choices":[{"message":{"role":"assistant","content":"{}"},"finish_reason":"stop"}]}))
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("shield.rs"),
            "pub fn shield() -> f32 { 0.025 }\n",
        )
        .unwrap();
        let workspace = Workspace::unenforced(root.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("slot guard", "local", root.path(), SYSTEM)
            .unwrap();

        // Add a read that would otherwise trigger extraction, plus two near-duplicate
        // notes and an old one nothing backs, which only a consolidation would remove.
        let mut call = Message::text(Role::Assistant, "");
        call.tool_calls.push(ToolCall {
            id: "read1".into(),
            kind: "function".into(),
            function: Function {
                name: "read_file".into(),
                arguments: json!({"path":"shield.rs"}).to_string(),
            },
        });
        store.append(&session, &call).unwrap();
        store.claim_tool(&session, "read1").unwrap();
        let output = workspace
            .execute(&builder_tools::Action::ReadFile {
                path: "shield.rs".into(),
                start_line: None,
                end_line: None,
            })
            .await
            .unwrap();
        store.complete_tool(&session, "read1", &output).unwrap();
        let seq = store.memory_latest_seq(&session).unwrap();
        let scope = builder_app::memory::MemoryRuntime::scope(&workspace);
        let ev = Evidence {
            session: session.clone(),
            seq,
            call_id: "read1".into(),
            path: "shield.rs".into(),
            hash: workspace.source_hash("shield.rs").unwrap(),
            kind: EvidenceKind::FileRead,
        };
        for (key, text) in [
            (
                "shield_a",
                "shield.rs returns 0.025 for the default shield drop rate",
            ),
            (
                "shield_b",
                "shield.rs returns 0.025 for the default shield drop rate.",
            ),
        ] {
            store
                .memory_put(
                    &scope,
                    0,
                    Memory {
                        key: key.into(),
                        revision: 0,
                        kind: MemoryKind::Finding,
                        text: text.into(),
                        evidence: vec![ev.clone()],
                        origin_session: session.clone(),
                        origin_seq: seq,
                        created_at: String::new(),
                        pinned: false,
                        confidence: Some(0.8),
                        last_verified_at: None,
                    },
                )
                .unwrap();
        }

        store
            .memory_put(
                &scope,
                0,
                Memory {
                    key: "forgotten_old".into(),
                    revision: 0,
                    kind: MemoryKind::Finding,
                    text: "an unrelated remark nothing backs any longer".into(),
                    evidence: vec![],
                    origin_session: session.clone(),
                    origin_seq: seq,
                    created_at: String::new(),
                    pinned: false,
                    confidence: Some(0.9),
                    last_verified_at: Some("2020-01-01T00:00:00+00:00".into()),
                },
            )
            .unwrap();

        let mut config = Config::default();
        config.memory.enabled = true;
        config.memory.embedding_backend = EmbeddingBackend::Lexical;
        config.profiles.insert("local".into(), profile.clone());
        let agent = Agent::new(
            Endpoint::new(profile.clone()).unwrap(),
            profile,
            workspace,
            session,
            ApprovalMode::ReadOnly,
            Some(2),
        )
        .with_memory(builder_app::memory::MemoryRuntime::from_config(&config).unwrap());

        let mut task = start_memory_task(&agent, home.path(), &config, Ok(None));
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let status = task.as_ref().and_then(MemoryTask::memory_status);
                if chat_calls.load(Ordering::SeqCst) > 0
                    || status.as_deref().is_some_and(|s| s.contains("deferred"))
                {
                    break status.unwrap_or_default();
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        stop_memory_task(&mut task).await;
        server.abort();

        let keys = |store: &Store| -> Vec<String> {
            store
                .memory_list(&scope)
                .unwrap()
                .into_iter()
                .map(|memory| memory.key)
                .collect()
        };
        let notes = keys(&store);
        builder_app::memory::consolidate_memories(
            &mut store,
            &Workspace::unenforced(root.path()).unwrap(),
        )
        .unwrap();
        IdleRun {
            status: outcome.expect("worker should either defer or extract"),
            chat_calls: chat_calls.load(Ordering::SeqCst),
            notes,
            consolidated: keys(&store),
        }
    }

    #[tokio::test]
    async fn idle_worker_defers_llm_extraction_on_single_slot_server_and_changes_no_notes() {
        let run = idle_worker_against_props_server(1).await;
        assert!(run.status.contains("single-slot"), "{}", run.status);
        assert_eq!(
            run.chat_calls, 0,
            "single-slot KV-cache guard must block idle LLM extraction"
        );
        // The idle pass leaves the near-duplicates and the old note in place...
        let mut notes = run.notes.clone();
        notes.sort();
        assert_eq!(notes, ["forgotten_old", "shield_a", "shield_b"]);
        // ...and `memory consolidate` still merges and prunes them.
        assert_eq!(run.consolidated.len(), 1, "{:?}", run.consolidated);
        assert!(run.consolidated[0].starts_with("shield_"));
    }

    /// The control for the test above: the same worker, scenario and server
    /// with room for a second request does extract, so the single-slot test
    /// proves the guard and not a worker that never gets that far.
    #[tokio::test]
    async fn idle_worker_extracts_on_a_multi_slot_server() {
        let run = idle_worker_against_props_server(4).await;
        assert!(!run.status.contains("deferred"), "{}", run.status);
        assert!(run.chat_calls > 0, "a multi-slot server permits extraction");
    }

    #[tokio::test]
    async fn idle_worker_defers_llm_extraction_on_mismatched_llama_gate_model() {
        use axum::{
            Json, Router,
            routing::{get, post},
        };
        use builder_config::EmbeddingBackend;
        use builder_core::domain::protocol::{Function, ToolCall};
        use serde_json::json;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let chat_calls = Arc::new(AtomicUsize::new(0));
        let chat_calls_handler = chat_calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let profile = Profile {
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            model: "qwen4-35b-a3b".into(),
            stream: false,
            ..Default::default()
        };
        let app = Router::new()
            .route(
                "/gate/status",
                get(|| async {
                    Json(json!({
                        "switcher": {
                            "active_model": "qwen4-27b",
                            "switching_to": null,
                            "models": ["qwen4-27b", "qwen4-35b-a3b"]
                        },
                        "backends": [{
                            "id": 1,
                            "up": true,
                            "reported_model": "qwen4-27b",
                            "slots": [{"id": 0}, {"id": 1}],
                            "layout": {"per_slot": 65536}
                        }]
                    }))
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move || {
                    let calls = chat_calls_handler.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(json!({"choices":[{"message":{"role":"assistant","content":"{}"},"finish_reason":"stop"}]}))
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("shield.rs"),
            "pub fn shield() -> f32 { 0.025 }\n",
        )
        .unwrap();
        let workspace = Workspace::unenforced(root.path()).unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("gate-swap guard", "local", root.path(), SYSTEM)
            .unwrap();
        let mut call = Message::text(Role::Assistant, "");
        call.tool_calls.push(ToolCall {
            id: "read1".into(),
            kind: "function".into(),
            function: Function {
                name: "read_file".into(),
                arguments: json!({"path":"shield.rs"}).to_string(),
            },
        });
        store.append(&session, &call).unwrap();
        store.claim_tool(&session, "read1").unwrap();
        let output = workspace
            .execute(&builder_tools::Action::ReadFile {
                path: "shield.rs".into(),
                start_line: None,
                end_line: None,
            })
            .await
            .unwrap();
        store.complete_tool(&session, "read1", &output).unwrap();

        let mut config = Config::default();
        config.memory.enabled = true;
        config.memory.embedding_backend = EmbeddingBackend::Lexical;
        config.profiles.insert("local".into(), profile.clone());
        let agent = Agent::new(
            Endpoint::new(profile.clone()).unwrap(),
            profile,
            workspace,
            session,
            ApprovalMode::ReadOnly,
            Some(2),
        )
        .with_memory(builder_app::memory::MemoryRuntime::from_config(&config).unwrap());

        let mut task = start_memory_task(&agent, home.path(), &config, Ok(None));
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Some(status) = task.as_ref().and_then(MemoryTask::memory_status)
                    && status.contains("deferred")
                {
                    break status;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        stop_memory_task(&mut task).await;
        server.abort();

        let status = outcome.expect("worker should defer mismatched llama-gate extraction");
        assert!(status.contains("prevent unintended swap"), "{status}");
        assert_eq!(
            chat_calls.load(Ordering::SeqCst),
            0,
            "gate mismatch guard must never trigger an unintended model swap"
        );
    }
}
