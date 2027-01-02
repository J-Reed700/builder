use axum::{Json, Router, routing::post};
use builder_config::Config;
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::schedule::{
    Access, Cadence, Definition, RunStatus, ScheduleRepository, ScheduleState,
};
use builder_core::domain::session::JournalRepository;
use builder_store::Store;
use serde_json::{Value, json};
use std::{
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

fn definition(home: &Path) -> Definition {
    Definition {
        name: "Scheduled inspection".into(),
        prompt: "Read the project and report its status".into(),
        workspace: dunce::canonicalize(home).unwrap(),
        profile: "local".into(),
        model: None,
        cadence: Cadence::Every { seconds: 60 },
        access: Access::ReadOnly,
        timeout_seconds: 30,
    }
}

fn cli(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_buildog"))
        .arg("--home")
        .arg(home)
        .arg("-C")
        .arg(home)
        .args(args)
        .output()
        .unwrap()
}

/// Run one in-process scheduler pass (`once = true`) on an isolated test `home`.
///
/// On Unix, parallel tests in this binary spawn child processes (`Command::spawn`
/// / `sh -c`) while sibling tests hold `SchedulerGuard`'s `flock(2)` lock.
/// Because `O_CLOEXEC` only closes inherited descriptors at `execve()` (not
/// `fork()`), a child mid-`fork`..`execve` can briefly keep the previous open
/// file description alive for a few milliseconds after `serve()` returns, causing
/// an immediate back-to-back `serve()` on the same isolated `TempDir` to hit a
/// transient `"already running"` `EWOULDBLOCK` at `scheduler_lock()` before any
/// work is claimed. Retrying only that startup contention error for a bounded
/// window eliminates the parallel `fork`/`flock` race without masking real bugs.
async fn serve_once(home: &Path) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut store = Store::open(home)?;
        match builder_app::scheduling::serve(
            &mut store,
            home,
            home,
            true,
            builder::terminal::ui::safe,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(error)
                if format!("{error:#}")
                    .contains("A Buildog scheduler is already running for this home")
                    && Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Wait for any sibling test's `fork()`..`execve()` window to release an
/// inherited `O_CLOEXEC` `scheduler.lock` descriptor before asserting idle state.
/// A loaded CI runner has held one past 2 s; a lock that is really kept never
/// clears, so the wait cannot hide one.
async fn assert_scheduler_idle(store: &Store) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while store.scheduler_running().unwrap() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!store.scheduler_running().unwrap());
}

