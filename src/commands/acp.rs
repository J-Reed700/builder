//! `builder acp`: Agent Client Protocol (ACP) JSON-RPC 2.0 stdio server for
//! IDE integrations (such as Zed).
//!
//! Speaks newline-delimited JSON-RPC 2.0 over stdin/stdout (diagnostics go to
//! stderr only). Backed directly by Builder's [`builder_app::session::Session`]
//! service, [`Agent`], and durable [`Store`].
//!
//! Supported methods:
//! - `initialize`
//! - `session/new`
//! - `session/load`
//! - `session/prompt` (streams `session/update` notifications for text chunks,
//!   thought chunks, tool calls, and todo plans)
//! - `session/cancel` (cancels an in-flight `session/prompt` turn)

use crate::cli::Cli;
use anyhow::{Result, anyhow, bail};
use builder_app::{
    agent::{Agent, AgentEvent, Approval, ApprovalMode, RunOptions, permissions::PolicyDecision},
    session,
};
use builder_config::{Config, Gate, Profile, ProfileOverrides, TypedFlags};
use builder_core::domain::{
    protocol::Role,
    session::{
        JournalRepository, SessionLocks, SessionRepository, SessionStateRepository, TurnRepository,
    },
    todo::Status as TodoStatus,
};
use builder_provider::{Endpoint, Event, Provider};
use builder_store::{SessionGuard, Store};
use builder_tools::{Workspace, WorkspacePolicy};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

const ACP_PROTOCOL_VERSION: u64 = 1;
const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_INTERNAL: i64 = -32603;

/// Configuration handed into [`serve`] for opening workspaces and sessions.
pub(crate) struct AcpConfig {
    pub(crate) home: PathBuf,
    pub(crate) config_home: PathBuf,
    pub(crate) config: Config,
    pub(crate) default_workspace: PathBuf,
    pub(crate) profile_name: Option<String>,
    pub(crate) overrides: ProfileOverrides,
    pub(crate) approval: ApprovalMode,
    pub(crate) max_rounds: Option<usize>,
}

/// Factory that constructs a [`Provider`] for a session's resolved [`Profile`].
pub(crate) trait ProviderFactory {
    type Provider: Provider;
    fn build(&self, profile: &Profile) -> Result<Self::Provider>;

    fn sync_after_run<'a>(
        &'a self,
        _state: &'a mut session::Session,
        _agent: &'a mut Agent<Self::Provider>,
        _store: &'a mut Store,
        _switches_before: usize,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>> {
        Box::pin(async {})
    }
}

struct EndpointFactory;

impl ProviderFactory for EndpointFactory {
    type Provider = Endpoint;

    fn build(&self, profile: &Profile) -> Result<Endpoint> {
        Endpoint::new(profile.clone())
    }

    fn sync_after_run<'a>(
        &'a self,
        state: &'a mut session::Session,
        agent: &'a mut Agent<Endpoint>,
        store: &'a mut Store,
        switches_before: usize,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>> {
        Box::pin(async move {
            state.sync_after_run(agent, store, switches_before).await;
        })
    }
}

/// Run `builder acp` over process stdin/stdout.
pub(crate) async fn run(
    cli: &Cli,
    home: PathBuf,
    config_home: PathBuf,
    config: Config,
) -> Result<()> {
    let mut overrides = cli.profile_overrides()?;
    if let Some(model) = &cli.model {
        overrides.set_model(model)?;
    }
    let acp_config = AcpConfig {
        home,
        config_home,
        config,
        default_workspace: cli.workspace.clone(),
        profile_name: cli.profile.clone(),
        overrides,
        approval: cli.approval_mode(),
        max_rounds: cli.max_rounds.map(usize::from),
    };
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    serve(stdin, stdout, acp_config, EndpointFactory).await
}

struct ActiveSession<P> {
    agent: Agent<P>,
    state: session::Session,
    store: Store,
    _lock: SessionGuard,
}

