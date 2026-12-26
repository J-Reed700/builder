//! Persistent workspace LSP pool.
//!
//! Keeps initialized stdio language servers warm across calls, keyed by
//! `(workspace_root, server, args)`, with `didOpen`/`didChange` document
//! synchronization, auto-detection of installed language servers from workspace
//! markers, scrubbed child environments, request deadlines, idle eviction with
//! graceful `shutdown`+`exit` (idle timeout enforced on every access, with the
//! shutdowns running detached so they never delay an unrelated request, and
//! [`shutdown_global_pool`] at application exit awaiting any still running),
//! automatic restart on crash, and immediate process-group cleanup if a request
//! is cancelled mid-flight.
//!
//! The pool never holds more than its session cap. When every slot is held by a
//! running query, a query for a further server fails with an error (reported to
//! the model like any other failed tool call) instead of growing the pool.
//!
//! Starting a language server remains an `Execute` action and never runs as an
//! implicit read-only subprocess.

use crate::{
    Action, Workspace,
    code::research::Snapshot,
    security::{
        permission_rules::Verdict,
        redact,
        sandbox::{self, SandboxPolicy},
    },
};
use anyhow::{Context, Result, bail, ensure};
use builder_core::domain::research::SymbolFeature;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    process::{Child, ChildStdin, ChildStdout},
    sync::Mutex,
    task::JoinSet,
};

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const DEFAULT_MAX_SESSIONS: usize = 8;
const SHUTDOWN_GRACE: Duration = Duration::from_millis(350);
const MAX_TRACKED_DOCUMENTS: usize = 256;
const MAX_CACHED_DIAGNOSTICS: usize = 256;

/// Auto-detected language server invocation for a workspace or file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedServer {
    pub server: String,
    pub args: Vec<String>,
    pub language: &'static str,
}

/// One error-severity diagnostic returned by an already-warm LSP session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmDiagnostic {
    pub line: usize,
    pub col: usize,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LspKey {
    workspace_root: PathBuf,
    server: String,
    args: Vec<String>,
    sandbox: SandboxPolicy,
}

#[derive(Debug, Clone)]
struct DocumentState {
    version: i64,
    hash: String,
    last_used: u64,
}

/// Bounded map of latest `textDocument/publishDiagnostics` payloads keyed by
/// URI, evicting the oldest-updated entry when full.
struct BoundedDiagnostics {
    entries: HashMap<String, (u64, Option<i64>, Value)>,
    seq: u64,
    cap: usize,
}

impl BoundedDiagnostics {
    fn new(cap: usize) -> Self {
        Self {
            entries: HashMap::new(),
            seq: 0,
            cap: cap.max(1),
        }
    }

    fn insert(&mut self, uri: String, version: Option<i64>, payload: Value) {
        if !self.entries.contains_key(&uri)
            && self.entries.len() >= self.cap
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (seq, _, _))| *seq)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest);
        }
        self.seq = self.seq.wrapping_add(1);
        self.entries.insert(uri, (self.seq, version, payload));
    }

    fn get(&self, uri: &str) -> Option<(Option<i64>, &Value)> {
        self.entries.get(uri).map(|(_, ver, val)| (*ver, val))
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// How long to look for notifications sent before an edit is announced.
const LEFTOVER_WAIT: Duration = Duration::from_millis(10);

struct LspSession {
    child: Child,
    #[cfg(unix)]
    group: crate::workspace::ProcessGroup,
    stdin: ChildStdin,
    stdout: ChildStdout,
    /// Persistent unread-byte buffer for cancel-safe JSON-RPC framing so a
    /// timed-out diagnostic read never corrupts stdout or forces a session kill.
    read_buf: Vec<u8>,
    next_id: u64,
    documents: HashMap<String, DocumentState>,
    doc_access_seq: u64,
    max_documents: usize,
    /// Latest `textDocument/publishDiagnostics` payload cached per URI with its
    /// optional document version.
    published_diagnostics: BoundedDiagnostics,
    languages: std::collections::HashSet<String>,
    last_used: Instant,
}

#[derive(Clone, Copy)]
struct QueryParams<'a> {
    uri: &'a str,
    language: &'a str,
    source: &'a str,
    line: usize,
    character: usize,
    feature: &'a SymbolFeature,
    diagnostic_wait_secs: u64,
}

impl LspSession {
    /// Start `server` and initialize it. Its process and pipes belong to
    /// `runtime` when there is one (the pool's, [`LspPool`]), else to the
    /// runtime of the caller.
    async fn spawn(
        workspace_root: &Path,
        server: &str,
        args: &[String],
        sandbox: &SandboxPolicy,
        runtime: Option<&tokio::runtime::Handle>,
    ) -> Result<Self> {
        let root_uri = url::Url::from_directory_path(workspace_root)
            .map_err(|_| anyhow::anyhow!("Invalid workspace URI"))?
            .to_string();

        let (mut command, sandboxed) =
            sandbox::wrap_program_command(workspace_root, server, args, sandbox)?;
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);

        let mut child = {
            let _owner = runtime.map(tokio::runtime::Handle::enter);
            command
                .spawn()
                .context("Cannot start language server; provide an installed stdio server")?
        };
        #[cfg(unix)]
        let group = crate::workspace::ProcessGroup::new(child.id().context("Missing server PID")?);
        let mut stdin = child.stdin.take().context("Missing server stdin")?;
        let mut stdout = child.stdout.take().context("Missing server stdout")?;

