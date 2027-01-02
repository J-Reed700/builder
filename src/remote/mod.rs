//! Authenticated application adapter. The existing agent owns all durable execution semantics.

mod auth;
mod catalog;
mod ceiling;
mod changes;
pub use changes::has_uncommitted_changes;
mod commands;
pub mod connection;
mod diagnostics;
mod error;
mod execution;
mod files;
mod hub;
mod mcp_apps;
mod memory;
mod schedules;
mod session;
mod store_pool;
mod subagents;
mod timeline;
mod worktrees;

use self::auth::{authenticate, headers, load_token};
use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    extract::DefaultBodyLimit,
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE, ETAG, IF_NONE_MATCH, VARY},
    },
    middleware,
    response::{IntoResponse, Response},
    routing::get,
};
use builder_app::agent::{
    ApprovalMode, SubagentManager,
    permissions::{ApprovalChoice, PermissionPolicy},
};
use builder_config::{Config, PermissionsConfig, ProfileOverrides, TypedFlags};
use builder_core::domain::session::SessionLocks;
use builder_remote_protocol::{WEB_ASSETS, WebAsset, accepts_gzip, etag_matches};
use builder_store::{SessionGuard, Store};
use builder_tools::extensions::mcp::McpManager;
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path as FilePath, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// The host's shared state, read through a poisoned lock: every critical section inserts,
/// removes or replaces whole values, so a panic caught elsewhere leaves
/// nothing half-written and the host keeps serving (ARCHITECTURE.md, Ownership
/// and cancellation).
pub(crate) fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
use tokio::sync::{Notify, Semaphore, oneshot, watch};

pub struct RemoteOptions {
    pub home: PathBuf,
    pub config_home: PathBuf,
    pub workspace: PathBuf,
    pub profile: Option<String>,
    /// Command-line `--model`, `--base-url`, `--set` and `--pipeline`
    /// overrides, with the profile and server they were typed for; see
    /// [`RemoteOptions::flags_for`] for where they apply. The host pins what
    /// they were typed for when it starts ([`RemoteControl::new`]); until then,
    /// and for a host built without that, it is `profile`, else the config's
    /// default.
    pub flags: TypedFlags,
    pub approval: ApprovalMode,
    pub max_rounds: Option<usize>,
    pub origin: String,
}

impl RemoteOptions {
    /// Whether the host fixes the endpoint profile (`--profile`) to one other
    /// than `name` ([`builder_app::session::targets`]).
    pub(crate) fn fixes_another_than(&self, name: &str) -> bool {
        builder_app::session::targets::fixes_another(self.profile.as_deref(), name)
    }

    /// The profile the saved chat `chat` runs on at this host: the one the
    /// host fixes, else the chat's own. A chat saved on another profile has
    /// none of its overrides there ([`saved_overrides`]), and moves to it when
    /// the host next writes its record, as a resumed terminal session moves
    /// to the profile `--profile` names.
    ///
    /// [`saved_overrides`]: builder_app::bootstrap::startup::saved_overrides
    pub(crate) fn chat_profile<'a>(&'a self, chat: &'a builder_store::Session) -> &'a str {
        self.profile.as_deref().unwrap_or(&chat.profile)
    }

    /// The command-line overrides that apply to a chat on the configured
    /// profile `name`, to resolve through the config stack as its flags.
    /// Endpoint-bound overrides ([`ProfileOverrides::is_endpoint_bound`]:
    /// `--model`, `--base-url`, and the `--set` keys that describe a model or
    /// server) apply only to the profile the host was started on: `--profile`,
    /// else the default. A chat that selects another profile keeps that
    /// profile's own endpoint. Overrides about how this host drives any model
    /// (`stream`, `tools`, compaction, timeouts, retries, `pipeline.*`) apply
    /// to every profile. They stop applying to that profile too while
    /// `config.toml` points it at another server than the one the host started
    /// on, and apply again once it points back: the rule a session's flags
    /// follow ([`TypedFlags::applied_on`]).
    pub(crate) fn flags_for(&self, config: &Config, name: &str) -> Result<ProfileOverrides> {
        let typed = self.typed_flags(config);
        match Self::endpoint(config, name) {
            Some(here) if !typed.on.is_empty() => Ok(typed.applied_on(&here, "")?.0),
            _ => {
                let mut flags = typed.flags;
                flags.retain_portable()?;
                Ok(flags)
            }
        }
    }

    /// The command-line flags with the endpoint they were typed for: the one
    /// the host pinned when it started, else that of `profile` or the config's
    /// default. The router's admission and a chat's utility targets derive
    /// with them as a terminal session does with its own.
    pub(crate) fn typed_flags(&self, config: &Config) -> TypedFlags {
        let mut typed = self.flags.clone();
        if typed.on.is_empty() {
            let started = self.profile.as_deref().unwrap_or(&config.default_profile);
            typed.on = Self::endpoint(config, started).unwrap_or_default();
        }
        typed
    }

