//! Sandboxed MCP App widgets over the remote API:
//! - `GET /api/mcp/apps`
//! - `GET /api/mcp/apps/resource?server=<name>&uri=<ui://...>`
//! - `GET /api/mcp/apps/frame` (static, unauthenticated, token-free sandbox shell)
//! - `POST /api/mcp/apps/call` (approval-gated tool invocation)

use super::{
    Shared,
    auth::problem,
    catalog::scoped_session,
    error::ApiError,
    execution::{ForgetUngranted, run_approval},
    locked,
};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use builder_app::agent::{
    ApprovalMode,
    permissions::{PermissionPolicy, PolicyDecision},
};
use builder_config::{Config, Gate, trust::MCP_FILE};
use builder_core::domain::{routing::RoutingRepository, session::SessionStateRepository};
use builder_remote_protocol::ApprovalAcceptedResponse;
use builder_store::Store;
use builder_tools::{
    Action, SandboxPolicy, Workspace,
    extensions::mcp::{McpManager, parse_namespaced_tool, validate_server_name},
    security::{permission_rules::Verdict, redact::redact_secrets},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;

const MAX_RESOURCE_BYTES: usize = 128 * 1024;
const MAX_PENDING_MCP_APPROVALS: usize = 32;
const MAX_EXPIRED_MCP_APPROVALS: usize = 64;
const APPROVAL_TTL: Duration = Duration::from_secs(120);
/// The page and the gateway give up on a request after 12 seconds, so whatever
/// takes longer has to be reported before that. One deadline for the whole
/// request: the hooks, reaching the server, and the tool.
const MCP_CALL_TIMEOUT: Duration = Duration::from_secs(9);

const PLAN_MODE_REFUSAL: &str = "MCP app tool calls are disabled in plan mode";

pub(super) struct McpAppApprovalPending {
    pub id: String,
    pub session_id: Option<String>,
    pub server: String,
    pub tool: String,
    pub description: String,
    pub arguments: Value,
    /// The mode the call was asked for in, for the check once it is approved.
    mode: ApprovalMode,
    pub created_at: Instant,
}

#[derive(Default)]
pub(super) struct McpApprovalStore {
    pending: HashMap<String, McpAppApprovalPending>,
    expired: VecDeque<String>,
}

impl McpApprovalStore {
    fn sweep(&mut self, now: Instant) {
        let mut stale = Vec::new();
        self.pending.retain(|id, item| {
            let keep = now.duration_since(item.created_at) < APPROVAL_TTL;
            if !keep {
                stale.push(id.clone());
            }
            keep
        });
        for id in stale {
            self.remember_expired(id);
        }
    }

    fn remember_expired(&mut self, id: String) {
        if self.expired.iter().any(|seen| seen == &id) {
            return;
        }
        self.expired.push_back(id);
        while self.expired.len() > MAX_EXPIRED_MCP_APPROVALS {
            self.expired.pop_front();
        }
    }

    fn take_expired(&mut self, id: &str) -> bool {
        if let Some(pos) = self.expired.iter().position(|seen| seen == id) {
            self.expired.remove(pos);
            true
        } else {
            false
        }
    }
}

const SANDBOX_FRAME_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Buildog MCP App</title>
<style>
  :root {
    color-scheme: dark;
    --mcp-bg: #090b10;
    --mcp-surface: #141822;
    --mcp-raised: #1a202e;
    --mcp-hover: #22293a;
    --mcp-ink: #eef2ff;
    --mcp-muted: #8b95ad;
    --mcp-border: rgba(255,255,255,0.12);
    --mcp-border-subtle: rgba(255,255,255,0.09);
    --mcp-accent: #6c8cff;
    --mcp-code-bg: #0c0f16;
    font-family: ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif;
    background: var(--mcp-bg);
    color: var(--mcp-ink);
  }
  :root[data-theme="light"] {
    color-scheme: light;
    --mcp-bg: #f8f9fc;
    --mcp-surface: #ffffff;
    --mcp-raised: #ffffff;
    --mcp-hover: #eef2fa;
    --mcp-ink: #111827;
    --mcp-muted: #4b5563;
    --mcp-border: rgba(15,23,42,0.14);
    --mcp-border-subtle: rgba(15,23,42,0.09);
    --mcp-accent: #2563eb;
    --mcp-code-bg: #f1f5f9;
  }
  * { box-sizing: border-box; }
  body { margin: 0; padding: 10px; background: var(--mcp-bg); color: var(--mcp-ink); font-size: 12.5px; line-height: 1.5; }
  #app-root { width: 100%; }
  button {
    cursor: pointer; border: 1px solid var(--mcp-border); border-radius: 8px;
    background: var(--mcp-raised); color: var(--mcp-ink); padding: 5px 10px; font: inherit;
  }
  button:hover { background: var(--mcp-hover); border-color: var(--mcp-accent); }
  pre { margin: 6px 0 0; padding: 8px; border-radius: 8px; background: var(--mcp-code-bg); overflow: auto; font-size: 11.5px; }
  .muted { color: var(--mcp-muted); }
  .mcp-row {
    display: flex; justify-content: space-between; align-items: center;
    gap: 8px; margin-top: 6px; padding: 6px 8px;
    border: 1px solid var(--mcp-border-subtle); border-radius: 8px;
    background: var(--mcp-surface);
  }
</style>
</head>
<body>
<div id="app-root" class="muted">Waiting for MCP App payload…</div>
<script>
(function () {
  var root = document.getElementById('app-root');
  var currentApp = null;
  var innerFrame = null;
  var lastReportedHeight = 0;

  function applyTheme(theme) {
    if (theme !== 'light' && theme !== 'dark') return;
    document.documentElement.setAttribute('data-theme', theme);
    if (innerFrame && innerFrame.contentWindow) {
      innerFrame.contentWindow.postMessage({ type: 'mcp_app_theme', theme: theme }, '*');
    }
  }

  try {
    var params = new URLSearchParams(window.location.search);
    var initialTheme = params.get('theme');
    if (initialTheme === 'light' || initialTheme === 'dark') {
      applyTheme(initialTheme);
    }
  } catch (e) {}

  function sendToHost(payload) {
    if (window.parent && window.parent !== window) {
      window.parent.postMessage(payload, '*');
    }
  }

  function reportHeight() {
    var height = Math.max(
      document.documentElement ? document.documentElement.scrollHeight : 0,
      document.body ? document.body.scrollHeight : 0,
      root ? Math.ceil(root.getBoundingClientRect().height) + 20 : 0
    );
    height = Math.max(40, Math.min(2000, Math.ceil(height)));
    if (height === lastReportedHeight) return;
    lastReportedHeight = height;
    sendToHost({
      type: 'mcp_app_resize',
      server: currentApp && currentApp.server,
      uri: currentApp && currentApp.uri,
      height: height,
    });
  }

  if (typeof ResizeObserver === 'function') {
    var observer = new ResizeObserver(function () { reportHeight(); });
    observer.observe(document.documentElement);
    if (root) observer.observe(root);
  }

  function clearNode(node) {
    while (node.firstChild) node.removeChild(node.firstChild);
  }
  function renderStructured(payload) {
    clearNode(root);
    root.className = '';
    var title = document.createElement('div');
    title.style.fontWeight = '600';
    title.textContent = String(payload.title || payload.name || 'MCP App');
    root.appendChild(title);
    if (payload.summary) {
      var p = document.createElement('div');
      p.className = 'muted';
      p.textContent = String(payload.summary);
      root.appendChild(p);
    }
    var rows = Array.isArray(payload.items) ? payload.items : [];
    for (var i = 0; i < rows.length; i++) {
      var row = rows[i];
      var item = document.createElement('div');
      item.className = 'mcp-row';
      var label = document.createElement('span');
      label.textContent = String(row.label || row.name || 'Item');
      item.appendChild(label);
      if (row.action || row.tool) {
        (function (r) {
          var btn = document.createElement('button');
          btn.type = 'button';
          btn.textContent = String(r.actionLabel || 'Run');
          btn.onclick = function () {
            sendToHost({
              type: 'mcp_app_action',
              server: currentApp && currentApp.server,
              uri: currentApp && currentApp.uri,
              tool: r.tool || (currentApp && currentApp.defaultTool) || '',
              arguments: r.arguments || {},
            });
          };
          item.appendChild(btn);
        })(row);
      } else if (row.status != null) {
        var st = document.createElement('span');
        st.className = 'muted';
        st.textContent = String(row.status);
        item.appendChild(st);
      }
      root.appendChild(item);
    }
    if (payload.text) {
      var pre = document.createElement('pre');
      pre.textContent = String(payload.text);
      root.appendChild(pre);
    }
    reportHeight();
  }
  window.addEventListener('message', function (event) {
    if (innerFrame && event.source === innerFrame.contentWindow) {
      var innerMsg = event.data;
      if (!innerMsg || typeof innerMsg !== 'object') return;
      if (innerMsg.type === 'mcp_app_resize' && typeof innerMsg.height === 'number' && isFinite(innerMsg.height)) {
        var clamped = Math.max(40, Math.min(2000, Math.ceil(innerMsg.height)));
        innerFrame.style.height = clamped + 'px';
        reportHeight();
        return;
      }
      if (innerMsg.type !== 'mcp_app_action') return;
      var innerArgs = innerMsg.arguments && typeof innerMsg.arguments === 'object' && !Array.isArray(innerMsg.arguments)
        ? innerMsg.arguments
        : {};
      sendToHost({
        type: 'mcp_app_action',
        server: currentApp && currentApp.server,
        uri: currentApp && currentApp.uri,
        tool: typeof innerMsg.tool === 'string' && innerMsg.tool.trim()
          ? innerMsg.tool.trim()
          : (currentApp && currentApp.defaultTool) || '',
        arguments: innerArgs,
      });
      return;
    }
    if (event.source !== window.parent) return;
    var msg = event.data;
    if (!msg || typeof msg !== 'object') return;
    if (msg.type === 'mcp_app_theme') {
      applyTheme(msg.theme);
      return;
    }
    if (msg.type === 'mcp_app_render') {
      if (msg.theme) applyTheme(msg.theme);
      currentApp = { server: msg.server || '', uri: msg.uri || '', defaultTool: msg.defaultTool || '' };
      innerFrame = null;
      if (msg.kind === 'json' && msg.data && typeof msg.data === 'object') {
        renderStructured(msg.data);
      } else if (typeof msg.html === 'string') {
        root.className = '';
        var frame = document.createElement('iframe');
        frame.setAttribute('sandbox', 'allow-scripts');
        frame.style.width = '100%';
        frame.style.minHeight = '140px';
        frame.style.border = '0';
        frame.srcdoc = msg.html;
        frame.onload = function () {
          var currentTheme = document.documentElement.getAttribute('data-theme') || 'dark';
          if (frame.contentWindow) {
            frame.contentWindow.postMessage({ type: 'mcp_app_theme', theme: currentTheme }, '*');
          }
          reportHeight();
        };
        clearNode(root);
        root.appendChild(frame);
        innerFrame = frame;
        reportHeight();
      } else {
        clearNode(root);
        root.className = '';
        var pre = document.createElement('pre');
        pre.textContent = String(msg.text || '');
        root.appendChild(pre);
        reportHeight();
      }
    } else if (msg.type === 'mcp_app_result') {
      var resultText = String(msg.text || (msg.ok ? 'Done' : 'Failed'));
      if (innerFrame && innerFrame.contentWindow) {
        innerFrame.contentWindow.postMessage({
          type: 'mcp_app_result',
          ok: Boolean(msg.ok),
          text: resultText,
        }, '*');
      }
      var existing = document.getElementById('mcp-app-result');
      if (!existing) {
        existing = document.createElement('pre');
        existing.id = 'mcp-app-result';
        root.appendChild(existing);
      }
      existing.textContent = resultText;
      reportHeight();
    }
  });
  sendToHost({ type: 'mcp_app_ready' });
  reportHeight();
})();
</script>
</body>
</html>
"#;

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/mcp/apps", get(list_apps))
        .route("/api/mcp/apps/resource", get(read_resource))
        .route("/api/mcp/apps/call", post(call_tool))
}

