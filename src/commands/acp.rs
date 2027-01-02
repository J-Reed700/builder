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
//! - `session/cancel` (cancels an in-flight `session/prompt` turn, and any that
//!   is queued for the session)
//!
//! A call that needs approval is put to the client with
//! `session/request_permission`.

use crate::cli::Cli;
use anyhow::{Context, Result, anyhow, bail};
use builder::{
    presentation::authorize_approval,
    terminal::ui::{
        self,
        diff::{DiffOptions, render_action},
    },
};
use builder_app::{
    agent::{
        Agent, AgentEvent, Approval, ApprovalMode, RunOptions,
        mcp_bridge::ExtensionRuntime,
        permissions::{ApprovalChoice, ShellGrant, shell_grant},
    },
    session,
};
use builder_config::{Config, Gate, Profile, ProfileOverrides, Secret, Stack, TypedFlags};
use builder_core::domain::{
    execution::ExecutionRepository,
    protocol::Role,
    session::{
        JournalRepository, SessionLocks, SessionRepository, SessionStateRepository, TurnRepository,
    },
    todo::Status as TodoStatus,
};
use builder_provider::{Endpoint, Event, Provider};
use builder_store::{SessionGuard, Store};
use builder_tools::{
    Action, Workspace, WorkspacePolicy,
    extensions::{
        mcp::{McpConfig, McpManager, McpServerConfig, McpTransportKind},
        skills::SkillRegistry,
    },
};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{
        mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
        oneshot, watch,
    },
};

const ACP_PROTOCOL_VERSION: u64 = 1;
const TURN_WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;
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
    /// The approval mode typed on the command line, if one was.
    pub(crate) approval: Option<ApprovalMode>,
    pub(crate) max_rounds: Option<usize>,
}

pub(crate) struct EquipContext<'a> {
    pub(crate) config: &'a Config,
    pub(crate) config_home: &'a Path,
    pub(crate) gate: &'a Gate,
    pub(crate) stack: &'a Stack,
    pub(crate) resolved_profile: &'a Profile,
    pub(crate) overrides: ProfileOverrides,
    pub(crate) typed: TypedFlags,
}

pub(crate) type EquipFuture<'a, P> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Agent<P>>> + 'a>>;
pub(crate) type SyncFuture<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>>;

/// Factory that constructs and equips a [`Provider`] for a session's resolved [`Profile`].
pub(crate) trait ProviderFactory {
    type Provider: Provider + Send + 'static;
    fn build(&self, profile: &Profile) -> Result<Self::Provider>;

    fn equip<'a>(
        &'a self,
        agent: Agent<Self::Provider>,
        ctx: EquipContext<'a>,
    ) -> EquipFuture<'a, Self::Provider> {
        Box::pin(async move {
            let mut agent =
                agent.with_memory(builder_app::memory::MemoryRuntime::from_config(ctx.config)?);
            if let Ok(extensions) =
                builder_app::agent::mcp_bridge::ExtensionRuntime::load_with_trust(
                    Some(ctx.config_home),
                    agent.workspace.root(),
                    agent.workspace.honored_mcp(),
                    ctx.gate.is_trusted(),
                    agent.workspace.sandbox().clone(),
                )
            {
                agent = agent.with_extensions(extensions);
            }
            if let Some(fit) = agent.context_fit().await {
                eprintln!("{}", fit.notice());
            }
            Ok(agent)
        })
    }

    fn sync_after_run<'a>(
        &'a self,
        _state: &'a mut session::Session,
        _agent: &'a mut Agent<Self::Provider>,
        _store: &'a mut Store,
        _switches_before: usize,
    ) -> SyncFuture<'a> {
        Box::pin(async {})
    }
}

struct EndpointFactory;

impl ProviderFactory for EndpointFactory {
    type Provider = Endpoint;

    fn build(&self, profile: &Profile) -> Result<Endpoint> {
        Endpoint::new(profile.clone())
    }

    fn equip<'a>(
        &'a self,
        agent: Agent<Endpoint>,
        ctx: EquipContext<'a>,
    ) -> EquipFuture<'a, Endpoint> {
        Box::pin(async move {
            super::start::equip_endpoint_agent(
                agent,
                ctx.config,
                ctx.config_home,
                ctx.stack,
                ctx.resolved_profile,
                ctx.overrides,
                ctx.typed,
            )
            .await
        })
    }

    fn sync_after_run<'a>(
        &'a self,
        state: &'a mut session::Session,
        agent: &'a mut Agent<Endpoint>,
        store: &'a mut Store,
        switches_before: usize,
    ) -> SyncFuture<'a> {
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
        approval: cli.typed_approval(),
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
    /// Tool calls shown to the client so far. It tells them apart by id within
    /// a session, so the count goes on from one prompt to the next.
    tool_seq: u64,
    _lock: SessionGuard,
}

/// The connection to the client. Its two streams are read and written by tasks of
/// their own, so a message is never lost when a turn ends or is cancelled midway
/// through one, and the client can answer while a turn waits for it.
struct Client {
    incoming: UnboundedReceiver<String>,
    /// Lines that arrived while a turn ran, to be handled after it.
    queued: VecDeque<String>,
    outgoing: UnboundedSender<Value>,
    /// Requests sent to the client so far, which number them.
    requests: u64,
}