#[test]
fn cli_creates_inspects_pauses_and_retains_history_without_model_connection() {
    let home = tempfile::tempdir().unwrap();
    let created = cli(
        home.path(),
        &[
            "--auto",
            "schedule",
            "add",
            "--every",
            "90m",
            "--name",
            "Morning review",
            "Inspect files",
            "--json",
        ],
    );
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let created: Value = serde_json::from_slice(&created.stdout).unwrap();
    let id = created["schedule"]["id"].as_str().unwrap();
    assert_eq!(created["schedule"]["definition"]["access"], "read_only");
    assert_eq!(
        created["schedule"]["definition"]["cadence"]["seconds"],
        5400
    );
    assert_eq!(created["runner_connected"], false);
    let shown = cli(home.path(), &["schedule", "show", id]);
    let text = String::from_utf8(shown.stdout).unwrap();
    assert!(text.contains("Morning review"));
    assert!(text.contains("Offline"));
    for action in ["pause", "run", "delete"] {
        let result = cli(home.path(), &["schedule", action, id, "--json"]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let history = cli(home.path(), &["schedule", "history", id, "--json"]);
    let history: Value = serde_json::from_slice(&history.stdout).unwrap();
    assert_eq!(history["runs"][0]["status"], "cancelled");
    let empty = cli(home.path(), &["daemon", "--once"]);
    assert!(empty.status.success());
    assert!(
        !cli(
            home.path(),
            &["--approval", "read-only", "daemon", "--once"]
        )
        .status
        .success()
    );
}

async fn fixture(
    replies: Vec<Value>,
) -> (
    tempfile::TempDir,
    Arc<Mutex<Vec<Value>>>,
    tokio::task::JoinHandle<()>,
) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let replies = Arc::new(Mutex::new(std::collections::VecDeque::from(replies)));
    let app=Router::new().route("/v1/chat/completions",post(move |Json(body):Json<Value>| {
        seen.lock().unwrap().push(body);
        let reply=replies.lock().unwrap().pop_front().unwrap_or_else(||json!({"choices":[{"message":{"role":"assistant","content":"Finished"},"finish_reason":"stop"}]}));
        async move {Json(reply)}
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    let profile = config.profiles.get_mut("local").unwrap();
    profile.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    profile.stream = false;
    profile.max_attempts = 1;
    profile.pipeline.subagents = false;
    config.save(home.path()).unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (home, requests, task)
}
#[tokio::test]
async fn runner_uses_saved_profile_workspace_instruction_and_fresh_sessions() {
    let (home, requests, server) = fixture(vec![]).await;
    std::fs::write(
        home.path().join("AGENTS.md"),
        "Use the project conventions.",
    )
    .unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let schedule = store
        .schedule_create(&definition(home.path()), builder_app::scheduling::now())
        .unwrap();
    for _ in 0..2 {
        store
            .schedule_enqueue(&schedule.id, builder_app::scheduling::now())
            .unwrap();
        serve_once(home.path()).await.unwrap();
    }
    let runs = store.schedule_runs(&schedule.id, 10).unwrap();
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|r| r.status == RunStatus::Unverified));
    assert_ne!(runs[0].session_id, runs[1].session_id);
    {
        let seen = requests.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let serialized = seen[0].to_string();
        assert!(serialized.contains("Use the project conventions."));
        assert!(serialized.contains("Read the project and report its status"));
    }
    assert_scheduler_idle(&store).await;
    server.abort();
}
#[tokio::test]
async fn the_saved_instruction_is_marked_so_it_never_becomes_a_correction() {
    let (home, _, server) = fixture(vec![]).await;
    let mut definition = definition(home.path());
    definition.prompt = "Always run cargo fmt before finishing the task".into();
    let mut store = Store::open(home.path()).unwrap();
    let schedule = store
        .schedule_create(&definition, builder_app::scheduling::now())
        .unwrap();
    store
        .schedule_enqueue(&schedule.id, builder_app::scheduling::now())
        .unwrap();
    serve_once(home.path()).await.unwrap();
    let runs = store.schedule_runs(&schedule.id, 10).unwrap();
    let session = runs[0].session_id.as_deref().unwrap();
    let instruction = store
        .messages(session)
        .unwrap()
        .into_iter()
        .find(|m| m.role == builder_core::domain::protocol::Role::User)
        .and_then(|m| m.content)
        .unwrap();
    assert_eq!(
        instruction,
        format!(
            "{}{}",
            builder_core::domain::markers::SCHEDULED_PROMPT_HEADER,
            definition.prompt
        )
    );
    assert!(builder_core::domain::markers::is_runtime_synthesized(
        &instruction
    ));
    server.abort();
}
#[tokio::test]
async fn unattended_readonly_never_executes_mutation_and_still_runs_next_time() {
    let reply = json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"write1","type":"function","function":{"name":"write_file","arguments":"{\"path\":\"should-not-exist.txt\",\"content\":\"bad\"}"}}]},"finish_reason":"tool_calls"}]});
    let (home, _, server) = fixture(vec![reply]).await;
    let mut store = Store::open(home.path()).unwrap();
    let schedule = store
        .schedule_create(&definition(home.path()), builder_app::scheduling::now())
        .unwrap();
    store
        .schedule_enqueue(&schedule.id, builder_app::scheduling::now())
        .unwrap();
    serve_once(home.path()).await.unwrap();
    assert!(!home.path().join("should-not-exist.txt").exists());
    // It gave its answer without the write, which the next run would be
    // refused as well: there is nothing to pause for, but the run says it.
    let run = store.schedule_runs(&schedule.id, 10).unwrap().remove(0);
    assert_eq!(run.status, RunStatus::Unverified);
    assert!(
        format!("{run:?}").contains("read-only"),
        "the run names what was refused: {run:?}"
    );
    assert!(matches!(
        store.schedule_get(&schedule.id).unwrap().state,
        ScheduleState::Active
    ));
    server.abort();
}