/// Run the ACP JSON-RPC 2.0 loop over arbitrary async reader/writer streams.
pub(crate) async fn serve<R, W, F>(
    mut reader: R,
    mut writer: W,
    cfg: AcpConfig,
    factory: F,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
    F: ProviderFactory,
{
    let mut sessions: HashMap<String, ActiveSession<F::Provider>> = HashMap::new();
    let mut pending_lines: VecDeque<String> = VecDeque::new();
    let mut eof = false;

    loop {
        let line = if let Some(queued) = pending_lines.pop_front() {
            queued
        } else if eof {
            break;
        } else {
            let mut buf = String::new();
            match reader.read_line(&mut buf).await? {
                0 => break,
                _ => buf,
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                write_error(
                    &mut writer,
                    Value::Null,
                    ERR_PARSE,
                    &format!("Parse error: {err}"),
                )
                .await?;
                continue;
            }
        };
        let Some(obj) = msg.as_object() else {
            write_error(
                &mut writer,
                Value::Null,
                ERR_INVALID_REQUEST,
                "JSON-RPC message must be an object",
            )
            .await?;
            continue;
        };
        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            if let Some(req_id) = id {
                write_error(&mut writer, req_id, ERR_INVALID_REQUEST, "Missing method").await?;
            }
            continue;
        };
        let params = obj.get("params").cloned().unwrap_or(Value::Null);

        match method {
            "initialize" => {
                if let Some(req_id) = id {
                    write_result(&mut writer, req_id, initialize_result()).await?;
                }
            }
            "session/new" => {
                let res = handle_session_new(&cfg, &factory, &params, &mut sessions).await;
                if let Some(req_id) = id {
                    match res {
                        Ok(result) => write_result(&mut writer, req_id, result).await?,
                        Err(err) => {
                            write_error(&mut writer, req_id, ERR_INTERNAL, &format!("{err:#}"))
                                .await?;
                        }
                    }
                }
            }
            "session/load" => {
                let res =
                    handle_session_load(&cfg, &factory, &params, &mut sessions, &mut writer).await;
                if let Some(req_id) = id {
                    match res {
                        Ok(result) => write_result(&mut writer, req_id, result).await?,
                        Err(err) => {
                            let code = if err.downcast_ref::<InvalidParams>().is_some() {
                                ERR_INVALID_PARAMS
                            } else {
                                ERR_INTERNAL
                            };
                            write_error(&mut writer, req_id, code, &format!("{err:#}")).await?;
                        }
                    }
                }
            }
            "session/prompt" => {
                let Some(req_id) = id else {
                    continue;
                };
                match handle_session_prompt(
                    &factory,
                    &params,
                    &mut sessions,
                    &mut reader,
                    &mut writer,
                    &mut pending_lines,
                    &mut eof,
                )
                .await
                {
                    Ok(result) => write_result(&mut writer, req_id, result).await?,
                    Err(err) => {
                        let code = if err.downcast_ref::<InvalidParams>().is_some() {
                            ERR_INVALID_PARAMS
                        } else {
                            ERR_INTERNAL
                        };
                        write_error(&mut writer, req_id, code, &format!("{err:#}")).await?;
                    }
                }
            }
            "session/cancel" => {
                // No prompt currently active in this branch; acknowledge if it had an id.
                if let Some(req_id) = id {
                    write_result(&mut writer, req_id, json!({})).await?;
                }
            }
            other => {
                if let Some(req_id) = id {
                    write_error(
                        &mut writer,
                        req_id,
                        ERR_METHOD_NOT_FOUND,
                        &format!("Method not found: {other}"),
                    )
                    .await?;
                }
            }
        }
    }

    for (_, mut active) in sessions {
        let _ = active.agent.run_session_end_hooks().await;
        let _ = active.state.save_state(&mut active.store, &active.agent);
        if let Some(ext) = &active.agent.extensions {
            ext.shutdown().await;
        }
    }
    Ok(())
}

#[derive(Debug)]
struct InvalidParams(String);

impl std::fmt::Display for InvalidParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidParams {}