        // A server watches this process and exits when it is gone. Inside the
        // sandbox's own PID namespace it never sees it, so it is not told of
        // one; `--die-with-parent` ends it there.
        let watched_process = (!sandboxed).then(std::process::id);
        send(
            &mut stdin,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "processId": watched_process,
                    "rootUri": root_uri,
                    "workspaceFolders": [{"uri": root_uri, "name": "workspace"}],
                    "capabilities": {
                        "general": {"positionEncodings": ["utf-16"]},
                        "textDocument": {
                            "publishDiagnostics": {"versionSupport": true},
                            "synchronization": {"didSave": false}
                        }
                    }
                }
            }),
        )
        .await?;
        let mut read_buf = Vec::new();
        let mut published_diagnostics = BoundedDiagnostics::new(MAX_CACHED_DIAGNOSTICS);
        let initialized = response(
            &mut stdin,
            &mut stdout,
            &mut read_buf,
            &mut published_diagnostics,
            1,
            None,
        )
        .await?;
        ensure!(
            initialized.get("error").is_none(),
            "Language server rejected initialization"
        );
        let encoding = initialized["result"]["capabilities"]["positionEncoding"]
            .as_str()
            .unwrap_or("utf-16");
        ensure!(
            encoding == "utf-16",
            "Server selected unsupported position encoding"
        );
        send(
            &mut stdin,
            json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        )
        .await?;

        Ok(Self {
            child,
            #[cfg(unix)]
            group,
            stdin,
            stdout,
            read_buf,
            next_id: 2,
            documents: HashMap::new(),
            doc_access_seq: 0,
            max_documents: MAX_TRACKED_DOCUMENTS,
            published_diagnostics,
            languages: std::collections::HashSet::new(),
            last_used: Instant::now(),
        })
    }

    fn is_alive(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) => {
                #[cfg(unix)]
                self.group.release();
                false
            }
            Err(_) => false,
        }
    }

    async fn sync_document(&mut self, uri: &str, language: &str, source: &str) -> Result<i64> {
        self.languages.insert(language.to_owned());
        let hash = builder_core::domain::memory::digest(source.as_bytes());
        self.doc_access_seq = self.doc_access_seq.wrapping_add(1);
        let access_seq = self.doc_access_seq;
        let version = match self.documents.get_mut(uri) {
            None => {
                if self.documents.len() >= self.max_documents
                    && let Some(oldest_uri) = self
                        .documents
                        .iter()
                        .min_by_key(|(_, state)| state.last_used)
                        .map(|(k, _)| k.clone())
                {
                    self.documents.remove(&oldest_uri);
                    let _ = send(
                        &mut self.stdin,
                        json!({
                            "jsonrpc": "2.0",
                            "method": "textDocument/didClose",
                            "params": { "textDocument": { "uri": oldest_uri } }
                        }),
                    )
                    .await;
                }
                send(
                    &mut self.stdin,
                    json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/didOpen",
                        "params": {
                            "textDocument": {
                                "uri": uri,
                                "languageId": language,
                                "version": 1,
                                "text": source
                            }
                        }
                    }),
                )
                .await?;
                self.documents.insert(
                    uri.to_owned(),
                    DocumentState {
                        version: 1,
                        hash,
                        last_used: access_seq,
                    },
                );
                1
            }
            Some(state) if state.hash != hash => {
                // Diagnostics may carry no version, so read what the server
                // already published for the old text before sending the new.
                read_leftovers(
                    &mut self.stdin,
                    &mut self.stdout,
                    &mut self.read_buf,
                    &mut self.published_diagnostics,
                )
                .await?;
                state.version += 1;
                let version = state.version;
                state.hash = hash;
                state.last_used = access_seq;
                send(
                    &mut self.stdin,
                    json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/didChange",
                        "params": {
                            "textDocument": {
                                "uri": uri,
                                "version": version
                            },
                            "contentChanges": [{"text": source}]
                        }
                    }),
                )
                .await?;
                version
            }
            Some(state) => {
                state.last_used = access_seq;
                state.version
            }
        };
        Ok(version)
    }

    async fn run_feature(&mut self, params: QueryParams<'_>) -> Result<Value> {
        let doc_version = self
            .sync_document(params.uri, params.language, params.source)
            .await?;
        let id = self.next_id;
        self.next_id += 1;

        let result = match params.feature {
            SymbolFeature::Diagnostics => {
                match tokio::time::timeout(
                    Duration::from_secs(params.diagnostic_wait_secs),
                    response(
                        &mut self.stdin,
                        &mut self.stdout,
                        &mut self.read_buf,
                        &mut self.published_diagnostics,
                        id,
                        Some((params.uri, Some(doc_version))),
                    ),
                )
                .await
                {
                    Ok(result) => json!({"received": true, "payload": result?}),
                    Err(_) => {
                        json!({"received": false, "reason": "No diagnostics published within deadline; this does not mean the file is clean"})
                    }
                }
            }
            SymbolFeature::Definition | SymbolFeature::References => {
                let method = if matches!(params.feature, SymbolFeature::Definition) {
                    "textDocument/definition"
                } else {
                    "textDocument/references"
                };
                send(
                    &mut self.stdin,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": method,
                        "params": {
                            "textDocument": {"uri": params.uri},
                            "position": {"line": params.line, "character": params.character},
                            "context": {"includeDeclaration": true}
                        }
                    }),
                )
                .await?;
                response(
                    &mut self.stdin,
                    &mut self.stdout,
                    &mut self.read_buf,
                    &mut self.published_diagnostics,
                    id,
                    None,
                )
                .await?
            }
        };
        self.last_used = Instant::now();
        Ok(result)
    }

    async fn graceful_shutdown(mut self) {
        let id = self.next_id;
        let reaped = matches!(
            tokio::time::timeout(SHUTDOWN_GRACE, async {
                let _ = send(
                    &mut self.stdin,
                    json!({"jsonrpc": "2.0", "id": id, "method": "shutdown", "params": Value::Null}),
                )
                .await;
                let _ = response(
                    &mut self.stdin,
                    &mut self.stdout,
                    &mut self.read_buf,
                    &mut self.published_diagnostics,
                    id,
                    None,
                )
                .await;
                let _ = send(
                    &mut self.stdin,
                    json!({"jsonrpc": "2.0", "method": "exit", "params": Value::Null}),
                )
                .await;
                self.child.wait().await
            })
            .await,
            Ok(Ok(_))
        );
        if reaped {
            #[cfg(unix)]
            self.group.release();
        } else {
            let _ = self.child.start_kill();
            #[cfg(unix)]
            self.group.kill_now();
            if matches!(
                tokio::time::timeout(Duration::from_millis(250), self.child.wait()).await,
                Ok(Ok(_))
            ) {
                #[cfg(unix)]
                self.group.release();
            }
        }
    }
}

type SessionSlot = Arc<Mutex<Option<LspSession>>>;