impl Client {
    async fn next(&mut self) -> Option<String> {
        match self.queued.pop_front() {
            Some(line) => Some(line),
            None => self.incoming.recv().await,
        }
    }

    fn send(&self, message: Value) -> Result<()> {
        self.outgoing
            .send(message)
            .ok()
            .context("The ACP client closed its end")
    }

    /// Handle a line that arrived during a turn of `session_id`. Whether it
    /// cancels that turn is returned; what is not about a turn waits.
    fn during_turn(&mut self, line: String, session_id: &str) -> Result<bool> {
        let Some((cancelled, request)) = cancel_request(&line) else {
            self.queued.push_back(line);
            return Ok(false);
        };
        // A prompt still queued for the cancelled session never starts.
        let mut dropped = Vec::new();
        self.queued.retain(|queued| match prompt_request(queued) {
            Some((session, id)) if session == cancelled => {
                dropped.push(id);
                false
            }
            _ => true,
        });
        for id in dropped {
            self.send(result(id, json!({ "stopReason": "cancelled" })))?;
        }
        if let Some(id) = request {
            self.send(result(id, json!({})))?;
        }
        Ok(cancelled == session_id)
    }

    /// Put `prompt` to the client. The id its answer will carry is returned.
    fn ask(&mut self, session_id: &str, prompt: &PermissionPrompt) -> Result<Value> {
        self.requests += 1;
        let id = json!(format!("builder-{}", self.requests));
        let option = |id: &str, name: &str, kind: &str| json!({ "optionId": id, "name": name, "kind": kind });
        let mut options = vec![option("yes", "Allow", "allow_once")];
        if let Some(grant) = &prompt.grant {
            let name = format!("Allow {} for this session", grant.label());
            options.push(option("prefix", &name, "allow_always"));
        } else if prompt.lasting {
            options.push(option("always", "Allow for this session", "allow_always"));
        }
        options.push(option("no", "Deny", "reject_once"));
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/request_permission",
            "params": {
                "sessionId": session_id,
                "toolCall": prompt.tool_call,
                "options": options,
            },
        }))?;
        Ok(id)
    }
}

impl Asked {
    /// What `line` answers, when it is the answer to this question.
    fn answer(&self, line: &str) -> Option<Answer> {
        let message: Value = serde_json::from_str(line).ok()?;
        if message.get("method").is_some() || message["id"] != self.request {
            return None;
        }
        let outcome = &message["result"]["outcome"];
        Some(match outcome["optionId"].as_str() {
            _ if outcome["outcome"] == "cancelled" => Answer::Cancelled,
            Some("yes") => Answer::Choice(ApprovalChoice::Yes),
            Some("prefix") if self.prompt.grant.is_some() => Answer::Choice(ApprovalChoice::Prefix),
            Some("always") if self.prompt.grant.is_none() && self.prompt.lasting => {
                Answer::Choice(ApprovalChoice::Always)
            }
            _ => Answer::Choice(ApprovalChoice::No),
        })
    }
}

/// Request sent from the turn worker thread to the async ACP event loop when
/// a tool requires explicit client permission.
struct PermissionPrompt {
    tool_call: Value,
    grant: Option<ShellGrant>,
    lasting: bool,
    reply_tx: std::sync::mpsc::SyncSender<Answer>,
}

/// What the client said to a permission request.
enum Answer {
    Choice(ApprovalChoice),
    /// The turn is to end.
    Cancelled,
}

/// Every line `reader` has, in order. Bytes that are not UTF-8 are replaced, so
/// one bad message does not end the connection.
async fn read_lines<R: AsyncBufRead + Unpin>(mut reader: R, lines: UnboundedSender<String>) {
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line).await {
            Ok(0) => return,
            Ok(_) => {}
            Err(error) => {
                eprintln!("Reading from the ACP client failed: {error}");
                return;
            }
        }
        if lines
            .send(String::from_utf8_lossy(&line).into_owned())
            .is_err()
        {
            return;
        }
    }
}

async fn write_lines<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut messages: UnboundedReceiver<Value>,
) -> Result<()> {
    while let Some(message) = messages.recv().await {
        write_json_line(&mut writer, &message).await?;
    }
    Ok(())
}

/// Run the ACP JSON-RPC 2.0 loop over arbitrary async reader/writer streams.
pub(crate) async fn serve<R, W, F>(reader: R, writer: W, cfg: AcpConfig, factory: F) -> Result<()>
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    F: ProviderFactory,
{
    let (lines, incoming) = unbounded_channel();
    let (outgoing, messages) = unbounded_channel();
    let reading = tokio::spawn(read_lines(reader, lines));
    let writing = tokio::spawn(write_lines(writer, messages));
    let mut client = Client {
        incoming,
        queued: VecDeque::new(),
        outgoing,
        requests: 0,
    };
    let served = serve_client(&mut client, &cfg, &factory).await;
    reading.abort();
    drop(client);
    let written = writing.await.context("Writing to the ACP client failed")?;
    served.and(written)
}