fn initialize_result() -> Value {
    json!({
        "protocolVersion": ACP_PROTOCOL_VERSION,
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": {
                "embeddedContext": true,
                "image": false
            }
        },
        "agentInfo": {
            "name": "builder",
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

async fn handle_session_new<F: ProviderFactory>(
    cfg: &AcpConfig,
    factory: &F,
    params: &Value,
    sessions: &mut HashMap<String, ActiveSession<F::Provider>>,
) -> Result<Value> {
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| cfg.default_workspace.clone());
    let (session_id, active) = open_active_session(cfg, factory, &cwd, None).await?;
    let _ = active.agent.run_session_start_hooks().await;
    sessions.insert(session_id.clone(), active);
    Ok(json!({ "sessionId": session_id }))
}

async fn handle_session_load<W: AsyncWrite + Unpin, F: ProviderFactory>(
    cfg: &AcpConfig,
    factory: &F,
    params: &Value,
    sessions: &mut HashMap<String, ActiveSession<F::Provider>>,
    writer: &mut W,
) -> Result<Value> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!(InvalidParams("Missing required param 'sessionId'".into())))?;
    let cwd_override = params.get("cwd").and_then(Value::as_str).map(PathBuf::from);

    let resolved_id = if sessions.contains_key(session_id) {
        session_id.to_owned()
    } else {
        let store = Store::open(&cfg.home)?;
        let saved = store.resolve(session_id)?;
        let full_id = saved.id.clone();
        if !sessions.contains_key(&full_id) {
            let workspace_dir = cwd_override.unwrap_or_else(|| saved.workspace.clone());
            let (loaded_id, active) =
                open_active_session(cfg, factory, &workspace_dir, Some(saved.id)).await?;
            let _ = active.agent.run_session_start_hooks().await;
            sessions.insert(loaded_id, active);
        }
        full_id
    };

    // Replay durable conversation history as ACP `session/update` chunks.
    if let Some(active) = sessions.get(&resolved_id) {
        let history = active.store.history_messages(&resolved_id)?;
        for msg in history {
            let text = msg.content.as_deref().unwrap_or("");
            if text.is_empty() {
                continue;
            }
            let kind = match msg.role {
                Role::User => "user_message_chunk",
                Role::Assistant => "agent_message_chunk",
                Role::System | Role::Tool => continue,
            };
            write_notification(
                writer,
                "session/update",
                json!({
                    "sessionId": resolved_id,
                    "update": {
                        "sessionUpdate": kind,
                        "content": { "type": "text", "text": text }
                    }
                }),
            )
            .await?;
        }
    }

    Ok(json!({ "sessionId": resolved_id }))
}

