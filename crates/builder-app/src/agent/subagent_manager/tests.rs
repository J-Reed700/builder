use super::*;
use anyhow::Result;
use builder_core::domain::{
    execution::ToolOutcome,
    protocol::{Message, Role, Usage},
    session::{JournalRepository, Reopen, SessionRepository},
    subagent::{SavedReport, SubagentIsolation, SubagentRepository},
};
use builder_provider::{DynProvider, Event, Provider};
use builder_store::Store;
use builder_tools::Workspace;
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::{Barrier, Mutex as StdMutex};

type ScriptStep = Box<dyn Fn(&[Message]) -> Result<Message> + Send + Sync>;

struct ScriptedDynProvider {
    steps: StdMutex<VecDeque<ScriptStep>>,
}

impl ScriptedDynProvider {
    fn boxed(steps: Vec<ScriptStep>) -> Box<dyn DynProvider + Send + Sync> {
        Box::new(Self {
            steps: StdMutex::new(steps.into()),
        })
    }

    fn reply(text: impl Into<String>) -> Box<dyn DynProvider + Send + Sync> {
        let text = text.into();
        Self::boxed(vec![Box::new(move |_| {
            Ok(Message::text(Role::Assistant, text.clone()))
        })])
    }

    fn panicking(msg: &'static str) -> Box<dyn DynProvider + Send + Sync> {
        Self::boxed(vec![Box::new(move |_| panic!("{msg}"))])
    }
}

impl Provider for ScriptedDynProvider {
    async fn parallel_capacity(&self) -> Option<usize> {
        Some(2)
    }

    async fn context_capacity_for(&self, _model: &str) -> Option<usize> {
        Some(131_072)
    }

    async fn complete(
        &self,
        messages: &[Message],
        _tools: &[Value],
        emit: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        emit(Event::Usage(Usage {
            prompt_tokens: Some(120),
            completion_tokens: Some(40),
            ..Usage::default()
        }));
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Box::new(|_| Ok(Message::text(Role::Assistant, "done"))));
        step(messages)
    }
}

struct HangingProvider {
    entered: Arc<Barrier>,
}

impl Provider for HangingProvider {
    async fn context_capacity_for(&self, _model: &str) -> Option<usize> {
        Some(131_072)
    }

    async fn complete(
        &self,
        _messages: &[Message],
        _tools: &[Value],
        _emit: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        self.entered.wait();
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(Message::text(Role::Assistant, "late"))
    }
}

/// Long enough for a busy CI machine. A test that passes does not wait for it.
const PATIENCE: Duration = Duration::from_secs(60);

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    cond()
}

fn test_env() -> (tempfile::TempDir, Store, String, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let parent = store
        .create("local", "parent chat", dir.path(), "system")
        .unwrap();
    let ws = Workspace::unenforced(dir.path()).unwrap();
    (dir, store, parent, ws)
}

#[test]
fn background_slot_budget_reserves_one_slot_for_main_when_capacity_allows() {
    let profile = Profile::default();
    assert_eq!(
        SubagentManager::background_slot_budget(&profile, Some(4)),
        3
    );
    assert_eq!(
        SubagentManager::background_slot_budget(&profile, Some(2)),
        1
    );
    assert_eq!(
        SubagentManager::background_slot_budget(&profile, Some(1)),
        1
    );
    assert_eq!(SubagentManager::background_slot_budget(&profile, None), 3);
}

#[test]
fn panel_snapshots_hide_completed_and_keep_recent_failures() {
    let manager = SubagentManager::new(true);
    let now = Instant::now();
    {
        let mut entries = manager.entries.lock().unwrap();
        let make = |id: &str, status: SubagentStatus, finished_at: Option<Instant>| {
            let (cancel, _) = watch::channel(false);
            let (detach, _) = watch::channel(true);
            LiveEntry {
                snapshot: SubagentSnapshot {
                    call_id: id.into(),
                    session_id: format!("sess-{id}"),
                    parent_id: "parent-1".into(),
                    description: format!("task {id}"),
                    model: "test-model".into(),
                    isolation: SubagentIsolation::ReadOnly,
                    mode: SubagentMode::Background,
                    status,
                    activity: "working".into(),
                    actions: 2,
                    round: 1,
                    reporting: false,
                    context_used: 1200,
                    context_window: Some(64000),
                    total_tokens: 1500,
                    elapsed_ms: 1000,
                    slot_in_use: None,
                    slot_limit: None,
                    queue_position: None,
                    wait_elapsed_ms: 0,
                    finished_at_epoch_ms: None,
                    summary: None,
                    error: None,
                },
                queued_at: now,
                active_started_at: Some(now),
                started_at: now,
                finished_at,
                checkout: None,
                cancel,
                detach,
                settled: false,
            }
        };
        entries.push(make("wait", SubagentStatus::WaitingForSlot, None));
        entries.push(make("run", SubagentStatus::Running, None));
        entries.push(make("ok", SubagentStatus::Completed, Some(now)));
        entries.push(make("fail-recent", SubagentStatus::Failed, Some(now)));
        entries.push(make(
            "fail-old",
            SubagentStatus::Stopped,
            now.checked_sub(Duration::from_secs(35)),
        ));
    }
    let panel = manager.panel_snapshots(Some("parent-1"));
    let ids: Vec<_> = panel.iter().map(|s| s.call_id.as_str()).collect();
    assert_eq!(ids, vec!["wait", "run", "fail-recent"]);
}

#[test]
fn finished_subagents_are_forgotten_once_settled_and_off_the_panel() {
    let manager = SubagentManager::new(true);
    let now = Instant::now();
    {
        let mut entries = manager.entries.lock().unwrap();
        let make =
            |id: &str, status: SubagentStatus, finished_at: Option<Instant>, settled: bool| {
                let (cancel, _) = watch::channel(false);
                let (detach, _) = watch::channel(true);
                LiveEntry {
                    snapshot: SubagentSnapshot {
                        call_id: id.into(),
                        session_id: format!("sess-{id}"),
                        parent_id: "parent-1".into(),
                        description: format!("task {id}"),
                        model: "test-model".into(),
                        isolation: SubagentIsolation::ReadOnly,
                        mode: SubagentMode::Background,
                        status,
                        activity: "working".into(),
                        actions: 2,
                        round: 1,
                        reporting: false,
                        context_used: 1200,
                        context_window: Some(64000),
                        total_tokens: 1500,
                        elapsed_ms: 1000,
                        slot_in_use: None,
                        slot_limit: None,
                        queue_position: None,
                        wait_elapsed_ms: 0,
                        finished_at_epoch_ms: None,
                        summary: None,
                        error: None,
                    },
                    queued_at: now,
                    active_started_at: Some(now),
                    started_at: now,
                    finished_at,
                    checkout: None,
                    cancel,
                    detach,
                    settled,
                }
            };
        entries.push(make("run", SubagentStatus::Running, None, false));
        entries.push(make("ok", SubagentStatus::Completed, Some(now), true));
        entries.push(make(
            "ok-unsettled",
            SubagentStatus::Completed,
            Some(now),
            false,
        ));
        entries.push(make("fail-recent", SubagentStatus::Failed, Some(now), true));
        entries.push(make(
            "fail-old",
            SubagentStatus::Stopped,
            now.checked_sub(Duration::from_secs(35)),
            true,
        ));
        forget_finished(&mut entries);
    }
    // What is running, what has not handed its report on, and what the panel
    // still shows stay; the store keeps the rest for `/tasks`.
    let kept: Vec<_> = manager.snapshots().into_iter().map(|s| s.call_id).collect();
    assert_eq!(kept, ["run", "ok-unsettled", "fail-recent"]);
}