    fn endpoint(config: &Config, name: &str) -> Option<String> {
        config
            .profiles
            .get(name)
            .map(|profile| builder_config::endpoint_id(name, profile))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    #[default]
    Idle,
    Running,
    AwaitingApproval,
    Maintaining,
    Complete,
    Paused,
    Failed,
}

/// What the approval card may offer beyond allowing this one action: exactly
/// what [`PermissionPolicy`] would remember, in its own words.
#[derive(Clone, Serialize)]
struct GrantOffer {
    label: String,
}

#[derive(Clone, Serialize)]
struct ApprovalRequest {
    id: String,
    tool: String,
    description: String,
    /// `None` when the policy offers no session grant for this action.
    grant: Option<GrantOffer>,
}

/// The latest response's token use and speed, as the model server reported it.
#[derive(Clone, Default, Serialize)]
struct SnapshotUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    tok_per_sec: Option<f64>,
}

#[derive(Default, Serialize)]
struct Snapshot {
    phase: Phase,
    /// Transport completion is separate from evidence-backed task completion.
    task_outcome: Option<builder_app::agent::completion::Outcome>,
    /// Approval mode this run was started with.
    approval_mode: Option<&'static str>,
    /// The operation currently represented by this run. The browser combines
    /// this with `compacting` to identify where a queued message belongs.
    operation: Option<&'static str>,
    /// True while this run is inside context compaction. Automatic compaction
    /// happens inside an ordinary message run, so the operation name alone is
    /// not enough for clients to identify this window.
    compacting: bool,
    run_id: Option<String>,
    session: Option<String>,
    preview: String,
    preview_limited: bool,
    /// Reasoning streamed for the response in progress, shown beside the preview.
    thinking: String,
    /// Moves whenever something other than streamed text may have changed the
    /// saved transcript. The browser refetches history only when it moves,
    /// not on every poll while a run is busy.
    transcript_version: u64,
    notices: VecDeque<String>,
    /// The session's current todo list, refreshed whenever the agent records one.
    todos: Option<builder_core::domain::todo::List>,
    approval: Option<ApprovalRequest>,
    usage: SnapshotUsage,
    /// Canonical context-window accounting for the active run (single source of
    /// truth for the web/desktop context meter).
    context: Option<builder_core::domain::context::ContextAccounting>,
    error: Option<String>,
    /// What answering the pending approval with `scope: "grant"` records.
    #[serde(skip)]
    offered: Option<ApprovalChoice>,
    #[serde(skip)]
    reply: Option<oneshot::Sender<ApprovalChoice>>,
    #[serde(skip)]
    cancel: Option<watch::Sender<bool>>,
}

/// Compact view of a run's non-streaming metadata emitted on `event: run_state`
/// SSE frames so state transitions never re-serialize 64 KiB `preview`/`thinking` buffers.
#[derive(Clone, Serialize)]
pub(super) struct CompactRunState {
    phase: Phase,
    task_outcome: Option<builder_app::agent::completion::Outcome>,
    approval_mode: Option<&'static str>,
    operation: Option<&'static str>,
    compacting: bool,
    run_id: Option<String>,
    session: Option<String>,
    preview_limited: bool,
    transcript_version: u64,
    todos: Option<builder_core::domain::todo::List>,
    approval: Option<ApprovalRequest>,
    usage: SnapshotUsage,
    context: Option<builder_core::domain::context::ContextAccounting>,
    error: Option<String>,
}

impl Snapshot {
    pub(super) fn compact_state(&self) -> CompactRunState {
        CompactRunState {
            phase: self.phase,
            task_outcome: self.task_outcome,
            approval_mode: self.approval_mode,
            operation: self.operation,
            compacting: self.compacting,
            run_id: self.run_id.clone(),
            session: self.session.clone(),
            preview_limited: self.preview_limited,
            transcript_version: self.transcript_version,
            todos: self.todos.clone(),
            approval: self.approval.clone(),
            usage: self.usage.clone(),
            context: self.context,
            error: self.error.clone(),
        }
    }
}

/// Cached live model discovery outcome for one endpoint.
pub(crate) struct ModelCatalogCacheEntry {
    pub(crate) fetched_at: Instant,
    pub(crate) models: Option<Vec<(String, Option<usize>)>>,
    pub(crate) error: Option<String>,
}

const MAX_RUNS: u32 = 4;
const MAX_RETAINED_CHATS: usize = 64;
/// Most per-chat permission policies retained in memory at once.
const MAX_POLICIES: usize = 128;
/// Accepted request IDs remembered so that a resent request is not run twice.
/// A client resends within seconds, so the oldest are forgotten first.
const REMEMBERED_REQUESTS: usize = 4096;

struct Run {
    snapshot: Mutex<Snapshot>,
    done: AtomicBool,
}
struct FinishRun(Arc<Run>);
impl Drop for FinishRun {
    fn drop(&mut self) {
        self.0.done.store(true, Ordering::Release);
    }
}
#[derive(Default)]
struct Registry {
    runs: HashMap<String, Arc<Run>>,
    order: VecDeque<String>,
    requests: HashSet<String>,
    /// The same IDs as `requests`, oldest first.
    request_order: VecDeque<String>,
}

impl Registry {
    fn remember_request(&mut self, id: String) {
        if !self.requests.insert(id.clone()) {
            return;
        }
        self.request_order.push_back(id);
        if self.request_order.len() > REMEMBERED_REQUESTS
            && let Some(oldest) = self.request_order.pop_front()
        {
            self.requests.remove(&oldest);
        }
    }
}

