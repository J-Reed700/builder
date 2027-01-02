use super::{
    approvals::prompt_browser,
    events::event_update,
    http::{RunRequest, trigger_background_followup},
    policy::{ApprovalError, ForgetUngranted, run_approval},
    prepare::{RunInput, open_agent},
    worker::{begin, drive},
};
use crate::remote::{Phase, RemoteOptions, Run, Snapshot, locked};
use axum::{http::StatusCode, response::Response};
use builder_app::agent::{
    AgentEvent, ApprovalMode,
    permissions::{ApprovalChoice, shell_grant},
};
use builder_config::{Config, ProfileOverrides};
use builder_core::domain::session::{ChatListRepository, SessionLocks, SessionRepository};
use builder_provider::Event;
use builder_store::Store;
use builder_tools::{Action, Workspace};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::watch;
use uuid::Uuid;

fn options_with_approval(approval: ApprovalMode) -> RemoteOptions {
    RemoteOptions {
        home: PathBuf::from("/tmp"),
        config_home: PathBuf::from("/tmp"),
        workspace: PathBuf::from("/tmp"),
        profile: None,
        flags: Default::default(),
        approval,
        max_rounds: None,
        origin: "http://127.0.0.1:7432".into(),
    }
}

#[test]
fn a_usage_report_reaches_the_snapshot_without_moving_the_transcript() {
    use builder_core::domain::protocol::{Timings, Usage};
    let run = Run {
        snapshot: Mutex::new(Snapshot::default()),
        done: AtomicBool::new(false),
    };
    event_update(
        &run,
        AgentEvent::Model(Event::Usage(Usage {
            prompt_tokens: Some(120),
            completion_tokens: Some(30),
            cached_tokens: Some(100),
            timings: Some(Timings {
                predicted_per_second: Some(42.5),
                ..Default::default()
            }),
            ..Default::default()
        })),
    );
    let state = run.snapshot.lock().unwrap();
    let usage = serde_json::to_value(&state.usage).unwrap();
    assert_eq!(
        usage,
        json!({"prompt_tokens":120,"completion_tokens":30,"cached_tokens":100,"tok_per_sec":42.5})
    );
    assert_eq!(state.transcript_version, 0);
}

#[tokio::test]
async fn a_run_that_fails_to_start_leaves_no_policy_behind() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    Config::default().save(home.path()).unwrap();
    let control = crate::remote::RemoteControl::new(RemoteOptions {
        home: home.path().into(),
        config_home: home.path().into(),
        workspace: workspace.path().into(),
        ..options_with_approval(ApprovalMode::Ask)
    })
    .unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("hi", "local", workspace.path(), "system")
        .unwrap();
    let guard = store.lock(&id).unwrap();
    let config = Config::load(home.path()).unwrap();
    let profile = config.profiles["local"].clone();
    let run = Arc::new(Run {
        snapshot: Mutex::new(Snapshot {
            session: Some(id.clone()),
            ..Default::default()
        }),
        done: AtomicBool::new(false),
    });
    let (_cancel, receiver) = watch::channel(false);
    let (started, ready) = tokio::sync::oneshot::channel();
    // The gate was read for another folder, so the workspace will not open.
    let stack = builder_config::Stack::open(&config, &[], Some("local")).unwrap();
    let state = crate::remote::session::chat_session(
        &control.shared.options,
        &config,
        stack,
        ProfileOverrides::default(),
        &profile,
    );
    let input = RunInput {
        store,
        guard,
        config,
        state,
        profile,
        small: None,
        extraction: None,
        request: serde_json::from_value(json!({
            "request_id": Uuid::new_v4().to_string(),
            "operation": {"action": "message", "prompt": "hi"}
        }))
        .unwrap(),
        workspace: workspace.path().into(),
        trust_gate: builder_config::Gate::read(elsewhere.path(), &[]).unwrap(),
        approval: ApprovalMode::Ask,
        attachments: Default::default(),
    };
    let shared = control.shared.clone();
    let error = drive(shared.clone(), run, input, receiver, started)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("trust gate"), "{error:#}");
    let start_error = ready.await.unwrap().unwrap_err();
    assert!(start_error.contains("trust gate"), "{start_error}");
    assert!(shared.policies.lock().unwrap().is_empty());
}