async fn serve_client<F: ProviderFactory>(
    client: &mut Client,
    cfg: &AcpConfig,
    factory: &F,
) -> Result<()> {
    let mut sessions: HashMap<String, ActiveSession<F::Provider>> = HashMap::new();
    let handled = handle_messages(client, cfg, factory, &mut sessions).await;
    for (_, mut active) in sessions {
        let _ = active.agent.run_session_end_hooks().await;
        let _ = active.state.save_state(&mut active.store, &active.agent);
        if let Some(ext) = &active.agent.extensions {
            ext.shutdown().await;
        }
    }
    handled
}

async fn handle_messages<F: ProviderFactory>(
    client: &mut Client,
    cfg: &AcpConfig,
    factory: &F,
    sessions: &mut HashMap<String, ActiveSession<F::Provider>>,
) -> Result<()> {
    while let Some(line) = client.next().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let message = format!("Parse error: {err}");
                client.send(error(Value::Null, ERR_PARSE, &message))?;
                continue;
            }
        };
        let Some(obj) = msg.as_object() else {
            let message = "JSON-RPC message must be an object";
            client.send(error(Value::Null, ERR_INVALID_REQUEST, message))?;
            continue;
        };
        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            // An answer to a request of ours that is no longer waited for.
            let answer = obj.contains_key("result") || obj.contains_key("error");
            if let Some(id) = id.filter(|_| !answer) {
                client.send(error(id, ERR_INVALID_REQUEST, "Missing method"))?;
            }
            continue;
        };
        let params = obj.get("params").cloned().unwrap_or(Value::Null);

        let handled = match method {
            "initialize" => Ok(initialize_result()),
            "session/new" => Box::pin(handle_session_new(cfg, factory, &params, sessions)).await,
            "session/load" => {
                Box::pin(handle_session_load(cfg, factory, &params, sessions, client)).await
            }
            "session/prompt" if id.is_none() => continue,
            "session/prompt" => {
                Box::pin(handle_session_prompt(
                    cfg, factory, &params, sessions, client,
                ))
                .await
            }
            // No prompt is active here; acknowledge if it had an id.
            "session/cancel" => Ok(json!({})),
            other => {
                if let Some(id) = id {
                    let message = format!("Method not found: {other}");
                    client.send(error(id, ERR_METHOD_NOT_FOUND, &message))?;
                }
                continue;
            }
        };
        let Some(id) = id else { continue };
        client.send(response(id, handled))?;
    }
    Ok(())
}

/// The answer to request `id`.
fn response(id: Value, handled: Result<Value>) -> Value {
    match handled {
        Ok(value) => result(id, value),
        Err(err) => {
            let code = if err.downcast_ref::<InvalidParams>().is_some() {
                ERR_INVALID_PARAMS
            } else {
                ERR_INTERNAL
            };
            error(id, code, &format!("{err:#}"))
        }
    }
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
            },
            "mcpCapabilities": {
                "http": true,
                "sse": true
            }
        },
        "agentInfo": {
            "name": "buildog",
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
    let (session_id, active) = Box::pin(open_active_session(
        cfg,
        factory,
        &cwd,
        None,
        client_servers(params),
    ))
    .await?;
    let _ = active.agent.run_session_start_hooks().await;
    sessions.insert(session_id.clone(), active);
    Ok(json!({ "sessionId": session_id }))
}

async fn handle_session_load<F: ProviderFactory>(
    cfg: &AcpConfig,
    factory: &F,
    params: &Value,
    sessions: &mut HashMap<String, ActiveSession<F::Provider>>,
    client: &Client,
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
            let (loaded_id, active) = Box::pin(open_active_session(
                cfg,
                factory,
                &workspace_dir,
                Some(saved.id),
                client_servers(params),
            ))
            .await?;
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
                Role::User if msg.is_from_user() => "user_message_chunk",
                Role::Assistant => "agent_message_chunk",
                Role::User | Role::System | Role::Tool => continue,
            };
            client.send(update(
                &resolved_id,
                json!({
                    "sessionUpdate": kind,
                    "content": { "type": "text", "text": text }
                }),
            ))?;
        }
    }

    Ok(json!({ "sessionId": resolved_id }))
}

async fn open_active_session<F: ProviderFactory>(
    cfg: &AcpConfig,
    factory: &F,
    workspace_dir: &Path,
    existing_id: Option<String>,
    servers: McpConfig,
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
            store.create(
                builder_core::domain::session::UNTITLED_ACP,
                stack.name(),
                workspace.root(),
                &system,
            )?
        }
    };
    let lock = store.lock(&session_id)?;
    let approval =
        builder_app::session::starting_approval(cfg.approval, store.approval(&session_id)?);
    if let Some(notice) = &approval.notice {
        eprintln!("  {}", ui::safe(notice));
    }
    store.save_approval(&session_id, &approval.approval)?;
    builder_app::session::save_record(
        &mut store,
        &session_id,
        stack.name(),
        stack.base(),
        &overrides,
    )?;

    let provider = factory.build(&resolved.profile)?;
    let agent = Agent::new(
        provider,
        resolved.profile.clone(),
        workspace,
        session_id.clone(),
        approval.approval.mode,
        cfg.max_rounds,
    );
    let mut agent = factory
        .equip(
            agent,
            EquipContext {
                config: &cfg.config,
                config_home: &cfg.config_home,
                gate: &gate,
                stack: &stack,
                resolved_profile: &resolved.profile,
                overrides,
                typed: typed.clone(),
            },
        )
        .await?;
    if !servers.mcp_servers.is_empty() {
        let root = agent.workspace.root().to_path_buf();
        let sandbox = agent.workspace.sandbox().clone();
        agent
            .extensions
            .get_or_insert_with(|| {
                ExtensionRuntime::from_parts(
                    McpManager::new(root, McpConfig::default()).with_sandbox(sandbox),
                    SkillRegistry::empty(),
                )
            })
            .mcp_mut()
            .add_servers(servers);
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
            tool_seq: 0,
            _lock: lock,
        },
    ))
}

