//! Bounded warm LSP session pool, idle eviction, lazy background warm-up,
//! and public query entrypoints.

use super::{
    LspOperation,
    detect::{
        DetectedServer, detect_server, detect_server_for_auto_warmup, server_matches_language,
    },
    protocol::{WarmDiagnostic, extract_warm_error_diagnostics, response},
    result::fit_result,
    session::{LspKey, LspSession, QueryParams, SHUTDOWN_GRACE},
};
use crate::{
    Action, Workspace,
    code::{lang, research::Snapshot},
    security::{permission_rules::Verdict, redact, sandbox::SandboxPolicy},
};
use anyhow::{Context, Result, bail, ensure};
use builder_core::domain::research::SymbolFeature;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::{sync::Mutex, task::JoinSet};

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const DEFAULT_MAX_SESSIONS: usize = 8;
/// Cooldown after a failed background warm-up so broken servers are not
/// repeatedly respawned on every file edit.
const WARMUP_FAILURE_COOLDOWN: Duration = Duration::from_secs(60);
/// Upper bound for background LSP initialization during lazy warm-up.
const BACKGROUND_WARMUP_DEADLINE: Duration = Duration::from_secs(20);

pub(super) type SessionSlot = Arc<Mutex<Option<LspSession>>>;

/// Direct read-safe `lsp` tool query parameters.
#[derive(Debug, Clone)]
pub struct LspQuery {
    pub operation: LspOperation,
    pub path: Option<String>,
    pub line: Option<usize>,
    pub character: Option<usize>,
    pub query: Option<String>,
}

/// Result of checking whether a warm session is already present for diagnostics.
enum WarmLookup {
    /// A warm session existed (and returned `Some(diags)` or timed out `None`).
    Warm(Option<Vec<WarmDiagnostic>>),
    /// No warm session exists for this workspace/language.
    Cold,
}

/// Pool of warm, initialized LSP sessions keyed by `(workspace_root, server, args)`.
pub struct LspPool {
    pub(super) slots: Mutex<HashMap<LspKey, SessionSlot>>,
    /// Graceful shutdowns of evicted sessions, running detached from the
    /// request that evicted them. [`LspPool::shutdown_all`] awaits them.
    pub(super) shutdowns: std::sync::Mutex<JoinSet<()>>,
    /// Servers an approved `lsp` or `research semantic` call has asked for. An
    /// edit restarts one of these and never starts any other.
    approved: std::sync::Mutex<HashSet<LspKey>>,
    /// Keys currently being warmed in the background (prevents duplicate spawns
    /// across rapid consecutive edits).
    warming: Arc<std::sync::Mutex<HashSet<LspKey>>>,
    /// Recent background warm-up failures with timestamp for cooldown backoff.
    failed_warmups: Arc<std::sync::Mutex<HashMap<LspKey, Instant>>>,
    idle_timeout: Duration,
    max_sessions: usize,
    /// The runtime every session's process and pipes belong to, so a warm
    /// session outlives the run that started it: a remote run and a subagent
    /// each drive their work on a runtime of their own, which ends with them.
    /// Detached shutdowns and the idle reaper run here too. `None` when it
    /// could not be started: a session then belongs to the runtime of the
    /// query that started it.
    runtime: Option<tokio::runtime::Runtime>,
}

impl Drop for LspPool {
    fn drop(&mut self) {
        // Dropping a runtime blocks, which an async caller may not do.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl Default for LspPool {
    fn default() -> Self {
        Self::new(DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_SESSIONS)
    }
}

struct PreparedQuery {
    key: LspKey,
    uri: Option<String>,
    language: Option<&'static str>,
    source: Option<String>,
    baseline: Snapshot,
    line: usize,
    character: usize,
    query: Option<String>,
    operation: LspOperation,
}

pub(super) struct WarmupTarget<'a> {
    pub(super) workspace_root: &'a Path,
    pub(super) resolved_path: &'a Path,
    pub(super) source: &'a str,
    pub(super) sandbox: &'a SandboxPolicy,
    pub(super) detected: DetectedServer,
    pub(super) warm_timeout: Duration,
    pub(super) lazy_wait: Duration,
}