/// Memory work that takes longer than a moment to stop delays its own chat's
/// follow-up, never refuses it, and leaves other chats free to start.
#[tokio::test]
async fn a_follow_up_waits_for_memory_work_that_is_slow_to_stop() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    Config::default().save(home.path()).unwrap();
    let control = crate::remote::RemoteControl::new(RemoteOptions {
        home: home.path().into(),
        config_home: home.path().into(),
        workspace: workspace.path().into(),
        ..options_with_approval(ApprovalMode::Ask)
    })
    .unwrap();
    let shared = control.shared.clone();
    let chat = Store::open(home.path())
        .unwrap()
        .create("hi", "local", workspace.path(), "system")
        .unwrap();
    let (cancel, mut cancelled) = watch::channel(false);
    let run = Arc::new(Run {
        snapshot: Mutex::new(Snapshot {
            phase: Phase::Maintaining,
            session: Some(chat.clone()),
            cancel: Some(cancel),
            ..Default::default()
        }),
        done: AtomicBool::new(false),
    });
    locked(&shared.registry)
        .runs
        .insert(chat.clone(), run.clone());
    let starts = shared.starts.clone();
    let slow_stop = tokio::spawn(async move {
        cancelled.changed().await.unwrap();
        tokio::time::sleep(Duration::from_millis(900)).await;
        let free = starts.available_permits();
        run.done.store(true, Ordering::Release);
        free
    });
    let answer = trigger_background_followup(shared.clone(), chat, "Next".into(), Vec::new()).await;
    assert_eq!(answer.status(), StatusCode::ACCEPTED);
    assert_eq!(slow_stop.await.unwrap(), 1, "other chats could start");
    control.shutdown().await;
}

#[tokio::test]
async fn a_report_delivery_is_told_which_refusals_may_clear_up() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    let mut embedding = config.profiles["local"].clone();
    embedding.roles = vec![builder_config::ModelRole::Embed];
    config.profiles.insert("embedding".into(), embedding);
    config.save(home.path()).unwrap();
    let control = crate::remote::RemoteControl::new(RemoteOptions {
        home: home.path().into(),
        config_home: home.path().into(),
        workspace: workspace.path().into(),
        ..options_with_approval(ApprovalMode::Ask)
    })
    .unwrap();
    let shared = control.shared.clone();
    let mut store = Store::open(home.path()).unwrap();
    let chat = store
        .create("hi", "local", workspace.path(), "system")
        .unwrap();
    let deliver = |id: &str| {
        trigger_background_followup(shared.clone(), id.to_owned(), "Reports".into(), Vec::new())
    };
    let refusal = |response: Response| {
        assert_eq!(response.status(), StatusCode::CONFLICT);
        response
            .extensions()
            .get::<crate::remote::error::Transient>()
            .is_some()
    };

    // Another process holds the chat, or it is archived: for now.
    let held = store.lock(&chat).unwrap();
    assert!(refusal(deliver(&chat).await), "a held chat");
    drop(held);
    store.archive_chat(&chat, true).unwrap();
    assert!(refusal(deliver(&chat).await), "an archived chat");

    // A chat whose profile cannot chat is refused for good.
    let unrunnable = store
        .create("hi", "embedding", workspace.path(), "system")
        .unwrap();
    assert!(!refusal(deliver(&unrunnable).await), "an unrunnable chat");
}