/// A permission the client was asked for and has not answered yet.
struct Asked {
    request: Value,
    prompt: PermissionPrompt,
}

async fn handle_session_prompt<F: ProviderFactory>(
    cfg: &AcpConfig,
    factory: &F,
    params: &Value,
    sessions: &mut HashMap<String, ActiveSession<F::Provider>>,
    client: &mut Client,
) -> Result<Value> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!(InvalidParams("Missing required param 'sessionId'".into())))?
        .to_owned();
    let prompt_text = extract_prompt_text(params)?;
    let Some(active) = sessions.remove(&session_id) else {
        bail!(InvalidParams(format!("Unknown ACP session '{session_id}'")));
    };
    let mut active = Box::new(active);

    let hook_ctx = match active.agent.run_user_prompt_hooks(&prompt_text).await {
        Ok(ctx) => ctx,
        Err(err) => {
            sessions.insert(session_id, *active);
            return Err(err);
        }
    };
    let submitted =
        active
            .agent
            .submit_with_context(&mut active.store, &prompt_text, hook_ctx.as_deref());
    active.state.person_sent(&submitted);
    if let Err(err) = submitted {
        sessions.insert(session_id, *active);
        return Err(err);
    }

    let switches_before = active.state.router.profile_switches();
    let outgoing = client.outgoing.clone();
    let (perm_tx, mut perm_rx) = unbounded_channel::<PermissionPrompt>();
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let (done_tx, mut done_rx) = oneshot::channel();
    let worker_session_id = session_id.clone();

    // The turn's tasks run on the server's own runtime: what a turn starts, such
    // as an MCP connection, is used by the turns after it.
    let runtime = tokio::runtime::Handle::current();
    // Handed over once the thread runs, so a failed start keeps the session.
    let (start_tx, start_rx) = std::sync::mpsc::sync_channel::<Box<ActiveSession<F::Provider>>>(1);
    let spawn = std::thread::Builder::new()
        .name("builder-acp-turn".into())
        .stack_size(TURN_WORKER_STACK_BYTES)
        .spawn(move || {
            let Ok(mut owned) = start_rx.recv() else {
                return;
            };
            let active = &mut *owned;
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime.block_on(async {
                    let approval_mode = active.agent.approval;
                    let tool_seq = &mut active.tool_seq;
                    let active_tools = RefCell::new(VecDeque::new());
                    let permissions = RefCell::new(&mut active.state.permissions);
                    let cancelled = Cell::new(false);

                    let mut emit = |event: AgentEvent| {
                        permissions.borrow_mut().end_grants_on(&event);
                        let shown = agent_event_to_acp_update(
                            &event,
                            tool_seq,
                            &mut active_tools.borrow_mut(),
                        );
                        if let Some(shown) = shown {
                            let _ = outgoing.send(update(&worker_session_id, shown));
                        }
                    };
                    let cancel_check = cancel_rx.clone();
                    let mut approve = |approval: &Approval<'_>| {
                        if cancelled.get() || *cancel_check.borrow() {
                            cancelled.set(true);
                            return false;
                        }
                        authorize_approval(
                            &mut permissions.borrow_mut(),
                            approval_mode,
                            approval,
                            |permissions, approval, _| {
                                let command = match approval.action {
                                    Action::Shell { command, .. } | Action::ShellBg { command } => {
                                        Some(command)
                                    }
                                    _ => None,
                                };
                                let grant = command.and_then(|cmd| shell_grant(cmd));
                                let call = permission_tool_call(approval, &active_tools.borrow());
                                let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
                                let sent = perm_tx.send(PermissionPrompt {
                                    tool_call: call,
                                    grant,
                                    lasting: command.is_none(),
                                    reply_tx,
                                });
                                let answer = if sent.is_ok() {
                                    reply_rx.recv().unwrap_or(Answer::Cancelled)
                                } else {
                                    Answer::Cancelled
                                };
                                let choice = match answer {
                                    Answer::Choice(choice) => choice,
                                    Answer::Cancelled => {
                                        cancelled.set(true);
                                        ApprovalChoice::No
                                    }
                                };
                                permissions.ask_with(approval.action, |_, _| choice)
                            },
                        )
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
                    let wait_cancel = async {
                        while !*cancel_rx.borrow() {
                            if cancel_rx.changed().await.is_err() {
                                std::future::pending::<()>().await;
                            }
                        }
                    };
                    let run_result = tokio::select! {
                        biased;
                        () = wait_cancel => {
                            cancelled.set(true);
                            Ok(())
                        }
                        res = &mut task => res,
                    };
                    (run_result, cancelled.get())
                })
            }));
            let _ = done_tx.send((owned, ran.ok()));
        });
    if let Err(err) = spawn {
        sessions.insert(session_id, *active);
        return Err(err).context("Could not spawn ACP turn worker");
    }
    let _ = start_tx.send(active);

    let mut left = false;
    let mut asked: Option<Asked> = None;
    let mut turn_err: Option<anyhow::Error> = None;
    let outcome = loop {
        tokio::select! {
            biased;
            done = &mut done_rx => break done,
            Some(prompt) = perm_rx.recv(), if asked.is_none() => {
                if *cancel_tx.borrow() || left {
                    let _ = prompt.reply_tx.send(Answer::Cancelled);
                    continue;
                }
                match client.ask(&session_id, &prompt) {
                    Ok(request) => asked = Some(Asked { request, prompt }),
                    Err(_) => {
                        let _ = cancel_tx.send(true);
                        let _ = prompt.reply_tx.send(Answer::Cancelled);
                    }
                }
            }
            line = client.incoming.recv(), if !left => {
                let Some(line) = line else {
                    left = true;
                    // Nobody is there to answer.
                    if let Some(open) = asked.take() {
                        let _ = cancel_tx.send(true);
                        let _ = open.prompt.reply_tx.send(Answer::Cancelled);
                    }
                    continue;
                };
                let answer = asked.as_ref().and_then(|open| open.answer(&line));
                if let Some(answer) = answer {
                    if matches!(answer, Answer::Cancelled) {
                        let _ = cancel_tx.send(true);
                    }
                    if let Some(open) = asked.take() {
                        let _ = open.prompt.reply_tx.send(answer);
                    }
                    continue;
                }
                // Another conversation can be opened while this one works.
                if let Some((id, params)) = new_session_request(&line) {
                    let opened =
                        Box::pin(handle_session_new(cfg, factory, &params, sessions)).await;
                    if let Err(err) = client.send(response(id, opened)) {
                        let _ = cancel_tx.send(true);
                        turn_err = Some(err);
                    }
                    continue;
                }
                let stop = match client.during_turn(line, &session_id) {
                    Ok(cancelled) => cancelled,
                    Err(err) => {
                        turn_err = Some(err);
                        true
                    }
                };
                if stop {
                    let _ = cancel_tx.send(true);
                    if let Some(open) = asked.take() {
                        let _ = open.prompt.reply_tx.send(Answer::Cancelled);
                    }
                }
            }
        }
    };

    let (mut active, ran) = outcome.context("ACP turn worker stopped unexpectedly")?;
    let panicked = ran.is_none();
    let (run_result, worker_cancelled) =
        ran.unwrap_or_else(|| (Err(anyhow!("The turn stopped on an internal error")), false));
    let cancelled = worker_cancelled || (!panicked && *cancel_tx.borrow());

    if cancelled || panicked {
        let _ = active.store.interrupt_attempts(&session_id);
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
    let save_res = active.state.save_state(&mut active.store, &active.agent);
    sessions.insert(session_id, *active);
    save_res?;
    if let Some(err) = turn_err {
        return Err(err);
    }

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

/// The session a `session/cancel` line names, and its id when it is a request.
fn cancel_request(line: &str) -> Option<(String, Option<Value>)> {
    let message: Value = serde_json::from_str(line).ok()?;
    (message["method"] == "session/cancel").then_some(())?;
    let session = message["params"]["sessionId"].as_str()?.to_owned();
    Some((session, message.get("id").cloned()))
}

/// The id and the parameters of a `session/new` line.
fn new_session_request(line: &str) -> Option<(Value, Value)> {
    let message: Value = serde_json::from_str(line).ok()?;
    (message["method"] == "session/new").then_some(())?;
    Some((message.get("id")?.clone(), message["params"].clone()))
}

/// The MCP servers the client wants in the session: `mcpServers` of
/// `session/new` and `session/load`. One that cannot be used is left out and
/// said on stderr.
fn client_servers(params: &Value) -> McpConfig {
    let pairs = |value: &Value| -> Vec<(String, String)> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|pair| {
                Some((
                    pair["name"].as_str()?.to_owned(),
                    pair["value"].as_str()?.to_owned(),
                ))
            })
            .collect()
    };
    let mut servers = McpConfig::default();
    for given in params["mcpServers"].as_array().into_iter().flatten() {
        let title = given["name"].as_str().unwrap_or_default();
        // Names are part of the tools' names, which take fewer characters.
        let mut name: String = title
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .take(64)
            .collect();
        if name.is_empty() {
            name = "server".to_owned();
        }
        let transport = match given["type"].as_str() {
            None | Some("stdio") => McpTransportKind::Stdio,
            Some("http") => McpTransportKind::StreamableHttp,
            Some("sse") => McpTransportKind::Sse,
            Some(other) => {
                eprintln!(
                    "  MCP server '{}' skipped: unknown transport '{}'",
                    ui::safe(title),
                    ui::safe(other)
                );
                continue;
            }
        };
        let one = McpConfig {
            mcp_servers: std::iter::once((
                name.clone(),
                McpServerConfig {
                    command: given["command"].as_str().unwrap_or_default().to_owned(),
                    args: given["args"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|arg| arg.as_str().map(str::to_owned))
                        .collect(),
                    env: pairs(&given["env"]).into_iter().collect(),
                    url: given["url"].as_str().map(str::to_owned),
                    transport: Some(transport),
                    headers: pairs(&given["headers"])
                        .into_iter()
                        .map(|(name, value)| (name, Secret::Literal(value)))
                        .collect(),
                    ..McpServerConfig::default()
                },
            ))
            .collect(),
            ..McpConfig::default()
        };
        match one.validate() {
            Ok(()) => servers.merge_client(one),
            Err(err) => eprintln!("  MCP server skipped: {}", ui::safe(&format!("{err:#}"))),
        }
    }
    servers
}