async fn open_active_session<F: ProviderFactory>(
    cfg: &AcpConfig,
    factory: &F,
    workspace_dir: &Path,
    existing_id: Option<String>,
) -> Result<(String, ActiveSession<F::Provider>)> {
    let mut store = Store::open(&cfg.home)?;
    let gate = Gate::read(workspace_dir, &cfg.config.trusted_workspaces)?;
    let (stack, _) = builder_app::bootstrap::startup::open_stack(
        &cfg.config,
        &gate,
        cfg.profile_name.as_deref(),
    )?;
    let typed = TypedFlags::for_stack(cfg.overrides.clone(), &stack);
    let overrides = match existing_id.as_deref() {
        Some(id) => {
            let (restored, _) =
                builder_app::bootstrap::startup::resumed_overrides(&mut store, id, &stack)?;
            restored
        }
        None => ProfileOverrides::default(),
    };
    let resolved = stack.resolve(overrides.clone(), &cfg.overrides)?;
    let workspace = Workspace::open(
        workspace_dir,
        &gate,
        &cfg.config_home,
        WorkspacePolicy::of(stack.config()),
    )?;

    let session_id = match existing_id {
        Some(id) => id,
        None => {
            let system = builder_app::bootstrap::startup::system_prompt(
                &stack,
                workspace.root(),
                &cfg.config_home,
                None,
            );
            store.create("ACP session", stack.name(), workspace.root(), &system)?
        }
    };
    let lock = store.lock(&session_id)?;
    let approval =
        builder_app::session::starting_approval(Some(cfg.approval), store.approval(&session_id)?);
    store.save_approval(&session_id, &approval.approval)?;
    builder_app::session::save_record(
        &mut store,
        &session_id,
        stack.name(),
        stack.base(),
        &overrides,
    )?;

    let provider = factory.build(&resolved.profile)?;
    let mut agent = Agent::new(
        provider,
        resolved.profile.clone(),
        workspace,
        session_id.clone(),
        approval.approval.mode,
        cfg.max_rounds,
    );
    let workspace_trusted = gate.is_trusted();
    if let Ok(extensions) = builder_app::agent::mcp_bridge::ExtensionRuntime::load_with_trust(
        Some(&cfg.config_home),
        agent.workspace.root(),
        agent.workspace.honored_mcp(),
        workspace_trusted,
    ) {
        agent = agent.with_extensions(extensions);
    }

    let mut state = session::Session::new(
        cfg.home.clone(),
        cfg.config_home.clone(),
        cfg.config.clone(),
        stack,
        typed,
        resolved.overrides,
        &agent.profile,
    )
    .locked_read_only(approval.approval.locked);
    state.resume_state(&store, &agent)?;

    Ok((
        session_id,
        ActiveSession {
            agent,
            state,
            store,
            _lock: lock,
        },
    ))
}

async fn handle_session_prompt<R, W, F>(
    factory: &F,
    params: &Value,
    sessions: &mut HashMap<String, ActiveSession<F::Provider>>,
    reader: &mut R,
    writer: &mut W,
    pending_lines: &mut VecDeque<String>,
    eof: &mut bool,
) -> Result<Value>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
    F: ProviderFactory,
{
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!(InvalidParams("Missing required param 'sessionId'".into())))?
        .to_owned();
    let prompt_text = extract_prompt_text(params)?;
    let Some(active) = sessions.get_mut(&session_id) else {
        bail!(InvalidParams(format!("Unknown ACP session '{session_id}'")));
    };

    let hook_ctx = active.agent.run_user_prompt_hooks(&prompt_text).await?;
    let submitted =
        active
            .agent
            .submit_with_context(&mut active.store, &prompt_text, hook_ctx.as_deref());
    active.state.person_sent(&submitted);
    submitted?;

    let (notif_tx, mut notif_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let approval_mode = active.agent.approval;
    let switches_before = active.state.router.profile_switches();

    let mut cancelled = false;
    let mut tool_seq: u64 = 0;
    let mut active_tools: VecDeque<(String, String)> = VecDeque::new();
    let permissions = std::cell::RefCell::new(&mut active.state.permissions);

    let run_result = {
        let sid_for_emit = session_id.clone();
        let tx_for_emit = notif_tx.clone();
        let mut emit = |event: AgentEvent| {
            permissions.borrow_mut().end_grants_on(&event);
            if let Some(update) =
                agent_event_to_acp_update(&event, &mut tool_seq, &mut active_tools)
            {
                let _ = tx_for_emit.send(json!({
                    "sessionId": sid_for_emit,
                    "update": update,
                }));
            }
        };
        let mut approve = |approval: &Approval<'_>| {
            approval.ask_reason.is_none()
                && permissions
                    .borrow()
                    .evaluate(approval_mode, approval.action)
                    == PolicyDecision::Allow
        };
        let task = active.agent.run_with_options(
            &mut active.store,
            &mut emit,
            &mut approve,
            RunOptions {
                router: Some(&mut active.state.router),
                subagents: None,
            },
        );
        tokio::pin!(task);

        let mut line_buf = String::new();
        loop {
            tokio::select! {
                biased;
                Some(notif) = notif_rx.recv() => {
                    write_notification(writer, "session/update", notif).await?;
                }
                res = &mut task => {
                    // Drain any remaining queued notifications before returning.
                    while let Ok(notif) = notif_rx.try_recv() {
                        write_notification(writer, "session/update", notif).await?;
                    }
                    break res;
                }
                read_res = reader.read_line(&mut line_buf), if !*eof => {
                    let n = read_res?;
                    if n == 0 {
                        *eof = true;
                        continue;
                    }
                    let incoming = std::mem::take(&mut line_buf);
                    if is_cancel_for_session(&incoming, &session_id) {
                        cancelled = true;
                        break Ok(());
                    }
                    pending_lines.push_back(incoming);
                }
            }
        }
    };

    if cancelled {
        let _ = active.store.interrupt_turn(&session_id, None);
    }
    factory
        .sync_after_run(
            &mut active.state,
            &mut active.agent,
            &mut active.store,
            switches_before,
        )
        .await;
    active.state.save_state(&mut active.store, &active.agent)?;

    if cancelled {
        return Ok(json!({ "stopReason": "cancelled" }));
    }
    match run_result {
        Ok(()) => Ok(json!({ "stopReason": "end_turn" })),
        Err(err) => {
            let msg = format!("{err:#}");
            if msg.contains("model rounds") {
                Ok(json!({ "stopReason": "max_turn_requests" }))
            } else {
                Err(err)
            }
        }
    }
}