#[tokio::test]
async fn a_panicking_run_leaves_no_policy_behind_unless_it_holds_a_grant() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let control = crate::remote::RemoteControl::new(RemoteOptions {
        home: home.path().into(),
        config_home: home.path().into(),
        workspace: workspace.path().into(),
        ..options_with_approval(ApprovalMode::Ask)
    })
    .unwrap();
    let shared = control.shared.clone();
    let permissions = Config::default().permissions;
    let panicking_run = |session: &str| {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _forget = ForgetUngranted {
                shared: &shared,
                session,
            };
            panic!("the run panicked");
        }));
    };
    shared.policy("bare", &permissions);
    panicking_run("bare");
    assert!(shared.policies.lock().unwrap().is_empty());
    // A chat that holds a grant keeps its policy, and another chat's
    // entry is left alone.
    let granted = shared.policy("granted", &permissions);
    shared.policy("other", &permissions);
    let action = Action::Shell {
        command: "cargo test".into(),
        timeout_secs: None,
    };
    assert!(
        granted
            .lock()
            .unwrap()
            .authorize_with(ApprovalMode::Ask, &action, |_, _| ApprovalChoice::Prefix)
    );
    panicking_run("granted");
    let mut kept: Vec<_> = shared.policies.lock().unwrap().keys().cloned().collect();
    kept.sort();
    assert_eq!(kept, ["granted", "other"]);
}