#[derive(Default)]
struct PolicyStore {
    entries: HashMap<String, Arc<Mutex<PermissionPolicy>>>,
    /// Least recently used session IDs at the front, most recently used at the back.
    order: VecDeque<String>,
}

impl PolicyStore {
    fn touch(&mut self, session: &str) {
        self.order.retain(|id| id != session);
        self.order.push_back(session.to_owned());
    }

    fn remove(&mut self, session: &str) {
        self.entries.remove(session);
        self.order.retain(|id| id != session);
    }

    fn evict_if_full(&mut self) {
        if self.entries.len() < MAX_POLICIES {
            return;
        }
        // Prefer evicting the oldest inactive policy that carries no grants.
        let mut victim = self.order.iter().find(|id| {
            self.entries.get(id.as_str()).is_some_and(|policy| {
                Arc::strong_count(policy) == 1
                    && policy
                        .try_lock()
                        .is_ok_and(|guard| guard.session_summary().is_none())
            })
        });
        // Otherwise evict the oldest inactive policy so memory stays bounded.
        if victim.is_none() {
            victim = self.order.iter().find(|id| {
                self.entries
                    .get(id.as_str())
                    .is_some_and(|policy| Arc::strong_count(policy) == 1)
            });
        }
        if let Some(id) = victim.cloned() {
            self.remove(&id);
        }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn keys(&self) -> impl Iterator<Item = &String> {
        self.entries.keys()
    }
}

struct Shared {
    options: RemoteOptions,
    /// The host's own paths, to keep out of what a browser is shown.
    paths: error::HostPaths,
    token: String,
    registry: Mutex<Registry>,
    /// Session approvals, one policy per chat, bounded to [`MAX_POLICIES`].
    /// Kept in memory only: a host restart forgets them. See [`Shared::policy`].
    policies: Mutex<PolicyStore>,
    starts: Arc<Semaphore>,
    closing: AtomicBool,
    worker: Arc<Semaphore>,
    readers: Arc<Semaphore>,
    /// Separate concurrency lane for heavy workspace scans (`/api/changes`,
    /// `/api/files/search`, `/api/worktrees`) so metadata routes never starve.
    heavy_readers: Arc<Semaphore>,
    /// Memory searches in flight, which may call the embedding endpoint.
    searches: Arc<Semaphore>,
    /// Pooled warm SQLite WAL reader/writer handles shared across HTTP routes.
    store_pool: store_pool::StorePool,
    /// Short-TTL cache for live `/api/models` & `/api/sessions/{id}/routing` discovery.
    models_cache: Mutex<HashMap<String, ModelCatalogCacheEntry>>,
    /// Background and foreground subagent manager shared across remote chats.
    subagents: Arc<SubagentManager>,
    /// Pending permission requests raised by running subagents, keyed by approval ID.
    subagent_approvals: Mutex<HashMap<String, subagents::SubagentApprovalPending>>,
    /// Chats a delivery of subagent reports is under way for, or put off.
    delivering: Mutex<subagents::DeliverySlots>,
    /// Whether the background subagent coordinator pump has been spawned.
    subagent_pump_started: AtomicBool,
    /// Broadcast signal telling background host tasks to stop on shutdown/drop.
    shutdown_tx: watch::Sender<bool>,
    /// Wakes the background subagent pump immediately after run/subagent changes.
    subagent_wake: Arc<Notify>,
    /// Single-encode typed SSE delta hub with a bounded ring buffer for `Last-Event-ID`.
    event_hub: hub::EventHub,
    /// Concurrent `/api/events` SSE client limit (separate from short-lived `readers`).
    sse_clients: Arc<Semaphore>,
    /// Lazily initialized MCP manager for sandboxed MCP App widgets.
    mcp_manager: tokio::sync::Mutex<Option<Arc<McpManager>>>,
    /// Pending `ApprovalMode::Ask` approvals for MCP App tool calls.
    mcp_app_approvals: Mutex<mcp_apps::McpApprovalStore>,
}

impl Shared {
    /// Broadcast a full `event: status` snapshot once to all connected `/api/events`
    /// listeners (used for global state changes and backwards-compatible wakeups).
    pub(crate) fn notify_event(&self) {
        let payload = execution::status_payload(self);
        self.event_hub.publish_status(&payload);
    }

    /// Broadcast a compact `event: run_state` frame for one run.
    pub(crate) fn publish_run_state(&self, state: CompactRunState) {
        let session = state.session.clone();
        let run_id = state.run_id.clone();
        self.event_hub.publish_json("run_state", |seq| {
            serde_json::json!({
                "seq": seq,
                "session": session,
                "run_id": run_id,
                "state": state,
            })
        });
    }

    /// Snapshot and publish a compact `event: run_state` frame for `run`.
    pub(crate) fn publish_run_state_for(&self, run: &Run) {
        let compact = locked(&run.snapshot).compact_state();
        self.publish_run_state(compact);
    }