fn is_cancel_for_session(raw_line: &str, session_id: &str) -> bool {
    let Ok(val) = serde_json::from_str::<Value>(raw_line.trim()) else {
        return false;
    };
    val.get("method").and_then(Value::as_str) == Some("session/cancel")
        && val
            .get("params")
            .and_then(|p| p.get("sessionId"))
            .and_then(Value::as_str)
            == Some(session_id)
}

fn extract_prompt_text(params: &Value) -> Result<String> {
    let Some(prompt) = params.get("prompt") else {
        bail!(InvalidParams("Missing required param 'prompt'".into()));
    };
    if let Some(s) = prompt.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            bail!(InvalidParams("Prompt text cannot be empty".into()));
        }
        return Ok(trimmed.to_owned());
    }
    let Some(blocks) = prompt.as_array() else {
        bail!(InvalidParams(
            "Param 'prompt' must be a string or array of content blocks".into()
        ));
    };
    let mut parts = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    parts.push(text.to_owned());
                }
            }
            Some("resource") => {
                if let Some(res) = block.get("resource") {
                    let uri = res.get("uri").and_then(Value::as_str).unwrap_or("resource");
                    if let Some(text) = res.get("text").and_then(Value::as_str) {
                        parts.push(format!("[Resource: {uri}]\n{text}"));
                    }
                }
            }
            _ => {}
        }
    }
    let combined = parts.join("\n\n");
    if combined.trim().is_empty() {
        bail!(InvalidParams("Prompt contains no text content".into()));
    }
    Ok(combined)
}

fn tool_kind(name: &str) -> &'static str {
    match name {
        "read_file" | "list_files" | "read_skill" | "memory_get" => "read",
        "search" | "code_search" | "memory_search" => "search",
        "write_file" | "edit_file" | "multi_edit" | "apply_patch" => "edit",
        "shell" | "shell_bg" | "shell_logs" | "shell_stop" => "execute",
        "subagent" | "research" => "think",
        _ => "other",
    }
}