#[test]
fn approval_ceiling_allows_same_or_stricter_and_rejects_escalation() {
    let read_only = options_with_approval(ApprovalMode::ReadOnly);
    assert_eq!(run_approval(&read_only, None), Ok(ApprovalMode::ReadOnly));
    assert_eq!(
        run_approval(&read_only, Some("read-only")),
        Ok(ApprovalMode::ReadOnly)
    );
    assert_eq!(
        run_approval(&read_only, Some("ask")),
        Err(ApprovalError::Escalation {
            requested: ApprovalMode::Ask,
            ceiling: ApprovalMode::ReadOnly,
        })
    );
    assert_eq!(
        run_approval(&read_only, Some("trust")),
        Err(ApprovalError::Escalation {
            requested: ApprovalMode::Trust,
            ceiling: ApprovalMode::ReadOnly,
        })
    );
    assert_eq!(
        run_approval(&read_only, Some("auto")),
        Err(ApprovalError::Escalation {
            requested: ApprovalMode::Trust,
            ceiling: ApprovalMode::ReadOnly,
        })
    );

    let ask = options_with_approval(ApprovalMode::Ask);
    assert_eq!(run_approval(&ask, None), Ok(ApprovalMode::Ask));
    assert_eq!(run_approval(&ask, Some("ask")), Ok(ApprovalMode::Ask));
    assert_eq!(
        run_approval(&ask, Some("read-only")),
        Ok(ApprovalMode::ReadOnly)
    );
    assert_eq!(
        run_approval(&ask, Some("trust")),
        Err(ApprovalError::Escalation {
            requested: ApprovalMode::Trust,
            ceiling: ApprovalMode::Ask,
        })
    );
    assert_eq!(
        run_approval(&ask, Some("auto")),
        Err(ApprovalError::Escalation {
            requested: ApprovalMode::Trust,
            ceiling: ApprovalMode::Ask,
        })
    );

    let trust = options_with_approval(ApprovalMode::Trust);
    assert_eq!(run_approval(&trust, None), Ok(ApprovalMode::Trust));
    assert_eq!(run_approval(&trust, Some("trust")), Ok(ApprovalMode::Trust));
    assert_eq!(run_approval(&trust, Some("auto")), Ok(ApprovalMode::Trust));
    assert_eq!(run_approval(&trust, Some("ask")), Ok(ApprovalMode::Ask));
    assert_eq!(
        run_approval(&trust, Some("read-only")),
        Ok(ApprovalMode::ReadOnly)
    );

    assert_eq!(
        run_approval(&ask, Some("superuser")),
        Err(ApprovalError::Unknown(
            builder_core::domain::session::UnknownApprovalMode("superuser".into())
        ))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_prompt_does_not_hold_policy_lock_and_wakes_immediately_on_cancel() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let control = crate::remote::RemoteControl::new(RemoteOptions {
        home: home.path().into(),
        config_home: home.path().into(),
        workspace: workspace.path().into(),
        ..options_with_approval(ApprovalMode::Ask)
    })
    .unwrap();
    let shared = control.shared.clone();
    let policy = shared.policy("chat-1", &Config::default().permissions);
    let run = Arc::new(Run {
        snapshot: Mutex::new(Snapshot {
            session: Some("chat-1".into()),
            run_id: Some("run-1".into()),
            ..Default::default()
        }),
        done: AtomicBool::new(false),
    });
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let run_for_prompt = run.clone();
    let prompt_task = tokio::spawn(async move {
        let action = Action::Shell {
            command: "cargo test".into(),
            timeout_secs: None,
        };
        let grant = shell_grant("cargo test");
        prompt_browser(&run_for_prompt, &action, grant.as_ref(), &cancel_rx, None)
    });
    // Wait until the approval is published on the snapshot.
    for _ in 0..50 {
        if locked(&run.snapshot).approval.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(locked(&run.snapshot).approval.is_some());
    // The policy mutex is NOT held across the wait, so `try_lock` and `end_grants` never stall.
    assert!(policy.try_lock().is_ok());
    shared.end_grants("chat-1");

    let started = std::time::Instant::now();
    let _ = cancel_tx.send(true);
    let choice = prompt_task.await.unwrap();
    assert_eq!(choice, ApprovalChoice::No);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "cancellation should wake approval wait immediately"
    );
}

#[tokio::test]
async fn begin_validates_submission_preconditions_before_mutating_profile_or_grants() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    let mut cloud = config.profiles["local"].clone();
    cloud.base_url = "https://api.example.com/v1".into();
    cloud.model = "cloud-planner".into();
    config.profiles.insert("cloud".into(), cloud);
    config.profiles.get_mut("local").unwrap().routing.planner = Some(builder_config::RoleTarget {
        profile: Some("cloud".into()),
        model: None,
    });
    config.save(home.path()).unwrap();

    let control = crate::remote::RemoteControl::new(RemoteOptions {
        home: home.path().into(),
        config_home: home.path().into(),
        workspace: workspace.path().into(),
        ..options_with_approval(ApprovalMode::Ask)
    })
    .unwrap();
    let shared = control.shared.clone();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("hi", "local", workspace.path(), "system")
        .unwrap();
    let gate = builder_config::Gate::read(workspace.path(), &config.trusted_workspaces).unwrap();
    let (stack, _) =
        builder_app::bootstrap::startup::open_stack(&config, &gate, Some("local")).unwrap();
    let profile = config.profiles["local"].clone();
    let mut state = crate::remote::session::chat_session(
        &shared.options,
        &config,
        stack,
        ProfileOverrides::default(),
        &profile,
    );
    let ws = Workspace::open(
        workspace.path(),
        &gate,
        home.path(),
        builder_tools::WorkspacePolicy::of(&config),
    )
    .unwrap();
    let (mut agent, _) =
        open_agent(&shared, &config, ws, profile, None, &id, ApprovalMode::Ask).unwrap();
    let policy = shared.policy(&id, &config.permissions);
    let action = Action::Shell {
        command: "cargo test".into(),
        timeout_secs: None,
    };
    assert!(
        policy
            .lock()
            .unwrap()
            .authorize_with(ApprovalMode::Ask, &action, |_, _| ApprovalChoice::Prefix)
    );
    let run = Run {
        snapshot: Mutex::new(Snapshot {
            session: Some(id.clone()),
            ..Default::default()
        }),
        done: AtomicBool::new(false),
    };
    let bad_request: RunRequest = serde_json::from_value(json!({
        "request_id": Uuid::new_v4().to_string(),
        "session": id,
        "plan_mode": true,
        "operation": {"action": "message", "prompt": "   "}
    }))
    .unwrap();
    let err = begin(
        &run,
        &mut state,
        &mut agent,
        &mut store,
        &policy,
        &bad_request,
        &Default::default(),
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("empty"), "{err:#}");
    // Session grants and active profile remain untouched on rejected submission.
    assert!(policy.lock().unwrap().session_summary().is_some());
    assert_eq!(agent.profile.model, config.profiles["local"].model);
    assert!(!state.router.plan_mode());
}