#[test]
fn background_all_foreground_promotes_only_active_foreground_agents() {
    let manager = SubagentManager::new(false);
    let (cancel, _) = watch::channel(false);
    let (detach, detach_rx) = watch::channel(false);
    {
        let mut entries = manager.entries.lock().unwrap();
        entries.push(LiveEntry {
            snapshot: SubagentSnapshot {
                call_id: "c1".into(),
                session_id: "s1".into(),
                parent_id: "p1".into(),
                description: "explore".into(),
                model: "m".into(),
                isolation: SubagentIsolation::ReadOnly,
                mode: SubagentMode::Foreground,
                status: SubagentStatus::Running,
                activity: "reading".into(),
                actions: 0,
                round: 1,
                reporting: false,
                context_used: 0,
                context_window: None,
                total_tokens: 0,
                elapsed_ms: 0,
                slot_in_use: None,
                slot_limit: None,
                queue_position: None,
                wait_elapsed_ms: 0,
                finished_at_epoch_ms: None,
                summary: None,
                error: None,
            },
            queued_at: Instant::now(),
            active_started_at: Some(Instant::now()),
            started_at: Instant::now(),
            finished_at: None,
            checkout: None,
            cancel,
            detach,
            settled: false,
        });
    }
    assert!(manager.has_foreground());
    assert_eq!(manager.background_all_foreground(), 1);
    assert!(!manager.has_foreground());
    assert!(*detach_rx.borrow());
}

#[test]
fn spawn_background_subagent_runs_persists_and_queues_completion() {
    let (_dir, store, parent, ws) = test_env();
    let manager = SubagentManager::new(true);
    let (sid, fg_rx, _) = manager
        .spawn_subagent(
            store.reopen().unwrap(),
            SpawnSubagentRequest {
                parent_session: parent.clone(),
                call_id: "call-bg-1".into(),
                description: "inspect auth".into(),
                prompt: "check auth".into(),
                isolation: SubagentIsolation::ReadOnly,
                apply_patch: false,
                mode: SubagentMode::Background,
                profile: Profile::default(),
                requested_model: None,
                workspace: ws,
                tool_filter: None,
                provider: ScriptedDynProvider::reply("Auth is verified."),
                parallel_capacity: Some(4),
                gate_active: false,
            },
        )
        .unwrap();
    assert!(fg_rx.is_none());
    assert!(wait_until(PATIENCE, || {
        manager.has_pending_completions(Some(&parent))
    }));

    let completions = manager.take_completions(Some(&parent));
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].session_id, sid);
    assert_eq!(completions[0].status, SubagentStatus::Completed);
    assert!(completions[0].report.contains("Auth is verified."));
    assert_eq!(manager.active_count(Some(&parent)), 0);
    assert!(manager.panel_snapshots(Some(&parent)).is_empty());

    let persisted = store.list_subagents(&parent).unwrap();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].status, SubagentStatus::Completed);
    assert_eq!(persisted[0].summary.as_deref(), Some("Auth is verified."));
}

#[test]
fn stop_requires_exact_parent_and_exact_id_no_prefix_or_cross_chat() {
    let (_dir, mut store, parent_a, ws) = test_env();
    let parent_b = store
        .create("local", "other chat", ws.root(), "system")
        .unwrap();
    let manager = SubagentManager::new(true);
    let entered = Arc::new(Barrier::new(2));
    let entered_clone = Arc::clone(&entered);

    let blocking_provider: Box<dyn DynProvider + Send + Sync> = Box::new(HangingProvider {
        entered: entered_clone,
    });

    let (sid_a, _, _) = manager
        .spawn_subagent(
            store.reopen().unwrap(),
            SpawnSubagentRequest {
                parent_session: parent_a.clone(),
                call_id: "call-alpha".into(),
                description: "task a".into(),
                prompt: "work".into(),
                isolation: SubagentIsolation::ReadOnly,
                apply_patch: false,
                mode: SubagentMode::Background,
                profile: Profile::default(),
                requested_model: None,
                workspace: ws,
                tool_filter: None,
                provider: blocking_provider,
                parallel_capacity: Some(4),
                gate_active: false,
            },
        )
        .unwrap();

    entered.wait();

    // Prefix match must be refused.
    let prefix = &sid_a[..1];
    assert!(!manager.stop(&parent_a, prefix));
    assert!(!manager.stop(&parent_a, "call-"));
    assert!(!manager.stop(&parent_a, ""));

    // Wrong parent chat must be refused even with exact session_id/call_id.
    assert!(!manager.stop(&parent_b, &sid_a));
    assert!(!manager.stop(&parent_b, "call-alpha"));
    assert_eq!(manager.active_count(Some(&parent_a)), 1);

    // Exact parent + exact ID stops ONLY that subagent.
    assert!(manager.stop(&parent_a, &sid_a));
    assert!(wait_until(PATIENCE, || {
        manager.active_count(Some(&parent_a)) == 0
    }));
    let snap = manager.snapshots_for_parent(&parent_a);
    assert_eq!(snap[0].status, SubagentStatus::Stopped);
}

#[test]
fn waiting_after_stop_all_leaves_no_worktree_behind() {
    let (dir, store, parent, ws) = test_env();
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "base",
        ][..],
    ] {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
    }
    let manager = SubagentManager::new(true);
    let entered = Arc::new(Barrier::new(2));
    manager
        .spawn_subagent(
            store.reopen().unwrap(),
            SpawnSubagentRequest {
                parent_session: parent.clone(),
                call_id: "call-worktree".into(),
                description: "isolated task".into(),
                prompt: "work".into(),
                isolation: SubagentIsolation::Worktree,
                apply_patch: false,
                mode: SubagentMode::Background,
                profile: Profile::default(),
                requested_model: None,
                workspace: ws,
                tool_filter: None,
                provider: Box::new(HangingProvider {
                    entered: Arc::clone(&entered),
                }),
                parallel_capacity: Some(4),
                gate_active: false,
            },
        )
        .unwrap();
    entered.wait();
    let worktrees = dir.path().join(".buildog/worktrees");
    // Worktree directories, and the owner locks beside them.
    let count = || std::fs::read_dir(&worktrees).map_or(0, |entries| entries.count());
    assert_eq!(count(), 2);

    manager.stop_all();
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(manager.wait_until_idle(Duration::from_secs(10)));

    assert_eq!(manager.active_count(None), 0);
    assert_eq!(count(), 0);
}