pub(super) async fn sandbox_frame() -> Response {
    (
        StatusCode::OK,
        [("content-type", "text/html; charset=utf-8")],
        SANDBOX_FRAME_HTML,
    )
        .into_response()
}

/// The host's MCP servers, started again when `mcp.json`, the folder's trust,
/// or the sandbox policy has changed.
async fn get_mcp_manager(shared: &Shared) -> Result<Arc<McpManager>, ApiError> {
    let config_home = shared.options.config_home.clone();
    let workspace = shared.options.workspace.clone();
    let profile = shared.options.profile.clone();
    let current = tokio::task::spawn_blocking(move || -> Result<McpManager, ApiError> {
        let config = Config::load(&config_home)?;
        let gate = Gate::read(&workspace, &config.trusted_workspaces)?;
        let (stack, _) =
            builder_app::bootstrap::startup::open_stack(&config, &gate, profile.as_deref())?;
        let sandbox = SandboxPolicy::from_config_and_env(&stack.config().sandbox)
            .with_config_dir(config_home.clone());
        Ok(McpManager::from_paths(
            Some(&config_home),
            &workspace,
            gate.honored(MCP_FILE),
            sandbox,
        )?)
    })
    .await
    .map_err(|_| ApiError::internal("Failed to load MCP manager configuration"))??;

    let mut slot = shared.mcp_manager.lock().await;
    if let Some(running) = slot.as_ref()
        && running.config() == current.config()
        && running.sandbox() == current.sandbox()
    {
        return Ok(Arc::clone(running));
    }
    if let Some(old) = slot.take() {
        old.shutdown_all().await;
    }
    Ok(Arc::clone(slot.insert(Arc::new(current))))
}

