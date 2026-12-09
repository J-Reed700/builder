//! Persistent workspace LSP pool.
//!
//! Keeps initialized stdio language servers warm across calls, keyed by
//! `(workspace_root, server, args)`, with `didOpen`/`didChange` document
//! synchronization, auto-detection of installed language servers from workspace
//! markers, scrubbed child environments, request deadlines, idle eviction with
//! graceful `shutdown`+`exit`, automatic restart on crash, and immediate
//! process-group cleanup if a request is cancelled mid-flight.
//!
//! Starting a language server remains an `Execute` action and never runs as an
//! implicit read-only subprocess.

use crate::{Workspace, env, redact, research::Snapshot};
use anyhow::{Context, Result, bail, ensure};
use builder_core::research::SymbolFeature;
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
};

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const DEFAULT_MAX_SESSIONS: usize = 8;
const SHUTDOWN_GRACE: Duration = Duration::from_millis(350);

/// Auto-detected language server invocation for a workspace or file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedServer {
    pub server: String,
    pub args: Vec<String>,
    pub language: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LspKey {
    workspace_root: PathBuf,
    server: String,
    args: Vec<String>,
}

#[derive(Debug, Clone)]
struct DocumentState {
    version: i64,
    hash: String,
}

struct LspSession {
    child: Child,
    #[cfg(unix)]
    _group: crate::workspace::ProcessGroup,
    stdin: ChildStdin,
    stdout: ChildStdout,
    next_id: u64,
    documents: HashMap<String, DocumentState>,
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
    async fn spawn(workspace_root: &Path, server: &str, args: &[String]) -> Result<Self> {
        let root_uri = url::Url::from_directory_path(workspace_root)
            .map_err(|_| anyhow::anyhow!("Invalid workspace URI"))?
            .to_string();

        let mut command = tokio::process::Command::new(server);
        env::apply_scrubbed_env(&mut command);
        command
            .args(args)
            .current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);

        let mut child = command
            .spawn()
            .context("Cannot start language server; provide an installed stdio server")?;
        #[cfg(unix)]
        let group = crate::workspace::ProcessGroup(child.id().context("Missing server PID")?);
        let mut stdin = child.stdin.take().context("Missing server stdin")?;
        let mut stdout = child.stdout.take().context("Missing server stdout")?;

        send(
            &mut stdin,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "processId": std::process::id(),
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
        let initialized = response(&mut stdin, &mut stdout, 1, None).await?;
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
            _group: group,
            stdin,
            stdout,
            next_id: 2,
            documents: HashMap::new(),
            last_used: Instant::now(),
        })
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn sync_document(&mut self, uri: &str, language: &str, source: &str) -> Result<()> {
        let hash = builder_core::memory::digest(source.as_bytes());
        match self.documents.get_mut(uri) {
            None => {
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
                self.documents
                    .insert(uri.to_owned(), DocumentState { version: 1, hash });
            }
            Some(state) if state.hash != hash => {
                state.version += 1;
                let version = state.version;
                state.hash = hash;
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
            }
            Some(_) => {}
        }
        Ok(())
    }

    async fn run_feature(&mut self, params: QueryParams<'_>) -> Result<Value> {
        self.sync_document(params.uri, params.language, params.source)
            .await?;
        let id = self.next_id;
        self.next_id += 1;

        let result = match params.feature {
            SymbolFeature::Diagnostics => {
                match tokio::time::timeout(
                    Duration::from_secs(params.diagnostic_wait_secs),
                    response(&mut self.stdin, &mut self.stdout, id, Some(params.uri)),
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
                response(&mut self.stdin, &mut self.stdout, id, None).await?
            }
        };
        self.last_used = Instant::now();
        Ok(result)
    }

    async fn graceful_shutdown(mut self) {
        let id = self.next_id;
        let _ = tokio::time::timeout(SHUTDOWN_GRACE, async {
            let _ = send(
                &mut self.stdin,
                json!({"jsonrpc": "2.0", "id": id, "method": "shutdown", "params": Value::Null}),
            )
            .await;
            let _ = response(&mut self.stdin, &mut self.stdout, id, None).await;
            let _ = send(
                &mut self.stdin,
                json!({"jsonrpc": "2.0", "method": "exit", "params": Value::Null}),
            )
            .await;
            let _ = self.child.wait().await;
        })
        .await;
        let _ = self.child.start_kill();
    }
}

type SessionSlot = Arc<Mutex<Option<LspSession>>>;