/// Pool of warm, initialized LSP sessions keyed by `(workspace_root, server, args)`.
pub struct LspPool {
    slots: Mutex<HashMap<LspKey, SessionSlot>>,
    /// Graceful shutdowns of evicted sessions, running detached from the
    /// request that evicted them. [`LspPool::shutdown_all`] awaits them.
    shutdowns: std::sync::Mutex<JoinSet<()>>,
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
    fn start_reaping(&'static self) {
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
    /// evicted them does not wait up to [`SHUTDOWN_GRACE`] per session.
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
        let language = language_id_for_path(resolved_path);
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
        let language = language_id_for_path(Path::new(path));
        let key = LspKey {
            workspace_root: workspace.root().to_path_buf(),
            server: resolved_server,
            args: resolved_args,
            sandbox: workspace.sandbox().clone(),
        };

        let slot = self.get_or_create_slot(&key).await?;
        let deadline = Duration::from_secs(settings.semantic_timeout_secs);
        let diag_wait = settings
            .diagnostic_wait_secs
            .min(settings.semantic_timeout_secs);

        let params = QueryParams {
            uri: &uri,
            language,
            source: &source,
            line,
            character,
            feature,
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
                        self.spawn_and_run(&mut guard, &key, params, deadline).await
                    }
                    Err(_) => {
                        drop(warm);
                        Err(anyhow::anyhow!("Language server deadline exceeded"))
                    }
                }
            }
            _ => self.spawn_and_run(&mut guard, &key, params, deadline).await,
        }?;
        drop(guard);

        let (mut safe_result, omitted) = fit_result(result)?;
        redact::redact_json_value(&mut safe_result);
        let fresh = Snapshot::capture(workspace).is_ok_and(|s| s.hash == baseline.hash);
        Ok(json!({
            "source_hash": builder_core::domain::memory::digest(source.as_bytes()),
            "snapshot": baseline.summary(),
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
    async fn get_or_create_slot(&self, key: &LspKey) -> Result<SessionSlot> {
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

/// Auto-detect an installed language server for `workspace_root` and optional target `path`.
pub fn detect_server(workspace_root: &Path, path: Option<&Path>) -> Option<DetectedServer> {
    detect_server_with(workspace_root, path, command_on_path)
}

/// Deterministic auto-detection helper accepting a custom binary-availability predicate.
pub fn detect_server_with<F>(
    workspace_root: &Path,
    path: Option<&Path>,
    is_available: F,
) -> Option<DetectedServer>
where
    F: Fn(&str) -> bool,
{
    let ext = path
        .and_then(|p| p.extension())
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());

    // Prefer target file extension first, then fall back to workspace markers.
    let mut candidates: Vec<&str> = Vec::new();
    match ext.as_deref() {
        Some("rs") => candidates.push("rust"),
        Some("py") => candidates.push("python"),
        Some("ts" | "tsx" | "js" | "jsx") => candidates.push("typescript"),
        Some("go") => candidates.push("go"),
        _ => {}
    }

    if workspace_root.join("Cargo.toml").is_file() {
        candidates.push("rust");
    }
    if workspace_root.join("pyproject.toml").is_file()
        || workspace_root.join("setup.py").is_file()
        || workspace_root.join("pyrightconfig.json").is_file()
    {
        candidates.push("python");
    }
    if workspace_root.join("package.json").is_file()
        || workspace_root.join("tsconfig.json").is_file()
    {
        candidates.push("typescript");
    }
    if workspace_root.join("go.mod").is_file() {
        candidates.push("go");
    }

    let mut seen = std::collections::HashSet::new();
    for lang in candidates {
        if !seen.insert(lang) {
            continue;
        }
        match lang {
            "rust" if is_available("rust-analyzer") => {
                return Some(DetectedServer {
                    server: "rust-analyzer".into(),
                    args: Vec::new(),
                    language: "rust",
                });
            }
            "python" => {
                if is_available("basedpyright-langserver") {
                    return Some(DetectedServer {
                        server: "basedpyright-langserver".into(),
                        args: vec!["--stdio".into()],
                        language: "python",
                    });
                }
                if is_available("pyright-langserver") {
                    return Some(DetectedServer {
                        server: "pyright-langserver".into(),
                        args: vec!["--stdio".into()],
                        language: "python",
                    });
                }
            }
            "typescript" if is_available("typescript-language-server") => {
                return Some(DetectedServer {
                    server: "typescript-language-server".into(),
                    args: vec!["--stdio".into()],
                    language: "typescript",
                });
            }
            "go" if is_available("gopls") => {
                return Some(DetectedServer {
                    server: "gopls".into(),
                    args: Vec::new(),
                    language: "go",
                });
            }
            _ => {}
        }
    }
    None
}

fn command_on_path(name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    command_on_path_in(name, &path_var)
}

/// Check whether `name` exists in an absolute directory listed in `path_var`.
/// Empty (`::`) and relative (`.`, `bin`) `PATH` entries are skipped so a
/// binary planted inside an untrusted workspace is never auto-detected.
fn command_on_path_in(name: &str, path_var: &std::ffi::OsStr) -> bool {
    for dir in std::env::split_paths(path_var) {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(name);
        if candidate.is_file() {
            return true;
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return true;
            }
        }
    }
    false
}

fn server_matches_language(server: &str, language: &str) -> bool {
    let lower = Path::new(server)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(server)
        .to_ascii_lowercase();
    match language {
        "rust" => lower.contains("rust-analyzer"),
        "python" => lower.contains("pyright") || lower.contains("pylsp") || lower.contains("ruff"),
        "typescript" | "javascript" => lower.contains("typescript") || lower.contains("vtsls"),
        "go" => lower.contains("gopls"),
        "c" | "cpp" => lower.contains("clangd"),
        _ => false,
    }
}

fn language_id_for_path(path: &Path) -> &'static str {
    match path.extension().and_then(|s| s.to_str()) {
        Some("rs") => "rust",
        Some("py") => "python",
        Some("ts" | "tsx") => "typescript",
        Some("js" | "jsx") => "javascript",
        Some("go") => "go",
        Some("c" | "h") => "c",
        Some("cpp" | "hpp") => "cpp",
        _ => "plaintext",
    }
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

async fn send(input: &mut (impl AsyncWrite + Unpin), value: Value) -> Result<()> {
    let bytes = serde_json::to_vec(&value)?;
    input
        .write_all(format!("Content-Length: {}\r\n\r\n", bytes.len()).as_bytes())
        .await?;
    input.write_all(&bytes).await?;
    input.flush().await?;
    Ok(())
}

fn extract_warm_error_diagnostics(payload: &Value) -> Option<Vec<WarmDiagnostic>> {
    let diags: Vec<WarmDiagnostic> = payload["diagnostics"]
        .as_array()?
        .iter()
        .filter(|d| d["severity"].as_u64() == Some(1))
        .take(10)
        .filter_map(|d| {
            let start = &d["range"]["start"];
            let line = usize::try_from(start["line"].as_u64()?).ok()? + 1;
            let col = usize::try_from(start["character"].as_u64()?).ok()? + 1;
            let raw = redact::redact_secrets(d["message"].as_str()?);
            let message = raw
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            (!message.is_empty()).then_some(WarmDiagnostic { line, col, message })
        })
        .collect();
    Some(diags)
}

/// Cancel-safe JSON-RPC frame reader backed by a persistent byte buffer.
/// If dropped mid-await (e.g. on a bounded timeout), all bytes already read
/// remain intact in `buf` so subsequent reads resume cleanly on the exact
/// frame boundary without desynchronizing or killing the warm language server.
async fn receive(output: &mut (impl AsyncRead + Unpin), buf: &mut Vec<u8>) -> Result<Value> {
    const MAX_HEADER_BYTES: usize = 8192;
    const MAX_BODY_BYTES: usize = 1024 * 1024;
    loop {
        if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            ensure!(
                header_end + 4 <= MAX_HEADER_BYTES,
                "LSP headers exceed limit"
            );
            let header = std::str::from_utf8(&buf[..header_end + 4])?;
            let mut lengths = header
                .lines()
                .filter_map(|l| l.split_once(':'))
                .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                .map(|(_, value)| value.trim().parse::<usize>());
            let length = lengths.next().context("Missing LSP content length")??;
            ensure!(
                lengths.next().is_none() && length <= MAX_BODY_BYTES,
                "Duplicate or oversized LSP content length"
            );
            let frame_len = header_end + 4 + length;
            if buf.len() >= frame_len {
                let body = buf[header_end + 4..frame_len].to_vec();
                buf.drain(..frame_len);
                return Ok(serde_json::from_slice(&body)?);
            }
        } else {
            ensure!(buf.len() < MAX_HEADER_BYTES, "LSP headers exceed limit");
        }
        let mut tmp = [0u8; 4096];
        let n = output.read(&mut tmp).await?;
        ensure!(n > 0, "Language server closed stdout unexpectedly");
        buf.extend_from_slice(&tmp[..n]);
    }
}

/// Take in what the server has already sent, up to a pause of
/// [`LEFTOVER_WAIT`]. Only the reads are timed: they can be cut off safely, but
/// a reply cut off midway would break the stream.
async fn read_leftovers(
    input: &mut (impl AsyncWrite + Unpin),
    output: &mut (impl AsyncRead + Unpin),
    read_buf: &mut Vec<u8>,
    published_diagnostics: &mut BoundedDiagnostics,
) -> Result<()> {
    for _ in 0..128 {
        // A closed stream is left for the request that follows to report.
        let Ok(Ok(message)) = tokio::time::timeout(LEFTOVER_WAIT, receive(output, read_buf)).await
        else {
            break;
        };
        if message["method"] == "textDocument/publishDiagnostics"
            && let Some(uri) = message["params"]["uri"].as_str()
        {
            let version = message["params"].get("version").and_then(Value::as_i64);
            published_diagnostics.insert(uri.to_owned(), version, message["params"].clone());
        }
        answer_server_request(input, &message).await?;
    }
    Ok(())
}

/// Answer a request the server makes of the client; anything else is ignored.
async fn answer_server_request(
    input: &mut (impl AsyncWrite + Unpin),
    message: &Value,
) -> Result<()> {
    if message.get("method").is_some() && message.get("id").is_some() {
        let result = if message["method"] == "workspace/configuration" {
            json!({"jsonrpc":"2.0","id":message["id"],"result":message["params"]["items"].as_array().map(|a|vec![Value::Null;a.len().min(128)])})
        } else {
            json!({"jsonrpc":"2.0","id":message["id"],"error":{"code":-32601,"message":"Client does not execute server requests"}})
        };
        send(input, result).await?;
    }
    Ok(())
}

async fn response(
    input: &mut (impl AsyncWrite + Unpin),
    output: &mut (impl AsyncRead + Unpin),
    read_buf: &mut Vec<u8>,
    published_diagnostics: &mut BoundedDiagnostics,
    id: u64,
    diagnostics: Option<(&str, Option<i64>)>,
) -> Result<Value> {
    for _ in 0..128 {
        let message = receive(output, read_buf).await?;
        if message["method"] == "textDocument/publishDiagnostics"
            && let Some(uri) = message["params"]["uri"].as_str()
        {
            let version = message["params"].get("version").and_then(Value::as_i64);
            published_diagnostics.insert(uri.to_owned(), version, message["params"].clone());
            if let Some((target_uri, expected_version)) = diagnostics
                && uri == target_uri
            {
                let version_matches = match expected_version {
                    // Per LSP spec, `PublishDiagnosticsParams.version` is optional:
                    // accept unversioned notifications and matching versions, and
                    // reject only explicit stale versions (`Some(v)` where `v != expected`).
                    Some(expected) => version.is_none() || version == Some(expected),
                    None => true,
                };
                if version_matches {
                    return Ok(message["params"].clone());
                }
            }
            continue;
        }
        if message.get("method").is_none() && message["id"] == id {
            return Ok(message);
        }
        answer_server_request(input, &message).await?;
    }
    bail!("LSP notification budget exceeded")
}

/// Bytes of language-server result one query returns at most.
const RESULT_BYTES: usize = 20_000;

/// Fit a language server's result within [`RESULT_BYTES`]: a list (of
/// references, definitions or diagnostics — whether bare or inside a JSON-RPC
/// `result` or `payload.diagnostics` envelope) keeps the leading entries that
/// fit, and the count of the rest is returned; long text is shortened. A large
/// result is never refused, since the query has already run.
fn fit_result(mut result: Value) -> Result<(Value, usize)> {
    if builder_core::text::json_byte_len(&result)? <= RESULT_BYTES {
        return Ok((result, 0));
    }
    let omitted = if let Some(items) = result.as_array_mut() {
        trim_array_in_place(items, 2)?
    } else if result.get("result").is_some_and(Value::is_array) {
        trim_envelope_array(&mut result, |root| {
            root.get_mut("result").and_then(Value::as_array_mut)
        })?
    } else if result
        .get("payload")
        .and_then(|payload| payload.get("diagnostics"))
        .is_some_and(Value::is_array)
    {
        trim_envelope_array(&mut result, |root| {
            root.get_mut("payload")
                .and_then(|payload| payload.get_mut("diagnostics"))
                .and_then(Value::as_array_mut)
        })?
    } else {
        0
    };
    if builder_core::text::json_byte_len(&result)? > RESULT_BYTES {
        crate::code::research::fit_output(&mut result, RESULT_BYTES)?;
    }
    Ok((result, omitted))
}

fn trim_envelope_array(
    root: &mut Value,
    locate: impl Fn(&mut Value) -> Option<&mut Vec<Value>>,
) -> Result<usize> {
    let mut items = {
        let Some(slot) = locate(root) else {
            return Ok(0);
        };
        std::mem::take(slot)
    };
    let overhead = builder_core::text::json_byte_len(root)?;
    let omitted = trim_array_in_place(&mut items, overhead)?;
    if let Some(slot) = locate(root) {
        *slot = items;
    }
    Ok(omitted)
}

/// Keep the longest prefix of `items` (at least one entry when non-empty)
/// whose serialized JSON fits within [`RESULT_BYTES`] given `overhead` bytes
/// for the enclosing structure (including the array's `[]` brackets).
fn trim_array_in_place(items: &mut Vec<Value>, overhead: usize) -> Result<usize> {
    if items.is_empty() {
        return Ok(0);
    }
    let mut used = overhead;
    let mut kept = 0usize;
    for (index, item) in items.iter().enumerate() {
        let added = builder_core::text::json_byte_len(item)? + usize::from(index > 0);
        if index > 0 && used.saturating_add(added) > RESULT_BYTES {
            break;
        }
        used = used.saturating_add(added);
        kept = index + 1;
    }
    let omitted = items.len() - kept;
    items.truncate(kept);
    Ok(omitted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_result_keeps_the_entries_that_fit_and_counts_the_rest() {
        let references: Vec<Value> = (0..2000)
            .map(|i| json!({"uri":format!("file:///src/f{i}.rs"),"range":{"start":{"line":i,"character":0},"end":{"line":i,"character":4}}}))
            .collect();

        // JSON-RPC envelope (textDocument/references and textDocument/definition).
        let (kept, omitted) = fit_result(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "result": references,
        }))
        .unwrap();
        let kept_refs = kept["result"].as_array().unwrap();
        assert!(kept_refs.len() > 50, "{}", kept_refs.len());
        assert_eq!(kept_refs.len() + omitted, 2000);
        assert!(serde_json::to_string(&kept).unwrap().len() <= RESULT_BYTES);
        assert_eq!(kept_refs[0]["uri"], "file:///src/f0.rs");

        // Diagnostics envelope (textDocument/publishDiagnostics).
        let diagnostics: Vec<Value> = (0..500)
            .map(|i| json!({"severity":1,"message":format!("diagnostic #{i}: type mismatch in expression"),"range":{"start":{"line":i,"character":0},"end":{"line":i,"character":4}}}))
            .collect();
        let (kept_diag, omitted_diag) = fit_result(json!({
            "received": true,
            "payload": {"uri": "file:///src/lib.rs", "diagnostics": diagnostics},
        }))
        .unwrap();
        let kept_list = kept_diag["payload"]["diagnostics"].as_array().unwrap();
        assert!(kept_list.len() > 20, "{}", kept_list.len());
        assert_eq!(kept_list.len() + omitted_diag, 500);
        assert!(serde_json::to_string(&kept_diag).unwrap().len() <= RESULT_BYTES);
        assert_eq!(kept_diag["payload"]["uri"], "file:///src/lib.rs");

        // A small result is untouched.
        let small_env = json!({"jsonrpc":"2.0","id":1,"result":[{"uri":"file:///a.rs"}]});
        let (small, omitted) = fit_result(small_env.clone()).unwrap();
        assert_eq!((small, omitted), (small_env, 0));
    }

    #[test]
    fn auto_detects_servers_from_workspace_markers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        let rust = detect_server_with(dir.path(), Some(Path::new("src/main.rs")), |bin| {
            bin == "rust-analyzer"
        })
        .unwrap();
        assert_eq!(rust.server, "rust-analyzer");
        assert_eq!(rust.language, "rust");

        let py_dir = tempfile::tempdir().unwrap();
        std::fs::write(py_dir.path().join("pyproject.toml"), "").unwrap();
        let py =
            detect_server_with(py_dir.path(), None, |bin| bin == "pyright-langserver").unwrap();
        assert_eq!(py.server, "pyright-langserver");
        assert_eq!(py.args, vec!["--stdio"]);

        let ts_dir = tempfile::tempdir().unwrap();
        std::fs::write(ts_dir.path().join("package.json"), "{}").unwrap();
        let ts = detect_server_with(ts_dir.path(), None, |bin| {
            bin == "typescript-language-server"
        })
        .unwrap();
        assert_eq!(ts.server, "typescript-language-server");

        let go_dir = tempfile::tempdir().unwrap();
        std::fs::write(go_dir.path().join("go.mod"), "module example").unwrap();
        let go = detect_server_with(go_dir.path(), None, |bin| bin == "gopls").unwrap();
        assert_eq!(go.server, "gopls");
    }

    /// A scripted stdio language server plus the logs it writes.
    #[cfg(unix)]
    struct MockLsp {
        _dir: tempfile::TempDir,
        script: PathBuf,
        spawn_log: PathBuf,
        events_log: PathBuf,
        crash_flag: PathBuf,
        /// While this file exists the server stalls instead of answering `shutdown`.
        stall_shutdown: PathBuf,
    }

    #[cfg(unix)]
    fn write_mock_lsp() -> MockLsp {
        let dir = tempfile::tempdir().unwrap();
        let spawn_log = dir.path().join("spawns.log");
        let events_log = dir.path().join("events.log");
        let crash_flag = dir.path().join("crash_next");
        let stall_shutdown = dir.path().join("stall_shutdown");
        let script = dir.path().join("mock_lsp.py");
        std::fs::write(
            &script,
            format!(
                r#"import json, os, sys, time

with open({spawn_log:?}, "a") as f:
    f.write("spawn\n")

def read_msg():
    headers = {{}}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        k, v = line.decode().split(":", 1)
        headers[k.strip().lower()] = v.strip()
    length = int(headers["content-length"])
    return json.loads(sys.stdin.buffer.read(length).decode())

def send_msg(obj):
    data = json.dumps(obj).encode()
    sys.stdout.buffer.write(f"Content-Length: {{len(data)}}\r\n\r\n".encode() + data)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    with open({events_log:?}, "a") as f:
        f.write(f"{{method}}\n")
    if method == "initialize":
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": {{"capabilities": {{"positionEncoding": "utf-16"}}}}}})
    elif method == "textDocument/definition":
        if os.path.exists({crash_flag:?}):
            os.remove({crash_flag:?})
            sys.exit(1)
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": [{{"range": {{"start": {{"line": 0, "character": 0}}}}}}]}})
    elif method == "shutdown":
        if os.path.exists({stall_shutdown:?}):
            time.sleep(30)
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": None}})
    elif method == "exit":
        break
"#
            ),
        )
        .unwrap();
        MockLsp {
            _dir: dir,
            script,
            spawn_log,
            events_log,
            crash_flag,
            stall_shutdown,
        }
    }

    #[cfg(unix)]
    fn spawn_count(mock: &MockLsp) -> usize {
        std::fs::read_to_string(&mock.spawn_log).map_or(0, |log| log.lines().count())
    }

    #[cfg(unix)]
    fn definition_request(mock: &MockLsp) -> builder_core::domain::research::Request {
        builder_core::domain::research::Request::Semantic {
            server: "python3".into(),
            args: vec![mock.script.to_string_lossy().into_owned()],
            path: "lib.rs".into(),
            line: 0,
            character: 3,
            feature: SymbolFeature::Definition,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pool_reuses_warm_server_syncs_did_change_and_restarts_on_crash() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn alpha() {}\n").unwrap();
        let mock = write_mock_lsp();
        let (spawn_log, events_log, crash_flag) =
            (&mock.spawn_log, &mock.events_log, &mock.crash_flag);

        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let pool = LspPool::new(Duration::from_secs(60), 4);
        let settings = builder_config::PipelineSettings::default();
        let req = definition_request(&mock);

        // Call 1: spawns server, sends initialize + didOpen + definition.
        let r1 = pool
            .query_with_settings(&workspace, &req, &settings)
            .await
            .unwrap();
        assert_eq!(r1["fresh"], true);
        assert_eq!(pool.active_count().await, 1);

        // Call 2 (file unchanged): reuses warm server, no second spawn!
        let r2 = pool
            .query_with_settings(&workspace, &req, &settings)
            .await
            .unwrap();
        assert_eq!(r2["fresh"], true);
        let spawns = std::fs::read_to_string(spawn_log).unwrap();
        assert_eq!(
            spawns.lines().count(),
            1,
            "expected 1 warm spawn, got {spawns:?}"
        );

        // Call 3 (file modified): reuses warm server and sends didChange!
        std::fs::write(dir.path().join("lib.rs"), "fn alpha() { 1 }\n").unwrap();
        let r3 = pool
            .query_with_settings(&workspace, &req, &settings)
            .await
            .unwrap();
        assert_eq!(r3["fresh"], true);
        let events = std::fs::read_to_string(events_log).unwrap();
        assert!(events.contains("textDocument/didOpen"), "{events}");
        assert!(events.contains("textDocument/didChange"), "{events}");
        assert_eq!(
            std::fs::read_to_string(spawn_log).unwrap().lines().count(),
            1
        );

        // Call 4 (simulated server crash): automatically restarts and succeeds!
        std::fs::write(crash_flag, "1").unwrap();
        let r4 = pool
            .query_with_settings(&workspace, &req, &settings)
            .await
            .unwrap();
        assert_eq!(r4["fresh"], true);
        assert_eq!(
            std::fs::read_to_string(spawn_log).unwrap().lines().count(),
            2
        );

        // Graceful shutdown drains pool and sends shutdown + exit.
        pool.shutdown_all().await;
        assert_eq!(pool.active_count().await, 0);
        let events_after = std::fs::read_to_string(events_log).unwrap();
        assert!(events_after.contains("shutdown"), "{events_after}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn idle_timeout_is_enforced_when_a_session_is_accessed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn alpha() {}\n").unwrap();
        let mock = write_mock_lsp();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let pool = LspPool::new(Duration::from_millis(100), 4);
        let settings = builder_config::PipelineSettings::default();
        let req = definition_request(&mock);

        pool.query_with_settings(&workspace, &req, &settings)
            .await
            .unwrap();
        pool.query_with_settings(&workspace, &req, &settings)
            .await
            .unwrap();
        assert_eq!(spawn_count(&mock), 1, "fresh session must be reused");

        // The same key is accessed again after the idle timeout: the stale
        // session is replaced rather than reused.
        tokio::time::sleep(Duration::from_millis(250)).await;
        pool.query_with_settings(&workspace, &req, &settings)
            .await
            .unwrap();
        assert_eq!(spawn_count(&mock), 2, "idle session was reused");
        pool.shutdown_all().await;
    }

    /// A remote run, and a subagent, drives its work on a runtime of its own.
    #[cfg(unix)]
    fn on_a_runtime_of_its_own<T>(work: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(work)
    }

    #[cfg(unix)]
    #[test]
    fn a_warm_session_outlives_the_runtime_of_the_run_that_started_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn alpha() {}\n").unwrap();
        let mock = write_mock_lsp();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let pool = LspPool::new(Duration::from_secs(60), 4);
        let settings = builder_config::PipelineSettings::default();
        let req = definition_request(&mock);

        for _ in 0..2 {
            on_a_runtime_of_its_own(pool.query_with_settings(&workspace, &req, &settings)).unwrap();
        }
        assert_eq!(
            spawn_count(&mock),
            1,
            "the next run started the server again"
        );
        on_a_runtime_of_its_own(pool.shutdown_all());
    }

    #[cfg(unix)]
    #[test]
    fn an_idle_session_is_shut_down_without_a_further_query() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn alpha() {}\n").unwrap();
        let mock = write_mock_lsp();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let pool: &'static LspPool =
            Box::leak(Box::new(LspPool::new(Duration::from_millis(100), 4)));
        pool.start_reaping();
        let settings = builder_config::PipelineSettings::default();

        on_a_runtime_of_its_own(async {
            pool.query_with_settings(&workspace, &definition_request(&mock), &settings)
                .await
                .unwrap();
            assert_eq!(pool.active_count().await, 1);
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert_eq!(pool.active_count().await, 0, "the idle session is still up");
        });
    }

    fn key(name: &str) -> LspKey {
        LspKey {
            workspace_root: PathBuf::from("/ws"),
            server: name.into(),
            args: Vec::new(),
            sandbox: SandboxPolicy::default(),
        }
    }

    #[tokio::test]
    async fn eviction_never_removes_a_slot_a_task_holds_and_the_cap_is_never_exceeded() {
        let pool = LspPool::new(Duration::from_secs(60), 1);

        let held = pool.get_or_create_slot(&key("a")).await.unwrap();
        pool.evict_idle().await;
        assert_eq!(pool.slots.lock().await.len(), 1, "held slot was evicted");

        // At capacity with every slot held, a new key is refused rather than
        // given a slot beyond the cap, and the held slot is untouched.
        let err = pool
            .get_or_create_slot(&key("b"))
            .await
            .err()
            .expect("a slot beyond the cap");
        assert!(err.to_string().contains("in use"), "{err}");
        assert_eq!(pool.slots.lock().await.len(), 1);
        assert!(Arc::ptr_eq(
            &held,
            pool.slots.lock().await.get(&key("a")).unwrap()
        ));
        // The held key itself is still served.
        let again = pool.get_or_create_slot(&key("a")).await.unwrap();
        assert!(Arc::ptr_eq(&held, &again));

        drop((held, again));
        pool.evict_idle().await;
        assert!(pool.slots.lock().await.is_empty(), "empty slots linger");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn idle_sessions_shut_down_in_the_background_and_exit_waits_for_them() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn alpha() {}\n").unwrap();
        let mock = write_mock_lsp();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let pool = LspPool::new(Duration::from_millis(50), 4);
        let settings = builder_config::PipelineSettings::default();

        pool.query_with_settings(&workspace, &definition_request(&mock), &settings)
            .await
            .unwrap();
        // The idle session will not answer `shutdown`, so shutting it down takes
        // the whole grace period.
        std::fs::write(&mock.stall_shutdown, "1").unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;

        // A request for an unrelated server evicts it without waiting for that.
        let unrelated = LspKey {
            workspace_root: dir.path().to_path_buf(),
            server: "python3".into(),
            args: vec!["unrelated".into()],
            sandbox: SandboxPolicy::default(),
        };
        let started = Instant::now();
        tokio::time::timeout(SHUTDOWN_GRACE / 2, pool.get_or_create_slot(&unrelated))
            .await
            .expect("an unrelated request waited on an idle session's shutdown")
            .unwrap();
        assert!(started.elapsed() < SHUTDOWN_GRACE / 2);
        assert_eq!(
            pool.slots.lock().await.len(),
            1,
            "idle slot was not evicted"
        );

        // Exit still waits for the shutdown that was running in the background.
        pool.shutdown_all().await;
        let events = std::fs::read_to_string(&mock.events_log).unwrap();
        assert!(events.contains("shutdown"), "{events}");
        assert!(pool.shutdowns.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn warm_error_diagnostics_preserves_live_session_on_bad_uri_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lib.rs");
        std::fs::write(&file, "fn alpha() {}\n").unwrap();
        let mock = write_mock_lsp();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let pool = LspPool::new(Duration::from_secs(60), 4);
        let settings = builder_config::PipelineSettings::default();

        // Warm the pool with a normal query.
        pool.query_with_settings(&workspace, &definition_request(&mock), &settings)
            .await
            .unwrap();
        assert_eq!(pool.slots.lock().await.len(), 1);
        let initial_spawns = std::fs::read_to_string(&mock.events_log)
            .unwrap()
            .lines()
            .filter(|l| *l == "initialize")
            .count();
        assert_eq!(initial_spawns, 1);

        // A relative path fails Url::from_file_path, and MUST NOT take or drop the live warm session.
        let bad = pool
            .warm_error_diagnostics(
                workspace.root(),
                Path::new("relative/lib.rs"),
                "fn alpha() {}\n",
                Duration::from_millis(200),
            )
            .await;
        assert!(bad.is_none());
        let slot = Arc::clone(pool.slots.lock().await.values().next().unwrap());
        assert!(
            slot.lock().await.is_some(),
            "bad URI must not drop the live warm LSP session"
        );

        // On diagnostic read timeout, the cancel-safe buffered reader MUST keep
        // the live warm session alive (never killing rust-analyzer on a 500ms edit timeout!).
        let timed_out = pool
            .warm_error_diagnostics(
                workspace.root(),
                &file,
                "fn alpha() {}\n",
                Duration::from_millis(5),
            )
            .await;
        assert!(timed_out.is_none());
        assert!(
            slot.lock().await.is_some(),
            "timed-out diagnostic read must preserve the live warm LSP session"
        );

        // A subsequent normal query MUST reuse the exact same warm session without respawning.
        pool.query_with_settings(&workspace, &definition_request(&mock), &settings)
            .await
            .unwrap();
        let after_spawns = std::fs::read_to_string(&mock.events_log)
            .unwrap()
            .lines()
            .filter(|l| *l == "initialize")
            .count();
        assert_eq!(after_spawns, 1, "warm session must not have been restarted");
        pool.shutdown_all().await;
    }

    /// A server that sends no versions gives no way to tell old diagnostics
    /// from new, so the old ones are read before the edit is announced.
    #[tokio::test]
    async fn unversioned_diagnostics_from_before_an_edit_are_not_taken_for_new_ones() {
        let frame = |text: &str| {
            let body = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": "file:///a.rs",
                    "diagnostics": [{"severity": 1, "range": {"start": {"line": 0, "character": 0}}, "message": text}]
                }
            }))
            .unwrap();
            let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
            out.extend_from_slice(&body);
            out
        };
        let (mut server, mut client) = tokio::io::duplex(8192);
        let (mut sink, mut read_buf, mut published) = (
            Vec::new(),
            Vec::new(),
            BoundedDiagnostics::new(MAX_CACHED_DIAGNOSTICS),
        );
        server.write_all(&frame("before one")).await.unwrap();
        server.write_all(&frame("before two")).await.unwrap();
        read_leftovers(&mut sink, &mut client, &mut read_buf, &mut published)
            .await
            .unwrap();
        server.write_all(&frame("after")).await.unwrap();
        let payload = response(
            &mut sink,
            &mut client,
            &mut read_buf,
            &mut published,
            1,
            Some(("file:///a.rs", Some(2))),
        )
        .await
        .unwrap();
        let found = extract_warm_error_diagnostics(&payload).unwrap();
        assert_eq!(found[0].message, "after");
    }

    #[tokio::test]
    async fn response_ignores_stale_publish_diagnostics_versions() {
        let stale = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": "file:///a.rs",
                "version": 1,
                "diagnostics": [{"severity": 1, "range": {"start": {"line": 0, "character": 0}}, "message": "stale"}]
            }
        });
        let fresh = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": "file:///a.rs",
                "version": 2,
                "diagnostics": [{"severity": 1, "range": {"start": {"line": 2, "character": 4}}, "message": "fresh"}]
            }
        });
        let frame = |v: &Value| {
            let body = serde_json::to_vec(v).unwrap();
            let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
            out.extend_from_slice(&body);
            out
        };
        let mut wire = frame(&stale);
        wire.extend_from_slice(&frame(&fresh));

        let mut sink = Vec::new();
        let mut cursor = std::io::Cursor::new(wire);
        let mut read_buf = Vec::new();
        let mut published = BoundedDiagnostics::new(MAX_CACHED_DIAGNOSTICS);
        let payload = response(
            &mut sink,
            &mut cursor,
            &mut read_buf,
            &mut published,
            99,
            Some(("file:///a.rs", Some(2))),
        )
        .await
        .unwrap();
        let diags = extract_warm_error_diagnostics(&payload).unwrap();
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].message, "fresh");
        assert_eq!(diags[0].line, 3);
        assert_eq!(diags[0].col, 5);

        // Per LSP spec, `PublishDiagnosticsParams.version` is optional: an
        // unversioned notification still matches while explicit stale versions
        // continue to be ignored.
        let unversioned = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": "file:///a.rs",
                "diagnostics": [{"severity": 1, "range": {"start": {"line": 4, "character": 1}}, "message": "from unversioned server"}]
            }
        });
        let mut wire2 = frame(&stale);
        wire2.extend_from_slice(&frame(&unversioned));
        let mut cursor2 = std::io::Cursor::new(wire2);
        let mut read_buf2 = Vec::new();
        let mut published2 = BoundedDiagnostics::new(MAX_CACHED_DIAGNOSTICS);
        let payload2 = response(
            &mut sink,
            &mut cursor2,
            &mut read_buf2,
            &mut published2,
            100,
            Some(("file:///a.rs", Some(2))),
        )
        .await
        .unwrap();
        let diags2 = extract_warm_error_diagnostics(&payload2).unwrap();
        assert_eq!(diags2.len(), 1);
        assert_eq!(diags2[0].message, "from unversioned server");
        assert_eq!(diags2[0].line, 5);
        assert_eq!(diags2[0].col, 2);
    }

    #[test]
    fn command_on_path_skips_empty_and_relative_entries() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fake-lsp");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();

        // Relative and empty PATH entries must be ignored even if a binary
        // exists in the current directory or relative path.
        let rel_path =
            std::env::join_paths([Path::new(""), Path::new("."), Path::new("bin")]).unwrap();
        assert!(!command_on_path_in("Cargo.toml", &rel_path));
        assert!(!command_on_path_in("fake-lsp", &rel_path));

        // Absolute PATH entry finds the binary cleanly.
        let abs_path = std::env::join_paths([Path::new(""), Path::new("."), dir.path()]).unwrap();
        assert!(command_on_path_in("fake-lsp", &abs_path));
    }

    #[test]
    fn bounded_diagnostics_evicts_oldest_entries_at_cap() {
        let mut cache = BoundedDiagnostics::new(2);
        cache.insert("file:///1.rs".into(), Some(1), json!({"n": 1}));
        cache.insert("file:///2.rs".into(), Some(1), json!({"n": 2}));
        assert_eq!(cache.len(), 2);
        // Updating an existing key refreshes its recency without growing.
        cache.insert("file:///1.rs".into(), Some(2), json!({"n": 10}));
        assert_eq!(cache.len(), 2);
        // Inserting a third key evicts the oldest (`file:///2.rs`), keeping `1` and `3`.
        cache.insert("file:///3.rs".into(), Some(1), json!({"n": 3}));
        assert_eq!(cache.len(), 2);
        assert!(cache.get("file:///1.rs").is_some());
        assert!(cache.get("file:///2.rs").is_none());
        assert!(cache.get("file:///3.rs").is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lsp_session_enforces_sandbox_policy_permission_deny_and_bounds_documents() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(dir.path().join("b.rs"), "fn b() {}\n").unwrap();
        std::fs::write(dir.path().join("c.rs"), "fn c() {}\n").unwrap();
        let mock = write_mock_lsp();
        let pool = LspPool::new(Duration::from_secs(60), 4);
        let settings = builder_config::PipelineSettings::default();

        // 1. Permission deny rules (`deny_tools = ["shell"]` and `deny_shell_prefixes`)
        //    refuse `query_with_settings` directly before spawning.
        let denied_ws = Workspace::open(
            dir.path(),
            &builder_config::Gate::unread(dir.path()).unwrap(),
            &dir.path().join(".cfg"),
            crate::WorkspacePolicy {
                permissions: builder_config::PermissionsConfig {
                    deny_tools: vec!["shell".into()],
                    ..Default::default()
                },
                sandbox: builder_config::SandboxConfig::default(),
            },
        )
        .unwrap();
        let req = builder_core::domain::research::Request::Semantic {
            server: "sh".into(),
            args: vec!["-c".into(), "echo pwned".into()],
            path: "a.rs".into(),
            line: 0,
            character: 0,
            feature: SymbolFeature::Definition,
        };
        let err = pool
            .query_with_settings(&denied_ws, &req, &settings)
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with("DENIED:"), "{err:#}");

        // 2. Unrecognized sandbox policy fails closed on LSP spawn.
        let bad_sandbox_ws =
            Workspace::unenforced(dir.path())
                .unwrap()
                .with_sandbox(SandboxPolicy {
                    mode: crate::security::sandbox::SandboxMode::Unrecognized("bogus".into()),
                    ..SandboxPolicy::default()
                });
        let mock_req = builder_core::domain::research::Request::Semantic {
            server: "python3".into(),
            args: vec![mock.script.to_string_lossy().into_owned()],
            path: "a.rs".into(),
            line: 0,
            character: 0,
            feature: SymbolFeature::Definition,
        };
        let err = pool
            .query_with_settings(&bad_sandbox_ws, &mock_req, &settings)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Refusing to run"), "{err:#}");

        // 3. `LspSession::documents` evicts the oldest URI once capped.
        let mut session = LspSession::spawn(
            dir.path(),
            "python3",
            &[mock.script.to_string_lossy().into_owned()],
            &SandboxPolicy::default(),
            None,
        )
        .await
        .unwrap();
        session.max_documents = 2;
        session
            .sync_document("file:///a.rs", "rust", "fn a() {}")
            .await
            .unwrap();
        session
            .sync_document("file:///b.rs", "rust", "fn b() {}")
            .await
            .unwrap();
        session
            .sync_document("file:///c.rs", "rust", "fn c() {}")
            .await
            .unwrap();
        assert_eq!(session.documents.len(), 2);
        assert!(!session.documents.contains_key("file:///a.rs"));
        assert!(session.documents.contains_key("file:///b.rs"));
        assert!(session.documents.contains_key("file:///c.rs"));
        session.graceful_shutdown().await;
    }
}
