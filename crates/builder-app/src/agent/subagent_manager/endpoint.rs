//! Per-endpoint concurrency and `llama-gate` model-switch coordination for
//! background and foreground subagents.
//!
//! Enforces three invariants:
//! 1. **Dynamic concurrency limits**: each endpoint's slot budget updates to
//!    the latest configured limit on every acquire rather than freezing at the
//!    first profile's setting.
//! 2. **Non-blocking routed switches**: on a single-model `llama-gate`
//!    endpoint, a routed model switch defers cleanly when active subagents are
//!    running on a different model instead of stalling the main chat
//!    indefinitely.
//! 3. **No background swap-back**: once a `llama-gate` endpoint is serving a
//!    pinned model, newly spawned or follow-up background subagents stay on
//!    that loaded model instead of reloading the server back to an older model.
use super::types::EndpointSlotSummary;
use anyhow::{Result, bail};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};
use tokio::sync::{Notify, watch};

/// Result of asking [`EndpointCoordinator`] to begin a same-endpoint model
/// switch.
pub enum EndpointSwitchDecision {
    /// No conflicting subagents are running on this endpoint; proceed while
    /// holding the returned permit.
    Proceed(EndpointSwitchPermit),
    /// At least one active subagent on this single-model endpoint is running
    /// on another model. Defer the transition instead of blocking the main
    /// chat indefinitely.
    Deferred { active_count: usize },
}

/// Model selected for a subagent after applying endpoint pinning rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSubagentModel {
    pub model: String,
    /// Original requested model if it had to be pinned to the currently loaded
    /// `llama-gate` model to avoid swapping VRAM underneath active work.
    pub pinned_from: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SlotWaitInfo {
    pub in_use: usize,
    pub limit: usize,
    pub queue_position: usize,
}

struct SlotPool {
    in_use: usize,
    limit: usize,
    waiters: VecDeque<u64>,
    next_waiter_id: u64,
    notify: Arc<Notify>,
}

struct WaiterGuard {
    slots: Arc<Mutex<HashMap<String, SlotPool>>>,
    endpoint_key: String,
    id: Option<u64>,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        let Some(wid) = self.id.take() else {
            return;
        };
        let mut pools = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pool) = pools.get_mut(&self.endpoint_key) {
            let before = pool.waiters.len();
            pool.waiters.retain(|id| *id != wid);
            if pool.waiters.len() != before {
                pool.notify.notify_waiters();
            }
        }
    }
}

struct EndpointModelState {
    active_models: HashMap<String, usize>,
    pinned_model: Option<String>,
    switching_to: Option<String>,
    gate_managed: bool,
    switch_done: Arc<Notify>,
}

impl EndpointModelState {
    fn new() -> Self {
        Self {
            active_models: HashMap::new(),
            pinned_model: None,
            switching_to: None,
            gate_managed: false,
            switch_done: Arc::new(Notify::new()),
        }
    }

    fn active_total(&self) -> usize {
        self.active_models.values().sum()
    }

    fn active_other_than(&self, model: &str) -> usize {
        let lower = model.to_ascii_lowercase();
        self.active_models
            .iter()
            .filter(|(k, _)| **k != lower)
            .map(|(_, count)| *count)
            .sum()
    }
}

/// Shared coordinator for per-endpoint concurrency limits and single-model
/// `llama-gate` switch exclusion.
pub(super) struct EndpointCoordinator {
    slots: Arc<Mutex<HashMap<String, SlotPool>>>,
    models: Arc<Mutex<HashMap<String, EndpointModelState>>>,
}