    /// Broadcast a tiny `event: delta` frame for streamed preview/thinking chunks or resets.
    pub(crate) fn publish_delta(
        &self,
        session: Option<&str>,
        run_id: Option<&str>,
        field: &'static str,
        append: Option<&str>,
        reset: bool,
        limited: bool,
    ) {
        self.event_hub.publish_json("delta", |seq| {
            let mut obj = serde_json::Map::new();
            obj.insert("seq".into(), serde_json::json!(seq));
            obj.insert("session".into(), serde_json::json!(session));
            obj.insert("run_id".into(), serde_json::json!(run_id));
            obj.insert("field".into(), serde_json::json!(field));
            if let Some(text) = append {
                obj.insert("append".into(), serde_json::json!(text));
            }
            if reset {
                obj.insert("reset".into(), serde_json::json!(true));
            }
            if limited {
                obj.insert("limited".into(), serde_json::json!(true));
            }
            serde_json::Value::Object(obj)
        });
    }

    /// Broadcast an `event: transcript_dirty` frame when durable messages changed.
    pub(crate) fn publish_transcript_dirty(&self, session: Option<&str>, transcript_version: u64) {
        self.event_hub.publish_json("transcript_dirty", |seq| {
            serde_json::json!({
                "seq": seq,
                "session": session,
                "transcript_version": transcript_version,
            })
        });
    }

    /// Broadcast an `event: notice` frame when a run's bounded notices queue changed.
    pub(crate) fn publish_notice(&self, session: Option<&str>, notices: Vec<String>) {
        self.event_hub.publish_json("notice", |seq| {
            serde_json::json!({
                "seq": seq,
                "session": session,
                "notices": notices,
            })
        });
    }

    /// Broadcast an `event: subagents` frame when subagent snapshots or approvals change.
    pub(crate) fn publish_subagents(&self) {
        let (subagents, subagent_version, subagent_approvals, subagent_slots, mcp_app_approvals) =
            execution::subagent_status_parts(self);
        self.event_hub.publish_json("subagents", |seq| {
            serde_json::json!({
                "seq": seq,
                "subagents": subagents,
                "subagent_version": subagent_version,
                "subagent_approvals": subagent_approvals,
                "subagent_slots": subagent_slots,
                "mcp_app_approvals": mcp_app_approvals,
            })
        });
    }

    /// Run read-only store work on the blocking pool using a pooled WAL reader handle.
    pub(crate) async fn with_store<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self, &Store) -> Result<T, error::ApiError> + Send + 'static,
    ) -> Result<T, error::ApiError> {
        let permit = self.store_pool.acquire_reader().await?;
        let shared = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut guard = shared.store_pool.checkout_reader(&shared.closing)?;
            let result = work(&shared, guard.get());
            guard.mark_healthy();
            result
        })
        .await
        .unwrap_or_else(|_| Err(error::ApiError::internal("Storage worker failed")))
    }

    /// Run mutable store work on the blocking pool using the serialized WAL writer handle.
    pub(crate) async fn with_store_mut<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self, &mut Store) -> Result<T, error::ApiError> + Send + 'static,
    ) -> Result<T, error::ApiError> {
        let permit = self.store_pool.acquire_writer().await?;
        let shared = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut guard = shared.store_pool.checkout_writer(&shared.closing)?;
            let result = work(&shared, guard.get_mut());
            guard.mark_healthy();
            result
        })
        .await
        .unwrap_or_else(|_| Err(error::ApiError::internal("Storage worker failed")))
    }

    /// Acquire a session lock, mapping cross-process lock contention to a
    /// [`error::Transient`] 409 so background deliveries retry cleanly.
    pub(crate) fn lock_session(
        store: &mut Store,
        id: &str,
    ) -> Result<SessionGuard, error::ApiError> {
        store.lock(id).map_err(|error| {
            let contended = error.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(builder_config::files::lockfile::lock_contended)
            });
            if contended {
                error::ApiError::transient(format!("{error:#}"))
            } else {
                error.into()
            }
        })
    }
    /// The approvals granted in `session` and the config's allow lists as
    /// they are now. A chat keeps its policy from one run to the next, so a
    /// grant lasts for the chat, while the allow lists follow the config that
    /// each run reads.
    fn policy(
        &self,
        session: &str,
        permissions: &PermissionsConfig,
    ) -> Arc<Mutex<PermissionPolicy>> {
        let policy = {
            let mut store = locked(&self.policies);
            if let Some(existing) = store.entries.get(session).cloned() {
                store.touch(session);
                existing
            } else {
                store.evict_if_full();
                let created = Arc::new(Mutex::new(PermissionPolicy::from_config(permissions)));
                store.entries.insert(session.to_owned(), created.clone());
                store.order.push_back(session.to_owned());
                return created;
            }
        };
        locked(&policy).reload_config(permissions);
        policy
    }
    /// End every grant of `session`: they were given for the profile it was
    /// on.
    fn end_grants(&self, session: &str) {
        let policy = locked(&self.policies).entries.get(session).cloned();
        if let Some(policy) = policy {
            locked(&policy).clear_session_grants();
        }
    }
    /// Drop `session`'s policy when it holds no grant and no active run holds a
    /// handle to it, so a chat that never asked for a grant leaves nothing in
    /// the map while a concurrently started run on the same chat is never
    /// orphaned.
    fn forget_ungranted(&self, session: &str) {
        // Poisoned locks are read through: this runs while a panic unwinds.
        let mut store = locked(&self.policies);
        let ungranted = store.entries.get(session).is_some_and(|policy| {
            Arc::strong_count(policy) == 1 && locked(policy).session_summary().is_none()
        });
        if ungranted {
            store.remove(session);
        }
    }
    /// Drop `session`'s policy, with its grants, when the chat is archived or
    /// gone, so the map follows the chats that can still run.
    fn forget_grants(&self, session: &str) {
        locked(&self.policies).remove(session);
    }
}