#[tokio::test]
async fn sse_events_emits_initial_and_live_updates_and_closes_on_shutdown() {
    use futures_util::StreamExt;
    use tower::ServiceExt;

    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    Config::default().save(home.path()).unwrap();
    let control = crate::remote::RemoteControl::new(RemoteOptions {
        home: home.path().into(),
        config_home: home.path().into(),
        workspace: workspace.path().into(),
        ..options_with_approval(ApprovalMode::Ask)
    })
    .unwrap();
    let token = control.token().to_owned();
    let router = control.router();
    let request = axum::http::Request::builder()
        .method("GET")
        .uri("/api/events")
        .header("x-buildog-token", token)
        .body(axum::body::Body::empty())
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let mut stream = response.into_body().into_data_stream();
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let first_text = String::from_utf8_lossy(&first);
    assert!(first_text.contains("event: status"), "{first_text}");
    assert!(
        first_text.contains("\"approval_mode\":\"ask\""),
        "{first_text}"
    );

    // Trigger a live update and verify the SSE stream pushes a new status frame.
    control.shared.notify_event();
    let second = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let second_text = String::from_utf8_lossy(&second);
    assert!(second_text.contains("event: status"), "{second_text}");

    // Shutting down closes the stream cleanly instead of hanging.
    control.cancel();
    let ended = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap();
    assert!(ended.is_none());
}

#[test]
fn remote_session_view_and_snapshot_expose_canonical_context_and_ignore_auxiliary_usage() {
    use crate::remote::{Run, Snapshot, execution::events::event_update, locked};
    use builder_app::agent::AgentEvent;
    use builder_core::domain::{
        context::ContextAccounting,
        protocol::{Message, Role, Usage},
        session::{JournalRepository, SessionRepository},
    };
    use std::sync::{Mutex, atomic::AtomicBool};

    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    Config::default().save(home.path()).unwrap();
    let config = Config::load(home.path()).unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("ctx-parity", "local", workspace.path(), "You are Buildog.")
        .unwrap();
    store
        .append(&id, &Message::text(Role::User, "hello world"))
        .unwrap();
    let session = store.session(&id).unwrap();
    let options = RemoteOptions {
        home: home.path().into(),
        config_home: home.path().into(),
        workspace: workspace.path().into(),
        ..options_with_approval(ApprovalMode::Ask)
    };
    let view = crate::remote::session::view(&options, &config, &store, &session).unwrap();
    let ctx: ContextAccounting = serde_json::from_value(view["context"].clone())
        .expect("GET /api/sessions/{id} includes context");
    assert!(ctx.window > 0);
    assert!(ctx.conversation > 0);
    assert!(ctx.reserved_output > 0);
    // Nothing gives this profile a window, so the one counted against is only
    // the default, and the page is told so.
    assert_eq!(view["context"]["window_known"], false);

    // Live Snapshot updates via ContextUpdated, ignores AuxiliaryUsage, and
    // formats AutoCompact / Compacting / Compacted notices with real numbers.
    let run = Run {
        snapshot: Mutex::new(Snapshot::default()),
        done: AtomicBool::new(false),
    };
    let updated = ContextAccounting {
        conversation: 60_000,
        images: 4_000,
        overhead: 8_000,
        reserved_output: 8_000,
        window: 100_000,
        compact_at_percent: 80,
        calibrated: true,
    };
    event_update(&run, AgentEvent::ContextUpdated(updated));
    assert_eq!(locked(&run.snapshot).context, Some(updated));

    event_update(
        &run,
        AgentEvent::AuxiliaryUsage {
            model: "m".into(),
            local: true,
            usage: Usage {
                prompt_tokens: Some(1_234),
                completion_tokens: Some(56),
                ..Usage::default()
            },
        },
    );
    assert_eq!(locked(&run.snapshot).usage.prompt_tokens, None);
    assert_eq!(locked(&run.snapshot).context, Some(updated));

    event_update(
        &run,
        AgentEvent::AutoCompact {
            conversation: 60_000,
            images: 4_000,
            overhead: 8_000,
            reserved: 8_000,
            threshold: 80_000,
            context_tokens: 100_000,
        },
    );
    event_update(
        &run,
        AgentEvent::Compacting {
            before: 64_000,
            context_tokens: 100_000,
        },
    );
    event_update(
        &run,
        AgentEvent::Compacted {
            before: 64_000,
            after: 18_000,
            context_tokens: 100_000,
        },
    );
    let notices: Vec<String> = locked(&run.snapshot).notices.iter().cloned().collect();
    assert!(
        notices
            .iter()
            .any(|n| n.contains("80%") && n.contains("80.0k")),
        "{notices:?}"
    );
    assert!(notices.iter().any(|n| n.contains("64.0k")), "{notices:?}");
    assert!(
        notices
            .iter()
            .any(|n| n.contains("64.0k") && n.contains("18.0k")),
        "{notices:?}"
    );
}