/// Make `dir` a git repository with one empty commit, so a worktree child can
/// start from it.
fn init_git_repo(dir: &std::path::Path) {
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "base",
        ][..],
    ] {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success());
    }
}

/// Spawn a background child of `parent` that runs `provider` and wait for its
/// completion.
fn run_background(
    store: &Store,
    parent: &str,
    ws: Workspace,
    isolation: SubagentIsolation,
    provider: Box<dyn DynProvider + Send + Sync>,
) -> SubagentCompletion {
    let manager = SubagentManager::new(true);
    manager
        .spawn_subagent(
            store.reopen().unwrap(),
            SpawnSubagentRequest {
                parent_session: parent.to_owned(),
                call_id: "call-bg".into(),
                description: "background task".into(),
                prompt: "work".into(),
                isolation,
                apply_patch: false,
                mode: SubagentMode::Background,
                profile: Profile::default(),
                requested_model: None,
                workspace: ws,
                tool_filter: None,
                provider,
                parallel_capacity: Some(4),
                gate_active: false,
            },
        )
        .unwrap();
    assert!(wait_until(Duration::from_secs(20), || {
        manager.has_pending_completions(Some(parent))
    }));
    let mut completions = manager.take_completions(Some(parent));
    assert_eq!(completions.len(), 1);
    completions.remove(0)
}

/// Managed workers finalize under `FinalizePolicy::Lenient`: a worktree that
/// cannot be read back in full costs only the diff, never the report. (By
/// contrast, direct foreground delegation uses `FinalizePolicy::Strict` and
/// fails the parent's tool call with the read error.)
#[cfg(unix)]
#[test]
fn a_background_worktree_report_survives_a_diff_that_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    let (dir, store, parent, ws) = test_env();
    init_git_repo(dir.path());
    let worktrees = dir.path().join(".buildog/worktrees");
    let unreadable = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&unreadable);
    // The child leaves a file in its worktree that the diff cannot read.
    let provider = ScriptedDynProvider::boxed(vec![Box::new(move |_| {
        for entry in std::fs::read_dir(&worktrees).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                let file = path.join("unreadable.txt");
                std::fs::write(&file, "x").unwrap();
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
                seen.store(std::fs::File::open(&file).is_err(), Ordering::SeqCst);
            }
        }
        Ok(Message::text(Role::Assistant, "Child report text."))
    })]);

    let completion = run_background(&store, &parent, ws, SubagentIsolation::Worktree, provider);
    if !unreadable.load(Ordering::SeqCst) {
        eprintln!("skipped: running as root, so nothing is unreadable");
        return;
    }

    let report = &completion.report;
    assert_eq!(completion.status, SubagentStatus::Completed, "{report}");
    assert!(report.contains("Child report text."), "{report}");
    assert!(report.contains("unreadable.txt"), "{report}");
    let persisted = store.list_subagents(&parent).unwrap();
    assert_eq!(persisted[0].status, SubagentStatus::Completed);
    assert_eq!(persisted[0].error, None);
}

/// A background child that stops before reporting, with nothing gathered,
/// records its own error; only its report says what stopped.
#[test]
fn a_background_child_that_never_reported_records_its_own_error() {
    for (isolation, stopped) in [
        (
            SubagentIsolation::ReadOnly,
            "Subagent stopped before reporting",
        ),
        (
            SubagentIsolation::Worktree,
            "Worktree subagent stopped before reporting",
        ),
    ] {
        let (dir, store, parent, ws) = test_env();
        init_git_repo(dir.path());
        let offline: Vec<ScriptStep> = (0..8)
            .map(|_| -> ScriptStep { Box::new(|_| anyhow::bail!("model offline")) })
            .collect();

        let completion = run_background(
            &store,
            &parent,
            ws,
            isolation,
            ScriptedDynProvider::boxed(offline),
        );

        assert_eq!(completion.status, SubagentStatus::Failed);
        let persisted = store.list_subagents(&parent).unwrap();
        let error = persisted[0].error.as_deref().unwrap();
        assert!(error.contains("model offline"), "{error}");
        assert!(!error.contains(stopped), "{error}");
        assert_eq!(completion.report, format!("ERROR: {stopped}: {error}"));
    }
}

#[test]
fn crashed_worker_marks_failed_and_notifies_background_and_foreground() {
    let (_dir, store, parent, ws) = test_env();
    let manager = SubagentManager::new(true);

    // 1. Background crash must transition to Failed and deliver completion.
    let (bg_sid, _, _) = manager
        .spawn_subagent(
            store.reopen().unwrap(),
            SpawnSubagentRequest {
                parent_session: parent.clone(),
                call_id: "call-crash-bg".into(),
                description: "boom bg".into(),
                prompt: "crash".into(),
                isolation: SubagentIsolation::ReadOnly,
                apply_patch: false,
                mode: SubagentMode::Background,
                profile: Profile::default(),
                requested_model: None,
                workspace: ws.clone(),
                tool_filter: None,
                provider: ScriptedDynProvider::panicking("simulated worker panic"),
                parallel_capacity: Some(4),
                gate_active: false,
            },
        )
        .unwrap();
    assert!(wait_until(PATIENCE, || {
        manager.has_pending_completions(Some(&parent))
    }));
    let completions = manager.take_completions(Some(&parent));
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].session_id, bg_sid);
    assert_eq!(completions[0].status, SubagentStatus::Failed);
    assert!(completions[0].report.contains("simulated worker panic"));
    assert_eq!(manager.active_count(Some(&parent)), 0);
    assert_eq!(
        manager.active_on_endpoint(&Profile::default().endpoint_key()),
        0
    );

    // 2. Foreground crash must resolve fg_rx with ToolOutcome::Failed, NOT "moved to background".
    let (_fg_sid, fg_rx, _) = manager
        .spawn_subagent(
            store.reopen().unwrap(),
            SpawnSubagentRequest {
                parent_session: parent.clone(),
                call_id: "call-crash-fg".into(),
                description: "boom fg".into(),
                prompt: "crash".into(),
                isolation: SubagentIsolation::ReadOnly,
                apply_patch: false,
                mode: SubagentMode::Foreground,
                profile: Profile::default(),
                requested_model: None,
                workspace: ws,
                tool_filter: None,
                provider: ScriptedDynProvider::panicking("foreground panic"),
                parallel_capacity: Some(4),
                gate_active: false,
            },
        )
        .unwrap();
    let fg_outcome = fg_rx.unwrap().blocking_recv().unwrap();
    assert_eq!(fg_outcome.outcome, ToolOutcome::Failed);
    assert!(!fg_outcome.detached_to_background);
    assert!(fg_outcome.output.contains("foreground panic"));
}