/// Dropping the owner cancels the host worker, including a pending approval.
pub struct RemoteControl {
    shared: Arc<Shared>,
}
impl RemoteControl {
    pub fn new(mut options: RemoteOptions) -> Result<Self> {
        options.workspace =
            dunce::canonicalize(&options.workspace).context("Workspace does not exist")?;
        ensure!(options.workspace.is_dir(), "Workspace must be a directory");
        builder_remote_protocol::validate_origin(&options.origin).map_err(anyhow::Error::msg)?;
        HeaderValue::from_str(&options.origin).context("Invalid origin")?;
        let config = Config::load(&options.config_home)?;
        let gate = builder_config::Gate::read(&options.workspace, &config.trusted_workspaces)?;
        let (stack, _) = builder_app::bootstrap::startup::open_stack(
            &config,
            &gate,
            options.profile.as_deref(),
        )?;
        // Pinned here: a later change of `default_profile` in config.toml must
        // not move the command-line overrides to another profile. Preserve an
        // explicit endpoint pinned by `TypedFlags::for_stack`.
        if options.flags.on.is_empty() {
            options.flags.on = stack.endpoint_id();
        }
        let resolved = stack.resolve(
            ProfileOverrides::default(),
            &options.flags_for(&config, stack.name())?,
        )?;
        stack.config().check_run(stack.name(), &resolved.profile)?;
        let token = load_token(&options.home)?;
        let (shutdown_tx, _) = watch::channel(false);
        let store_pool = store_pool::StorePool::new(options.home.clone());
        let shared = Arc::new(Shared {
            paths: error::HostPaths::of(&options),
            options,
            token,
            registry: Mutex::new(Registry::default()),
            policies: Mutex::new(PolicyStore::default()),
            starts: Arc::new(Semaphore::new(1)),
            closing: AtomicBool::new(false),
            worker: Arc::new(Semaphore::new(MAX_RUNS as usize)),
            readers: Arc::new(Semaphore::new(16)),
            heavy_readers: Arc::new(Semaphore::new(6)),
            searches: Arc::new(Semaphore::new(memory::MAX_SEARCHES)),
            store_pool,
            models_cache: Mutex::new(HashMap::new()),
            subagents: SubagentManager::new(true),
            subagent_approvals: Mutex::new(HashMap::new()),
            delivering: Mutex::new(subagents::DeliverySlots::default()),
            subagent_pump_started: AtomicBool::new(false),
            shutdown_tx,
            subagent_wake: Arc::new(Notify::new()),
            event_hub: hub::EventHub::new(),
            sse_clients: Arc::new(Semaphore::new(16)),
            mcp_manager: tokio::sync::Mutex::new(None),
            mcp_app_approvals: Mutex::new(mcp_apps::McpApprovalStore::default()),
        });
        subagents::ensure_background_pump(&shared);
        Ok(Self { shared })
    }
    pub fn workspace(&self) -> &FilePath {
        &self.shared.options.workspace
    }
    pub fn token_path(&self) -> PathBuf {
        self.shared.options.home.join("remote-token")
    }
    /// What a client sends to be let in. The desktop app gives it to its page.
    pub fn token(&self) -> &str {
        &self.shared.token
    }
    /// Whether a chat or a subagent runs, which shutting down would stop.
    pub fn is_working(&self) -> bool {
        self.shared.worker.available_permits() < MAX_RUNS as usize
            || self.shared.subagents.active_count(None) > 0
    }
    pub fn router(&self) -> Router {
        subagents::ensure_background_pump(&self.shared);
        let api = Router::new()
            .merge(catalog::router())
            .merge(changes::router())
            .merge(commands::router())
            .merge(execution::router())
            .merge(memory::router())
            .merge(diagnostics::router())
            .merge(files::router())
            .merge(mcp_apps::router())
            .merge(schedules::router())
            .merge(subagents::router())
            .merge(timeline::router())
            .merge(worktrees::router())
            .layer(DefaultBodyLimit::max(128 * 1024))
            .route_layer(middleware::from_fn_with_state(
                self.shared.clone(),
                authenticate,
            ))
            .layer(middleware::from_fn_with_state(
                self.shared.clone(),
                error::normalize,
            ));
        // The client's files are routes on the API router, not a second router
        // merged in: merging would replace the fallback that answers an
        // unknown API path with a JSON error.
        let base = Router::new()
            .merge(api)
            .route("/api/mcp/apps/frame", get(mcp_apps::sandbox_frame));
        WEB_ASSETS
            .iter()
            .copied()
            .fold(base, |router, asset| {
                router.route(
                    asset.path,
                    get(move |req_headers: HeaderMap| async move {
                        serve_web_asset(asset, &req_headers)
                    }),
                )
            })
            .layer(middleware::from_fn(headers))
            .with_state(self.shared.clone())
    }
    pub async fn shutdown(&self) {
        self.cancel();
        // Wait for every worker's RAII cleanup, not just the last selected
        // chat, and for stopped subagents to remove their worktrees.
        let runs = tokio::time::timeout(
            Duration::from_secs(5),
            self.shared.worker.acquire_many(MAX_RUNS),
        );
        let subagents = self
            .shared
            .subagents
            .wait_until_idle(Duration::from_secs(5));
        let mcp = async {
            let cached = {
                let mut slot = self.shared.mcp_manager.lock().await;
                slot.take()
            };
            if let Some(cached) = cached {
                cached.shutdown_all().await;
            }
        };
        let _ = tokio::join!(runs, subagents, mcp);
        self.shared.store_pool.clear();
    }
    fn cancel(&self) {
        self.shared.closing.store(true, Ordering::Release);
        let _ = self.shared.shutdown_tx.send(true);
        self.shared.notify_event();
        self.shared.subagents.stop_all();
        for run in locked(&self.shared.registry).runs.values() {
            if let Some(cancel) = &locked(&run.snapshot).cancel {
                let _ = cancel.send(true);
            }
        }
        self.shared.store_pool.clear();
    }
}