fn agent_event_to_acp_update(
    event: &AgentEvent,
    tool_seq: &mut u64,
    active_tools: &mut VecDeque<(String, String)>,
) -> Option<Value> {
    match event {
        AgentEvent::Model(Event::Delta(text)) => Some(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": text }
        })),
        AgentEvent::Model(Event::Reasoning(text)) => Some(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": text }
        })),
        AgentEvent::ToolStarted { name, detail } => {
            *tool_seq += 1;
            let call_id = format!("call_{tool_seq}");
            let title = if detail.is_empty() {
                name.clone()
            } else {
                format!("{name}: {detail}")
            };
            active_tools.push_back((name.clone(), call_id.clone()));
            Some(json!({
                "sessionUpdate": "tool_call",
                "toolCallId": call_id,
                "title": title,
                "kind": tool_kind(name),
                "status": "in_progress"
            }))
        }
        AgentEvent::ToolFinished {
            name,
            detail,
            note,
            failed,
        } => {
            let call_id = active_tools
                .iter()
                .position(|(n, _)| n == name)
                .and_then(|idx| active_tools.remove(idx))
                .map(|(_, id)| id)
                .unwrap_or_else(|| {
                    *tool_seq += 1;
                    format!("call_{tool_seq}")
                });
            let title = if detail.is_empty() {
                name.clone()
            } else {
                format!("{name}: {detail}")
            };
            let mut update = json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": call_id,
                "title": title,
                "status": if *failed { "failed" } else { "completed" }
            });
            if let Some(note) = note {
                update["content"] = json!([{
                    "type": "content",
                    "content": { "type": "text", "text": note }
                }]);
            }
            Some(update)
        }
        AgentEvent::TodosUpdated(list) => {
            let entries: Vec<Value> = list
                .items
                .iter()
                .map(|item| {
                    let status = match item.status {
                        TodoStatus::Pending => "pending",
                        TodoStatus::InProgress => "in_progress",
                        TodoStatus::Completed => "completed",
                    };
                    json!({
                        "content": item.content,
                        "status": status,
                        "priority": "medium"
                    })
                })
                .collect();
            Some(json!({
                "sessionUpdate": "plan",
                "entries": entries
            }))
        }
        _ => None,
    }
}

async fn write_json_line<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) -> Result<()> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn write_result<W: AsyncWrite + Unpin>(
    writer: &mut W,
    id: Value,
    result: Value,
) -> Result<()> {
    write_json_line(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }),
    )
    .await
}

async fn write_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    id: Value,
    code: i64,
    message: &str,
) -> Result<()> {
    write_json_line(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
            }
        }),
    )
    .await
}

