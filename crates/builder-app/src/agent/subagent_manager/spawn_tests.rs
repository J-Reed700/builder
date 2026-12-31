use super::{
    FollowupSubagentRequest, SpawnSubagentRequest, SubagentManager,
    types::{ActiveWorkerGuard, WorkerEnd},
};
use anyhow::Result;
use builder_config::Profile;
use builder_core::domain::{
    execution::ToolOutcome,
    protocol::{Message, Role},
    session::{SessionLocks, SessionRepository},
    subagent::{
        SubagentIsolation, SubagentMode, SubagentRepository, SubagentStartMeta, SubagentStatus,
    },
};
use builder_provider::{Event, Provider};
use builder_store::Store;
use builder_tools::{
    Workspace,
    extensions::agents::{AgentScope, CustomAgent},
};
use serde_json::Value;
use std::{sync::Arc, time::Instant};
use tokio::sync::watch;

struct DummyProvider;
impl Provider for DummyProvider {
    async fn complete(
        &self,
        _: &[Message],
        _: &[Value],
        _: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        Ok(Message::text(Role::Assistant, "ok"))
    }
}

#[test]
fn spawn_thread_failure_leaves_no_fake_crash_or_orphaned_running_row() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut parent_store = Store::open(home.path()).unwrap();
    let parent = parent_store
        .create("parent", "local", dir.path(), "sys")
        .unwrap();
    let child_store = Store::open(home.path()).unwrap();
    let workspace = Workspace::unenforced(dir.path()).unwrap();
    let profile = Profile::default();
    let endpoint_key = profile.endpoint_key();

    let manager = SubagentManager::new(false);
    let err = manager
        .spawn_subagent_with(
            child_store,
            SpawnSubagentRequest {
                parent_session: parent.clone(),
                call_id: "call-1".into(),
                description: "inspect".into(),
                prompt: "check".into(),
                isolation: SubagentIsolation::ReadOnly,
                apply_patch: false,
                mode: SubagentMode::Background,
                profile: profile.clone(),
                requested_model: None,
                workspace: workspace.clone(),
                tool_filter: None,
                provider: Box::new(DummyProvider),
                parallel_capacity: None,
                gate_active: false,
            },
            |_, _| Err(std::io::Error::other("simulated thread exhaustion")),
        )
        .err()
        .expect("spawn failure must propagate");
    assert!(format!("{err:#}").contains("Failed to spawn subagent worker thread"));

    // No fake crash completion queued, no leaked endpoint count, and no
    // orphaned Running SQLite row.
    assert!(manager.take_completions(Some(&parent)).is_empty());
    assert_eq!(manager.active_on_endpoint(&endpoint_key), 0);
    assert!(manager.snapshots_for_parent(&parent).is_empty());
    let records = parent_store.list_subagents(&parent).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, SubagentStatus::Failed);
    assert!(
        parent_store
            .undelivered_reports(&parent)
            .unwrap()
            .is_empty(),
        "spawn error was returned synchronously, so recovery must not queue a duplicate report"
    );

    // Same invariant for follow-up thread spawn failure.
    let followup_store = Store::open(home.path()).unwrap();
    let followup_err = manager
        .send_followup_message_with(
            followup_store,
            FollowupSubagentRequest {
                parent_session: parent.clone(),
                child_session: records[0].session_id.clone(),
                description: "inspect".into(),
                message: "follow up".into(),
                profile,
                workspace,
                tool_filter: None,
                provider: Box::new(DummyProvider),
                gate_active: false,
            },
            |_, _| Err(std::io::Error::other("simulated thread exhaustion")),
        )
        .expect_err("followup spawn failure must propagate");
    assert!(format!("{followup_err:#}").contains("Failed to spawn subagent follow-up thread"));
    assert!(manager.take_completions(Some(&parent)).is_empty());
    assert_eq!(manager.active_on_endpoint(&endpoint_key), 0);
}