/// Serve one embedded web client asset with `ETag` (`304 Not Modified`) and
/// pre-compressed `gzip` content negotiation.
fn serve_web_asset(asset: WebAsset, request_headers: &HeaderMap) -> Response {
    let etag = HeaderValue::from_static(asset.etag);
    if request_headers
        .get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| etag_matches(value, asset.etag))
    {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        response.headers_mut().insert(ETAG, etag);
        if asset.gzip.is_some() {
            response
                .headers_mut()
                .insert(VARY, HeaderValue::from_static("accept-encoding"));
        }
        return response;
    }

    let use_gzip = asset.gzip.is_some()
        && request_headers
            .get(ACCEPT_ENCODING)
            .and_then(|value| value.to_str().ok())
            .is_some_and(accepts_gzip);
    let body = if use_gzip {
        asset.gzip.unwrap_or(asset.body)
    } else {
        asset.body
    };
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(asset.content_type));
    headers.insert(ETAG, etag);
    if asset.gzip.is_some() {
        headers.insert(VARY, HeaderValue::from_static("accept-encoding"));
    }
    if use_gzip {
        headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    response
}
impl Drop for RemoteControl {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::{Profile, ReasoningHistory, Stack};

    #[test]
    fn accepted_requests_are_remembered_without_ever_filling_up() {
        let mut registry = Registry::default();
        for n in 0..REMEMBERED_REQUESTS + 10 {
            registry.remember_request(n.to_string());
        }
        registry.remember_request((REMEMBERED_REQUESTS + 9).to_string());
        assert_eq!(registry.requests.len(), REMEMBERED_REQUESTS);
        assert_eq!(registry.request_order.len(), REMEMBERED_REQUESTS);
        assert!(!registry.requests.contains("9"));
        assert!(registry.requests.contains("10"));
        assert!(
            registry
                .requests
                .contains(&(REMEMBERED_REQUESTS + 9).to_string())
        );
    }