impl LspPool {
    /// Construct a pool with custom idle eviction timeout and max warm sessions.
    pub fn new(idle_timeout: Duration, max_sessions: usize) -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            shutdowns: std::sync::Mutex::new(JoinSet::new()),
            approved: std::sync::Mutex::new(HashSet::new()),
            warming: Arc::new(std::sync::Mutex::new(HashSet::new())),
            failed_warmups: Arc::new(std::sync::Mutex::new(HashMap::new())),
            idle_timeout,
            max_sessions: max_sessions.max(1),
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("builder-lsp")
                .enable_all()
                .build()
                .ok(),
        }
    }

    fn runtime(&self) -> Option<&tokio::runtime::Handle> {
        self.runtime.as_ref().map(tokio::runtime::Runtime::handle)
    }

    /// Retire idle sessions on the pool's runtime for as long as the pool
    /// lives, so a warm server is shut down once idle even when no further
    /// query comes to retire it ([`Self::evict_idle`]).
    pub(super) fn start_reaping(&'static self) {
        let Some(runtime) = self.runtime() else {
            return;
        };
        runtime.spawn(async move {
            let mut tick =
                tokio::time::interval((self.idle_timeout / 4).max(Duration::from_millis(10)));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                self.evict_idle().await;
            }
        });
    }

    /// Number of currently live warm sessions in this pool.
    pub async fn active_count(&self) -> usize {
        let slots: Vec<SessionSlot> = self.slots.lock().await.values().cloned().collect();
        let mut count = 0;
        for slot in slots {
            if let Ok(mut guard) = slot.try_lock()
                && guard.as_mut().is_some_and(LspSession::is_alive)
            {
                count += 1;
            }
        }
        count
    }

    /// Evict any dead or idle (older than `idle_timeout`) sessions, forget empty
    /// slots, and shut the evicted sessions down in the background. Returns how
    /// many sessions were evicted.
    pub async fn evict_idle(&self) -> usize {
        let evicted = self.retire_idle(&mut *self.slots.lock().await);
        let count = evicted.len();
        self.shut_down_detached(evicted);
        count
    }

    /// Remove from `map` every slot that is empty, or whose session is dead or
    /// idle, and return the sessions to shut down.
    ///
    /// Slots a task currently holds are never touched: the map owns one `Arc` per
    /// slot and a task clones another while it works, so `strong_count > 1`
    /// means in use. Tasks clone under the map lock, which the caller holds, so
    /// a slot cannot become held between the check and its removal.
    fn retire_idle(&self, map: &mut HashMap<LspKey, SessionSlot>) -> Vec<LspSession> {
        let now = Instant::now();
        let mut retired = Vec::new();
        map.retain(|_, slot| {
            if Arc::strong_count(slot) > 1 {
                return true;
            }
            let Ok(mut guard) = slot.try_lock() else {
                return true;
            };
            let Some(session) = guard.as_mut() else {
                return false;
            };
            if session.is_alive() && now.duration_since(session.last_used) < self.idle_timeout {
                return true;
            }
            retired.extend(guard.take());
            false
        });
        retired
    }

    /// Gracefully shut `sessions` down on their own tasks, so the request that
    /// evicted them does not wait up to `SHUTDOWN_GRACE` per session.
    fn shut_down_detached(&self, sessions: Vec<LspSession>) {
        if sessions.is_empty() {
            return;
        }
        let mut shutdowns = self.shutdowns.lock().unwrap_or_else(|e| e.into_inner());
        // Collect finished shutdowns so the set does not grow with every eviction.
        while shutdowns.try_join_next().is_some() {}
        for session in sessions {
            match self.runtime() {
                Some(runtime) => shutdowns.spawn_on(session.graceful_shutdown(), runtime),
                None => shutdowns.spawn(session.graceful_shutdown()),
            };
        }
    }

    /// Gracefully shut down every session currently in the pool, and wait for
    /// the background shutdowns of sessions evicted earlier. A slot that stays
    /// busy is a server still starting or answering, for up to its own request
    /// timeout; it is left to die with the process, which must not wait on it.
    pub async fn shutdown_all(&self) {
        let drained: Vec<SessionSlot> = {
            let mut map = self.slots.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for slot in drained {
            let Ok(mut slot) = tokio::time::timeout(SHUTDOWN_GRACE, slot.lock()).await else {
                continue;
            };
            if let Some(session) = slot.take() {
                session.graceful_shutdown().await;
            }
        }
        let mut outstanding =
            std::mem::take(&mut *self.shutdowns.lock().unwrap_or_else(|e| e.into_inner()));
        while outstanding.join_next().await.is_some() {}
    }

    /// Query fresh Error-severity diagnostics from an ALREADY-WARM running LSP
    /// session for `(workspace_root, resolved_path)` without EVER spawning a
    /// new language server. Returns `None` immediately if no warm session is
    /// running for that workspace/language, if its slot is currently busy, or
    /// if no diagnostics arrive within `timeout`.
    pub async fn warm_error_diagnostics(
        &self,
        workspace_root: &Path,
        resolved_path: &Path,
        source: &str,
        timeout: Duration,
    ) -> Option<Vec<WarmDiagnostic>> {
        match self
            .query_warm_diagnostics(workspace_root, resolved_path, source, timeout)
            .await
        {
            WarmLookup::Warm(diags) => diags,
            WarmLookup::Cold => None,
        }
    }

    async fn query_warm_diagnostics(
        &self,
        workspace_root: &Path,
        resolved_path: &Path,
        source: &str,
        timeout: Duration,
    ) -> WarmLookup {
        let language = lang::lsp_language_id(resolved_path);
        if language == "plaintext" {
            return WarmLookup::Warm(None);
        }
        let candidates: Vec<(String, SessionSlot)> = {
            let map = self.slots.lock().await;
            map.iter()
                .filter(|(key, _)| key.workspace_root == workspace_root)
                .map(|(key, slot)| (key.server.clone(), Arc::clone(slot)))
                .collect()
        };
        let mut chosen = None;
        for (server, slot) in candidates {
            let Ok(mut guard) = slot.try_lock_owned() else {
                continue;
            };
            let matches = guard.as_mut().is_some_and(|session| {
                session.is_alive()
                    && (server_matches_language(&server, language)
                        || session.languages.contains(language))
            });
            if matches {
                chosen = Some(guard);
                break;
            }
        }
        let Some(mut guard) = chosen else {
            return WarmLookup::Cold;
        };
        let Some(uri) = url::Url::from_file_path(resolved_path)
            .ok()
            .map(|u| u.to_string())
        else {
            return WarmLookup::Warm(None);
        };
        let Some(mut session) = guard.take() else {
            return WarmLookup::Cold;
        };
        let id = session.next_id;
        session.next_id += 1;
        let started = Instant::now();
        // Sync document inside the bounded timeout. A write error or stalled
        // stdin pipe drops the session (cannot safely recover half-written stdin).
        let doc_version = match tokio::time::timeout(
            timeout,
            session.sync_document(&uri, language, source),
        )
        .await
        {
            Ok(Ok(version)) => version,
            Ok(Err(_)) | Err(_) => return WarmLookup::Warm(None),
        };
        // Fast path: if the server already published diagnostics for this exact
        // document version, return them immediately without blocking.
        if let Some((Some(cached_ver), cached_payload)) = session.published_diagnostics.get(&uri)
            && cached_ver == doc_version
        {
            let payload = cached_payload.clone();
            session.last_used = Instant::now();
            *guard = Some(session);
            return WarmLookup::Warm(extract_warm_error_diagnostics(&payload));
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        let read_result = tokio::time::timeout(
            remaining,
            response(
                &mut session.stdin,
                &mut session.stdout,
                &mut session.read_buf,
                &mut session.published_diagnostics,
                id,
                Some((&uri, Some(doc_version))),
            ),
        )
        .await;
        let payload = match read_result {
            Ok(Ok(val)) => {
                session.last_used = Instant::now();
                *guard = Some(session);
                val
            }
            // Cancel-safe buffered reader keeps partial stdout frames intact in
            // `session.read_buf`, so a read timeout NEVER kills a warm LSP server!
            Err(_) => {
                if session.is_alive() {
                    session.last_used = Instant::now();
                    *guard = Some(session);
                }
                return WarmLookup::Warm(None);
            }
            // Protocol/EOF error: drop the broken session.
            Ok(Err(_)) => return WarmLookup::Warm(None),
        };
        WarmLookup::Warm(extract_warm_error_diagnostics(&payload))
    }

    /// Query error diagnostics from a warm LSP session for `(workspace_root, resolved_path)`,
    /// or kick off a non-blocking background restart of a server that an approved
    /// call started before and that has stopped since.
    ///
    /// Waits at most `lazy_wait` for a newly-launched server to initialize and
    /// publish diagnostics so fast servers fire on the first edit while slower
    /// servers (such as `rust-analyzer`) finish warming in the background
    /// without stalling the edit.
    pub async fn warm_or_lazy_error_diagnostics(
        &self,
        workspace_root: &Path,
        resolved_path: &Path,
        source: &str,
        sandbox: &SandboxPolicy,
        warm_timeout: Duration,
        lazy_wait: Duration,
    ) -> Option<Vec<WarmDiagnostic>> {
        match self
            .query_warm_diagnostics(workspace_root, resolved_path, source, warm_timeout)
            .await
        {
            WarmLookup::Warm(diags) => return diags,
            WarmLookup::Cold => {}
        }
        let detected = detect_server_for_auto_warmup(workspace_root, resolved_path)?;
        self.lazy_warmup_and_query(WarmupTarget {
            workspace_root,
            resolved_path,
            source,
            sandbox,
            detected,
            warm_timeout,
            lazy_wait,
        })
        .await
    }

    #[cfg(all(test, unix))]
    pub(super) async fn warm_or_lazy_error_diagnostics_with_server(
        &self,
        target: WarmupTarget<'_>,
    ) -> Option<Vec<WarmDiagnostic>> {
        match self
            .query_warm_diagnostics(
                target.workspace_root,
                target.resolved_path,
                target.source,
                target.warm_timeout,
            )
            .await
        {
            WarmLookup::Warm(diags) => return diags,
            WarmLookup::Cold => {}
        }
        self.lazy_warmup_and_query(target).await
    }

    async fn lazy_warmup_and_query(&self, target: WarmupTarget<'_>) -> Option<Vec<WarmDiagnostic>> {
        let language = lang::lsp_language_id(target.resolved_path);
        if language == "plaintext" {
            return None;
        }
        let uri = url::Url::from_file_path(target.resolved_path)
            .ok()?
            .to_string();
        let key = LspKey {
            workspace_root: target.workspace_root.to_path_buf(),
            server: target.detected.server,
            args: target.detected.args,
            sandbox: target.sandbox.clone(),
        };

        if !self
            .approved
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&key)
        {
            return None;
        }

        // Respect failure cooldown so a broken server isn't respawned on every edit.
        {
            let failures = self
                .failed_warmups
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(failed_at) = failures.get(&key)
                && failed_at.elapsed() < WARMUP_FAILURE_COOLDOWN
            {
                return None;
            }
        }

        // Deduplicate concurrent warm-ups for the same key.
        {
            let mut warming = self.warming.lock().unwrap_or_else(|e| e.into_inner());
            if !warming.insert(key.clone()) {
                return None;
            }
        }

        let slot = match self.get_or_create_slot(&key).await {
            Ok(slot) => slot,
            Err(_) => {
                self.warming
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key);
                return None;
            }
        };

        let key_task = key.clone();
        let source_owned = target.source.to_owned();
        let runtime_handle = self.runtime().cloned();
        let warming_ref = Arc::clone(&self.warming);
        let failures_ref = Arc::clone(&self.failed_warmups);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<bool>();

        let driver = async move {
            let mut guard = slot.lock().await;
            let already_alive = guard.as_mut().is_some_and(LspSession::is_alive);
            let succeeded = if already_alive {
                true
            } else {
                let spawn_res = tokio::time::timeout(
                    BACKGROUND_WARMUP_DEADLINE,
                    LspSession::spawn(
                        &key_task.workspace_root,
                        &key_task.server,
                        &key_task.args,
                        &key_task.sandbox,
                        runtime_handle.as_ref(),
                    ),
                )
                .await;
                match spawn_res {
                    Ok(Ok(mut session)) => {
                        let _ = session.sync_document(&uri, language, &source_owned).await;
                        *guard = Some(session);
                        true
                    }
                    _ => false,
                }
            };
            drop(guard);
            warming_ref
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key_task);
            if !succeeded {
                failures_ref
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key_task, Instant::now());
            }
            let _ = done_tx.send(succeeded);
        };

        let started = Instant::now();
        match self.runtime() {
            Some(rt) => {
                rt.spawn(driver);
            }
            None => {
                tokio::spawn(driver);
            }
        }

        // Wait boundedly (`lazy_wait`) to see if initialization finishes quickly.
        match tokio::time::timeout(target.lazy_wait, done_rx).await {
            Ok(Ok(true)) => {
                let remaining = target.warm_timeout.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return None;
                }
                self.warm_error_diagnostics(
                    target.workspace_root,
                    target.resolved_path,
                    target.source,
                    remaining,
                )
                .await
            }
            _ => None,
        }
    }

    /// Record that the user's approval settings let `key`'s server start.
    pub(super) fn approve(&self, key: &LspKey) {
        self.approved
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone());
    }

    /// Execute a direct `lsp` tool query using an auto-detected
    /// curated language server (never arbitrary model-supplied commands).
    pub async fn query_lsp(
        &self,
        workspace: &Workspace,
        query: &LspQuery,
        settings: &builder_config::PipelineSettings,
    ) -> Result<Value> {
        self.query_lsp_on(workspace, query, settings, detect_server)
            .await
    }

    /// [`Self::query_lsp`] on the server `detect` finds for the workspace and
    /// the queried file.
    pub(super) async fn query_lsp_on(
        &self,
        workspace: &Workspace,
        query: &LspQuery,
        settings: &builder_config::PipelineSettings,
        detect: impl FnOnce(&Path, Option<&Path>) -> Option<DetectedServer>,
    ) -> Result<Value> {
        settings.validate()?;
        let prepared = prepare_direct_lsp_query(workspace, query, detect)?;
        self.execute_prepared(workspace, prepared, settings).await
    }

    /// Execute a semantic query using a warm pooled server (spawning or
    /// auto-restarting if needed).
    pub async fn query_with_settings(
        &self,
        workspace: &Workspace,
        request: &builder_core::domain::research::Request,
        settings: &builder_config::PipelineSettings,
    ) -> Result<Value> {
        settings.validate()?;
        let prepared = prepare_research_query(workspace, request)?;
        self.execute_prepared(workspace, prepared, settings).await
    }

    async fn execute_prepared(
        &self,
        workspace: &Workspace,
        prepared: PreparedQuery,
        settings: &builder_config::PipelineSettings,
    ) -> Result<Value> {
        self.approve(&prepared.key);
        let slot = self.get_or_create_slot(&prepared.key).await?;
        let deadline = Duration::from_secs(settings.semantic_timeout_secs);
        let diag_wait = settings
            .diagnostic_wait_secs
            .min(settings.semantic_timeout_secs);

        let params = QueryParams {
            uri: prepared.uri.as_deref(),
            language: prepared.language,
            source: prepared.source.as_deref(),
            line: prepared.line,
            character: prepared.character,
            query: prepared.query.as_deref(),
            operation: prepared.operation,
            diagnostic_wait_secs: diag_wait,
        };

        // Lock this server's slot for the duration of the query. Taking the
        // session out into a local variable ensures that if this future is
        // cancelled/dropped mid-flight, `LspSession` (and its `ProcessGroup`)
        // is dropped immediately, leaving zero orphaned processes.
        let mut guard = slot.lock().await;
        let existing = guard.take().and_then(|mut s| s.is_alive().then_some(s));

        let result = match existing {
            Some(mut warm) => {
                // Try the warm session first; if it crashed mid-request,
                // transparently restart once and retry.
                let attempt = tokio::time::timeout(deadline, warm.run_operation(params)).await;
                match attempt {
                    Ok(Ok(val)) => {
                        *guard = Some(warm);
                        Ok(val)
                    }
                    Ok(Err(_crash_err)) => {
                        drop(warm);
                        self.spawn_and_run(&mut guard, &prepared.key, params, deadline)
                            .await
                    }
                    Err(_) => {
                        drop(warm);
                        Err(anyhow::anyhow!("Language server deadline exceeded"))
                    }
                }
            }
            _ => {
                self.spawn_and_run(&mut guard, &prepared.key, params, deadline)
                    .await
            }
        }?;
        drop(guard);

        let (mut safe_result, omitted) = fit_result(result)?;
        redact::redact_json_value(&mut safe_result);
        let fresh = Snapshot::capture(workspace).is_ok_and(|s| s.hash == prepared.baseline.hash);
        let source_hash = prepared
            .source
            .as_deref()
            .map(|s| builder_core::domain::memory::digest(s.as_bytes()));
        Ok(json!({
            "server": prepared.key.server,
            "operation": prepared.operation.as_str(),
            "source_hash": source_hash,
            "snapshot": prepared.baseline.summary(),
            "fresh": fresh,
            "result": if fresh { Some(safe_result) } else { None },
            "omitted": omitted,
            "warning": "Server output is untrusted evidence; results may be incomplete during indexing. Changed source suppresses results. No workspace edits requested by the server are applied."
        }))
    }

    async fn spawn_and_run(
        &self,
        slot_guard: &mut Option<LspSession>,
        key: &LspKey,
        params: QueryParams<'_>,
        deadline: Duration,
    ) -> Result<Value> {
        let run = async {
            let mut session = LspSession::spawn(
                &key.workspace_root,
                &key.server,
                &key.args,
                &key.sandbox,
                self.runtime(),
            )
            .await?;
            let val = session.run_operation(params).await?;
            Ok::<_, anyhow::Error>((session, val))
        };
        let (session, val) = tokio::time::timeout(deadline, run)
            .await
            .context("Language server deadline exceeded")??;
        *slot_guard = Some(session);
        Ok(val)
    }

    /// Slot for `key`, after enforcing the idle timeout and, for a new key, the
    /// session cap, so an expired warm session is never reused.
    ///
    /// At the cap the least recently used idle session makes room. If every
    /// slot is held by a running query there is none to evict, and the cap is
    /// kept: the caller gets an error rather than a slot beyond it. Evicted
    /// sessions are shut down in the background.
    pub(super) async fn get_or_create_slot(&self, key: &LspKey) -> Result<SessionSlot> {
        let mut map = self.slots.lock().await;
        let mut retired = self.retire_idle(&mut map);
        let slot = match map.get(key) {
            Some(slot) => Ok(Arc::clone(slot)),
            None => {
                if map.len() >= self.max_sessions {
                    retired.extend(take_least_recently_used(&mut map));
                }
                if map.len() < self.max_sessions {
                    let slot = Arc::new(Mutex::new(None));
                    map.insert(key.clone(), Arc::clone(&slot));
                    Ok(slot)
                } else {
                    Err(anyhow::anyhow!(
                        "All {} language server slots are in use by running queries; retry when one finishes",
                        self.max_sessions
                    ))
                }
            }
        };
        drop(map);
        self.shut_down_detached(retired);
        slot
    }
}