impl EndpointCoordinator {
    pub(super) fn new() -> Self {
        Self {
            slots: Arc::new(Mutex::new(HashMap::new())),
            models: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Acquire a dynamic concurrency slot on `endpoint_key`, updating the
    /// endpoint's concurrency limit to `budget.max(1)`. Calls `on_wait`
    /// whenever the caller must wait in the FIFO queue or its queue position
    /// changes. Returns `None` if `cancel_rx` fires while waiting for a slot.
    pub(super) async fn acquire_slot(
        &self,
        endpoint_key: &str,
        budget: usize,
        cancel_rx: &mut watch::Receiver<bool>,
        mut on_wait: impl FnMut(SlotWaitInfo),
    ) -> Option<EndpointSlotPermit> {
        let limit = budget.max(1);
        let mut waiter = WaiterGuard {
            slots: Arc::clone(&self.slots),
            endpoint_key: endpoint_key.to_owned(),
            id: None,
        };
        let mut last_reported: Option<SlotWaitInfo> = None;
        loop {
            if *cancel_rx.borrow() {
                return None;
            }
            let (notified, wait_info) = {
                let mut pools = self.slots.lock().unwrap_or_else(|e| e.into_inner());
                let pool = pools
                    .entry(endpoint_key.to_owned())
                    .or_insert_with(|| SlotPool {
                        in_use: 0,
                        limit,
                        waiters: VecDeque::new(),
                        next_waiter_id: 1,
                        notify: Arc::new(Notify::new()),
                    });
                let prev_limit = pool.limit;
                pool.limit = limit;
                if limit > prev_limit {
                    pool.notify.notify_waiters();
                }
                let can_acquire = pool.in_use < pool.limit
                    && match waiter.id {
                        Some(id) => pool.waiters.front() == Some(&id),
                        None => pool.waiters.is_empty(),
                    };
                if can_acquire {
                    if waiter.id.take().is_some() {
                        pool.waiters.pop_front();
                    }
                    pool.in_use += 1;
                    if pool.in_use < pool.limit && !pool.waiters.is_empty() {
                        pool.notify.notify_waiters();
                    }
                    return Some(EndpointSlotPermit {
                        slots: Arc::clone(&self.slots),
                        endpoint_key: endpoint_key.to_owned(),
                    });
                }
                let wid = match waiter.id {
                    Some(id) => id,
                    None => {
                        let id = pool.next_waiter_id;
                        pool.next_waiter_id = pool.next_waiter_id.wrapping_add(1);
                        pool.waiters.push_back(id);
                        waiter.id = Some(id);
                        id
                    }
                };
                let queue_position = pool
                    .waiters
                    .iter()
                    .position(|id| *id == wid)
                    .map_or(pool.waiters.len(), |idx| idx + 1);
                let info = SlotWaitInfo {
                    in_use: pool.in_use,
                    limit: pool.limit,
                    queue_position,
                };
                // Register the waiter BEFORE dropping the mutex so a concurrent
                // `notify_waiters()` cannot be lost between unlock and poll.
                let mut notified = Box::pin(Arc::clone(&pool.notify).notified_owned());
                notified.as_mut().enable();
                (notified, info)
            };
            if last_reported != Some(wait_info) {
                last_reported = Some(wait_info);
                on_wait(wait_info);
            }
            tokio::select! {
                () = notified => {}
                () = wait_cancelled(cancel_rx) => return None,
            }
        }
    }

    pub(super) fn slot_summary(&self) -> Vec<EndpointSlotSummary> {
        let pools = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<EndpointSlotSummary> = pools
            .iter()
            .map(|(endpoint_key, pool)| EndpointSlotSummary {
                endpoint_key: endpoint_key.clone(),
                in_use: pool.in_use,
                limit: pool.limit,
                queued: pool.waiters.len(),
            })
            .collect();
        out.sort_by(|a, b| a.endpoint_key.cmp(&b.endpoint_key));
        out
    }

    /// Wait if a switch on `endpoint_key` is currently in flight (returns
    /// `false` if cancelled while waiting).
    pub(super) async fn wait_for_inflight_switch(
        &self,
        endpoint_key: &str,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> bool {
        loop {
            if *cancel_rx.borrow() {
                return false;
            }
            let notified = {
                let models = self.models.lock().unwrap_or_else(|e| e.into_inner());
                match models.get(endpoint_key) {
                    Some(state) if state.switching_to.is_some() => {
                        // Register the waiter BEFORE dropping the mutex so a
                        // concurrent `switch_done.notify_waiters()` is never lost.
                        let mut notified =
                            Box::pin(Arc::clone(&state.switch_done).notified_owned());
                        notified.as_mut().enable();
                        notified
                    }
                    _ => return true,
                }
            };
            tokio::select! {
                () = notified => {}
                () = wait_cancelled(cancel_rx) => return false,
            }
        }
    }

    pub(super) fn is_gate_managed(&self, endpoint_key: &str) -> bool {
        let models = self.models.lock().unwrap_or_else(|e| e.into_inner());
        models
            .get(endpoint_key)
            .is_some_and(|state| state.gate_managed)
    }

    pub(super) fn active_on_endpoint(&self, endpoint_key: &str) -> usize {
        let models = self.models.lock().unwrap_or_else(|e| e.into_inner());
        models
            .get(endpoint_key)
            .map_or(0, EndpointModelState::active_total)
    }

    /// Resolve which model a background subagent should run on for
    /// `endpoint_key`. On a `llama-gate` endpoint, pins to the currently
    /// loaded/pinned model so background subagents never trigger an unwanted
    /// VRAM swap underneath the main conversation.
    pub(super) fn resolve_subagent_model(
        &self,
        endpoint_key: &str,
        requested_model: &str,
        gate_active: bool,
        gate_loaded_model: Option<&str>,
    ) -> ResolvedSubagentModel {
        let mut models = self.models.lock().unwrap_or_else(|e| e.into_inner());
        let state = models
            .entry(endpoint_key.to_owned())
            .or_insert_with(EndpointModelState::new);
        if gate_active {
            state.gate_managed = true;
        }
        if !state.gate_managed {
            return ResolvedSubagentModel {
                model: requested_model.to_owned(),
                pinned_from: None,
            };
        }
        let effective_loaded = state
            .switching_to
            .clone()
            .or_else(|| state.pinned_model.clone())
            .or_else(|| gate_loaded_model.map(str::to_owned));
        if let Some(loaded) = effective_loaded {
            if !loaded.eq_ignore_ascii_case(requested_model) {
                return ResolvedSubagentModel {
                    model: loaded,
                    pinned_from: Some(requested_model.to_owned()),
                };
            }
        } else {
            state.pinned_model = Some(requested_model.to_owned());
        }
        ResolvedSubagentModel {
            model: requested_model.to_owned(),
            pinned_from: None,
        }
    }

    /// Atomically validate and register an active subagent run on
    /// `endpoint_key` using `model`. Closes any TOCTOU window between model
    /// resolution and a concurrent routed switch.
    pub(super) fn register_run(
        &self,
        endpoint_key: &str,
        model: &str,
        gate_active: bool,
    ) -> Result<EndpointRunGuard> {
        let mut models = self.models.lock().unwrap_or_else(|e| e.into_inner());
        let state = models
            .entry(endpoint_key.to_owned())
            .or_insert_with(EndpointModelState::new);
        if gate_active {
            state.gate_managed = true;
        }
        if state.gate_managed {
            if let Some(target) = &state.switching_to
                && !target.eq_ignore_ascii_case(model)
            {
                bail!(
                    "Endpoint is switching to {target}; cannot start a subagent on {model} until the switch completes"
                );
            }
            if let Some(pinned) = &state.pinned_model
                && !pinned.eq_ignore_ascii_case(model)
            {
                bail!(
                    "Endpoint is pinned to {pinned}; background subagents cannot reload llama-gate to {model}"
                );
            }
            if state.pinned_model.is_none() {
                state.pinned_model = Some(model.to_owned());
            }
        }
        let lower = model.to_ascii_lowercase();
        *state.active_models.entry(lower.clone()).or_insert(0) += 1;
        Ok(EndpointRunGuard {
            models: Arc::clone(&self.models),
            endpoint_key: endpoint_key.to_owned(),
            model_lower: lower,
        })
    }

    /// Non-blocking check before a same-endpoint routed model switch.
    ///
    /// On a `llama-gate` endpoint, returns [`EndpointSwitchDecision::Deferred`]
    /// immediately if any active subagent is using a different model, rather
    /// than blocking the main chat indefinitely.
    pub(super) fn try_begin_switch(
        &self,
        endpoint_key: &str,
        to_model: &str,
        gate_active: bool,
        gate_loaded_model: Option<&str>,
    ) -> EndpointSwitchDecision {
        let mut models = self.models.lock().unwrap_or_else(|e| e.into_inner());
        let state = models
            .entry(endpoint_key.to_owned())
            .or_insert_with(EndpointModelState::new);
        if gate_active {
            state.gate_managed = true;
            if state.pinned_model.is_none()
                && let Some(loaded) = gate_loaded_model
            {
                state.pinned_model = Some(loaded.to_owned());
            }
        }
        if !state.gate_managed {
            return EndpointSwitchDecision::Proceed(EndpointSwitchPermit {
                models: Arc::clone(&self.models),
                endpoint_key: endpoint_key.to_owned(),
                claimed_switch: false,
                committed: false,
            });
        }
        if state.switching_to.is_some() {
            return EndpointSwitchDecision::Deferred {
                active_count: state.active_total().max(1),
            };
        }
        let conflicting = state.active_other_than(to_model);
        if conflicting > 0 {
            return EndpointSwitchDecision::Deferred {
                active_count: conflicting,
            };
        }
        state.switching_to = Some(to_model.to_owned());
        EndpointSwitchDecision::Proceed(EndpointSwitchPermit {
            models: Arc::clone(&self.models),
            endpoint_key: endpoint_key.to_owned(),
            claimed_switch: true,
            committed: false,
        })
    }
}

/// RAII concurrency slot permit on an endpoint.
pub(super) struct EndpointSlotPermit {
    slots: Arc<Mutex<HashMap<String, SlotPool>>>,
    endpoint_key: String,
}

impl Drop for EndpointSlotPermit {
    fn drop(&mut self) {
        let mut pools = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pool) = pools.get_mut(&self.endpoint_key) {
            pool.in_use = pool.in_use.saturating_sub(1);
            pool.notify.notify_waiters();
        }
    }
}

/// RAII registration of an active subagent run's model on an endpoint.
/// Automatically unregisters on normal exit, cancellation, or worker panic.
pub(super) struct EndpointRunGuard {
    models: Arc<Mutex<HashMap<String, EndpointModelState>>>,
    endpoint_key: String,
    model_lower: String,
}

impl Drop for EndpointRunGuard {
    fn drop(&mut self) {
        let mut models = self.models.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = models.get_mut(&self.endpoint_key)
            && let Some(count) = state.active_models.get_mut(&self.model_lower)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.active_models.remove(&self.model_lower);
            }
        }
    }
}