#[tokio::test]
async fn nonzero_shell_exit_cannot_be_reported_as_schedule_success() {
    let reply = json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"check","type":"function","function":{"name":"shell","arguments":"{\"command\":\"exit 7\",\"timeout_secs\":5}"}}]},"finish_reason":"tool_calls"}]});
    let answer = json!({"choices":[{"message":{"role":"assistant","content":"The required check failed. I cannot complete the task."},"finish_reason":"stop"}]});
    let (home, _, server) = fixture(vec![reply, answer]).await;
    let mut store = Store::open(home.path()).unwrap();
    let mut definition = definition(home.path());
    definition.access = Access::Trust;
    let schedule = store
        .schedule_create(&definition, builder_app::scheduling::now())
        .unwrap();
    store
        .schedule_enqueue(&schedule.id, builder_app::scheduling::now())
        .unwrap();
    serve_once(home.path()).await.unwrap();
    let runs = store.schedule_runs(&schedule.id, 10).unwrap();
    assert_eq!(runs[0].status, RunStatus::Failed);
    let detail = runs[0].detail.as_deref().unwrap();
    assert!(
        detail.contains("1 call failed and was not rerun successfully: `exit 7`"),
        "{detail}"
    );
    assert_eq!(
        store
            .tool_outcomes(runs[0].session_id.as_deref().unwrap())
            .unwrap()["check"],
        builder_store::ToolOutcome::Failed
    );
    assert!(matches!(
        store.schedule_get(&schedule.id).unwrap().state,
        ScheduleState::Paused
    ));
    server.abort();
}
#[tokio::test]
async fn configuration_failure_is_durable_and_does_not_poison_other_jobs() {
    let (home, _, server) = fixture(vec![]).await;
    let mut store = Store::open(home.path()).unwrap();
    let mut bad = definition(home.path());
    bad.profile = "removed-profile".into();
    let a = store.schedule_create(&bad, 1000).unwrap();
    let b = store
        .schedule_create(&definition(home.path()), 2000)
        .unwrap();
    serve_once(home.path()).await.unwrap();
    assert_eq!(
        store.schedule_runs(&a.id, 10).unwrap()[0].status,
        RunStatus::Failed
    );
    serve_once(home.path()).await.unwrap();
    assert_eq!(
        store.schedule_runs(&b.id, 10).unwrap()[0].status,
        RunStatus::Unverified
    );
    server.abort();
}
#[test]
fn daemon_prints_a_service_definition_without_installing_it() {
    let home = tempfile::tempdir().unwrap();
    let output = cli(home.path(), &["daemon", "--service", "launchd"]);
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout).unwrap().contains("<plist"));
}