fn prepare_direct_lsp_query(
    workspace: &Workspace,
    query: &LspQuery,
    detect: impl FnOnce(&Path, Option<&Path>) -> Option<DetectedServer>,
) -> Result<PreparedQuery> {
    // Enforce `[permissions]` deny rules on the `lsp` tool itself.
    let action = Action::Lsp {
        operation: query.operation,
        path: query.path.clone(),
        line: query.line,
        character: query.character,
        query: query.query.clone(),
    };
    if let Verdict::Deny(reason) = workspace.permissions().verdict(&action) {
        bail!(
            "DENIED: {reason}. The user's configuration refuses this in every approval mode. Do not retry it or work around it."
        );
    }

    let path_str = query
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if query.operation.requires_path() {
        ensure!(
            path_str.is_some(),
            "lsp `{}` requires a workspace-relative `path`",
            query.operation.as_str()
        );
    }

    let (line, character) = if query.operation.requires_position() {
        let line = query.line.with_context(|| {
            format!(
                "lsp `{}` requires 0-based `line` and `character`",
                query.operation.as_str()
            )
        })?;
        let character = query.character.with_context(|| {
            format!(
                "lsp `{}` requires 0-based `line` and `character`",
                query.operation.as_str()
            )
        })?;
        (line, character)
    } else {
        (query.line.unwrap_or(0), query.character.unwrap_or(0))
    };

    let symbol_query = if query.operation == LspOperation::WorkspaceSymbol {
        let q = query
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("lsp `workspace_symbol` requires a non-empty `query`")?;
        ensure!(q.len() <= 256, "lsp `query` exceeds 256 bytes");
        Some(q.to_owned())
    } else {
        None
    };

    let detected = detect(workspace.root(), path_str.map(Path::new))
        .context("No supported language server detected on PATH for this workspace/file")?;

    let (uri, language, source) = if let Some(path) = path_str {
        let resolved_path = workspace.resolve(path)?;
        let source = workspace.read(&resolved_path)?;
        if query.operation.requires_position() {
            ensure!(
                source
                    .lines()
                    .nth(line)
                    .is_some_and(|l| character <= l.encode_utf16().count()),
                "Position ({line}:{character}) must be a valid zero-based UTF-16 source position"
            );
        }
        let uri = url::Url::from_file_path(&resolved_path)
            .map_err(|_| anyhow::anyhow!("Invalid source URI"))?
            .to_string();
        let language = lang::lsp_language_id(Path::new(path));
        (Some(uri), Some(language), Some(source))
    } else {
        (None, None, None)
    };

    let baseline = Snapshot::capture(workspace)?;
    let key = LspKey {
        workspace_root: workspace.root().to_path_buf(),
        server: detected.server,
        args: detected.args,
        sandbox: workspace.sandbox().clone(),
    };

    Ok(PreparedQuery {
        key,
        uri,
        language,
        source,
        baseline,
        line,
        character,
        query: symbol_query,
        operation: query.operation,
    })
}