#[test]
fn stopping_subagent_purges_queued_and_marks_taken_approval_cancelled() {
    let manager = SubagentManager::new(true);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (detach_tx, _) = watch::channel(true);
    {
        let mut entries = manager.entries.lock().unwrap();
        entries.push(LiveEntry {
            snapshot: SubagentSnapshot {
                call_id: "c-app".into(),
                session_id: "s-app".into(),
                parent_id: "p-app".into(),
                description: "worktree task".into(),
                model: "m".into(),
                isolation: SubagentIsolation::Worktree,
                mode: SubagentMode::Background,
                status: SubagentStatus::Running,
                activity: "working".into(),
                actions: 0,
                round: 1,
                reporting: false,
                context_used: 0,
                context_window: None,
                total_tokens: 0,
                elapsed_ms: 0,
                slot_in_use: None,
                slot_limit: None,
                queue_position: None,
                wait_elapsed_ms: 0,
                finished_at_epoch_ms: None,
                summary: None,
                error: None,
            },
            queued_at: Instant::now(),
            active_started_at: Some(Instant::now()),
            started_at: Instant::now(),
            finished_at: None,
            checkout: None,
            cancel: cancel_tx,
            detach: detach_tx,
            settled: false,
        });
    }

    let mgr_thread = Arc::clone(&manager);
    let handle = std::thread::spawn(move || {
        let action = builder_tools::Action::Shell {
            command: "cargo test".into(),
            timeout_secs: None,
        };
        let approval = Approval::new(&action, Some("needs approval"));
        mgr_thread.request_approval(
            ApprovalRequestMeta {
                call_id: "c-app",
                session_id: "s-app",
                parent_id: "p-app",
                subagent_description: "worktree task",
            },
            &approval,
            &cancel_rx,
        )
    });

    assert!(wait_until(Duration::from_secs(2), || {
        manager.has_pending_approval(Some("p-app"))
    }));

    // Stopping before the approval is popped purges it immediately.
    assert!(manager.stop("p-app", "s-app"));
    assert!(!manager.has_pending_approval(Some("p-app")));
    assert!(manager.take_approval(Some("p-app")).is_none());
    assert!(!handle.join().unwrap());

    // Also test an already-taken approval being marked cancelled on stop.
    let (cancel_tx2, cancel_rx2) = watch::channel(false);
    let (detach_tx2, _) = watch::channel(true);
    {
        let mut entries = manager.entries.lock().unwrap();
        entries[0].snapshot.status = SubagentStatus::Running;
        entries[0].cancel = cancel_tx2;
        entries[0].detach = detach_tx2;
    }
    let mgr_thread2 = Arc::clone(&manager);
    let handle2 = std::thread::spawn(move || {
        let action = builder_tools::Action::Shell {
            command: "cargo build".into(),
            timeout_secs: None,
        };
        let approval = Approval::new(&action, None);
        mgr_thread2.request_approval(
            ApprovalRequestMeta {
                call_id: "c-app",
                session_id: "s-app",
                parent_id: "p-app",
                subagent_description: "worktree task",
            },
            &approval,
            &cancel_rx2,
        )
    });
    assert!(wait_until(Duration::from_secs(2), || {
        manager.has_pending_approval(Some("p-app"))
    }));
    let taken = manager.take_approval(Some("p-app")).unwrap();
    assert!(!taken.is_cancelled());
    assert!(manager.stop("p-app", "s-app"));
    assert!(taken.is_cancelled());
    assert!(!taken.respond(true));
    assert!(!handle2.join().unwrap());
}

#[test]
fn gate_switch_defers_without_stalling_and_pins_new_subagents_after_switch() {
    let manager = SubagentManager::new(true);
    let ep = "http://localhost:8080";

    // Register an active subagent on planner-model on a llama-gate endpoint.
    let run_guard = manager
        .endpoints
        .register_run(ep, "planner-model", true)
        .unwrap();

    // Routed switch to implementer-model MUST defer immediately (never block).
    match manager.try_begin_endpoint_switch(ep, "implementer-model", true, Some("planner-model")) {
        EndpointSwitchDecision::Deferred { active_count } => assert_eq!(active_count, 1),
        EndpointSwitchDecision::Proceed(_) => panic!("expected deferral while subagent runs"),
    }

    // Once the planner subagent finishes, the switch proceeds and pins implementer-model.
    drop(run_guard);
    let permit = match manager.try_begin_endpoint_switch(
        ep,
        "implementer-model",
        true,
        Some("planner-model"),
    ) {
        EndpointSwitchDecision::Proceed(p) => p,
        EndpointSwitchDecision::Deferred { .. } => panic!("expected switch to proceed"),
    };
    permit.commit("implementer-model", true);

    // Any newly requested subagent for planner-model is pinned to implementer-model.
    let resolved =
        manager.resolve_subagent_model(ep, "planner-model", true, Some("implementer-model"));
    assert_eq!(resolved.model, "implementer-model");
    assert_eq!(resolved.pinned_from.as_deref(), Some("planner-model"));

    // Direct raced registration for planner-model is rejected.
    assert!(
        manager
            .endpoints
            .register_run(ep, "planner-model", true)
            .is_err()
    );
    // Registration on the pinned model succeeds.
    let _ok = manager
        .endpoints
        .register_run(ep, "implementer-model", true)
        .unwrap();
}

#[test]
fn dynamic_endpoint_concurrency_limit_updates_for_later_profiles() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let manager = SubagentManager::new(true);
        let ep = "http://localhost:8081";
        let (_tx, mut rx1) = watch::channel(false);
        let (_tx2, mut rx2) = watch::channel(false);

        // First profile sets limit = 1.
        let p1 = manager
            .endpoints
            .acquire_slot(ep, 1, &mut rx1, |_| {})
            .await
            .unwrap();

        // Second profile raises limit to 2; it must acquire immediately without waiting on p1!
        let p2 = tokio::time::timeout(
            Duration::from_millis(200),
            manager.endpoints.acquire_slot(ep, 2, &mut rx2, |_| {}),
        )
        .await
        .expect("raising limit to 2 must not stall")
        .unwrap();

        // Lowering limit back to 1 blocks a third caller until both p1 and p2 drop.
        let (_tx3, mut rx3) = watch::channel(false);
        let third_blocked = tokio::time::timeout(
            Duration::from_millis(50),
            manager.endpoints.acquire_slot(ep, 1, &mut rx3, |_| {}),
        )
        .await
        .is_err();
        assert!(third_blocked);

        drop(p1);
        drop(p2);
        let _p3 = tokio::time::timeout(
            Duration::from_millis(200),
            manager.endpoints.acquire_slot(ep, 1, &mut rx3, |_| {}),
        )
        .await
        .expect("slot should be available once earlier permits drop")
        .unwrap();
    });
}