#[test]
fn ephemeral_events_never_bump_transcript_version_while_durable_events_do() {
    use builder_app::agent::{MacroPhase, SubagentActivity, TransitionReason};
    use builder_provider::Activity;

    let run = Run {
        snapshot: Mutex::new(Snapshot {
            session: Some("s1".into()),
            run_id: Some("r1".into()),
            ..Default::default()
        }),
        done: AtomicBool::new(false),
    };

    let ephemeral_events = vec![
        AgentEvent::ModelLoading {
            model: "qwen3".into(),
        },
        AgentEvent::Model(Event::Activity(Activity::Connected)),
        AgentEvent::Model(Event::Activity(Activity::Thinking)),
        AgentEvent::Model(Event::Activity(Activity::PreparingTools)),
        AgentEvent::Model(Event::Prompt { bytes: 1024 }),
        AgentEvent::Model(Event::Attempt {
            number: 2,
            maximum: 3,
        }),
        AgentEvent::Model(Event::Retry {
            delay_ms: 500,
            reason: "busy".into(),
        }),
        AgentEvent::Model(Event::Delta("hello ".into())),
        AgentEvent::Model(Event::Reasoning("thinking...".into())),
        AgentEvent::PromptSize { tokens: 1200 },
        AgentEvent::ContextTrimmed {
            before: 9000,
            after: 6000,
            superseded_reads: 1,
            folded_outputs: 2,
        },
        AgentEvent::RepetitionNotice {
            name: "read_file".into(),
            count: 3,
            limit: 4,
        },
        AgentEvent::SubagentNotice("subagent queued".into()),
        AgentEvent::SubagentProgress {
            call_id: "c1".into(),
            session_id: Some("sub1".into()),
            description: "worker".into(),
            model: "qwen3".into(),
            actions: 1,
            round: 1,
            reporting: false,
            context_used: 100,
            context_window: Some(32768),
            total_tokens: 150,
            elapsed_ms: 50,
            activity: SubagentActivity::Tool {
                name: "search".into(),
                detail: "foo".into(),
            },
        },
        AgentEvent::PhaseRouted {
            phase: MacroPhase::Plan,
            profile: "local".into(),
            model: "qwen3".into(),
            same_endpoint: true,
            reason: TransitionReason::PlanningStarted,
            context_tokens: 32768,
            effort: None,
        },
        AgentEvent::WorkflowStageChanged {
            stage: "implement".into(),
            cycle: 1,
            max_cycles: 3,
            detail: "working".into(),
        },
        AgentEvent::MemoryNotice("saved memory".into()),
        AgentEvent::Compacting {
            before: 10_000,
            context_tokens: 32_768,
        },
    ];

    for event in ephemeral_events {
        let emission = event_update(&run, event);
        assert!(
            emission.transcript_dirty.is_none(),
            "ephemeral event must not emit transcript_dirty"
        );
    }
    assert_eq!(locked(&run.snapshot).transcript_version, 0);

    // Durable transcript transitions DO bump transcript_version and emit transcript_dirty.
    let e1 = event_update(
        &run,
        AgentEvent::ToolStarted {
            name: "read_file".into(),
            detail: "src/lib.rs".into(),
        },
    );
    assert_eq!(e1.transcript_dirty, Some(1));
    assert!(e1.deltas.iter().any(|d| d.field == "preview" && d.reset));
    assert!(e1.deltas.iter().any(|d| d.field == "thinking" && d.reset));

    let e2 = event_update(
        &run,
        AgentEvent::ToolFinished {
            name: "read_file".into(),
            detail: "src/lib.rs".into(),
            note: None,
            failed: false,
        },
    );
    assert_eq!(e2.transcript_dirty, Some(2));

    let e3 = event_update(
        &run,
        AgentEvent::Compacted {
            before: 10_000,
            after: 3_000,
            context_tokens: 32_768,
        },
    );
    assert_eq!(e3.transcript_dirty, Some(3));
    assert_eq!(locked(&run.snapshot).transcript_version, 3);
}