/// RAII permit held while a same-endpoint model switch is executing.
pub struct EndpointSwitchPermit {
    models: Arc<Mutex<HashMap<String, EndpointModelState>>>,
    endpoint_key: String,
    claimed_switch: bool,
    committed: bool,
}

impl EndpointSwitchPermit {
    /// Finalize the switch and pin `model` as the loaded model when the
    /// endpoint is managed by `llama-gate` (or when `gate_switched` is true).
    pub fn commit(mut self, model: &str, gate_switched: bool) {
        self.committed = true;
        let mut models = self.models.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = models.get_mut(&self.endpoint_key) {
            if self.claimed_switch {
                state.switching_to = None;
            }
            if gate_switched || state.gate_managed {
                state.gate_managed = true;
                state.pinned_model = Some(model.to_owned());
            }
            state.switch_done.notify_waiters();
        }
    }
}

impl Drop for EndpointSwitchPermit {
    fn drop(&mut self) {
        if self.committed || !self.claimed_switch {
            return;
        }
        let mut models = self.models.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = models.get_mut(&self.endpoint_key) {
            state.switching_to = None;
            state.switch_done.notify_waiters();
        }
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn acquire_slot_and_wait_for_switch_never_lose_wakeups() {
        let coord = Arc::new(EndpointCoordinator::new());
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        // Hammer acquire_slot across many contending tasks with budget=1.
        let mut handles = Vec::new();
        for _ in 0..32 {
            let c = Arc::clone(&coord);
            let mut rx = cancel_rx.clone();
            handles.push(tokio::spawn(async move {
                for _ in 0..10 {
                    let permit = tokio::time::timeout(
                        Duration::from_secs(5),
                        c.acquire_slot("ep://slot-test", 1, &mut rx, |_| {}),
                    )
                    .await
                    .expect("acquire_slot must not deadlock on lost wakeup")
                    .expect("not cancelled");
                    tokio::task::yield_now().await;
                    drop(permit);
                }
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }

        // Hammer wait_for_inflight_switch against rapid try_begin_switch + commit.
        for i in 0..40 {
            let model = format!("m{i}");
            let EndpointSwitchDecision::Proceed(permit) =
                coord.try_begin_switch("ep://switch-test", &model, true, None)
            else {
                panic!("expected proceed");
            };
            let c = Arc::clone(&coord);
            let mut rx = cancel_rx.clone();
            let waiter = tokio::spawn(async move {
                tokio::time::timeout(
                    Duration::from_secs(5),
                    c.wait_for_inflight_switch("ep://switch-test", &mut rx),
                )
                .await
                .expect("wait_for_inflight_switch must not deadlock on lost wakeup")
            });
            tokio::task::yield_now().await;
            permit.commit(&model, true);
            assert!(waiter.await.unwrap());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn acquire_slot_tracks_fifo_positions_and_updates_on_cancel() {
        let coord = Arc::new(EndpointCoordinator::new());
        let (_tx1, mut rx1) = watch::channel(false);
        let (tx2, mut rx2) = watch::channel(false);
        let (_tx3, mut rx3) = watch::channel(false);

        let p1 = coord
            .acquire_slot("ep://fifo", 1, &mut rx1, |_| {})
            .await
            .unwrap();

        let waits2 = Arc::new(Mutex::new(Vec::new()));
        let waits3 = Arc::new(Mutex::new(Vec::new()));
        let w2 = Arc::clone(&waits2);
        let w3 = Arc::clone(&waits3);

        let c2 = Arc::clone(&coord);
        let h2 = tokio::spawn(async move {
            c2.acquire_slot("ep://fifo", 1, &mut rx2, move |info| {
                w2.lock().unwrap().push(info);
            })
            .await
        });
        while waits2.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }

        let c3 = Arc::clone(&coord);
        let h3 = tokio::spawn(async move {
            c3.acquire_slot("ep://fifo", 1, &mut rx3, move |info| {
                w3.lock().unwrap().push(info);
            })
            .await
        });
        while waits3.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }

        assert_eq!(
            waits2.lock().unwrap().as_slice(),
            &[SlotWaitInfo {
                in_use: 1,
                limit: 1,
                queue_position: 1,
            }]
        );
        assert_eq!(
            waits3.lock().unwrap().as_slice(),
            &[SlotWaitInfo {
                in_use: 1,
                limit: 1,
                queue_position: 2,
            }]
        );
        assert_eq!(
            coord.slot_summary(),
            vec![EndpointSlotSummary {
                endpoint_key: "ep://fifo".into(),
                in_use: 1,
                limit: 1,
                queued: 2,
            }]
        );

        // Cancel waiter 2; waiter 3 must advance to queue_position 1.
        let _ = tx2.send(true);
        assert!(h2.await.unwrap().is_none());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while waits3.lock().unwrap().last().map(|w| w.queue_position) != Some(1) {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::task::yield_now().await;
        }

        drop(p1);
        let p3 = h3.await.unwrap().expect("waiter 3 should acquire slot");
        assert_eq!(
            coord.slot_summary(),
            vec![EndpointSlotSummary {
                endpoint_key: "ep://fifo".into(),
                in_use: 1,
                limit: 1,
                queued: 0,
            }]
        );
        drop(p3);
    }
}