#[test]
fn followup_message_runs_in_background_and_delivers_report() {
    let (_dir, store, parent, ws) = test_env();
    let manager = SubagentManager::new(true);
    let (sid, _, _) = manager
        .spawn_subagent(
            store.reopen().unwrap(),
            SpawnSubagentRequest {
                parent_session: parent.clone(),
                call_id: "call-f1".into(),
                description: "explore".into(),
                prompt: "first question".into(),
                isolation: SubagentIsolation::ReadOnly,
                apply_patch: false,
                mode: SubagentMode::Background,
                profile: Profile::default(),
                requested_model: None,
                workspace: ws.clone(),
                tool_filter: None,
                provider: ScriptedDynProvider::reply("First answer."),
                parallel_capacity: Some(4),
                gate_active: false,
            },
        )
        .unwrap();
    assert!(wait_until(PATIENCE, || {
        manager.has_pending_completions(Some(&parent))
    }));
    let _ = manager.take_completions(Some(&parent));

    manager
        .send_followup_message(
            store.reopen().unwrap(),
            FollowupSubagentRequest {
                parent_session: parent.clone(),
                child_session: sid.clone(),
                description: "explore".into(),
                message: "follow up question".into(),
                profile: Profile::default(),
                workspace: ws,
                tool_filter: None,
                provider: ScriptedDynProvider::reply("Follow-up answer."),
                gate_active: false,
            },
        )
        .unwrap();
    assert!(wait_until(PATIENCE, || {
        manager.has_pending_completions(Some(&parent))
    }));
    let completions = manager.take_completions(Some(&parent));
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].session_id, sid);
    assert_eq!(completions[0].status, SubagentStatus::Completed);
    assert!(
        completions[0].report.contains("Follow-up answer."),
        "unexpected report: {:?}; messages: {:?}",
        completions[0].report,
        store.history_messages(&sid).unwrap()
    );
}

#[test]
fn a_followup_waits_for_the_one_slot_a_two_slot_server_leaves_subagents() {
    let (_dir, mut store, parent, ws) = test_env();
    let manager = SubagentManager::new(true);
    let child = store
        .create_subagent(&parent, "call-w1", "explore", "system")
        .unwrap();
    let endpoint_key = Profile::default().endpoint_key();
    let (_cancel, mut cancel_rx) = watch::channel(false);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let running = rt
        .block_on(
            manager
                .endpoints
                .acquire_slot(&endpoint_key, 1, &mut cancel_rx, |_| {}),
        )
        .unwrap();

    manager
        .send_followup_message(
            store.reopen().unwrap(),
            FollowupSubagentRequest {
                parent_session: parent.clone(),
                child_session: child,
                description: "explore".into(),
                message: "follow up question".into(),
                profile: Profile::default(),
                workspace: ws,
                tool_filter: None,
                provider: ScriptedDynProvider::reply("Follow-up answer."),
                gate_active: false,
            },
        )
        .unwrap();
    assert!(!wait_until(Duration::from_millis(300), || {
        manager.has_pending_completions(Some(&parent))
    }));

    drop(running);
    assert!(wait_until(PATIENCE, || {
        manager.has_pending_completions(Some(&parent))
    }));
}

#[test]
fn foreground_detach_via_ctrl_b_delivers_report_as_background_completion() {
    let (_dir, store, parent, ws) = test_env();
    let manager = SubagentManager::new(false);
    let started = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let started_c = Arc::clone(&started);
    let release_c = Arc::clone(&release);

    let provider = ScriptedDynProvider::boxed(vec![Box::new(move |_| {
        started_c.wait();
        release_c.wait();
        Ok(Message::text(Role::Assistant, "Detached report ready."))
    })]);

    let (sid, _fg_rx, detach_rx) = manager
        .spawn_subagent(
            store.reopen().unwrap(),
            SpawnSubagentRequest {
                parent_session: parent.clone(),
                call_id: "call-detach".into(),
                description: "slow task".into(),
                prompt: "go".into(),
                isolation: SubagentIsolation::ReadOnly,
                apply_patch: false,
                mode: SubagentMode::Foreground,
                profile: Profile::default(),
                requested_model: None,
                workspace: ws,
                tool_filter: None,
                provider,
                parallel_capacity: Some(4),
                gate_active: false,
            },
        )
        .unwrap();

    started.wait();
    assert_eq!(manager.background_all_foreground(), 1);
    assert!(*detach_rx.borrow());
    release.wait();

    assert!(wait_until(PATIENCE, || {
        manager.has_pending_completions(Some(&parent))
    }));
    let completions = manager.take_completions(Some(&parent));
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].session_id, sid);
    assert!(completions[0].report.contains("Detached report ready."));
}

#[test]
fn recovery_queues_unreceived_reports_once_and_interrupts_what_no_one_runs() {
    use builder_core::domain::subagent::{INTERRUPTED_REPORT, SubagentFinishMeta};

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let parent = store
        .create("parent", "local", home.path(), "system")
        .unwrap();
    let finished = store
        .create_subagent(&parent, "a", "finished", "system")
        .unwrap();
    let cut = store
        .create_subagent(&parent, "b", "cut short", "system")
        .unwrap();
    // In the background: its parent waits for no call of its own to say it
    // was interrupted.
    store
        .record_subagent_start(
            &cut,
            &builder_core::domain::subagent::SubagentStartMeta {
                description: "cut short",
                model: "m",
                isolation: SubagentIsolation::ReadOnly,
                mode: SubagentMode::Background,
                context_window: None,
            },
        )
        .unwrap();
    store
        .finish_subagent(
            &finished,
            &SubagentFinishMeta {
                status: SubagentStatus::Completed,
                actions: 1,
                context_used: 0,
                context_window: None,
                total_tokens: 0,
                elapsed_ms: 0,
                summary: Some("summary"),
                error: None,
                report: Some(SavedReport {
                    text: "what it found",
                    delivered: false,
                }),
            },
        )
        .unwrap();

    // A new process: nothing runs these any more.
    let manager = SubagentManager::new(true);
    assert_eq!(manager.recover(&mut store, &parent).unwrap(), 2);
    // Recovering again (another start, a remote list) queues nothing twice.
    assert_eq!(manager.recover(&mut store, &parent).unwrap(), 0);
    let completions = manager.take_completions(Some(&parent));
    let got: Vec<(&str, &str)> = completions
        .iter()
        .map(|c| (c.session_id.as_str(), c.report.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            (finished.as_str(), "what it found"),
            (cut.as_str(), INTERRUPTED_REPORT)
        ]
    );
    assert_eq!(completions[1].status, SubagentStatus::Failed);

    // Taken but not delivered (a failed submit puts them back): still
    // recoverable after a restart until marked delivered.
    let restarted = SubagentManager::new(true);
    assert_eq!(restarted.recover(&mut store, &parent).unwrap(), 2);
    store
        .set_subagents_delivered(&[finished.clone(), cut.clone()], true)
        .unwrap();
    assert_eq!(
        SubagentManager::new(true)
            .recover(&mut store, &parent)
            .unwrap(),
        0
    );
}