async fn write_notification<W: AsyncWrite + Unpin>(
    writer: &mut W,
    method: &str,
    params: Value,
) -> Result<()> {
    write_json_line(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::protocol::{Function, Message, ToolCall};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::io::duplex;

    #[derive(Clone)]
    enum ScriptedStep {
        ToolThenAnswer {
            tool_name: String,
            tool_args: String,
            answer: String,
        },
        SlowAnswer {
            delay_ms: u64,
            answer: String,
        },
    }

    struct ScriptedProvider {
        step: ScriptedStep,
        calls: Arc<AtomicUsize>,
    }

    impl Provider for ScriptedProvider {
        async fn complete(
            &self,
            _messages: &[Message],
            _tools: &[Value],
            emit: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            match &self.step {
                ScriptedStep::ToolThenAnswer {
                    tool_name,
                    tool_args,
                    answer,
                } => {
                    if n == 0 {
                        emit(Event::Reasoning("Planning steps".into()));
                        Ok(Message {
                            role: Role::Assistant,
                            content: None,
                            reasoning: Some("Planning steps".into()),
                            tool_calls: vec![ToolCall {
                                id: "tc-1".into(),
                                kind: "function".into(),
                                function: Function {
                                    name: tool_name.clone(),
                                    arguments: tool_args.clone(),
                                },
                            }],
                            tool_call_id: None,
                            provider_state: None,
                            images: vec![],
                        })
                    } else {
                        emit(Event::Delta(answer.clone()));
                        Ok(Message::text(Role::Assistant, answer.clone()))
                    }
                }
                ScriptedStep::SlowAnswer { delay_ms, answer } => {
                    emit(Event::Delta("working...".into()));
                    tokio::time::sleep(std::time::Duration::from_millis(*delay_ms)).await;
                    Ok(Message::text(Role::Assistant, answer.clone()))
                }
            }
        }
    }

    struct ScriptedFactory {
        step: ScriptedStep,
    }

    impl ProviderFactory for ScriptedFactory {
        type Provider = ScriptedProvider;

        fn build(&self, _profile: &Profile) -> Result<Self::Provider> {
            Ok(ScriptedProvider {
                step: self.step.clone(),
                calls: Arc::new(AtomicUsize::new(0)),
            })
        }
    }

    fn test_acp_config(home: &Path, ws: &Path) -> AcpConfig {
        let mut config = Config {
            default_profile: "local".into(),
            ..Config::default()
        };
        config.profiles.insert(
            "local".into(),
            Profile {
                model: "test-model".into(),
                ..Profile::default()
            },
        );
        AcpConfig {
            home: home.to_path_buf(),
            config_home: home.to_path_buf(),
            config,
            default_workspace: ws.to_path_buf(),
            profile_name: Some("local".into()),
            overrides: ProfileOverrides::default(),
            approval: ApprovalMode::Trust,
            max_rounds: Some(4),
        }
    }

    async fn read_json_msg<R: AsyncBufRead + Unpin>(reader: &mut R) -> Value {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.unwrap();
        assert!(n > 0, "unexpected EOF from ACP server");
        serde_json::from_str(line.trim()).unwrap()
    }

    #[tokio::test]
    async fn acp_initialize_new_prompt_streaming_and_load_replay() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("hello.txt"), "world").unwrap();

        let (client_write, server_read) = duplex(64 * 1024);
        let (server_write, client_read) = duplex(64 * 1024);
        let mut client_write = client_write;
        let mut client_read = BufReader::new(client_read);

        let cfg = test_acp_config(home.path(), ws.path());
        let factory = ScriptedFactory {
            step: ScriptedStep::ToolThenAnswer {
                tool_name: "todo_write".into(),
                tool_args: r#"{"todos":[{"content":"Inspect hello.txt","status":"in_progress"},{"content":"Report","status":"pending"}]}"#.into(),
                answer: "All done!".into(),
            },
        };

        let ws_cwd = ws.path().to_string_lossy().into_owned();
        let server_fut = serve(BufReader::new(server_read), server_write, cfg, factory);
        let client_fut = async move {
            // 1. initialize
            write_json_line(
                &mut client_write,
                &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
            )
            .await
            .unwrap();
            let init_resp = read_json_msg(&mut client_read).await;
            assert_eq!(init_resp["id"], 1);
            assert_eq!(init_resp["result"]["protocolVersion"], 1);
            assert_eq!(init_resp["result"]["agentInfo"]["name"], "builder");
            assert_eq!(
                init_resp["result"]["agentCapabilities"]["loadSession"],
                true
            );

            // 2. session/new
            write_json_line(
                &mut client_write,
                &json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd": ws_cwd}}),
            )
            .await
            .unwrap();
            let new_resp = read_json_msg(&mut client_read).await;
            assert_eq!(new_resp["id"], 2);
            let session_id = new_resp["result"]["sessionId"].as_str().unwrap().to_owned();
            assert!(!session_id.is_empty());

            // 3. session/prompt
            write_json_line(
                &mut client_write,
                &json!({
                    "jsonrpc":"2.0",
                    "id":3,
                    "method":"session/prompt",
                    "params":{
                        "sessionId": session_id,
                        "prompt":[{"type":"text","text":"Create a plan and reply"}]
                    }
                }),
            )
            .await
            .unwrap();

            let mut updates = Vec::new();
            let prompt_resp = loop {
                let msg = read_json_msg(&mut client_read).await;
                if msg.get("id") == Some(&json!(3)) {
                    break msg;
                }
                assert_eq!(msg["method"], "session/update");
                updates.push(
                    msg["params"]["update"]["sessionUpdate"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                );
            };
            assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
            assert!(
                updates.contains(&"agent_thought_chunk".to_owned()),
                "{updates:?}"
            );
            assert!(updates.contains(&"tool_call".to_owned()), "{updates:?}");
            assert!(
                updates.contains(&"tool_call_update".to_owned()),
                "{updates:?}"
            );
            assert!(updates.contains(&"plan".to_owned()), "{updates:?}");
            assert!(
                updates.contains(&"agent_message_chunk".to_owned()),
                "{updates:?}"
            );

            // 4. Unknown method returns -32601
            write_json_line(
                &mut client_write,
                &json!({"jsonrpc":"2.0","id":4,"method":"unknown/method","params":{}}),
            )
            .await
            .unwrap();
            let err_resp = read_json_msg(&mut client_read).await;
            assert_eq!(err_resp["id"], 4);
            assert_eq!(err_resp["error"]["code"], ERR_METHOD_NOT_FOUND);

            drop(client_write);
            session_id
        };
        let (server_res, session_id) = tokio::join!(server_fut, client_fut);
        server_res.unwrap();

        // Verify session/load on a fresh server replays durable history!
        let (mut c2_write, s2_read) = duplex(64 * 1024);
        let (s2_write, c2_read) = duplex(64 * 1024);
        let mut c2_read = BufReader::new(c2_read);
        let cfg2 = test_acp_config(home.path(), ws.path());
        let factory2 = ScriptedFactory {
            step: ScriptedStep::SlowAnswer {
                delay_ms: 10,
                answer: "ok".into(),
            },
        };
        let server2_fut = serve(BufReader::new(s2_read), s2_write, cfg2, factory2);
        let client2_fut = async move {
            write_json_line(
                &mut c2_write,
                &json!({"jsonrpc":"2.0","id":10,"method":"session/load","params":{"sessionId": session_id}}),
            )
            .await
            .unwrap();
            let mut replayed = Vec::new();
            let load_resp = loop {
                let msg = read_json_msg(&mut c2_read).await;
                if msg.get("id") == Some(&json!(10)) {
                    break msg;
                }
                replayed.push(
                    msg["params"]["update"]["sessionUpdate"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                );
            };
            assert_eq!(load_resp["result"]["sessionId"], session_id);
            assert!(
                replayed.contains(&"user_message_chunk".to_owned()),
                "{replayed:?}"
            );
            assert!(
                replayed.contains(&"agent_message_chunk".to_owned()),
                "{replayed:?}"
            );
            drop(c2_write);
        };
        let (server2_res, ()) = tokio::join!(server2_fut, client2_fut);
        server2_res.unwrap();
    }

    #[tokio::test]
    async fn acp_session_cancel_stops_inflight_prompt() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();

        let (mut client_write, server_read) = duplex(64 * 1024);
        let (server_write, client_read) = duplex(64 * 1024);
        let mut client_read = BufReader::new(client_read);

        let cfg = test_acp_config(home.path(), ws.path());
        let factory = ScriptedFactory {
            step: ScriptedStep::SlowAnswer {
                delay_ms: 10_000,
                answer: "never".into(),
            },
        };
        let server_fut = serve(BufReader::new(server_read), server_write, cfg, factory);
        let client_fut = async move {
            write_json_line(
                &mut client_write,
                &json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd": ws.path().to_string_lossy()}}),
            )
            .await
            .unwrap();
            let new_resp = read_json_msg(&mut client_read).await;
            let session_id = new_resp["result"]["sessionId"].as_str().unwrap().to_owned();

            write_json_line(
                &mut client_write,
                &json!({
                    "jsonrpc":"2.0",
                    "id":2,
                    "method":"session/prompt",
                    "params":{"sessionId": session_id, "prompt":[{"type":"text","text":"slow task"}]}
                }),
            )
            .await
            .unwrap();

            // Wait for the first streaming chunk so we know the prompt is active.
            let chunk = read_json_msg(&mut client_read).await;
            assert_eq!(chunk["method"], "session/update");

            // Send session/cancel notification mid-flight.
            write_json_line(
                &mut client_write,
                &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId": session_id}}),
            )
            .await
            .unwrap();

            let resp = read_json_msg(&mut client_read).await;
            assert_eq!(resp["id"], 2);
            assert_eq!(resp["result"]["stopReason"], "cancelled");

            drop(client_write);
        };
        let (server_res, ()) = tokio::join!(server_fut, client_fut);
        server_res.unwrap();
    }
}
