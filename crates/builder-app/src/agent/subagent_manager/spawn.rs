//! Worker thread spawning for initial subagent runs and transcript follow-ups.

use super::{
    FollowupSubagentRequest, ForegroundWaitOutcome, SpawnSubagentRequest, SubagentManager,
    SubagentSnapshot, forget_finished,
    lifecycle::with_retries,
    types::{ActiveWorkerGuard, LiveEntry},
    worker::{
        FollowupWorkerContext, SpawnWorkerContext, panic_message, run_followup_worker,
        run_spawned_worker,
    },
};
use crate::agent::{
    Repositories,
    subagent::{
        IsolationSpec, isolation_spec_with_custom, prepare_child_profile, resolve_child_profile,
        validate_requested_model, validate_subagent_inputs,
    },
};
use anyhow::{Context, Result, ensure};
use builder_core::domain::{
    protocol::{Message, Role},
    subagent::{
        SavedReport, SubagentFinishMeta, SubagentIsolation, SubagentMode, SubagentStartMeta,
        SubagentStatus,
    },
};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::{oneshot, watch};

impl SubagentManager {
    /// Launch a subagent in either background or foreground mode.
    ///
    /// Returns immediately with the child `session_id` and (for foreground
    /// runs) a `oneshot::Receiver<ForegroundWaitOutcome>` plus the `detach`
    /// watch receiver so the caller can await foreground completion OR return
    /// immediately if `Ctrl+B` promotes it to background.
    pub fn spawn_subagent<S: Repositories + Send + 'static>(
        self: &Arc<Self>,
        child_store: S,
        req: SpawnSubagentRequest,
    ) -> Result<(
        String,
        Option<oneshot::Receiver<ForegroundWaitOutcome>>,
        watch::Receiver<bool>,
    )> {
        self.spawn_custom_subagent(child_store, req, None)
    }

    /// Launch a subagent, optionally applying a declarative custom subagent
    /// persona (`.builder/agents/*.md`).
    pub fn spawn_custom_subagent<S: Repositories + Send + 'static>(
        self: &Arc<Self>,
        child_store: S,
        req: SpawnSubagentRequest,
        custom: Option<builder_tools::extensions::agents::CustomAgent>,
    ) -> Result<(
        String,
        Option<oneshot::Receiver<ForegroundWaitOutcome>>,
        watch::Receiver<bool>,
    )> {
        validate_subagent_inputs(&req.description, &req.prompt)?;
        validate_requested_model(req.requested_model.as_deref())?;
        self.spawn_subagent_with_custom(child_store, req, custom, |name, task| {
            std::thread::Builder::new()
                .name(name.into())
                .spawn(task)
                .map(|_| ())
        })
    }

    #[cfg(test)]
    pub(super) fn spawn_subagent_with<S, F>(
        self: &Arc<Self>,
        child_store: S,
        req: SpawnSubagentRequest,
        spawn_thread: F,
    ) -> Result<(
        String,
        Option<oneshot::Receiver<ForegroundWaitOutcome>>,
        watch::Receiver<bool>,
    )>
    where
        S: Repositories + Send + 'static,
        F: FnOnce(&str, Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    {
        self.spawn_subagent_with_custom(child_store, req, None, spawn_thread)
    }

    pub(super) fn spawn_subagent_with_custom<S, F>(
        self: &Arc<Self>,
        mut child_store: S,
        req: SpawnSubagentRequest,
        custom: Option<builder_tools::extensions::agents::CustomAgent>,
        spawn_thread: F,
    ) -> Result<(
        String,
        Option<oneshot::Receiver<ForegroundWaitOutcome>>,
        watch::Receiver<bool>,
    )>
    where
        S: Repositories + Send + 'static,
        F: FnOnce(&str, Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    {
        let profile = resolve_child_profile(&req.profile, req.requested_model.as_deref());
        let endpoint_key = profile.endpoint_key();
        let endpoint_run =
            self.endpoints
                .register_run(&endpoint_key, &profile.model, req.gate_active)?;

        let IsolationSpec {
            isolation: effective_isolation,
            apply_patch: effective_apply_patch,
            title,
            system,
            tools,
            approval_mode,
        } = isolation_spec_with_custom(
            req.isolation,
            req.apply_patch,
            &req.description,
            custom.as_ref(),
        );
        let tools = tools.narrowed(req.tool_filter.as_ref());

        let session_id = child_store.create_subagent(
            &req.parent_session,
            &req.call_id,
            &title,
            system.as_ref(),
        )?;
        // Held while the worker runs: another process finding the subagent
        // recorded as running leaves it alone while this lock stands.
        let held = child_store.lock(&session_id)?;
        let start_meta = SubagentStartMeta {
            description: req.description.trim(),
            model: &profile.model,
            isolation: effective_isolation,
            mode: req.mode,
            context_window: profile.context_tokens,
        };
        let _ = child_store.record_subagent_start(&session_id, &start_meta);
        child_store.append(&session_id, &Message::text(Role::User, &req.prompt))?;

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (detach_tx, detach_rx) = watch::channel(req.mode == SubagentMode::Background);
        let slot_budget = Self::background_slot_budget(&req.profile, req.parallel_capacity);
        let queued_at = Instant::now();

        let snapshot = SubagentSnapshot {
            call_id: req.call_id.clone(),
            session_id: session_id.clone(),
            parent_id: req.parent_session.clone(),
            description: req.description.trim().to_owned(),
            model: profile.model.clone(),
            isolation: effective_isolation,
            mode: req.mode,
            status: SubagentStatus::WaitingForSlot,
            activity: "waiting for slot".to_owned(),
            actions: 0,
            round: 0,
            reporting: false,
            context_used: 0,
            context_window: profile.context_tokens,
            total_tokens: 0,
            elapsed_ms: 0,
            slot_in_use: None,
            slot_limit: None,
            queue_position: None,
            wait_elapsed_ms: 0,
            finished_at_epoch_ms: None,
            summary: None,
            error: None,
        };

        {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            forget_finished(&mut entries);
            entries.push(LiveEntry {
                snapshot,
                queued_at,
                active_started_at: None,
                started_at: queued_at,
                finished_at: None,
                checkout: None,
                cancel: cancel_tx,
                detach: detach_tx,
                settled: false,
            });
        }
        self.bump();

        let (fg_tx, fg_rx) = if req.mode == SubagentMode::Foreground {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        let manager = Arc::clone(self);
        let session_for_thread = session_id.clone();
        let detach_for_thread = detach_rx.clone();
        let store_slot = Arc::new(Mutex::new(Some(child_store)));
        let worker_store = Arc::clone(&store_slot);
        let context_window = profile.context_tokens;

        // Construct `ActiveWorkerGuard` *inside* the spawned thread so a thread
        // spawn failure never drops an armed guard (which would queue a fake
        // crash completion) and lets us recover `child_store` to close the
        // SQLite row cleanly.
        let spawn_result = spawn_thread(
            "builder-subagent",
            Box::new(move || {
                let Some(mut child_store) = worker_store
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                else {
                    return;
                };
                let mut guard = ActiveWorkerGuard {
                    manager: Arc::clone(&manager),
                    session_id: session_for_thread.clone(),
                    call_id: req.call_id.clone(),
                    parent_id: req.parent_session.clone(),
                    description: req.description.trim().to_owned(),
                    model: profile.model.clone(),
                    isolation: effective_isolation,
                    context_window,
                    active_started_at: None,
                    fg_tx,
                    detach_rx: detach_for_thread,
                    session_lock: Some(Box::new(held)),
                    endpoint_run: Some(endpoint_run),
                    disarmed: false,
                };
                let panic_result = catch_unwind(AssertUnwindSafe(|| {
                    run_spawned_worker(
                        &manager,
                        &mut child_store,
                        &mut guard,
                        req.provider,
                        SpawnWorkerContext {
                            session_id: &session_for_thread,
                            call_id: &req.call_id,
                            parent_session: &req.parent_session,
                            description: req.description.trim(),
                            isolation: effective_isolation,
                            apply_patch: effective_apply_patch,
                            profile: &profile,
                            workspace: &req.workspace,
                            tools,
                            approval_mode,
                            endpoint_key: &endpoint_key,
                            slot_budget,
                            cancel_rx,
                        },
                    );
                }));
                if let Err(payload) = panic_result {
                    let msg = format!("Subagent worker crashed: {}", panic_message(&payload));
                    guard.fail(&mut child_store, &msg);
                }
            }),
        );

        if let Err(err) = spawn_result {
            {
                let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
                entries.retain(|e| e.snapshot.session_id != session_id);
            }
            if let Some(mut child_store) =
                store_slot.lock().unwrap_or_else(|e| e.into_inner()).take()
            {
                let msg = format!("Failed to spawn subagent worker thread: {err}");
                let report = format!("ERROR: {msg}");
                let finish_meta = SubagentFinishMeta {
                    status: SubagentStatus::Failed,
                    actions: 0,
                    context_used: 0,
                    context_window,
                    total_tokens: 0,
                    elapsed_ms: 0,
                    summary: None,
                    error: Some(&msg),
                    report: Some(SavedReport {
                        text: &report,
                        delivered: true,
                    }),
                };
                let _ = with_retries(|| child_store.finish_subagent(&session_id, &finish_meta));
            }
            self.bump();
            return Err(err).context("Failed to spawn subagent worker thread");
        }

        Ok((session_id, fg_rx, detach_rx))
    }

    /// Send a follow-up user message to an existing child subagent session and
    /// run a background turn on it (used from the transcript viewer).
    pub fn send_followup_message<S: Repositories + Send + 'static>(
        self: &Arc<Self>,
        child_store: S,
        req: FollowupSubagentRequest,
    ) -> Result<()> {
        self.send_followup_message_with(child_store, req, |name, task| {
            std::thread::Builder::new()
                .name(name.into())
                .spawn(task)
                .map(|_| ())
        })
    }

    pub(super) fn send_followup_message_with<S, F>(
        self: &Arc<Self>,
        mut child_store: S,
        req: FollowupSubagentRequest,
        spawn_thread: F,
    ) -> Result<()>
    where
        S: Repositories + Send + 'static,
        F: FnOnce(&str, Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    {
        ensure!(!req.message.trim().is_empty(), "Message is empty");
        let running = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|e| e.snapshot.session_id == req.child_session && e.snapshot.status.is_active());
        ensure!(
            !running,
            "This subagent is still running; wait for its report or stop it first"
        );

        let child_profile = prepare_child_profile(req.profile.clone());

        let endpoint_key = child_profile.endpoint_key();
        let endpoint_run =
            self.endpoints
                .register_run(&endpoint_key, &child_profile.model, req.gate_active)?;

        let held = child_store
            .lock(&req.child_session)
            .context("This subagent is running in another Buildog process")?;
        child_store.append(&req.child_session, &Message::text(Role::User, &req.message))?;

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (detach_tx, detach_rx) = watch::channel(true);
        let queued_at = Instant::now();
        let call_id = format!("followup-{}", &uuid::Uuid::new_v4().to_string()[..8]);

        {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = entries
                .iter_mut()
                .find(|e| e.snapshot.session_id == req.child_session)
            {
                existing.snapshot.status = SubagentStatus::WaitingForSlot;
                existing.snapshot.mode = SubagentMode::Background;
                existing.snapshot.model = child_profile.model.clone();
                existing.snapshot.activity = "waiting for slot".to_owned();
                existing.snapshot.reporting = false;
                existing.snapshot.error = None;
                existing.snapshot.elapsed_ms = 0;
                existing.snapshot.slot_in_use = None;
                existing.snapshot.slot_limit = None;
                existing.snapshot.queue_position = None;
                existing.snapshot.wait_elapsed_ms = 0;
                existing.finished_at = None;
                existing.queued_at = queued_at;
                existing.active_started_at = None;
                existing.started_at = queued_at;
                existing.cancel = cancel_tx;
                existing.detach = detach_tx;
                existing.settled = false;
            } else {
                forget_finished(&mut entries);
                entries.push(LiveEntry {
                    snapshot: SubagentSnapshot {
                        call_id: call_id.clone(),
                        session_id: req.child_session.clone(),
                        parent_id: req.parent_session.clone(),
                        description: req.description.clone(),
                        model: child_profile.model.clone(),
                        isolation: SubagentIsolation::ReadOnly,
                        mode: SubagentMode::Background,
                        status: SubagentStatus::WaitingForSlot,
                        activity: "waiting for slot".to_owned(),
                        actions: 0,
                        round: 0,
                        reporting: false,
                        context_used: 0,
                        context_window: child_profile.context_tokens,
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
                    queued_at,
                    active_started_at: None,
                    started_at: queued_at,
                    finished_at: None,
                    checkout: None,
                    cancel: cancel_tx,
                    detach: detach_tx,
                    settled: false,
                });
            }
        }
        self.bump();

        let manager = Arc::clone(self);
        let child_session = req.child_session.clone();
        let parent_session = req.parent_session.clone();
        let description = req.description.clone();
        let model_name = child_profile.model.clone();

        // Construct `ActiveWorkerGuard` inside the spawned thread so a spawn
        // failure never drops an armed guard or queues a fake crash report.
        let spawn_result = spawn_thread(
            "builder-subagent-msg",
            Box::new(move || {
                let mut guard = ActiveWorkerGuard {
                    manager: Arc::clone(&manager),
                    session_id: child_session.clone(),
                    call_id: call_id.clone(),
                    parent_id: parent_session.clone(),
                    description: description.clone(),
                    model: model_name,
                    isolation: SubagentIsolation::ReadOnly,
                    // Until the worker measures the window it is what the profile sets.
                    context_window: child_profile.context_tokens,
                    active_started_at: None,
                    fg_tx: None,
                    detach_rx,
                    session_lock: Some(Box::new(held)),
                    endpoint_run: Some(endpoint_run),
                    disarmed: false,
                };
                let panic_result = catch_unwind(AssertUnwindSafe(|| {
                    run_followup_worker(
                        &manager,
                        &mut child_store,
                        &mut guard,
                        FollowupWorkerContext {
                            child_session: &child_session,
                            description: &description,
                            child_profile: &child_profile,
                            workspace: &req.workspace,
                            tool_filter: req.tool_filter,
                            provider: req.provider,
                            endpoint_key: &endpoint_key,
                            cancel_rx,
                        },
                    );
                }));
                if let Err(payload) = panic_result {
                    let msg = format!(
                        "Subagent follow-up worker crashed: {}",
                        panic_message(&payload)
                    );
                    guard.fail(&mut child_store, &msg);
                }
            }),
        );

        if let Err(err) = spawn_result {
            self.update_entry(&req.child_session, |entry| {
                entry.snapshot.status = SubagentStatus::Failed;
                entry.snapshot.error = Some(format!("Failed to spawn worker thread: {err}"));
                entry.snapshot.activity = "failed".to_owned();
                entry.finished_at = Some(Instant::now());
                entry.settled = true;
            });
            return Err(err).context("Failed to spawn subagent follow-up thread");
        }
        Ok(())
    }
}