#[test]
fn a_report_in_flight_is_queued_once_until_it_is_settled_or_put_back() {
    use builder_core::domain::subagent::SubagentFinishMeta;

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let parent = store
        .create("parent", "local", home.path(), "system")
        .unwrap();
    let mut finished = Vec::new();
    for (name, report) in [("a", "first report"), ("b", "second report")] {
        let id = store
            .create_subagent(&parent, name, name, "system")
            .unwrap();
        store
            .finish_subagent(
                &id,
                &SubagentFinishMeta {
                    status: SubagentStatus::Completed,
                    actions: 1,
                    context_used: 0,
                    context_window: None,
                    total_tokens: 0,
                    elapsed_ms: 0,
                    summary: None,
                    error: None,
                    report: Some(SavedReport {
                        text: report,
                        delivered: false,
                    }),
                },
            )
            .unwrap();
        finished.push(id);
    }
    let ids = |items: &[SubagentCompletion]| -> Vec<String> {
        items.iter().map(|item| item.session_id.clone()).collect()
    };

    let manager = SubagentManager::new(true);
    assert_eq!(manager.recover(&mut store, &parent).unwrap(), 2);
    assert_eq!(
        manager.parents_awaiting_delivery(),
        std::slice::from_ref(&parent)
    );

    // A batch holds what fits, and always the first report.
    let first = manager.take_batch(&parent, 1);
    assert_eq!(ids(&first), finished[..1]);
    // While a delivery is in flight no other starts for the parent, and a
    // recovery (another run's start, a remote list) queues nothing again.
    assert!(manager.parents_awaiting_delivery().is_empty());
    assert_eq!(manager.recover(&mut store, &parent).unwrap(), 0);

    // Put back after a failure that may pass, it is first again.
    manager.requeue(first);
    let both = manager.take_batch(&parent, usize::MAX);
    assert_eq!(ids(&both), finished);
    assert!(!manager.has_pending_completions(Some(&parent)));

    // Settled without being marked delivered (refused for good), the store
    // still holds them for the parent's next recovery.
    manager.settle(&ids(&both));
    assert_eq!(manager.recover(&mut store, &parent).unwrap(), 2);
    let again = manager.take_completions(Some(&parent));
    store.set_subagents_delivered(&ids(&again), true).unwrap();
    manager.settle(&ids(&again));
    assert_eq!(manager.recover(&mut store, &parent).unwrap(), 0);
    assert!(manager.parents_awaiting_delivery().is_empty());
}

#[test]
fn waiting_for_slot_tracks_queue_wait_timer_and_transitions_to_active_running_with_live_tokens() {
    struct GatedUsageProvider {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
        prompt_tokens: u64,
        completion_tokens: u64,
        reply: &'static str,
    }

    impl Provider for GatedUsageProvider {
        async fn context_capacity_for(&self, _model: &str) -> Option<usize> {
            Some(131_072)
        }

        async fn complete(
            &self,
            _messages: &[Message],
            _tools: &[Value],
            emit: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            emit(Event::Usage(Usage {
                prompt_tokens: Some(self.prompt_tokens),
                completion_tokens: Some(self.completion_tokens),
                ..Usage::default()
            }));
            self.entered.wait();
            self.release.wait();
            Ok(Message::text(Role::Assistant, self.reply))
        }
    }

    let (_dir, store, parent, ws) = test_env();
    let manager = SubagentManager::new(true);
    let profile = Profile::default();
    let endpoint_key = profile.endpoint_key();

    let a1_entered = Arc::new(Barrier::new(2));
    let a1_release = Arc::new(Barrier::new(2));
    let a2_entered = Arc::new(Barrier::new(2));
    let a2_release = Arc::new(Barrier::new(2));

    let (sid1, _, _) = manager
        .spawn_subagent(
            store.reopen().unwrap(),
            SpawnSubagentRequest {
                parent_session: parent.clone(),
                call_id: "call-slot-1".into(),
                description: "first agent".into(),
                prompt: "work 1".into(),
                isolation: SubagentIsolation::ReadOnly,
                apply_patch: false,
                mode: SubagentMode::Background,
                profile: profile.clone(),
                requested_model: None,
                workspace: ws.clone(),
                tool_filter: None,
                provider: Box::new(GatedUsageProvider {
                    entered: Arc::clone(&a1_entered),
                    release: Arc::clone(&a1_release),
                    prompt_tokens: 100,
                    completion_tokens: 25,
                    reply: "first done",
                }),
                parallel_capacity: Some(1),
                gate_active: false,
            },
        )
        .unwrap();

    a1_entered.wait();

    let (sid2, _, _) = manager
        .spawn_subagent(
            store.reopen().unwrap(),
            SpawnSubagentRequest {
                parent_session: parent.clone(),
                call_id: "call-slot-2".into(),
                description: "second agent".into(),
                prompt: "work 2".into(),
                isolation: SubagentIsolation::ReadOnly,
                apply_patch: false,
                mode: SubagentMode::Background,
                profile: profile.clone(),
                requested_model: None,
                workspace: ws,
                tool_filter: None,
                provider: Box::new(GatedUsageProvider {
                    entered: Arc::clone(&a2_entered),
                    release: Arc::clone(&a2_release),
                    prompt_tokens: 200,
                    completion_tokens: 55,
                    reply: "second done",
                }),
                parallel_capacity: Some(1),
                gate_active: false,
            },
        )
        .unwrap();

    assert!(wait_until(PATIENCE, || {
        manager
            .panel_snapshots(Some(&parent))
            .into_iter()
            .find(|s| s.session_id == sid2)
            .is_some_and(|s| {
                s.status == SubagentStatus::WaitingForSlot
                    && s.slot_in_use == Some(1)
                    && s.slot_limit == Some(1)
                    && s.queue_position == Some(1)
            })
    }));

    let snap2_t0 = manager
        .panel_snapshots(Some(&parent))
        .into_iter()
        .find(|s| s.session_id == sid2)
        .unwrap();
    assert_eq!(snap2_t0.elapsed_ms, 0);
    std::thread::sleep(Duration::from_millis(30));
    let snap2_t1 = manager
        .panel_snapshots(Some(&parent))
        .into_iter()
        .find(|s| s.session_id == sid2)
        .unwrap();
    assert_eq!(snap2_t1.status, SubagentStatus::WaitingForSlot);
    assert_eq!(snap2_t1.elapsed_ms, 0);
    assert!(
        snap2_t1.wait_elapsed_ms > snap2_t0.wait_elapsed_ms,
        "wait_elapsed_ms should advance while waiting: {} -> {}",
        snap2_t0.wait_elapsed_ms,
        snap2_t1.wait_elapsed_ms
    );
    assert_eq!(
        manager.slot_summary(),
        vec![EndpointSlotSummary {
            endpoint_key: endpoint_key.clone(),
            in_use: 1,
            limit: 1,
            queued: 1,
        }]
    );

    // Finish agent 1; agent 2 acquires the slot and begins active work.
    a1_release.wait();
    a2_entered.wait();

    assert!(wait_until(PATIENCE, || {
        manager
            .panel_snapshots(Some(&parent))
            .into_iter()
            .find(|s| s.session_id == sid2)
            .is_some_and(|s| {
                s.status == SubagentStatus::Running
                    && s.queue_position.is_none()
                    && s.slot_in_use.is_none()
                    && s.slot_limit.is_none()
                    && s.total_tokens == 255
            })
    }));

    let active_t0 = manager
        .panel_snapshots(Some(&parent))
        .into_iter()
        .find(|s| s.session_id == sid2)
        .unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let active_t1 = manager
        .panel_snapshots(Some(&parent))
        .into_iter()
        .find(|s| s.session_id == sid2)
        .unwrap();
    assert!(active_t1.elapsed_ms > active_t0.elapsed_ms);
    assert_eq!(
        manager.slot_summary(),
        vec![EndpointSlotSummary {
            endpoint_key,
            in_use: 1,
            limit: 1,
            queued: 0,
        }]
    );

    a2_release.wait();
    assert!(wait_until(PATIENCE, || {
        manager.active_count(Some(&parent)) == 0
    }));
    let completions = manager.take_completions(Some(&parent));
    assert_eq!(completions.len(), 2);
    assert!(completions.iter().any(|c| c.session_id == sid1));
    assert!(completions.iter().any(|c| c.session_id == sid2));
}