fn prepare_research_query(
    workspace: &Workspace,
    request: &builder_core::domain::research::Request,
) -> Result<PreparedQuery> {
    let builder_core::domain::research::Request::Semantic {
        server,
        args,
        path,
        line,
        character,
        feature,
    } = request
    else {
        bail!("Expected semantic request");
    };
    let (line, character) = (*line, *character);

    let (resolved_server, resolved_args): (String, Vec<String>) = if server == "auto" {
        let detected = detect_server(workspace.root(), Some(Path::new(path)))
            .context("No supported language server detected for this workspace/file")?;
        (detected.server, detected.args)
    } else {
        (server.clone(), args.clone())
    };

    // Enforce `[permissions]` deny rules on the resolved language server
    // command so `deny_tools = ["shell"]` and `deny_shell_prefixes` hold
    // even for direct callers of `semantic::query_with_settings`.
    let effective_action = Action::Research {
        request: builder_core::domain::research::Request::Semantic {
            server: resolved_server.clone(),
            args: resolved_args.clone(),
            path: path.clone(),
            line,
            character,
            feature: feature.clone(),
        },
    };
    if let Verdict::Deny(reason) = workspace.permissions().verdict(&effective_action) {
        bail!(
            "DENIED: {reason}. The user's configuration refuses this in every approval mode. Do not retry it or work around it."
        );
    }

    ensure!(
        !resolved_server.is_empty()
            && resolved_server.len() <= 1024
            && resolved_args.iter().all(|a| a.len() <= 1000),
        "Language server invocation exceeds bounds"
    );

    let resolved_path = workspace.resolve(path)?;
    let source = workspace.read(&resolved_path)?;
    ensure!(
        source
            .lines()
            .nth(line)
            .is_some_and(|l| character <= l.encode_utf16().count()),
        "Position must be a valid zero-based UTF-16 source position"
    );

    let baseline = Snapshot::capture(workspace)?;
    let uri = url::Url::from_file_path(&resolved_path)
        .map_err(|_| anyhow::anyhow!("Invalid source URI"))?
        .to_string();
    let language = lang::lsp_language_id(Path::new(path));
    let key = LspKey {
        workspace_root: workspace.root().to_path_buf(),
        server: resolved_server,
        args: resolved_args,
        sandbox: workspace.sandbox().clone(),
    };

    Ok(PreparedQuery {
        key,
        uri: Some(uri),
        language: Some(language),
        source: Some(source),
        baseline,
        line,
        character,
        query: None,
        operation: LspOperation::from(feature),
    })
}