/// Pool of warm, initialized LSP sessions keyed by `(workspace_root, server, args)`.
pub struct LspPool {
    slots: Mutex<HashMap<LspKey, SessionSlot>>,
    idle_timeout: Duration,
    max_sessions: usize,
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
            idle_timeout,
            max_sessions: max_sessions.max(1),
        }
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

    /// Evict and gracefully shut down any idle sessions older than `idle_timeout`.
    pub async fn evict_idle(&self) -> usize {
        let now = Instant::now();
        let entries: Vec<(LspKey, SessionSlot)> = {
            let map = self.slots.lock().await;
            map.iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        let mut evicted = 0usize;
        let mut to_shutdown = Vec::new();
        let mut empty_keys = Vec::new();

        for (key, slot) in entries {
            if let Ok(mut guard) = slot.try_lock() {
                let stale = match guard.as_mut() {
                    Some(session) => {
                        !session.is_alive()
                            || now.duration_since(session.last_used) >= self.idle_timeout
                    }
                    None => {
                        empty_keys.push(key);
                        continue;
                    }
                };
                if stale && let Some(session) = guard.take() {
                    to_shutdown.push(session);
                    empty_keys.push(key);
                    evicted += 1;
                }
            }
        }

        if !empty_keys.is_empty() {
            let mut map = self.slots.lock().await;
            for key in empty_keys {
                let removable = map
                    .get(&key)
                    .and_then(|slot| slot.try_lock().ok())
                    .is_some_and(|guard| guard.is_none());
                if removable {
                    map.remove(&key);
                }
            }
        }

        for session in to_shutdown {
            session.graceful_shutdown().await;
        }
        evicted
    }

    /// Gracefully shut down every session currently in the pool.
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
    }

    /// Execute a semantic query using a warm pooled server (spawning or
    /// auto-restarting if needed).
    pub async fn query_with_settings(
        &self,
        workspace: &Workspace,
        request: &builder_core::research::Request,
        settings: &builder_core::config::PipelineSettings,
    ) -> Result<Value> {
        settings.validate()?;
        let builder_core::research::Request::Semantic {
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

        ensure!(
            !resolved_server.is_empty()
                && resolved_server.len() <= 1024
                && resolved_args.len() <= 8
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

        let baseline = Snapshot::capture_with_settings(workspace, settings)?;
        let uri = url::Url::from_file_path(&resolved_path)
            .map_err(|_| anyhow::anyhow!("Invalid source URI"))?
            .to_string();
        let language = language_id_for_path(Path::new(path));
        let key = LspKey {
            workspace_root: workspace.root().to_path_buf(),
            server: resolved_server,
            args: resolved_args,
        };

        let slot = self.get_or_create_slot(&key).await;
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

        let serialized = serde_json::to_string(&result)?;
        ensure!(
            serialized.len() <= 20000,
            "Semantic result exceeds 20000 bytes; narrow the location/query"
        );
        let safe_result: Value = match redact::redact_secrets(&serialized) {
            std::borrow::Cow::Borrowed(_) => result,
            std::borrow::Cow::Owned(redacted) => serde_json::from_str(&redacted).unwrap_or(result),
        };
        let fresh = Snapshot::capture_with_settings(workspace, settings)
            .is_ok_and(|s| s.hash == baseline.hash);
        Ok(json!({
            "source_hash": builder_core::memory::digest(source.as_bytes()),
            "snapshot": baseline.summary(),
            "fresh": fresh,
            "result": if fresh { Some(safe_result) } else { None },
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
            let mut session =
                LspSession::spawn(&key.workspace_root, &key.server, &key.args).await?;
            let val = session.run_feature(params).await?;
            Ok::<_, anyhow::Error>((session, val))
        };
        let (session, val) = tokio::time::timeout(deadline, run)
            .await
            .context("Language server deadline exceeded")??;
        *slot_guard = Some(session);
        Ok(val)
    }

    async fn get_or_create_slot(&self, key: &LspKey) -> SessionSlot {
        {
            let map = self.slots.lock().await;
            if let Some(slot) = map.get(key) {
                return Arc::clone(slot);
            }
        }
        // Evict idle sessions before potentially exceeding `max_sessions`.
        self.evict_idle().await;
        self.evict_lru_if_full().await;

        let mut map = self.slots.lock().await;
        Arc::clone(
            map.entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(None))),
        )
    }

    async fn evict_lru_if_full(&self) {
        let candidate: Option<LspSession> = {
            let mut map = self.slots.lock().await;
            if map.len() < self.max_sessions {
                return;
            }
            let mut oldest: Option<(LspKey, Instant)> = None;
            for (k, slot) in map.iter() {
                if let Ok(guard) = slot.try_lock()
                    && let Some(session) = guard.as_ref()
                    && oldest.as_ref().is_none_or(|(_, t)| session.last_used < *t)
                {
                    oldest = Some((k.clone(), session.last_used));
                }
            }
            if let Some((key, _)) = oldest
                && let Some(slot) = map.remove(&key)
                && let Ok(mut guard) = slot.try_lock()
            {
                guard.take()
            } else {
                None
            }
        };
        if let Some(session) = candidate {
            session.graceful_shutdown().await;
        }
    }
}

/// Process-wide persistent workspace LSP pool used by [`query`] and [`query_with_settings`].
pub fn global_pool() -> &'static LspPool {
    static POOL: OnceLock<LspPool> = OnceLock::new();
    POOL.get_or_init(LspPool::default)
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
    for dir in std::env::split_paths(&path_var) {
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
    let request = builder_core::research::Request::Semantic {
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
        &builder_core::config::PipelineSettings::default(),
    )
    .await
}

pub async fn query_with_settings(
    workspace: &Workspace,
    request: &builder_core::research::Request,
    settings: &builder_core::config::PipelineSettings,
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

async fn receive(output: &mut (impl AsyncRead + Unpin)) -> Result<Value> {
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        ensure!(header.len() < 8192, "LSP headers exceed limit");
        header.push(output.read_u8().await?);
    }
    let header = std::str::from_utf8(&header)?;
    let mut lengths = header
        .lines()
        .filter_map(|l| l.split_once(':'))
        .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| value.trim().parse::<usize>());
    let length = lengths.next().context("Missing LSP content length")??;
    ensure!(
        lengths.next().is_none() && length <= 1024 * 1024,
        "Duplicate or oversized LSP content length"
    );
    let mut body = vec![0; length];
    output.read_exact(&mut body).await?;
    Ok(serde_json::from_slice(&body)?)
}