#[test]
fn cancelling_waiting_subagent_records_zero_active_elapsed_and_clears_queue() {
    let (_dir, store, parent, ws) = test_env();
    let manager = SubagentManager::new(true);
    let entered = Arc::new(Barrier::new(2));

    let (_sid1, _, _) = manager
        .spawn_subagent(
            store.reopen().unwrap(),
            SpawnSubagentRequest {
                parent_session: parent.clone(),
                call_id: "call-busy".into(),
                description: "busy task".into(),
                prompt: "hold slot".into(),
                isolation: SubagentIsolation::ReadOnly,
                apply_patch: false,
                mode: SubagentMode::Background,
                profile: Profile::default(),
                requested_model: None,
                workspace: ws.clone(),
                tool_filter: None,
                provider: Box::new(HangingProvider {
                    entered: Arc::clone(&entered),
                }),
                parallel_capacity: Some(1),
                gate_active: false,
            },
        )
        .unwrap();
    entered.wait();

    let (sid2, _, _) = manager
        .spawn_subagent(
            store.reopen().unwrap(),
            SpawnSubagentRequest {
                parent_session: parent.clone(),
                call_id: "call-wait-cancel".into(),
                description: "queued task".into(),
                prompt: "wait then cancel".into(),
                isolation: SubagentIsolation::ReadOnly,
                apply_patch: false,
                mode: SubagentMode::Background,
                profile: Profile::default(),
                requested_model: None,
                workspace: ws,
                tool_filter: None,
                provider: ScriptedDynProvider::reply("never runs"),
                parallel_capacity: Some(1),
                gate_active: false,
            },
        )
        .unwrap();

    assert!(wait_until(PATIENCE, || {
        manager
            .panel_snapshots(Some(&parent))
            .into_iter()
            .any(|s| s.session_id == sid2 && s.queue_position == Some(1))
    }));
    std::thread::sleep(Duration::from_millis(20));

    assert!(manager.stop(&parent, &sid2));
    assert!(wait_until(PATIENCE, || {
        manager
            .snapshots_for_parent(&parent)
            .into_iter()
            .find(|s| s.session_id == sid2)
            .is_some_and(|s| s.status == SubagentStatus::Stopped)
    }));

    let snap2 = manager
        .snapshots_for_parent(&parent)
        .into_iter()
        .find(|s| s.session_id == sid2)
        .unwrap();
    assert_eq!(snap2.elapsed_ms, 0);
    assert!(snap2.wait_elapsed_ms >= 15);
    assert_eq!(snap2.queue_position, None);
    let record2 = store.subagent(&sid2).unwrap().unwrap();
    assert_eq!(record2.status, SubagentStatus::Stopped);
    assert_eq!(record2.elapsed_ms, 0);
    assert_eq!(manager.slot_summary()[0].queued, 0);

    manager.stop_all();
    assert!(wait_until(PATIENCE, || {
        manager.active_count(Some(&parent)) == 0
    }));
}

#[test]
fn waiting_for_slot_activity_and_snapshot_serde_backwards_compatibility() {
    let act1 = crate::agent::SubagentActivity::WaitingForSlot {
        in_use: 1,
        limit: 1,
        queue_position: 1,
    };
    assert!(!act1.is_live());
    assert_eq!(format_activity(&act1), "waiting for slot (1/1 busy)");

    let act2 = crate::agent::SubagentActivity::WaitingForSlot {
        in_use: 2,
        limit: 2,
        queue_position: 3,
    };
    assert!(!act2.is_live());
    assert_eq!(format_activity(&act2), "waiting for slot (#3, 2/2 busy)");

    let legacy_json = serde_json::json!({
        "call_id": "c1",
        "session_id": "s1",
        "parent_id": "p1",
        "description": "legacy",
        "model": "m",
        "isolation": "readonly",
        "mode": "background",
        "status": "running",
        "activity": "thinking",
        "actions": 1,
        "round": 1,
        "reporting": false,
        "context_used": 100,
        "context_window": 4096,
        "total_tokens": 150,
        "elapsed_ms": 500,
        "finished_at_epoch_ms": null,
        "summary": null,
        "error": null
    });
    let snap: SubagentSnapshot = serde_json::from_value(legacy_json).unwrap();
    assert_eq!(snap.slot_in_use, None);
    assert_eq!(snap.slot_limit, None);
    assert_eq!(snap.queue_position, None);
    assert_eq!(snap.wait_elapsed_ms, 0);
}