#[tokio::test]
async fn sse_events_emits_typed_deltas_and_resumes_from_last_event_id() {
    use futures_util::StreamExt;
    use tower::ServiceExt;

    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    Config::default().save(home.path()).unwrap();
    let control = crate::remote::RemoteControl::new(RemoteOptions {
        home: home.path().into(),
        config_home: home.path().into(),
        workspace: workspace.path().into(),
        ..options_with_approval(ApprovalMode::Ask)
    })
    .unwrap();
    let token = control.token().to_owned();
    let router = control.router();

    // Emit typed delta, transcript_dirty, notice, and subagents frames.
    control.shared.publish_delta(
        Some("s1"),
        Some("r1"),
        "preview",
        Some("hello"),
        false,
        false,
    );
    control.shared.publish_transcript_dirty(Some("s1"), 4);
    control
        .shared
        .publish_notice(Some("s1"), vec!["Running search".into()]);
    control.shared.publish_subagents();

    // Resume from Last-Event-ID: 1 replays frames 2, 3, 4 without a full status dump.
    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/api/events")
        .header("x-buildog-token", &token)
        .header("last-event-id", "1")
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut stream = resp.into_body().into_data_stream();

    let mut received = String::new();
    for _ in 0..3 {
        let chunk = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        received.push_str(&String::from_utf8_lossy(&chunk));
    }
    assert!(received.contains("event: transcript_dirty"), "{received}");
    assert!(received.contains("id: 2"), "{received}");
    assert!(received.contains("event: notice"), "{received}");
    assert!(received.contains("id: 3"), "{received}");
    assert!(received.contains("event: subagents"), "{received}");
    assert!(received.contains("id: 4"), "{received}");
    assert!(!received.contains("event: status"), "{received}");

    // Stale/ahead Last-Event-ID falls back cleanly to a full status snapshot.
    let stale_req = axum::http::Request::builder()
        .method("GET")
        .uri("/api/events")
        .header("x-buildog-token", &token)
        .header("last-event-id", "999999")
        .body(axum::body::Body::empty())
        .unwrap();
    let stale_resp = router.oneshot(stale_req).await.unwrap();
    let mut stale_stream = stale_resp.into_body().into_data_stream();
    let first = tokio::time::timeout(Duration::from_secs(2), stale_stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let first_text = String::from_utf8_lossy(&first);
    assert!(first_text.contains("event: status"), "{first_text}");
    assert!(first_text.contains("id: 4"), "{first_text}");

    control.cancel();
}
