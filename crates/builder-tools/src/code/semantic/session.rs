//! Single warm stdio LSP server session: spawn, document sync, query, shutdown.

use super::{
    LspOperation,
    protocol::{BoundedDiagnostics, MAX_CACHED_DIAGNOSTICS, read_leftovers, response, send},
};
use crate::security::sandbox::{self, SandboxPolicy};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::process::{Child, ChildStdin, ChildStdout};

pub(super) const SHUTDOWN_GRACE: Duration = Duration::from_millis(350);
const MAX_TRACKED_DOCUMENTS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct LspKey {
    pub(super) workspace_root: PathBuf,
    pub(super) server: String,
    pub(super) args: Vec<String>,
    pub(super) sandbox: SandboxPolicy,
}

#[derive(Debug, Clone)]
pub(super) struct DocumentState {
    version: i64,
    hash: String,
    last_used: u64,
}

#[derive(Clone, Copy)]
pub(super) struct QueryParams<'a> {
    pub(super) uri: Option<&'a str>,
    pub(super) language: Option<&'a str>,
    pub(super) source: Option<&'a str>,
    pub(super) line: usize,
    pub(super) character: usize,
    pub(super) query: Option<&'a str>,
    pub(super) operation: LspOperation,
    pub(super) diagnostic_wait_secs: u64,
}

pub(super) struct LspSession {
    child: Child,
    #[cfg(unix)]
    group: crate::workspace::ProcessGroup,
    pub(super) stdin: ChildStdin,
    pub(super) stdout: ChildStdout,
    /// Persistent unread-byte buffer for cancel-safe JSON-RPC framing so a
    /// timed-out diagnostic read never corrupts stdout or forces a session kill.
    pub(super) read_buf: Vec<u8>,
    pub(super) next_id: u64,
    pub(super) documents: HashMap<String, DocumentState>,
    doc_access_seq: u64,
    pub(super) max_documents: usize,
    /// Latest `textDocument/publishDiagnostics` payload cached per URI with its
    /// optional document version.
    pub(super) published_diagnostics: BoundedDiagnostics,
    pub(super) languages: HashSet<String>,
    pub(super) last_used: Instant,
}

impl LspSession {
    /// Start `server` and initialize it. Its process and pipes belong to
    /// `runtime` when there is one (the pool's), else to the runtime of the caller.
    pub(super) async fn spawn(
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
                        "workspace": {
                            "symbol": {}
                        },
                        "textDocument": {
                            "definition": {"linkSupport": false},
                            "references": {},
                            "implementation": {"linkSupport": false},
                            "hover": {"contentFormat": ["markdown", "plaintext"]},
                            "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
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
            languages: HashSet::new(),
            last_used: Instant::now(),
        })
    }

    pub(super) fn is_alive(&mut self) -> bool {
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

    pub(super) async fn sync_document(
        &mut self,
        uri: &str,
        language: &str,
        source: &str,
    ) -> Result<i64> {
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

    pub(super) async fn run_operation(&mut self, params: QueryParams<'_>) -> Result<Value> {
        let doc_version = match (params.uri, params.language, params.source) {
            (Some(uri), Some(language), Some(source)) => {
                Some(self.sync_document(uri, language, source).await?)
            }
            _ => None,
        };
        let id = self.next_id;
        self.next_id += 1;

        let result = match params.operation {
            LspOperation::Diagnostics => {
                let uri = params.uri.context("`diagnostics` requires a file path")?;
                let expected_version = doc_version;
                if let Some((Some(cached_ver), cached_payload)) =
                    self.published_diagnostics.get(uri)
                    && Some(cached_ver) == expected_version
                {
                    json!({"received": true, "payload": cached_payload.clone()})
                } else {
                    match tokio::time::timeout(
                        Duration::from_secs(params.diagnostic_wait_secs),
                        response(
                            &mut self.stdin,
                            &mut self.stdout,
                            &mut self.read_buf,
                            &mut self.published_diagnostics,
                            id,
                            Some((uri, expected_version)),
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
            }
            LspOperation::Definition
            | LspOperation::References
            | LspOperation::Hover
            | LspOperation::Implementation => {
                let uri = params.uri.with_context(|| {
                    format!("`{}` requires a file path", params.operation.as_str())
                })?;
                let (method, req_params) = match params.operation {
                    LspOperation::Definition => (
                        "textDocument/definition",
                        json!({
                            "textDocument": {"uri": uri},
                            "position": {"line": params.line, "character": params.character},
                            "context": {"includeDeclaration": true}
                        }),
                    ),
                    LspOperation::References => (
                        "textDocument/references",
                        json!({
                            "textDocument": {"uri": uri},
                            "position": {"line": params.line, "character": params.character},
                            "context": {"includeDeclaration": true}
                        }),
                    ),
                    LspOperation::Hover => (
                        "textDocument/hover",
                        json!({
                            "textDocument": {"uri": uri},
                            "position": {"line": params.line, "character": params.character}
                        }),
                    ),
                    LspOperation::Implementation => (
                        "textDocument/implementation",
                        json!({
                            "textDocument": {"uri": uri},
                            "position": {"line": params.line, "character": params.character}
                        }),
                    ),
                    _ => unreachable!(),
                };
                send(
                    &mut self.stdin,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": method,
                        "params": req_params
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
            LspOperation::DocumentSymbol => {
                let uri = params
                    .uri
                    .context("`document_symbol` requires a file path")?;
                send(
                    &mut self.stdin,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": "textDocument/documentSymbol",
                        "params": {
                            "textDocument": {"uri": uri}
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
            LspOperation::WorkspaceSymbol => {
                let query = params.query.unwrap_or_default();
                send(
                    &mut self.stdin,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": "workspace/symbol",
                        "params": {
                            "query": query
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

    pub(super) async fn graceful_shutdown(mut self) {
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