async fn list_apps(State(shared): State<Arc<Shared>>) -> Response {
    let deadline = tokio::time::Instant::now() + MCP_CALL_TIMEOUT;
    let manager = match tokio::time::timeout_at(deadline, get_mcp_manager(&shared)).await {
        Ok(Ok(manager)) => manager,
        Ok(Err(error)) => return error.into_response(),
        Err(_) => {
            return ApiError::timed_out(format!(
                "MCP servers did not respond within {} seconds",
                MCP_CALL_TIMEOUT.as_secs()
            ))
            .into_response();
        }
    };
    if !manager.has_enabled_servers() {
        return Json(json!({ "apps": [], "errors": [] })).into_response();
    }

    let (resources, mut errors) =
        match tokio::time::timeout_at(deadline, manager.discover_ui_apps()).await {
            Ok(result) => result,
            Err(_) => {
                return ApiError::timed_out(format!(
                    "MCP app discovery timed out after {} seconds",
                    MCP_CALL_TIMEOUT.as_secs()
                ))
                .into_response();
            }
        };
    // The links between tools and apps come with each server's list of tools.
    // Query each server concurrently within the remaining request budget.
    let servers: BTreeSet<String> = resources.iter().map(|app| app.server.clone()).collect();
    let tool_results = futures_util::future::join_all(servers.into_iter().map(|server| {
        let manager = Arc::clone(&manager);
        async move {
            let outcome = tokio::time::timeout_at(deadline, manager.list_tools(&server)).await;
            (server, outcome)
        }
    }))
    .await;
    for (server, outcome) in tool_results {
        match outcome {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => errors.push((server, format!("{error:#}"))),
            Err(_) => errors.push((
                server,
                format!(
                    "Timed out listing tools after {} seconds",
                    MCP_CALL_TIMEOUT.as_secs()
                ),
            )),
        }
    }
    let tool_links = tokio::time::timeout_at(deadline, manager.ui_tool_links())
        .await
        .unwrap_or_default();
    let mut tools_by_app: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for ((server, tool), uri) in tool_links {
        tools_by_app.entry((server, uri)).or_default().push(tool);
    }

    let apps: Vec<Value> = resources
        .into_iter()
        .map(|res| {
            let linked_tools = tools_by_app
                .remove(&(res.server.clone(), res.uri.clone()))
                .unwrap_or_default();
            json!({
                "server": res.server,
                "uri": res.uri,
                "name": redact_secrets(&res.name),
                "description": res.description.as_deref().map(redact_secrets),
                "mime_type": res.mime_type,
                "kind": res.app_kind().unwrap_or("html"),
                "tools": linked_tools,
            })
        })
        .collect();

    let safe_errors: Vec<Value> = errors
        .into_iter()
        .map(|(server, msg)| {
            let safe = shared.paths.scrub(&redact_secrets(&msg));
            json!({ "server": server, "error": safe })
        })
        .collect();

    Json(json!({ "apps": apps, "errors": safe_errors })).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResourceQuery {
    server: String,
    uri: String,
}

async fn read_resource(
    State(shared): State<Arc<Shared>>,
    Query(query): Query<ResourceQuery>,
) -> Response {
    if validate_server_name(&query.server).is_err() {
        return problem(StatusCode::BAD_REQUEST, "Invalid MCP server name");
    }
    let uri = query.uri.trim();
    if !uri.starts_with("ui://") || uri.len() > 2048 {
        return problem(
            StatusCode::BAD_REQUEST,
            "MCP App resource URI must start with ui://",
        );
    }
    let deadline = tokio::time::Instant::now() + MCP_CALL_TIMEOUT;
    let manager = match tokio::time::timeout_at(deadline, get_mcp_manager(&shared)).await {
        Ok(Ok(manager)) => manager,
        Ok(Err(error)) => return error.into_response(),
        Err(_) => {
            return ApiError::timed_out(format!(
                "MCP servers did not respond within {} seconds",
                MCP_CALL_TIMEOUT.as_secs()
            ))
            .into_response();
        }
    };
    let contents =
        match tokio::time::timeout_at(deadline, manager.read_resource(&query.server, uri)).await {
            Ok(Ok(contents)) => contents,
            Ok(Err(error)) => {
                return ApiError::conflict(redact_secrets(&format!("{error:#}")).into_owned())
                    .into_response();
            }
            Err(_) => {
                return ApiError::timed_out(format!(
                    "Reading MCP app resource timed out after {} seconds",
                    MCP_CALL_TIMEOUT.as_secs()
                ))
                .into_response();
            }
        };

    let mut truncated = false;
    let mut items = Vec::with_capacity(contents.len());
    let mut total = 0usize;
    for item in contents {
        let remaining = MAX_RESOURCE_BYTES.saturating_sub(total);
        let text = item.text.map(|raw| {
            let redacted = redact_secrets(&raw);
            if redacted.len() > remaining {
                truncated = true;
                let cut = redacted.floor_char_boundary(remaining);
                redacted[..cut].to_owned()
            } else {
                redacted.into_owned()
            }
        });
        total = total.saturating_add(text.as_deref().map_or(0, str::len));
        items.push(json!({
            "uri": item.uri,
            "mime_type": item.mime_type,
            "text": text,
            "blob_bytes": item.blob_bytes,
        }));
    }

    Json(json!({
        "server": query.server,
        "uri": uri,
        "contents": items,
        "truncated": truncated,
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallToolRequest {
    server: String,
    tool: String,
    #[serde(default)]
    arguments: Value,
    session: Option<String>,
    /// The mode chosen in the composer and whether it is in plan mode, as a
    /// run sends them. Required, so that a call never runs under the host's
    /// wider mode because the page left them out.
    approval: String,
    plan_mode: bool,
}

/// Resolved policy state for a widget's MCP tool call before async hooks run.
enum StaticDecision {
    PlanMode,
    Deny,
    Proceed {
        workspace: Box<Workspace>,
        permissions: Box<builder_config::PermissionsConfig>,
        asked_by_rule: bool,
    },
}

/// Evaluate workspace permissions, persisted session lock/plan_mode, and
/// canonical `[permissions]` rules for a widget's tool call using a pooled store.
fn static_decide(
    shared: &Shared,
    store: &Store,
    session: Option<&str>,
    mode: ApprovalMode,
    client_plan_mode: bool,
    action: &Action,
) -> Result<StaticDecision, ApiError> {
    let mut workspace = shared.options.workspace.clone();
    let mut persisted_plan_mode = false;
    if let Some(id) = session {
        workspace = scoped_session(store, &shared.options, id)?.workspace;
        if store.approval(id)?.is_some_and(|saved| saved.locked) {
            return Ok(StaticDecision::Deny);
        }
        persisted_plan_mode = store.routing(id)?.is_some_and(|record| record.plan_mode);
    }
    let config = Config::load(&shared.options.config_home)?;
    let gate = Gate::read(&workspace, &config.trusted_workspaces)?;
    let (stack, _) = builder_app::bootstrap::startup::open_stack(
        &config,
        &gate,
        shared.options.profile.as_deref(),
    )?;
    let opened_workspace = Workspace::open(
        &workspace,
        &gate,
        &shared.options.config_home,
        builder_tools::WorkspacePolicy::of(stack.config()),
    )?;
    let verdict = opened_workspace.permissions().verdict(action);
    if matches!(verdict, Verdict::Deny(_)) {
        return Ok(StaticDecision::Deny);
    }
    if client_plan_mode || persisted_plan_mode {
        return Ok(StaticDecision::PlanMode);
    }
    if mode == ApprovalMode::ReadOnly {
        return Ok(StaticDecision::Deny);
    }
    Ok(StaticDecision::Proceed {
        workspace: Box::new(opened_workspace),
        permissions: Box::new(stack.config().permissions.clone()),
        asked_by_rule: matches!(verdict, Verdict::Ask(_)),
    })
}

/// Evaluate session/config [`PermissionPolicy`] for `action`, always setting
/// `workspace_root` on `Some(id)` (matching `execution/worker.rs`) and cleaning
/// up ungranted session policy entries on return.
fn evaluate_policy(
    shared: &Shared,
    session: Option<&str>,
    mode: ApprovalMode,
    workspace_root: &std::path::Path,
    permissions: &builder_config::PermissionsConfig,
    action: &Action,
    force_prompt: bool,
) -> PolicyDecision {
    let decision = match session {
        Some(id) => {
            // `_forget` is declared before `policy` so `policy` drops first
            // and `forget_ungranted` observes `Arc::strong_count == 1`.
            let _forget = ForgetUngranted {
                shared,
                session: id,
            };
            let policy = shared.policy(id, permissions);
            let mut guard = locked(&policy);
            guard.set_workspace_root(workspace_root.to_path_buf());
            guard.evaluate(mode, action)
        }
        None => PermissionPolicy::from_config(permissions)
            .with_workspace_root(workspace_root.to_path_buf())
            .evaluate(mode, action),
    };
    if decision == PolicyDecision::Allow && force_prompt {
        PolicyDecision::Prompt
    } else {
        decision
    }
}

/// [`static_decide`] off the async threads using the shared SQLite pool.
async fn static_decision(
    shared: &Arc<Shared>,
    session: Option<String>,
    mode: ApprovalMode,
    client_plan_mode: bool,
    action: Action,
) -> Result<StaticDecision, ApiError> {
    shared
        .with_store(move |shared, store| {
            static_decide(
                shared,
                store,
                session.as_deref(),
                mode,
                client_plan_mode,
                &action,
            )
        })
        .await
}

/// Full decision pipeline for a widget's MCP tool call: canonical workspace
/// permission rules, persisted plan mode & lock, `PreToolUse` hooks, and
/// session/config [`PermissionPolicy`].
async fn decide(
    shared: &Arc<Shared>,
    session: Option<String>,
    mode: ApprovalMode,
    client_plan_mode: bool,
    mut action: Action,
) -> Result<(PolicyDecision, Action, Option<String>), ApiError> {
    let static_outcome = static_decision(
        shared,
        session.clone(),
        mode,
        client_plan_mode,
        action.clone(),
    )
    .await?;

    let (workspace, permissions, mut force_prompt) = match static_outcome {
        StaticDecision::PlanMode => {
            return Ok((PolicyDecision::Deny, action, Some(PLAN_MODE_REFUSAL.into())));
        }
        StaticDecision::Deny => return Ok((PolicyDecision::Deny, action, None)),
        StaticDecision::Proceed {
            workspace,
            permissions,
            asked_by_rule,
        } => (workspace, permissions, asked_by_rule),
    };

    // Run `PreToolUse` hooks identically to the main agent admission path.
    match workspace.gate_with_effect(&action).await {
        Ok(effect) => {
            if let Some(updated) = effect.updated_action {
                let Action::McpTool { ref name, .. } = updated else {
                    return Ok((PolicyDecision::Deny, action, None));
                };
                if parse_namespaced_tool(name).is_none() {
                    return Ok((PolicyDecision::Deny, action, None));
                }
                match workspace.permissions().verdict(&updated) {
                    Verdict::Deny(_) => return Ok((PolicyDecision::Deny, updated, None)),
                    Verdict::Ask(_) => force_prompt = true,
                    _ => {}
                }
                action = updated;
            }
            if effect.ask.is_some() {
                force_prompt = true;
            }
        }
        Err(error) => {
            return Ok((
                PolicyDecision::Deny,
                action,
                Some(redact_secrets(&format!("{error:#}")).into_owned()),
            ));
        }
    }

    let decision = evaluate_policy(
        shared,
        session.as_deref(),
        mode,
        workspace.root(),
        &permissions,
        &action,
        force_prompt,
    );
    Ok((decision, action, None))
}

async fn call_tool(
    State(shared): State<Arc<Shared>>,
    Json(body): Json<CallToolRequest>,
) -> Response {
    if validate_server_name(&body.server).is_err() {
        return problem(StatusCode::BAD_REQUEST, "Invalid MCP server name");
    }
    let tool = body.tool.trim().to_owned();
    if tool.is_empty() || tool.len() > 128 {
        return problem(StatusCode::BAD_REQUEST, "Invalid MCP tool name");
    }
    let arguments = match body.arguments {
        Value::Null => json!({}),
        Value::Object(_) => body.arguments,
        _ => {
            return problem(
                StatusCode::BAD_REQUEST,
                "MCP tool arguments must be a JSON object",
            );
        }
    };
    let mode = match run_approval(&shared.options, Some(&body.approval)) {
        Ok(mode) => mode,
        Err(error) => return error.into_response(),
    };

    let action = Action::McpTool {
        name: format!("mcp__{}__{tool}", body.server),
        arguments: arguments.clone(),
    };
    let deadline = tokio::time::Instant::now() + MCP_CALL_TIMEOUT;
    let decided = tokio::time::timeout_at(
        deadline,
        decide(&shared, body.session.clone(), mode, body.plan_mode, action),
    )
    .await;
    let (decision, effective_action, deny_reason) = match decided {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => return error.into_response(),
        Err(_) => return not_run("its hooks").into_response(),
    };
    let (effective_server, effective_tool, effective_arguments) = match &effective_action {
        Action::McpTool { name, arguments } => match parse_namespaced_tool(name) {
            Some((srv, tl)) => (srv.to_owned(), tl.to_owned(), arguments.clone()),
            None => return problem(StatusCode::FORBIDDEN, "MCP app tool call is denied"),
        },
        _ => return problem(StatusCode::FORBIDDEN, "MCP app tool call is denied"),
    };
    let description = effective_action.description();

    match decision {
        PolicyDecision::Deny => problem(
            StatusCode::FORBIDDEN,
            deny_reason
                .as_deref()
                .unwrap_or("MCP app tool call is denied"),
        ),
        PolicyDecision::Prompt => {
            let approval_id = Uuid::new_v4().to_string();
            {
                let mut store = locked(&shared.mcp_app_approvals);
                let now = Instant::now();
                store.sweep(now);
                if store.pending.len() >= MAX_PENDING_MCP_APPROVALS {
                    return problem(
                        StatusCode::TOO_MANY_REQUESTS,
                        "Too many pending MCP app approvals",
                    );
                }
                store.pending.insert(
                    approval_id.clone(),
                    McpAppApprovalPending {
                        id: approval_id.clone(),
                        session_id: body.session,
                        server: effective_server.clone(),
                        tool: effective_tool.clone(),
                        description: description.clone(),
                        arguments: effective_arguments,
                        mode,
                        created_at: now,
                    },
                );
            }
            shared.notify_event();
            (
                StatusCode::ACCEPTED,
                Json(json!({
                    "status": "awaiting_approval",
                    "approval_id": approval_id,
                    "server": effective_server,
                    "tool": effective_tool,
                    "description": description,
                })),
            )
                .into_response()
        }
        PolicyDecision::Allow => {
            match run_tool(
                &shared,
                &effective_server,
                &effective_tool,
                effective_arguments,
                deadline,
            )
            .await
            {
                Ok(result) => Json(result).into_response(),
                Err(error) => error.into_response(),
            }
        }
    }
}

fn format_tool_result(
    server: &str,
    tool: &str,
    output: &builder_tools::extensions::mcp::McpCallOutput,
) -> Value {
    json!({
        "status": "completed",
        "server": server,
        "tool": tool,
        "text": redact_secrets(&output.text),
        "is_error": output.is_error,
    })
}

/// The time a widget may wait ran out on `what` before the tool was called.
fn not_run(what: &str) -> ApiError {
    ApiError::timed_out(format!(
        "The tool was not run: {what} took longer than the {} seconds a widget may wait.",
        MCP_CALL_TIMEOUT.as_secs()
    ))
}

/// Run a call the person approved, if it is still allowed: the rules, the
/// chat's lock and its plan mode may have changed while it waited. The hooks
/// have judged this very call and are not run again.
async fn run_approved(
    shared: &Arc<Shared>,
    pending: McpAppApprovalPending,
) -> Result<Value, ApiError> {
    let deadline = tokio::time::Instant::now() + MCP_CALL_TIMEOUT;
    let action = Action::McpTool {
        name: format!("mcp__{}__{}", pending.server, pending.tool),
        arguments: pending.arguments.clone(),
    };
    let session = pending.session_id;
    let check = static_decision(shared, session.clone(), pending.mode, false, action.clone());
    let allowed = match tokio::time::timeout_at(deadline, check)
        .await
        .map_err(|_| not_run("checking the rules"))??
    {
        StaticDecision::PlanMode => return Err(ApiError::forbidden(PLAN_MODE_REFUSAL)),
        StaticDecision::Deny => false,
        // That the policy would ask is answered: only a refusal counts.
        StaticDecision::Proceed {
            workspace,
            permissions,
            ..
        } => {
            evaluate_policy(
                shared,
                session.as_deref(),
                pending.mode,
                workspace.root(),
                &permissions,
                &action,
                false,
            ) != PolicyDecision::Deny
        }
    };
    if !allowed {
        return Err(ApiError::forbidden(
            "MCP app tool call was not run: it is no longer allowed since it was asked for",
        ));
    }
    run_tool(
        shared,
        &pending.server,
        &pending.tool,
        pending.arguments,
        deadline,
    )
    .await
}

async fn run_tool(
    shared: &Shared,
    server: &str,
    tool: &str,
    arguments: Value,
    deadline: tokio::time::Instant,
) -> Result<Value, ApiError> {
    let manager = tokio::time::timeout_at(deadline, get_mcp_manager(shared))
        .await
        .map_err(|_| not_run("the MCP servers"))??;
    let output = tokio::time::timeout_at(deadline, manager.call_tool(server, tool, arguments))
        .await
        .map_err(|_| {
            ApiError::timed_out(format!(
                "The tool took longer than the {} seconds a widget may wait. It may still finish.",
                MCP_CALL_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|error| ApiError::conflict(redact_secrets(&format!("{error:#}"))))?;
    Ok(format_tool_result(server, tool, &output))
}

pub(super) fn pending_approvals(shared: &Shared) -> Vec<Value> {
    let mut store = locked(&shared.mcp_app_approvals);
    let now = Instant::now();
    store.sweep(now);
    store
        .pending
        .values()
        .map(|pending| {
            json!({
                "id": pending.id,
                "session_id": pending.session_id,
                "server": pending.server,
                "tool": pending.tool,
                "description": pending.description,
            })
        })
        .collect()
}

pub(super) async fn try_answer_approval(
    shared: &Arc<Shared>,
    approval_id: &str,
    allow: bool,
) -> Option<Response> {
    let pending = {
        let mut store = locked(&shared.mcp_app_approvals);
        let now = Instant::now();
        store.sweep(now);
        if let Some(pending) = store.pending.remove(approval_id) {
            pending
        } else if store.take_expired(approval_id) {
            return Some(problem(StatusCode::CONFLICT, "Approval expired"));
        } else {
            return None;
        }
    };
    shared.notify_event();

    if !allow {
        return Some(
            Json(ApprovalAcceptedResponse {
                accepted: true,
                status: Some("denied".into()),
                result: None,
            })
            .into_response(),
        );
    }

    Some(match run_approved(shared, pending).await {
        Ok(result) => Json(ApprovalAcceptedResponse {
            accepted: true,
            status: Some("completed".into()),
            result: Some(result),
        })
        .into_response(),
        Err(error) => error.into_response(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{RemoteControl, RemoteOptions};
    use builder_core::domain::{
        routing::{MacroPhase, RoutingRecord, RoutingRepository},
        session::{SessionApproval, SessionRepository, SessionStateRepository},
    };
    use builder_tools::extensions::mcp::McpCallOutput;

    fn test_shared(
        ws: &std::path::Path,
        home: &std::path::Path,
        config_home: &std::path::Path,
    ) -> RemoteControl {
        RemoteControl::new(RemoteOptions {
            home: home.to_path_buf(),
            config_home: config_home.to_path_buf(),
            workspace: ws.to_path_buf(),
            profile: None,
            flags: Default::default(),
            approval: ApprovalMode::Trust,
            max_rounds: None,
            origin: "http://127.0.0.1:0".into(),
        })
        .unwrap()
    }

    #[tokio::test]
    async fn persisted_plan_mode_enforced_even_when_client_sends_false() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let cfg = tempfile::tempdir().unwrap();
        let control = test_shared(ws.path(), home.path(), cfg.path());

        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("plan-chat", "local", ws.path(), "system")
            .unwrap();
        store
            .save_routing(
                &session,
                &RoutingRecord {
                    home: None,
                    phase: MacroPhase::Plan,
                    plan_mode: true,
                    escalated: false,
                    reviewing: false,
                    review_profile: None,
                    role_pending: false,
                    stall_handoff: 0,
                    workflow: None,
                    ..RoutingRecord::default()
                },
            )
            .unwrap();

        let action = Action::McpTool {
            name: "mcp__demo__ping".into(),
            arguments: json!({}),
        };
        let (decision, _, reason) = decide(
            &control.shared,
            Some(session.clone()),
            ApprovalMode::Trust,
            false, // client tries to bypass plan mode
            action,
        )
        .await
        .unwrap();
        assert_eq!(decision, PolicyDecision::Deny);
        assert!(
            reason.as_deref().is_some_and(|r| r.contains("plan mode")),
            "{reason:?}"
        );
    }

    #[tokio::test]
    async fn decide_sets_workspace_root_on_session_policy_and_cleans_up_ungranted_entries() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let cfg = tempfile::tempdir().unwrap();
        let control = test_shared(ws.path(), home.path(), cfg.path());

        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("chat", "local", ws.path(), "system").unwrap();

        // 1. Ungranted session policy is cleaned up after decide() finishes.
        let action = Action::McpTool {
            name: "mcp__demo__ping".into(),
            arguments: json!({}),
        };
        let (decision, _, _) = decide(
            &control.shared,
            Some(session.clone()),
            ApprovalMode::Ask,
            false,
            action.clone(),
        )
        .await
        .unwrap();
        assert_eq!(decision, PolicyDecision::Prompt);
        assert!(
            !locked(&control.shared.policies)
                .entries
                .contains_key(&session),
            "ungranted session policy entry must be cleaned up by ForgetUngranted"
        );

        // 2. When a session policy entry already exists with a grant, decide()
        //    sets `workspace_root` on it and preserves the granted entry.
        let ws_canon = dunce::canonicalize(ws.path()).unwrap();
        let perms = builder_config::PermissionsConfig::default();
        {
            let policy = control.shared.policy(&session, &perms);
            let mut guard = locked(&policy);
            // Grant the action for the session so the entry is retained after decide().
            assert!(guard.ask_with(&action, |_, _| {
                builder_app::agent::permissions::ApprovalChoice::Always
            }));
        }
        let (decision_allow, _, _) = decide(
            &control.shared,
            Some(session.clone()),
            ApprovalMode::Ask,
            false,
            action,
        )
        .await
        .unwrap();
        assert_eq!(decision_allow, PolicyDecision::Allow);
        let retained = locked(&control.shared.policies)
            .entries
            .get(&session)
            .cloned()
            .expect("granted session policy must remain retained");
        // Verify workspace_root was set by evaluating a path-scoped workspace allow rule.
        let mut scoped_perms = builder_config::PermissionsConfig::default();
        scoped_perms.allow_tools.push("Write(allowed/**)".into());
        locked(&retained).reload_config(&scoped_perms);
        let write_allowed = Action::WriteFile {
            path: ws_canon
                .join("allowed/note.txt")
                .to_string_lossy()
                .into_owned(),
            content: "hi".into(),
        };
        assert_eq!(
            locked(&retained).evaluate(ApprovalMode::Ask, &write_allowed),
            PolicyDecision::Allow,
            "workspace_root must be set on session policy so workspace-relative rules match"
        );
    }

    fn widget_call(session: Option<&str>, approval: &str) -> Json<CallToolRequest> {
        Json(CallToolRequest {
            server: "demo".into(),
            tool: "ping".into(),
            arguments: json!({}),
            session: session.map(str::to_owned),
            approval: approval.into(),
            plan_mode: false,
        })
    }

    /// The status and JSON body of a response.
    async fn read(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// Time stands still except where the call waits, so the first of the
    /// timers to run out is the one the page would have met.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn stalled_mcp_server_times_out_list_apps_and_read_resource_before_auth_limit() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let cfg = tempfile::tempdir().unwrap();
        std::fs::write(
            cfg.path().join("mcp.json"),
            r#"{"mcpServers":{"hang":{"command":"sleep","args":["60"]}}}"#,
        )
        .unwrap();
        let control = test_shared(ws.path(), home.path(), cfg.path());

        let started = tokio::time::Instant::now();
        let list_resp = list_apps(State(control.shared.clone())).await;
        let (list_status, list_body) = read(list_resp).await;
        assert_eq!(list_status, StatusCode::GATEWAY_TIMEOUT, "{list_body}");
        assert!(
            list_body["error"]
                .as_str()
                .unwrap_or("")
                .to_ascii_lowercase()
                .contains("timed out"),
            "{list_body}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));

        let started = tokio::time::Instant::now();
        let res_resp = read_resource(
            State(control.shared.clone()),
            Query(ResourceQuery {
                server: "hang".into(),
                uri: "ui://hang/main".into(),
            }),
        )
        .await;
        let (res_status, res_body) = read(res_resp).await;
        assert_eq!(res_status, StatusCode::GATEWAY_TIMEOUT, "{res_body}");
        assert!(
            res_body["error"]
                .as_str()
                .unwrap_or("")
                .to_ascii_lowercase()
                .contains("timed out"),
            "{res_body}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));

        control.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn slow_hooks_end_a_call_before_the_page_gives_up_on_it() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let cfg = tempfile::tempdir().unwrap();
        std::fs::write(
            cfg.path().join("hooks.toml"),
            "[[pre_tool_use]]\nname = \"slow\"\ncommand = \"sleep 60\"\ntimeout_secs = 60\n",
        )
        .unwrap();
        let control = test_shared(ws.path(), home.path(), cfg.path());
        let started = tokio::time::Instant::now();
        let response = call_tool(State(control.shared.clone()), widget_call(None, "trust")).await;
        let (status, body) = read(response).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("was not run"),
            "{body}"
        );
        assert!(started.elapsed() < Duration::from_secs(12));
    }

    #[tokio::test]
    async fn an_approved_call_is_judged_again_before_it_runs() {
        type Change = fn(&mut Store, &str, &std::path::Path);
        let changes: [(&str, Change); 4] = [
            ("nothing", |_, _, _| {}),
            ("a deny rule", |_, _, cfg| {
                let mut config = Config::default();
                config.permissions.deny_tools = vec!["mcp__demo__ping".into()];
                config.save(cfg).unwrap();
            }),
            ("plan mode", |store, session, _| {
                let record = RoutingRecord {
                    home: None,
                    phase: MacroPhase::Plan,
                    plan_mode: true,
                    escalated: false,
                    reviewing: false,
                    review_profile: None,
                    role_pending: false,
                    stall_handoff: 0,
                    workflow: None,
                    ..RoutingRecord::default()
                };
                store.save_routing(session, &record).unwrap();
            }),
            ("a lock", |store, session, _| {
                let approval = SessionApproval {
                    mode: ApprovalMode::ReadOnly,
                    locked: true,
                };
                store.save_approval(session, &approval).unwrap();
            }),
        ];
        for (what, change) in changes {
            let ws = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            let cfg = tempfile::tempdir().unwrap();
            let control = test_shared(ws.path(), home.path(), cfg.path());
            let mut store = Store::open(home.path()).unwrap();
            let session = store.create("chat", "local", ws.path(), "system").unwrap();
            let asked = call_tool(
                State(control.shared.clone()),
                widget_call(Some(&session), "ask"),
            );
            let (status, body) = read(asked.await).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{what}: {body}");

            change(&mut store, &session, cfg.path());
            let approval_id = body["approval_id"].as_str().unwrap();
            let answered = try_answer_approval(&control.shared, approval_id, true).await;
            let (status, body) = read(answered.unwrap()).await;
            // The server is not configured, so a call let through is a conflict.
            let expected = if what == "nothing" {
                StatusCode::CONFLICT
            } else {
                StatusCode::FORBIDDEN
            };
            assert_eq!(status, expected, "{what}: {body}");
        }
    }

    #[test]
    fn tool_result_json_omits_spilled_path() {
        let output = McpCallOutput {
            text: "ok".into(),
            is_error: false,
            spilled_path: Some(".buildog/tool-outputs/secret-id.log".into()),
        };
        let payload = format_tool_result("demo", "ping", &output);
        assert_eq!(payload["status"], "completed");
        assert_eq!(payload["server"], "demo");
        assert_eq!(payload["tool"], "ping");
        assert_eq!(payload["text"], "ok");
        assert_eq!(payload["is_error"], false);
        assert!(
            payload.get("spilled_path").is_none(),
            "200 OK JSON response must not expose internal spilled_path: {payload}"
        );
    }

    #[tokio::test]
    async fn expired_mcp_approval_returns_approval_expired_not_stale_run() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let control = test_shared(ws.path(), home.path(), home.path());
        let expired_id = "mcp-expired-1".to_owned();
        locked(&control.shared.mcp_app_approvals).pending.insert(
            expired_id.clone(),
            McpAppApprovalPending {
                id: expired_id.clone(),
                session_id: None,
                server: "demo".into(),
                tool: "ping".into(),
                description: "mcp · demo:ping".into(),
                arguments: json!({}),
                mode: ApprovalMode::Ask,
                created_at: Instant::now() - APPROVAL_TTL - Duration::from_secs(5),
            },
        );
        // Even if `pending_approvals` sweeps the expired entry before POST arrives,
        // answering it must report "Approval expired" rather than "This run is no longer current".
        assert!(pending_approvals(&control.shared).is_empty());

        let app = control.router();
        let req = Request::builder()
            .method("POST")
            .uri("/api/approval")
            .header("x-buildog-token", control.token())
            .header("origin", &control.shared.options.origin)
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "approval_id": expired_id, "allow": true }).to_string(),
            ))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            text.contains("Approval expired"),
            "expected 'Approval expired', got {text}"
        );
        assert!(
            !text.contains("This run is no longer current"),
            "expired MCP approval must not fall through to run lookup: {text}"
        );
        control.shutdown().await;
    }

    #[tokio::test]
    async fn sandbox_frame_supports_light_dark_theme_and_resize_observer() {
        let resp = sandbox_frame().await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(html.contains(r#":root[data-theme="light"]"#));
        assert!(html.contains("mcp_app_theme"));
        assert!(html.contains("ResizeObserver"));
        assert!(html.contains("mcp_app_resize"));
    }
}