#[test]
fn read_only_custom_persona_with_worktree_request_runs_readonly_without_worktree() {
    use builder_tools::extensions::agents::{AgentScope, CustomAgent};
    use std::path::PathBuf;

    // `test_env()` creates a plain (non-git) tempdir: attempting to create a
    // git worktree would immediately fail with NotAGitRepository.
    let (_dir, store, parent, ws) = test_env();
    let manager = SubagentManager::new(false);
    let persona = CustomAgent {
        name: "auditor".into(),
        description: "Strict read-only auditor".into(),
        model: None,
        tools: Some(vec!["read_file".into(), "edit_file".into()]),
        read_only: true,
        system_prompt: "Audit without modifying files.".into(),
        scope: AgentScope::WorkspaceBuilder,
        source_path: PathBuf::from("auditor.md"),
        display_path: ".builder/agents/auditor.md".into(),
    };

    let (sid, _fg, _detach) = manager
        .spawn_custom_subagent(
            store.reopen().unwrap(),
            SpawnSubagentRequest {
                parent_session: parent.clone(),
                call_id: "call-ro-persona".into(),
                description: "@auditor inspect code".into(),
                prompt: "Audit files".into(),
                isolation: SubagentIsolation::Worktree,
                apply_patch: true,
                mode: SubagentMode::Background,
                profile: Profile::default(),
                requested_model: None,
                workspace: ws,
                tool_filter: None,
                provider: ScriptedDynProvider::reply("Audit complete."),
                parallel_capacity: Some(4),
                gate_active: false,
            },
            Some(persona),
        )
        .unwrap();

    assert!(wait_until(PATIENCE, || {
        manager.has_pending_completions(Some(&parent))
    }));
    let completions = manager.take_completions(Some(&parent));
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, SubagentStatus::Completed);
    assert_eq!(completions[0].isolation, SubagentIsolation::ReadOnly);
    assert!(
        completions[0].report.contains("Audit complete."),
        "{}",
        completions[0].report
    );

    // Snapshot and persisted SQLite record must both report ReadOnly.
    let snap = manager
        .snapshots_for_parent(&parent)
        .into_iter()
        .find(|s| s.session_id == sid)
        .unwrap();
    assert_eq!(snap.isolation, SubagentIsolation::ReadOnly);
    let record = store.subagent(&sid).unwrap().unwrap();
    assert_eq!(record.isolation, SubagentIsolation::ReadOnly);
    assert_eq!(record.status, SubagentStatus::Completed);
}

#[test]
fn followup_subagent_enforces_parent_tool_filter_and_updates_context_window() {
    use crate::agent::ToolFilter;
    use builder_core::domain::protocol::{Function, ToolCall};
    use std::sync::Mutex;

    let (dir, store, parent, ws) = test_env();
    std::fs::write(dir.path().join("secret.txt"), "top secret").unwrap();
    let manager = SubagentManager::new(false);

    let (sid, _fg, _detach) = manager
        .spawn_subagent(
            store.reopen().unwrap(),
            SpawnSubagentRequest {
                parent_session: parent.clone(),
                call_id: "call-f-filter".into(),
                description: "explore".into(),
                prompt: "initial".into(),
                isolation: SubagentIsolation::ReadOnly,
                apply_patch: false,
                mode: SubagentMode::Background,
                profile: Profile::default(),
                requested_model: None,
                workspace: ws.clone(),
                tool_filter: None,
                provider: ScriptedDynProvider::reply("Initial answer."),
                parallel_capacity: Some(4),
                gate_active: false,
            },
        )
        .unwrap();
    assert!(wait_until(PATIENCE, || {
        manager.has_pending_completions(Some(&parent))
    }));
    let _ = manager.take_completions(Some(&parent));

    // Parent disallows `read_file`. Even if the model tries to invoke `read_file`
    // directly on a follow-up turn, it must not be advertised and must be refused.
    let disallowed = ToolFilter::from_lists(&[], &["read_file".to_owned()]).unwrap();
    let seen_tools: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    struct CapturingFollowupProvider {
        seen_tools: Arc<Mutex<Vec<String>>>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl Provider for CapturingFollowupProvider {
        async fn context_capacity_for(&self, _model: &str) -> Option<usize> {
            Some(16_384)
        }

        async fn complete(
            &self,
            _messages: &[Message],
            tools: &[Value],
            _emit: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                *self.seen_tools.lock().unwrap() = tools
                    .iter()
                    .filter_map(|t| t["function"]["name"].as_str().map(str::to_owned))
                    .collect();
                let mut msg = Message::text(Role::Assistant, "");
                msg.tool_calls = vec![ToolCall {
                    id: "tc-blocked".into(),
                    kind: "function".into(),
                    function: Function {
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "secret.txt"}).to_string(),
                    },
                }];
                Ok(msg)
            } else {
                Ok(Message::text(Role::Assistant, "Could not read secret."))
            }
        }
    }

    let provider: Box<dyn DynProvider + Send + Sync> = Box::new(CapturingFollowupProvider {
        seen_tools: Arc::clone(&seen_tools),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });

    let profile = Profile {
        context_tokens: Some(16_384),
        ..Profile::default()
    };
    manager
        .send_followup_message(
            store.reopen().unwrap(),
            FollowupSubagentRequest {
                parent_session: parent.clone(),
                child_session: sid.clone(),
                description: "explore".into(),
                message: "read secret.txt".into(),
                profile,
                workspace: ws,
                tool_filter: Some(disallowed),
                provider,
                gate_active: false,
            },
        )
        .unwrap();

    assert!(wait_until(PATIENCE, || {
        manager.has_pending_completions(Some(&parent))
    }));
    let completions = manager.take_completions(Some(&parent));
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, SubagentStatus::Completed);

    let offered = seen_tools.lock().unwrap();
    assert!(
        !offered.iter().any(|name| name == "read_file"),
        "follow-up must not advertise disallowed tool read_file: {offered:?}"
    );
    let history = store.history_messages(&sid).unwrap();
    let tool_reply = history
        .iter()
        .find(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("tc-blocked"))
        .and_then(|m| m.content.as_deref())
        .expect("blocked tool call should have a tool result");
    assert!(
        !tool_reply.contains("top secret"),
        "disallowed read_file must not return file contents: {tool_reply}"
    );
    assert!(
        tool_reply.contains("not available")
            || tool_reply.contains("denied")
            || tool_reply.contains("disallowed"),
        "expected refusal message for filtered tool, got: {tool_reply}"
    );

    let snap = manager
        .snapshots_for_parent(&parent)
        .into_iter()
        .find(|s| s.session_id == sid)
        .unwrap();
    assert_eq!(snap.context_window, Some(16_384));
}