#[test]
fn a_read_only_persona_asked_to_use_a_worktree_is_recorded_as_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut parent_store = Store::open(home.path()).unwrap();
    let parent = parent_store
        .create("parent", "local", dir.path(), "sys")
        .unwrap();
    let persona = CustomAgent {
        name: "auditor".into(),
        description: "Audits".into(),
        model: None,
        tools: None,
        read_only: true,
        system_prompt: "Audit.".into(),
        scope: AgentScope::UserGlobal,
        source_path: "auditor.md".into(),
        display_path: "auditor.md".into(),
    };

    let manager = SubagentManager::new(false);
    // The worker is held back, so what it was started with can be read.
    let mut worker = None;
    let (child, _, _) = manager
        .spawn_subagent_with_custom(
            Store::open(home.path()).unwrap(),
            SpawnSubagentRequest {
                parent_session: parent.clone(),
                call_id: "call-1".into(),
                description: "@auditor inspect".into(),
                prompt: "check".into(),
                isolation: SubagentIsolation::Worktree,
                apply_patch: true,
                mode: SubagentMode::Background,
                profile: Profile::default(),
                requested_model: None,
                workspace: Workspace::unenforced(dir.path()).unwrap(),
                tool_filter: None,
                provider: Box::new(DummyProvider),
                parallel_capacity: None,
                gate_active: false,
            },
            Some(persona),
            |_, task| {
                worker = Some(task);
                Ok(())
            },
        )
        .unwrap();

    let live = manager.snapshots_for_parent(&parent);
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].isolation, SubagentIsolation::ReadOnly);
    let records = parent_store.list_subagents(&parent).unwrap();
    assert_eq!(records[0].session_id, child);
    assert_eq!(records[0].isolation, SubagentIsolation::ReadOnly);

    // The directory is no git repository, so a worktree would fail the run.
    worker.expect("the worker was handed over")();
    let records = parent_store.list_subagents(&parent).unwrap();
    assert_eq!(records[0].status, SubagentStatus::Completed);
    assert!(!dir.path().join(".buildog/worktrees").exists());
}

#[test]
fn finish_releases_session_lock_and_endpoint_before_completion_is_visible() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut parent_store = Store::open(home.path()).unwrap();
    let parent = parent_store
        .create("parent", "local", dir.path(), "sys")
        .unwrap();
    let mut child_store = Store::open(home.path()).unwrap();
    let child = child_store
        .create_subagent(&parent, "call-lock", "child", "sys")
        .unwrap();
    let profile = Profile::default();
    let endpoint_key = profile.endpoint_key();
    child_store
        .record_subagent_start(
            &child,
            &SubagentStartMeta {
                description: "inspect",
                model: &profile.model,
                isolation: SubagentIsolation::ReadOnly,
                mode: SubagentMode::Background,
                context_window: profile.context_tokens,
            },
        )
        .unwrap();

    let manager = SubagentManager::new(false);
    let endpoint_run = manager
        .endpoints
        .register_run(&endpoint_key, &profile.model, false)
        .unwrap();
    let held = child_store.lock(&child).unwrap();
    assert!(
        parent_store.lock(&child).is_err(),
        "session lock must be held while worker is active"
    );
    assert_eq!(manager.active_on_endpoint(&endpoint_key), 1);

    let (_detach_tx, detach_rx) = watch::channel(true);
    let mut guard = ActiveWorkerGuard {
        manager: Arc::clone(&manager),
        session_id: child.clone(),
        call_id: "call-lock".into(),
        parent_id: parent.clone(),
        description: "inspect".into(),
        model: profile.model.clone(),
        isolation: SubagentIsolation::ReadOnly,
        context_window: profile.context_tokens,
        active_started_at: Some(Instant::now()),
        fg_tx: None,
        detach_rx,
        session_lock: Some(Box::new(held)),
        endpoint_run: Some(endpoint_run),
        disarmed: false,
    };

    guard.finish(
        &mut child_store,
        WorkerEnd {
            status: SubagentStatus::Completed,
            metrics: None,
            summary: Some("done"),
            error: None,
            report: "All good.".into(),
            tool_outcome: ToolOutcome::Succeeded,
        },
    );

    // Even before `guard` itself drops, completion is visible AND both the
    // OS session lock and endpoint slot are already released so an
    // immediate follow-up cannot race on Windows or Unix.
    assert!(manager.has_pending_completions(Some(&parent)));
    assert_eq!(manager.active_on_endpoint(&endpoint_key), 0);
    let relock = parent_store
        .lock(&child)
        .expect("session lock must already be released once completion is visible");
    drop(relock);
    drop(guard);
}