#[tokio::test]
async fn deadline_cancels_generation_and_pauses_without_replaying() {
    let home = tempfile::tempdir().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Json(json!({"choices":[]}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = Config::default();
    let profile = config.profiles.get_mut("local").unwrap();
    profile.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    profile.stream = false;
    profile.pipeline.subagents = false;
    config.save(home.path()).unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut store = Store::open(home.path()).unwrap();
    let mut def = definition(home.path());
    def.timeout_seconds = 1;
    let schedule = store
        .schedule_create(&def, builder_app::scheduling::now())
        .unwrap();
    store
        .schedule_enqueue(&schedule.id, builder_app::scheduling::now())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), serve_once(home.path()))
        .await
        .unwrap()
        .unwrap();
    let runs = store.schedule_runs(&schedule.id, 10).unwrap();
    assert_eq!(runs[0].status, RunStatus::Failed);
    assert!(runs[0].detail.as_ref().unwrap().contains("deadline"));
    assert!(runs[0].session_id.is_some());
    serve_once(home.path()).await.unwrap();
    assert_eq!(store.schedule_runs(&schedule.id, 10).unwrap().len(), 1);
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_stops_an_active_daemon_and_records_interruption() {
    let home = tempfile::tempdir().unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Json(json!({"choices":[]}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = Config::default();
    let profile = config.profiles.get_mut("local").unwrap();
    profile.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    profile.stream = false;
    profile.pipeline.subagents = false;
    config.save(home.path()).unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut store = Store::open(home.path()).unwrap();
    let schedule = store
        .schedule_create(&definition(home.path()), builder_app::scheduling::now())
        .unwrap();
    store
        .schedule_enqueue(&schedule.id, builder_app::scheduling::now())
        .unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_buildog"))
        .arg("--home")
        .arg(home.path())
        .arg("daemon")
        .kill_on_drop(true)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            let runs = store.schedule_runs(&schedule.id, 10).unwrap();
            if runs[0].session_id.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().unwrap().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        store.schedule_runs(&schedule.id, 10).unwrap()[0].status,
        RunStatus::Interrupted
    );
    assert!(matches!(
        store.schedule_get(&schedule.id).unwrap().state,
        ScheduleState::Paused
    ));
    assert_scheduler_idle(&store).await;
    server.abort();
}

#[tokio::test]
async fn a_trusted_projects_deny_rule_refuses_a_tool_in_a_scheduled_run() {
    // `Access::Trust` asks nothing, so only the project's deny rule can stop
    // `touch`; the runner must open its workspace from the stack that carries
    // the project, not from the user's config alone.
    let run = |project: Option<&'static str>| async move {
        let call = json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"t","type":"function","function":{"name":"shell","arguments":"{\"command\":\"touch marker\",\"timeout_secs\":5}"}}]},"finish_reason":"tool_calls"}]});
        let done = json!({"choices":[{"message":{"role":"assistant","content":"Done"},"finish_reason":"stop"}]});
        let (home, _, server) = fixture(vec![call, done]).await;
        if let Some(project) = project {
            std::fs::write(home.path().join(".buildog.toml"), project).unwrap();
            let mut config = Config::load(home.path()).unwrap();
            config
                .trusted_workspaces
                .push(builder_config::TrustedWorkspace::Path(
                    dunce::canonicalize(home.path()).unwrap(),
                ));
            config.save(home.path()).unwrap();
        }
        let mut store = Store::open(home.path()).unwrap();
        let mut definition = definition(home.path());
        definition.access = Access::Trust;
        let schedule = store
            .schedule_create(&definition, builder_app::scheduling::now())
            .unwrap();
        store
            .schedule_enqueue(&schedule.id, builder_app::scheduling::now())
            .unwrap();
        serve_once(home.path()).await.unwrap();
        server.abort();
        home.path().join("marker").exists()
    };
    assert!(
        run(None).await,
        "without the project's rule the command runs"
    );
    assert!(
        !run(Some("[permissions]\ndeny_shell_prefixes = [\"touch\"]\n")).await,
        "the trusted project's deny rule must refuse it"
    );
}

#[tokio::test]
async fn a_scheduled_run_records_what_it_ignored_in_an_untrusted_workspace() {
    let done = json!({"choices":[{"message":{"role":"assistant","content":"Done"},"finish_reason":"stop"}]});
    let (home, _, server) = fixture(vec![done]).await;
    // Never trusted, so the project's file is ignored; the run must say so.
    std::fs::write(
        home.path().join(".buildog.toml"),
        "[permissions]\ndeny_shell_prefixes = [\"touch\"]\n",
    )
    .unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let schedule = store
        .schedule_create(&definition(home.path()), builder_app::scheduling::now())
        .unwrap();
    store
        .schedule_enqueue(&schedule.id, builder_app::scheduling::now())
        .unwrap();
    serve_once(home.path()).await.unwrap();
    server.abort();
    let detail = store.schedule_runs(&schedule.id, 10).unwrap()[0]
        .detail
        .clone()
        .unwrap_or_default();
    assert!(
        detail.contains("Notice:") && detail.contains("untrusted workspace"),
        "{detail}"
    );
}

#[tokio::test]
async fn scheduled_run_applies_definition_model_override() {
    let (home, requests, server) = fixture(vec![]).await;
    let mut store = Store::open(home.path()).unwrap();
    let mut def = definition(home.path());
    def.model = Some("Qwen/Qwen3-Coder-32B".into());
    let schedule = store
        .schedule_create(&def, builder_app::scheduling::now())
        .unwrap();
    store
        .schedule_enqueue(&schedule.id, builder_app::scheduling::now())
        .unwrap();
    serve_once(home.path()).await.unwrap();
    {
        let seen = requests.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["model"], "Qwen/Qwen3-Coder-32B");
    }
    assert_scheduler_idle(&store).await;
    server.abort();
}