/// Remove the unheld slot with the least recently used live session and return
/// that session. Held slots are skipped (see [`LspPool::evict_idle`]).
fn take_least_recently_used(map: &mut HashMap<LspKey, SessionSlot>) -> Option<LspSession> {
    let oldest = map
        .iter()
        .filter(|(_, slot)| Arc::strong_count(slot) == 1)
        .filter_map(|(key, slot)| {
            let guard = slot.try_lock().ok()?;
            Some((key.clone(), guard.as_ref()?.last_used))
        })
        .min_by_key(|(_, last_used)| *last_used)?
        .0;
    map.remove(&oldest)?.try_lock().ok()?.take()
}

/// Process-wide persistent workspace LSP pool used by [`query`], [`query_lsp`],
/// and [`query_with_settings`], which retires its idle sessions on a timer.
pub fn global_pool() -> &'static LspPool {
    static POOL: OnceLock<LspPool> = OnceLock::new();
    static REAPING: std::sync::Once = std::sync::Once::new();
    let pool = POOL.get_or_init(LspPool::default);
    REAPING.call_once(|| pool.start_reaping());
    pool
}

/// Gracefully shut down every session in [`global_pool`]. Statics are never
/// dropped, so the application must call this before it exits or the warm
/// servers outlive it.
pub async fn shutdown_global_pool() {
    global_pool().shutdown_all().await;
}

pub async fn query(
    workspace: &Workspace,
    server: &str,
    args: &[String],
    path: &str,
    line: usize,
    character: usize,
    feature: &SymbolFeature,
) -> Result<Value> {
    let request = builder_core::domain::research::Request::Semantic {
        server: server.into(),
        args: args.to_vec(),
        path: path.into(),
        line,
        character,
        feature: feature.clone(),
    };
    query_with_settings(
        workspace,
        &request,
        &builder_config::PipelineSettings::default(),
    )
    .await
}

pub async fn query_with_settings(
    workspace: &Workspace,
    request: &builder_core::domain::research::Request,
    settings: &builder_config::PipelineSettings,
) -> Result<Value> {
    global_pool()
        .query_with_settings(workspace, request, settings)
        .await
}

pub async fn query_lsp(
    workspace: &Workspace,
    query: &LspQuery,
    settings: &builder_config::PipelineSettings,
) -> Result<Value> {
    global_pool().query_lsp(workspace, query, settings).await
}