async fn response(
    input: &mut (impl AsyncWrite + Unpin),
    output: &mut (impl AsyncRead + Unpin),
    id: u64,
    diagnostics: Option<&str>,
) -> Result<Value> {
    for _ in 0..128 {
        let message = receive(output).await?;
        if diagnostics.is_some_and(|uri| {
            message["method"] == "textDocument/publishDiagnostics"
                && message["params"]["uri"] == uri
        }) {
            return Ok(message["params"].clone());
        }
        if message.get("method").is_none() && message["id"] == id {
            return Ok(message);
        }
        if message.get("method").is_some() && message.get("id").is_some() {
            let result = if message["method"] == "workspace/configuration" {
                json!({"jsonrpc":"2.0","id":message["id"],"result":message["params"]["items"].as_array().map(|a|vec![Value::Null;a.len().min(128)])})
            } else {
                json!({"jsonrpc":"2.0","id":message["id"],"error":{"code":-32601,"message":"Client does not execute server requests"}})
            };
            send(input, result).await?;
        }
    }
    bail!("LSP notification budget exceeded")
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[cfg(unix)]
    #[tokio::test]
    async fn pool_reuses_warm_server_syncs_did_change_and_restarts_on_crash() {
        let dir = tempfile::tempdir().unwrap();
        let script_dir = tempfile::tempdir().unwrap();
        let spawn_log = script_dir.path().join("spawns.log");
        let events_log = script_dir.path().join("events.log");
        let crash_flag = script_dir.path().join("crash_next");
        let script = script_dir.path().join("mock_lsp.py");

        std::fs::write(dir.path().join("lib.rs"), "fn alpha() {}\n").unwrap();
        std::fs::write(
            &script,
            format!(
                r#"import json, os, sys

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
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": None}})
    elif method == "exit":
        break
"#
            ),
        )
        .unwrap();

        let workspace = Workspace::new(dir.path()).unwrap();
        let pool = LspPool::new(Duration::from_secs(60), 4);
        let settings = builder_core::config::PipelineSettings::default();
        let req = builder_core::research::Request::Semantic {
            server: "python3".into(),
            args: vec![script.to_string_lossy().into_owned()],
            path: "lib.rs".into(),
            line: 0,
            character: 3,
            feature: SymbolFeature::Definition,
        };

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
        let spawns = std::fs::read_to_string(&spawn_log).unwrap();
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
        let events = std::fs::read_to_string(&events_log).unwrap();
        assert!(events.contains("textDocument/didOpen"), "{events}");
        assert!(events.contains("textDocument/didChange"), "{events}");
        assert_eq!(
            std::fs::read_to_string(&spawn_log).unwrap().lines().count(),
            1
        );

        // Call 4 (simulated server crash): automatically restarts and succeeds!
        std::fs::write(&crash_flag, "1").unwrap();
        let r4 = pool
            .query_with_settings(&workspace, &req, &settings)
            .await
            .unwrap();
        assert_eq!(r4["fresh"], true);
        assert_eq!(
            std::fs::read_to_string(&spawn_log).unwrap().lines().count(),
            2
        );

        // Graceful shutdown drains pool and sends shutdown + exit.
        pool.shutdown_all().await;
        assert_eq!(pool.active_count().await, 0);
        let events_after = std::fs::read_to_string(&events_log).unwrap();
        assert!(events_after.contains("shutdown"), "{events_after}");
    }
}
