//! Bounded warm LSP session pool, idle eviction, and public query entrypoints.

use super::{
    detect::{detect_server, server_matches_language},
    protocol::{WarmDiagnostic, extract_warm_error_diagnostics, response},
    result::fit_result,
    session::{LspKey, LspSession, QueryParams},
};
use crate::{
    Action, Workspace,
    code::{lang, research::Snapshot},
    security::{permission_rules::Verdict, redact},
};
use anyhow::{Context, Result, bail, ensure};
use builder_core::domain::research::SymbolFeature;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::{sync::Mutex, task::JoinSet};

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const DEFAULT_MAX_SESSIONS: usize = 8;

pub(super) type SessionSlot = Arc<Mutex<Option<LspSession>>>;

/// Pool of warm, initialized LSP sessions keyed by `(workspace_root, server, args)`.
pub struct LspPool {
    pub(super) slots: Mutex<HashMap<LspKey, SessionSlot>>,
    /// Graceful shutdowns of evicted sessions, running detached from the
    /// request that evicted them. [`LspPool::shutdown_all`] awaits them.
    pub(super) shutdowns: std::sync::Mutex<JoinSet<()>>,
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
    uri: String,
    language: &'static str,
    source: String,
    baseline: Snapshot,
    line: usize,
    character: usize,
    feature: SymbolFeature,
}

impl LspPool {
    /// Construct a pool with custom idle eviction timeout and max warm sessions.
    pub fn new(idle_timeout: Duration, max_sessions: usize) -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            shutdowns: std::sync::Mutex::new(JoinSet::new()),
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
    /// the background shutdowns of sessions evicted earlier.
    pub async fn shutdown_all(&self) {
        let drained: Vec<SessionSlot> = {
            let mut map = self.slots.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for slot in drained {
            let session = slot.lock().await.take();
            if let Some(session) = session {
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
        let language = lang::lsp_language_id(resolved_path);
        if language == "plaintext" {
            return None;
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
        let uri = url::Url::from_file_path(resolved_path).ok()?.to_string();
        let mut guard = chosen?;
        let mut session = guard.take()?;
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
            Ok(Err(_)) | Err(_) => return None,
        };
        // Fast path: if the server already published diagnostics for this exact
        // document version, return them immediately without blocking.
        if let Some((Some(cached_ver), cached_payload)) = session.published_diagnostics.get(&uri)
            && cached_ver == doc_version
        {
            let payload = cached_payload.clone();
            session.last_used = Instant::now();
            *guard = Some(session);
            return extract_warm_error_diagnostics(&payload);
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
                return None;
            }
            // Protocol/EOF error: drop the broken session.
            Ok(Err(_)) => return None,
        };
        extract_warm_error_diagnostics(&payload)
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
        let prepared = prepare_query(workspace, request)?;

        let slot = self.get_or_create_slot(&prepared.key).await?;
        let deadline = Duration::from_secs(settings.semantic_timeout_secs);
        let diag_wait = settings
            .diagnostic_wait_secs
            .min(settings.semantic_timeout_secs);

        let params = QueryParams {
            uri: &prepared.uri,
            language: prepared.language,
            source: &prepared.source,
            line: prepared.line,
            character: prepared.character,
            feature: &prepared.feature,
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
                let attempt = tokio::time::timeout(deadline, warm.run_feature(params)).await;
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
        Ok(json!({
            "source_hash": builder_core::domain::memory::digest(prepared.source.as_bytes()),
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
            let val = session.run_feature(params).await?;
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

fn prepare_query(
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
        uri,
        language,
        source,
        baseline,
        line,
        character,
        feature: feature.clone(),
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

/// Process-wide persistent workspace LSP pool used by [`query`] and
/// [`query_with_settings`], which retires its idle sessions on a timer.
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