    fn options(profile: Option<&str>, assignments: &[&str]) -> RemoteOptions {
        let mut overrides = ProfileOverrides::default();
        overrides
            .apply_assignments(
                &assignments
                    .iter()
                    .map(|a| a.to_string())
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        RemoteOptions {
            home: PathBuf::new(),
            config_home: PathBuf::new(),
            workspace: PathBuf::new(),
            profile: profile.map(str::to_owned),
            flags: TypedFlags {
                flags: overrides,
                ..Default::default()
            },
            approval: ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:1".into(),
        }
    }

    fn config() -> Config {
        let mut config = Config::default();
        let mut cloud = config.profiles["local"].clone();
        cloud.base_url = "https://api.example.com/v1".into();
        cloud.model = "cloud-model".into();
        config.profiles.insert("cloud".into(), cloud);
        config
    }

    /// The profile a chat on `name` runs, through the stack.
    fn effective(host: &RemoteOptions, config: &Config, name: &str) -> Profile {
        Stack::open(config, &[], Some(name))
            .unwrap()
            .resolve(
                ProfileOverrides::default(),
                &host.flags_for(config, name).unwrap(),
            )
            .unwrap()
            .profile
    }

    #[test]
    fn a_host_started_with_a_profile_lets_no_role_reach_another() {
        let config = config();
        let set = ["routing.planner=cloud/".to_owned()];
        let edit = session::OverrideEdit {
            set: &set,
            ..Default::default()
        };
        for (profile, allowed) in [(Some("local"), false), (Some("cloud"), true), (None, true)] {
            let host = options(profile, &[]);
            let stack = Stack::open(&config, &[], Some("local")).unwrap();
            let mut overrides = ProfileOverrides::default();
            let result = session::edit_overrides(&host, &config, &stack, &mut overrides, &edit);
            assert_eq!(result.is_ok(), allowed, "{profile:?}");
            assert_eq!(overrides.is_empty(), !allowed, "{profile:?}");
            let targets = session::routing_view(&host, &config, &stack, &overrides).unwrap();
            let offered: Vec<&str> = targets["targets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|target| target["profile"].as_str().unwrap())
                .collect();
            let expected: &[&str] = if profile == Some("local") {
                &["local"]
            } else {
                &["cloud", "local"]
            };
            assert_eq!(offered, expected, "{profile:?}");
        }
    }

    #[test]
    fn an_unset_role_is_a_chat_setting_that_hides_the_one_in_config_toml() {
        let mut config = config();
        config.profiles.get_mut("local").unwrap().routing.planner =
            Some(builder_config::RoleTarget::parse("cloud/").unwrap());
        let host = options(None, &[]);
        let stack = Stack::open(&config, &[], Some("local")).unwrap();
        let planner = |overrides: &ProfileOverrides| {
            let view = session::routing_view(&host, &config, &stack, overrides).unwrap();
            view["roles"][0]["target"].clone()
        };
        let mut overrides = ProfileOverrides::default();
        assert_eq!(planner(&overrides), "cloud/");
        let set = ["routing.planner=unset".to_owned()];
        let edit = session::OverrideEdit {
            set: &set,
            ..Default::default()
        };
        session::edit_overrides(&host, &config, &stack, &mut overrides, &edit).unwrap();
        assert!(planner(&overrides).is_null());
        // Resetting the key is the other thing: it returns to config.toml.
        let unset = ["routing.planner".to_owned()];
        let edit = session::OverrideEdit {
            unset: &unset,
            ..Default::default()
        };
        session::edit_overrides(&host, &config, &stack, &mut overrides, &edit).unwrap();
        assert_eq!(planner(&overrides), "cloud/");
    }

    #[test]
    fn the_profile_the_host_started_on_is_pinned_against_a_later_default() {
        let mut config = config();
        let mut host = options(None, &["model=local-override"]);
        // Pinned once, as `RemoteControl::new` does.
        host.flags.on = builder_config::endpoint_id("local", &config.profiles["local"]);
        assert_eq!(effective(&host, &config, "local").model, "local-override");
        // config.toml now names another default: the flags still belong to the
        // profile the host started on, and the new default is not given them.
        config.default_profile = "cloud".into();
        assert_eq!(effective(&host, &config, "local").model, "local-override");
        assert_eq!(effective(&host, &config, "cloud").model, "cloud-model");
        // Unpinned, they would have followed the default.
        host.flags.on.clear();
        assert_eq!(effective(&host, &config, "cloud").model, "local-override");
    }

    #[test]
    fn a_profile_config_toml_moved_to_another_server_loses_the_endpoint_flags() {
        let mut config = config();
        let mut host = options(None, &["model=local-override", "stream=false"]);
        host.flags.on = builder_config::endpoint_id("local", &config.profiles["local"]);
        let typed_for = config.profiles["local"].base_url.clone();
        // Another editor points `local` at another server: the model typed for
        // the old one does not follow it there, how to drive models still does.
        config.profiles.get_mut("local").unwrap().base_url = "http://127.0.0.1:11/v1".into();
        let moved = effective(&host, &config, "local");
        assert_eq!(moved.model, config.profiles["local"].model);
        assert!(!moved.stream);
        // Pointed back, the flags apply again.
        config.profiles.get_mut("local").unwrap().base_url = typed_for;
        assert_eq!(effective(&host, &config, "local").model, "local-override");
    }

    #[test]
    fn endpoint_overrides_reach_only_the_profile_the_host_started_on() {
        let config = config();
        let host = options(
            None,
            &[
                "model=local-override",
                "base_url=http://127.0.0.1:9000/v1",
                "context_tokens=32768",
                "temperature=0.2",
                "stream=false",
                "pipeline.enabled=false",
            ],
        );
        let local = effective(&host, &config, "local");
        assert_eq!(local.model, "local-override");
        assert_eq!(local.base_url, "http://127.0.0.1:9000/v1");
        assert_eq!(local.context_tokens, Some(32768));
        assert!(!local.stream);

        // A chat on another profile keeps its own endpoint, model, window and
        // sampling, so its credentials never go to the local server...
        let cloud = effective(&host, &config, "cloud");
        assert_eq!(cloud.model, "cloud-model");
        assert_eq!(cloud.base_url, "https://api.example.com/v1");
        assert_eq!(
            cloud.context_tokens,
            config.profiles["cloud"].context_tokens
        );
        assert_eq!(cloud.completion, config.profiles["cloud"].completion);
        // ...but still follows how this host was told to drive models.
        assert!(!cloud.stream);
        assert!(!cloud.pipeline.enabled);
    }

    #[test]
    fn server_capabilities_and_model_specific_settings_stay_on_the_started_profile() {
        let config = config();
        let host = options(None, &["stream_usage=false", "reasoning_history=send"]);
        let local = effective(&host, &config, "local");
        assert!(!local.stream_usage);
        assert_eq!(local.reasoning_history, ReasoningHistory::Send);

        let cloud = effective(&host, &config, "cloud");
        assert!(config.profiles["cloud"].stream_usage);
        assert_eq!(cloud.stream_usage, config.profiles["cloud"].stream_usage);
        assert_eq!(
            cloud.reasoning_history,
            config.profiles["cloud"].reasoning_history
        );
    }

    #[test]
    fn a_fixed_profile_receives_every_override() {
        let config = config();
        let host = options(Some("cloud"), &["model=pinned", "stream=false"]);
        let cloud = effective(&host, &config, "cloud");
        assert_eq!(cloud.model, "pinned");
        assert!(!cloud.stream);
        // The default profile is not the one the host was started on.
        let local = effective(&host, &config, "local");
        assert_eq!(local.model, config.profiles["local"].model);
    }

    #[test]
    fn policy_store_bounds_growth_preferring_ungranted_and_preserving_active() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let control = RemoteControl::new(RemoteOptions {
            home: home.path().into(),
            config_home: home.path().into(),
            workspace: workspace.path().into(),
            profile: None,
            flags: Default::default(),
            approval: ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:1".into(),
        })
        .unwrap();
        let shared = control.shared.clone();
        let permissions = PermissionsConfig::default();

        // Hold an active reference to `active-chat` (simulating an in-flight run).
        let active = shared.policy("active-chat", &permissions);
        // Grant a tool on `granted-chat` so ungranted entries are evicted before it.
        {
            let granted = shared.policy("granted-chat", &permissions);
            let action = builder_tools::Action::Shell {
                command: "cargo test".into(),
                timeout_secs: None,
            };
            assert!(
                granted
                    .lock()
                    .unwrap()
                    .authorize_with(ApprovalMode::Ask, &action, |_, _| ApprovalChoice::Prefix)
            );
        }
        // Create more ungranted inactive policies than `MAX_POLICIES`.
        for i in 0..(MAX_POLICIES + 20) {
            let _ = shared.policy(&format!("chat-{i}"), &permissions);
        }
        let store = shared.policies.lock().unwrap();
        assert_eq!(store.len(), MAX_POLICIES);
        assert!(
            store.entries.contains_key("active-chat"),
            "active policy must not be evicted"
        );
        assert!(
            store.entries.contains_key("granted-chat"),
            "granted policy should survive while ungranted inactive policies exist"
        );
        drop(active);
    }

    #[test]
    fn forget_ungranted_preserves_policy_while_another_run_holds_a_handle() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let control = RemoteControl::new(RemoteOptions {
            home: home.path().into(),
            config_home: home.path().into(),
            workspace: workspace.path().into(),
            profile: None,
            flags: Default::default(),
            approval: ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:1".into(),
        })
        .unwrap();
        let shared = control.shared.clone();
        let permissions = PermissionsConfig::default();

        // While a second run holds an `Arc` handle to the chat's policy,
        // `forget_ungranted` from a finishing run must not remove it.
        let active_handle = shared.policy("shared-chat", &permissions);
        shared.forget_ungranted("shared-chat");
        assert!(
            shared
                .policies
                .lock()
                .unwrap()
                .entries
                .contains_key("shared-chat")
        );

        // Once no run holds a handle, `forget_ungranted` removes the ungranted entry.
        drop(active_handle);
        shared.forget_ungranted("shared-chat");
        assert!(shared.policies.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn store_pool_reuses_warm_connections_and_heavy_lane_never_starves_metadata() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        Config::default().save(home.path()).unwrap();
        let control = RemoteControl::new(RemoteOptions {
            home: home.path().into(),
            config_home: home.path().into(),
            workspace: workspace.path().into(),
            profile: None,
            flags: Default::default(),
            approval: ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:1".into(),
        })
        .unwrap();

        // 10 sequential read queries reuse a single warm reader connection.
        for _ in 0..10 {
            let count = control
                .shared
                .with_store(|_shared, store| {
                    Ok(
                        builder_core::domain::session::SessionRepository::sessions(store)
                            .map(|list| list.len())?,
                    )
                })
                .await
                .unwrap();
            assert_eq!(count, 0);
        }
        assert_eq!(control.shared.store_pool.open_count(), 1);

        // Exhausting the heavy workspace scan lane does not block lightweight routes.
        let held_heavy = control
            .shared
            .heavy_readers
            .clone()
            .acquire_many_owned(6)
            .await
            .unwrap();
        let app = control.router();
        let heavy_req = Request::builder()
            .method("GET")
            .uri("/api/changes")
            .header("x-buildog-token", control.token())
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(heavy_req).await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        let light_req = Request::builder()
            .method("GET")
            .uri("/api/sessions")
            .header("x-buildog-token", control.token())
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(light_req).await.unwrap().status(),
            StatusCode::OK
        );
        drop(held_heavy);

        // Static assets support ETag -> 304 Not Modified and pre-compressed gzip.
        let index = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(index.status(), StatusCode::OK);
        assert_eq!(index.headers()["cache-control"], "no-store");
        let etag = index.headers()["etag"].to_str().unwrap().to_owned();
        let not_mod = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/")
                    .header("if-none-match", &etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);

        let js_gz = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/js/app.js")
                    .header("accept-encoding", "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(js_gz.status(), StatusCode::OK);
        assert_eq!(js_gz.headers()["content-encoding"], "gzip");

        // Immutable header middleware applies immutable Cache-Control on 200/304 under /assets/.
        let immutable_app = Router::new()
            .route("/assets/chunk-abc.js", get(|| async { "ok" }))
            .route("/fonts/inter.woff2", get(|| async { "ok" }))
            .layer(middleware::from_fn(headers));
        for uri in ["/assets/chunk-abc.js", "/fonts/inter.woff2"] {
            let resp = immutable_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                resp.headers()["cache-control"],
                builder_remote_protocol::CACHE_CONTROL_IMMUTABLE
            );
        }
        let missing_asset = immutable_app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/assets/does-not-exist.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_asset.status(), StatusCode::NOT_FOUND);
        assert_eq!(missing_asset.headers()["cache-control"], "no-store");

        control.shutdown().await;
    }
}