/// The session a `session/prompt` line names, and its id.
fn prompt_request(line: &str) -> Option<(String, Value)> {
    let message: Value = serde_json::from_str(line).ok()?;
    (message["method"] == "session/prompt").then_some(())?;
    let session = message["params"]["sessionId"].as_str()?.to_owned();
    Some((session, message.get("id")?.clone()))
}

/// The call the client is asked about: all of what it would do, and why it is
/// asked when a rule or a hook says so.
fn permission_tool_call(
    approval: &Approval<'_>,
    active_tools: &VecDeque<(String, String)>,
) -> Value {
    let action = approval.action;
    let name = action.tool_name();
    let arguments = serde_json::to_value(action)
        .ok()
        .and_then(|value| value.get("arguments").cloned())
        .unwrap_or_default();
    let options = DiffOptions::with_theme(120, ui::theme::Theme::dark_256(), false);
    let body = match action {
        Action::Shell { command, .. } | Action::ShellBg { command } => ui::reveal(command),
        _ => match render_action(action, &options) {
            Some(diff) => diff.lines.join("\n"),
            None => serde_json::to_string_pretty(&arguments).unwrap_or_default(),
        },
    };
    let mut text = format!("```\n{body}\n```");
    if let Some(reason) = approval.ask_reason {
        text = format!("Asking because {}.\n\n{text}", ui::reveal(reason));
    }
    let started = active_tools.iter().rev().find(|(tool, _)| tool == name);
    let title = match action.target_path() {
        Some(path) => format!("{name}: {}", ui::reveal(path)),
        None => name.to_owned(),
    };
    json!({
        "toolCallId": started.map_or(name, |(_, id)| id),
        "title": title,
        "kind": tool_kind(name),
        "status": "pending",
        "rawInput": arguments,
        "content": [{ "type": "content", "content": { "type": "text", "text": text } }],
    })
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
            Some("resource_link") => {
                if let Some(uri) = block.get("uri").and_then(Value::as_str) {
                    let name = block.get("name").and_then(Value::as_str).unwrap_or(uri);
                    parts.push(format!("[Linked resource: {name}] {uri}"));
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

fn result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn update(session_id: &str, update: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": session_id, "update": update },
    })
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
        /// Starts a task and panics; the next call needs that task's answer.
        PanicThenAskTask(Arc<std::sync::Mutex<Option<UnboundedSender<oneshot::Sender<()>>>>>),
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
                ScriptedStep::PanicThenAskTask(task) => {
                    if n == 0 {
                        let (asks, mut asked) = unbounded_channel::<oneshot::Sender<()>>();
                        tokio::spawn(async move {
                            while let Some(reply) = asked.recv().await {
                                let _ = reply.send(());
                            }
                        });
                        *task.lock().unwrap() = Some(asks);
                        panic!("the first turn panics");
                    }
                    let (reply, answered) = oneshot::channel();
                    let asks = task.lock().unwrap().clone().unwrap();
                    asks.send(reply).ok().context("The task ended")?;
                    answered.await?;
                    Ok(Message::text(Role::Assistant, "answered"))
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
            approval: Some(ApprovalMode::Trust),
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
            assert_eq!(init_resp["result"]["agentInfo"]["name"], "buildog");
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

    /// A client connected to a server of its own.
    struct TestClient {
        write: tokio::io::DuplexStream,
        read: BufReader<tokio::io::DuplexStream>,
        server: tokio::task::JoinHandle<Result<()>>,
    }

    impl TestClient {
        fn connect(cfg: AcpConfig, step: ScriptedStep) -> Self {
            let (write, server_read) = duplex(64 * 1024);
            let (server_write, read) = duplex(64 * 1024);
            let (done, finished) = tokio::sync::oneshot::channel();
            // On a thread of its own, as `builder acp` runs it: a turn that waits
            // for an answer blocks its thread, and is not `Send`.
            let handle = tokio::runtime::Handle::current();
            std::thread::spawn(move || {
                let served = handle.block_on(serve(
                    BufReader::new(server_read),
                    server_write,
                    cfg,
                    ScriptedFactory { step },
                ));
                let _ = done.send(served);
            });
            Self {
                write,
                read: BufReader::new(read),
                server: tokio::spawn(async { finished.await.context("the server panicked")? }),
            }
        }

        async fn send(&mut self, message: Value) {
            write_json_line(&mut self.write, &message).await.unwrap();
        }

        async fn receive(&mut self) -> Value {
            let next = read_json_msg(&mut self.read);
            tokio::time::timeout(std::time::Duration::from_secs(20), next)
                .await
                .expect("the server said nothing")
        }

        /// The next message that is not a `session/update`.
        async fn reply(&mut self) -> Value {
            loop {
                let message = self.receive().await;
                if message["method"] != "session/update" {
                    return message;
                }
            }
        }

        async fn new_session(&mut self) -> String {
            self.send(json!({"jsonrpc":"2.0","id":"new","method":"session/new","params":{}}))
                .await;
            let created = self.reply().await;
            created["result"]["sessionId"].as_str().unwrap().to_owned()
        }

        async fn prompt(&mut self, id: i64, session: &str) {
            self.send(json!({
                "jsonrpc":"2.0", "id": id, "method":"session/prompt",
                "params":{"sessionId": session, "prompt":[{"type":"text","text":"go"}]}
            }))
            .await;
        }

        async fn close(self) {
            drop(self.write);
            self.server.await.unwrap().unwrap();
        }
    }

    fn writes_file() -> ScriptedStep {
        ScriptedStep::ToolThenAnswer {
            tool_name: "write_file".into(),
            tool_args: r#"{"path":"made.txt","content":"by the agent\n"}"#.into(),
            answer: "done".into(),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_is_put_to_the_client_and_its_answer_holds() {
        for (outcome, allowed, stop) in [
            (
                json!({"outcome":"selected","optionId":"yes"}),
                true,
                "end_turn",
            ),
            (
                json!({"outcome":"selected","optionId":"no"}),
                false,
                "end_turn",
            ),
            (json!({"outcome":"cancelled"}), false, "cancelled"),
        ] {
            let home = tempfile::tempdir().unwrap();
            let ws = tempfile::tempdir().unwrap();
            let mut cfg = test_acp_config(home.path(), ws.path());
            cfg.approval = None;
            let mut client = TestClient::connect(cfg, writes_file());
            let session = client.new_session().await;
            client.prompt(1, &session).await;

            let asked = client.reply().await;
            assert_eq!(asked["method"], "session/request_permission", "{asked}");
            assert_eq!(asked["params"]["sessionId"], session);
            assert!(
                asked["params"]["toolCall"]
                    .to_string()
                    .contains("by the agent"),
                "the client shows what is written: {asked}"
            );
            assert!(!ws.path().join("made.txt").exists());
            // An answer to something else is not an answer to this.
            client
                .send(json!({"jsonrpc":"2.0","id":"other","result":{"outcome":{"outcome":"selected","optionId":"yes"}}}))
                .await;
            client
                .send(json!({"jsonrpc":"2.0","id":asked["id"],"result":{"outcome":outcome}}))
                .await;

            let ended = client.reply().await;
            assert_eq!(ended["id"], 1, "{ended}");
            assert_eq!(ended["result"]["stopReason"], stop, "{ended}");
            assert_eq!(ws.path().join("made.txt").exists(), allowed);
            client.close().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancel_ends_the_running_prompt_and_the_one_waiting_behind_it() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let slow = ScriptedStep::SlowAnswer {
            delay_ms: 60_000,
            answer: "never".into(),
        };
        let mut client = TestClient::connect(test_acp_config(home.path(), ws.path()), slow);
        let session = client.new_session().await;
        client.prompt(1, &session).await;
        assert_eq!(client.receive().await["method"], "session/update");
        client.prompt(2, &session).await;
        client
            .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}))
            .await;
        let mut ended = [client.reply().await, client.reply().await];
        ended.sort_by_key(|reply| reply["id"].as_i64());
        for (reply, id) in ended.iter().zip([1, 2]) {
            assert_eq!(reply["id"], id);
            assert_eq!(reply["result"]["stopReason"], "cancelled", "{reply}");
        }
        client.close().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_message_is_lost_across_the_end_of_a_turn_or_to_bad_bytes() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let quick = ScriptedStep::SlowAnswer {
            delay_ms: 300,
            answer: "ok".into(),
        };
        let mut client = TestClient::connect(test_acp_config(home.path(), ws.path()), quick);
        let session = client.new_session().await;
        client.prompt(1, &session).await;
        // Half a message while the turn runs, the rest after it ended.
        let next = json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{}}).to_string();
        let (start, rest) = next.split_at(20);
        client.write.write_all(start.as_bytes()).await.unwrap();
        assert_eq!(client.reply().await["id"], 1);
        client.write.write_all(rest.as_bytes()).await.unwrap();
        client.write.write_all(b"\n").await.unwrap();
        assert_eq!(client.reply().await["id"], 2);

        client.write.write_all(b"\xff\xfe\n").await.unwrap();
        assert_eq!(client.reply().await["error"]["code"], ERR_PARSE);
        client
            .send(json!({"jsonrpc":"2.0","id":3,"method":"initialize","params":{}}))
            .await;
        assert_eq!(client.reply().await["id"], 3);
        client.close().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn loading_a_read_only_session_keeps_it_read_only() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let session = {
            let mut store = Store::open(home.path()).unwrap();
            let id = store.create("locked", "local", ws.path(), "sys").unwrap();
            store.append(&id, &Message::text(Role::User, "hi")).unwrap();
            store
                .append(&id, &Message::text(Role::Assistant, "hello"))
                .unwrap();
            store
                .save_approval(
                    &id,
                    &builder_core::domain::session::SessionApproval {
                        mode: ApprovalMode::ReadOnly,
                        locked: true,
                    },
                )
                .unwrap();
            id
        };
        let mut cfg = test_acp_config(home.path(), ws.path());
        cfg.approval = None;
        let mut client = TestClient::connect(cfg, writes_file());
        client
            .send(json!({"jsonrpc":"2.0","id":1,"method":"session/load","params":{"sessionId":session}}))
            .await;
        assert_eq!(client.reply().await["id"], 1);
        client.prompt(2, &session).await;
        let ended = client.reply().await;
        assert_eq!(ended["id"], 2, "nothing is asked for: {ended}");
        assert!(!ws.path().join("made.txt").exists());
        client.close().await;
    }

    #[tokio::test]
    async fn a_turn_that_panics_keeps_its_session_and_what_it_started() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let cfg = test_acp_config(home.path(), ws.path());
        let step = ScriptedStep::PanicThenAskTask(Arc::default());
        let mut client = TestClient::connect(cfg, step);
        let session = client.new_session().await;

        client.prompt(1, &session).await;
        let ended = client.reply().await;
        assert_eq!(ended["id"], 1, "{ended}");
        assert_eq!(ended["error"]["code"], ERR_INTERNAL, "{ended}");

        client.prompt(2, &session).await;
        let ended = client.reply().await;
        assert_eq!(ended["id"], 2, "{ended}");
        assert_eq!(ended["result"]["stopReason"], "end_turn", "{ended}");
        client.close().await;
    }

    #[tokio::test]
    async fn acp_permission_prompt_works_on_single_threaded_current_thread_runtime() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let mut cfg = test_acp_config(home.path(), ws.path());
        cfg.approval = None;

        let (mut client_write, server_read) = duplex(64 * 1024);
        let (server_write, client_read) = duplex(64 * 1024);
        let mut client_read = BufReader::new(client_read);

        let server_fut = serve(
            BufReader::new(server_read),
            server_write,
            cfg,
            ScriptedFactory {
                step: writes_file(),
            },
        );
        let client_fut = async move {
            write_json_line(
                &mut client_write,
                &json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}),
            )
            .await
            .unwrap();
            let session = read_json_msg(&mut client_read).await["result"]["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();
            write_json_line(
                &mut client_write,
                &json!({
                    "jsonrpc":"2.0","id":2,"method":"session/prompt",
                    "params":{"sessionId":session,"prompt":[{"type":"text","text":"write"}]}
                }),
            )
            .await
            .unwrap();
            let asked = loop {
                let msg = read_json_msg(&mut client_read).await;
                if msg["method"] != "session/update" {
                    break msg;
                }
            };
            assert_eq!(asked["method"], "session/request_permission");
            write_json_line(
                &mut client_write,
                &json!({"jsonrpc":"2.0","id":asked["id"],"result":{"outcome":{"outcome":"selected","optionId":"yes"}}}),
            )
            .await
            .unwrap();
            let ended = loop {
                let msg = read_json_msg(&mut client_read).await;
                if msg["method"] != "session/update" {
                    break msg;
                }
            };
            assert_eq!(ended["id"], 2);
            assert_eq!(ended["result"]["stopReason"], "end_turn");
            drop(client_write);
        };
        let (server_res, ()) = tokio::join!(server_fut, client_fut);
        server_res.unwrap();
        assert!(ws.path().join("made.txt").exists());
    }

    #[tokio::test]
    async fn acp_cancel_racing_permission_prompt_terminates_without_deadlock() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let mut cfg = test_acp_config(home.path(), ws.path());
        cfg.approval = None;

        let (mut client_write, server_read) = duplex(64 * 1024);
        let (server_write, client_read) = duplex(64 * 1024);
        let mut client_read = BufReader::new(client_read);

        let server_fut = serve(
            BufReader::new(server_read),
            server_write,
            cfg,
            ScriptedFactory {
                step: writes_file(),
            },
        );
        let client_fut = async move {
            write_json_line(
                &mut client_write,
                &json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}),
            )
            .await
            .unwrap();
            let session = read_json_msg(&mut client_read).await["result"]["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();
            // Send session/prompt and immediately race session/cancel WITHOUT
            // answering any permission prompt and WITHOUT closing client_write.
            write_json_line(
                &mut client_write,
                &json!({
                    "jsonrpc":"2.0","id":2,"method":"session/prompt",
                    "params":{"sessionId":session,"prompt":[{"type":"text","text":"write"}]}
                }),
            )
            .await
            .unwrap();
            write_json_line(
                &mut client_write,
                &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}),
            )
            .await
            .unwrap();

            let ended = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let msg = read_json_msg(&mut client_read).await;
                    if msg.get("id") == Some(&json!(2)) {
                        break msg;
                    }
                }
            })
            .await
            .expect("session/cancel racing a permission prompt must not deadlock");
            assert_eq!(ended["result"]["stopReason"], "cancelled");
            drop(client_write);
        };
        let (server_res, ()) = tokio::join!(server_fut, client_fut);
        server_res.unwrap();
        assert!(!ws.path().join("made.txt").exists());
    }

    #[test]
    fn a_linked_file_is_named_in_the_prompt() {
        let text = extract_prompt_text(&json!({"prompt":[
            {"type":"text","text":"look at"},
            {"type":"resource_link","name":"a.rs","uri":"file:///work/a.rs"}
        ]}))
        .unwrap();
        assert!(
            text.contains("look at") && text.contains("/work/a.rs"),
            "{text}"
        );
    }
}
