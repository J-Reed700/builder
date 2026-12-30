//! Sandboxed MCP App widgets over the remote API:
//! - `GET /api/mcp/apps`
//! - `GET /api/mcp/apps/resource?server=<name>&uri=<ui://...>`
//! - `GET /api/mcp/apps/frame` (static, unauthenticated, token-free sandbox shell)
//! - `POST /api/mcp/apps/call` (approval-gated tool invocation)

use super::{
    Shared, auth::problem, catalog::scoped_session, error::ApiError, execution::run_approval,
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
use builder_core::domain::session::SessionStateRepository;
use builder_store::Store;
use builder_tools::{
    Action,
    extensions::mcp::{McpManager, validate_server_name},
    security::{permission_rules::ToolRuleMatcher, redact::redact_secrets},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;

const MAX_RESOURCE_BYTES: usize = 128 * 1024;
const MAX_PENDING_MCP_APPROVALS: usize = 32;
const APPROVAL_TTL: Duration = Duration::from_secs(120);
/// The page and the gateway give up on a request after 12 seconds, so a tool
/// that takes longer has to be reported before that.
const MCP_CALL_TIMEOUT: Duration = Duration::from_secs(9);

pub(super) struct McpAppApprovalPending {
    pub id: String,
    pub session_id: Option<String>,
    pub server: String,
    pub tool: String,
    pub description: String,
    pub arguments: Value,
    pub created_at: Instant,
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
    font-family: ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif;
    background: #0b0d12;
    color: #eef2ff;
  }
  * { box-sizing: border-box; }
  body { margin: 0; padding: 10px; background: #0b0d12; color: #eef2ff; font-size: 12.5px; line-height: 1.5; }
  #app-root { width: 100%; }
  button {
    cursor: pointer; border: 1px solid rgba(255,255,255,0.14); border-radius: 8px;
    background: #1a202e; color: #eef2ff; padding: 5px 10px; font: inherit;
  }
  button:hover { background: #22293a; border-color: #6c8cff; }
  pre { margin: 6px 0 0; padding: 8px; border-radius: 8px; background: #090b10; overflow: auto; font-size: 11.5px; }
  .muted { color: #8b95ad; }
</style>
</head>
<body>
<div id="app-root" class="muted">Waiting for MCP App payload…</div>
<script>
(function () {
  var root = document.getElementById('app-root');
  var currentApp = null;
  var innerFrame = null;
  function sendToHost(payload) {
    if (window.parent && window.parent !== window) {
      window.parent.postMessage(payload, '*');
    }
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
      item.style.display = 'flex';
      item.style.justifyContent = 'space-between';
      item.style.alignItems = 'center';
      item.style.gap = '8px';
      item.style.marginTop = '6px';
      item.style.padding = '6px 8px';
      item.style.border = '1px solid rgba(255,255,255,0.09)';
      item.style.borderRadius = '8px';
      item.style.background = '#141822';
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
  }
  window.addEventListener('message', function (event) {
    if (innerFrame && event.source === innerFrame.contentWindow) {
      var innerMsg = event.data;
      if (!innerMsg || typeof innerMsg !== 'object' || innerMsg.type !== 'mcp_app_action') return;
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
    if (msg.type === 'mcp_app_render') {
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
        clearNode(root);
        root.appendChild(frame);
        innerFrame = frame;
      } else {
        clearNode(root);
        root.className = '';
        var pre = document.createElement('pre');
        pre.textContent = String(msg.text || '');
        root.appendChild(pre);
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
    }
  });
  sendToHost({ type: 'mcp_app_ready' });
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

/// The host's MCP servers, started again when `mcp.json` or the folder's trust
/// has changed what they are.
async fn get_mcp_manager(shared: &Shared) -> Result<Arc<McpManager>, ApiError> {
    let config = Config::load(&shared.options.config_home)?;
    let gate = Gate::read(&shared.options.workspace, &config.trusted_workspaces)?;
    let current = McpManager::from_paths(
        Some(&shared.options.config_home),
        &shared.options.workspace,
        gate.honored(MCP_FILE),
    )?;

    let mut slot = shared.mcp_manager.lock().await;
    if let Some(running) = slot.as_ref()
        && running.config() == current.config()
    {
        return Ok(Arc::clone(running));
    }
    if let Some(old) = slot.take() {
        old.shutdown_all().await;
    }
    Ok(Arc::clone(slot.insert(Arc::new(current))))
}

async fn list_apps(State(shared): State<Arc<Shared>>) -> Response {
    let manager = match get_mcp_manager(&shared).await {
        Ok(manager) => manager,
        Err(error) => return error.into_response(),
    };
    if !manager.has_enabled_servers() {
        return Json(json!({ "apps": [], "errors": [] })).into_response();
    }

    let (resources, mut errors) = manager.discover_ui_apps().await;
    // The links between tools and apps come with each server's list of tools.
    let servers: BTreeSet<&str> = resources.iter().map(|app| app.server.as_str()).collect();
    for server in servers {
        if let Err(error) = manager.list_tools(server).await {
            errors.push((server.to_owned(), format!("{error:#}")));
        }
    }
    let tool_links = manager.ui_tool_links().await;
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
        .map(|(server, msg)| json!({ "server": server, "error": redact_secrets(&msg) }))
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
    let manager = match get_mcp_manager(&shared).await {
        Ok(manager) => manager,
        Err(error) => return error.into_response(),
    };
    let contents = match manager.read_resource(&query.server, uri).await {
        Ok(contents) => contents,
        Err(error) => {
            return ApiError::conflict(redact_secrets(&format!("{error:#}")).into_owned())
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

/// What the permissions of the chat say about a widget's tool call.
fn decide(
    shared: &Shared,
    session: Option<&str>,
    mode: ApprovalMode,
    action: &Action,
) -> Result<PolicyDecision, ApiError> {
    let store = Store::open(&shared.options.home)?;
    let mut workspace = shared.options.workspace.clone();
    if let Some(id) = session {
        workspace = scoped_session(&store, &shared.options, id)?.workspace;
        if store.approval(id)?.is_some_and(|saved| saved.locked) {
            return Ok(PolicyDecision::Deny);
        }
    }
    let workspace = dunce::canonicalize(workspace)?;
    let config = Config::load(&shared.options.config_home)?;
    let gate = Gate::read(&workspace, &config.trusted_workspaces)?;
    let (stack, _) = builder_app::bootstrap::startup::open_stack(
        &config,
        &gate,
        shared.options.profile.as_deref(),
    )?;
    let permissions = &stack.config().permissions;
    let listed = |entries: &[String]| {
        ToolRuleMatcher::from_entries(entries)
            .matches(action, Some(&workspace))
            .is_some()
    };
    if listed(&permissions.deny_tools) {
        return Ok(PolicyDecision::Deny);
    }
    let decision = match session {
        Some(id) => locked(&shared.policy(id, permissions)).evaluate(mode, action),
        None => PermissionPolicy::from_config(permissions)
            .with_workspace_root(workspace.clone())
            .evaluate(mode, action),
    };
    if decision == PolicyDecision::Allow && listed(&permissions.ask_tools) {
        return Ok(PolicyDecision::Prompt);
    }
    Ok(decision)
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
    if body.plan_mode {
        return problem(
            StatusCode::FORBIDDEN,
            "MCP app tool calls are disabled in plan mode",
        );
    }

    let action = Action::McpTool {
        name: format!("mcp__{}__{tool}", body.server),
        arguments: arguments.clone(),
    };
    let description = action.description();
    let shared_for_check = Arc::clone(&shared);
    let session = body.session.clone();
    let decision = tokio::task::spawn_blocking(move || {
        decide(&shared_for_check, session.as_deref(), mode, &action)
    })
    .await;
    let decision = match decision {
        Ok(Ok(decision)) => decision,
        Ok(Err(error)) => return error.into_response(),
        Err(_) => return problem(StatusCode::INTERNAL_SERVER_ERROR, "Policy check failed"),
    };

    match decision {
        PolicyDecision::Deny => problem(StatusCode::FORBIDDEN, "MCP app tool call is denied"),
        PolicyDecision::Prompt => {
            let approval_id = Uuid::new_v4().to_string();
            {
                let mut map = locked(&shared.mcp_app_approvals);
                let now = Instant::now();
                map.retain(|_, pending| now.duration_since(pending.created_at) < APPROVAL_TTL);
                if map.len() >= MAX_PENDING_MCP_APPROVALS {
                    return problem(
                        StatusCode::TOO_MANY_REQUESTS,
                        "Too many pending MCP app approvals",
                    );
                }
                map.insert(
                    approval_id.clone(),
                    McpAppApprovalPending {
                        id: approval_id.clone(),
                        session_id: body.session,
                        server: body.server.clone(),
                        tool: tool.clone(),
                        description: description.clone(),
                        arguments,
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
                    "server": body.server,
                    "tool": tool,
                    "description": description,
                })),
            )
                .into_response()
        }
        PolicyDecision::Allow => match run_tool(&shared, &body.server, &tool, arguments).await {
            Ok(result) => Json(result).into_response(),
            Err(error) => error.into_response(),
        },
    }
}

async fn run_tool(
    shared: &Shared,
    server: &str,
    tool: &str,
    arguments: Value,
) -> Result<Value, ApiError> {
    let manager = get_mcp_manager(shared).await?;
    let output = tokio::time::timeout(MCP_CALL_TIMEOUT, manager.call_tool(server, tool, arguments))
        .await
        .map_err(|_| {
            ApiError::timed_out(format!(
                "The tool took longer than the {} seconds a widget may wait. It may still finish.",
                MCP_CALL_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|error| ApiError::conflict(redact_secrets(&format!("{error:#}"))))?;
    Ok(json!({
        "status": "completed",
        "server": server,
        "tool": tool,
        "text": redact_secrets(&output.text),
        "is_error": output.is_error,
        "spilled_path": output.spilled_path,
    }))
}

/// An answer to `POST /api/approval`, of which only these fields matter to a
/// widget's call: it is approved once, so it has no scope.
#[derive(Deserialize)]
struct McpApprovalReply {
    approval_id: String,
    allow: bool,
}

pub(super) fn pending_approvals(shared: &Shared) -> Vec<Value> {
    let mut map = locked(&shared.mcp_app_approvals);
    let now = Instant::now();
    map.retain(|_, pending| now.duration_since(pending.created_at) < APPROVAL_TTL);
    map.values()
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

pub(super) async fn try_answer_approval(shared: &Arc<Shared>, raw_body: &[u8]) -> Option<Response> {
    let parsed: McpApprovalReply = serde_json::from_slice(raw_body).ok()?;
    let pending = {
        let mut map = locked(&shared.mcp_app_approvals);
        let now = Instant::now();
        map.retain(|_, item| now.duration_since(item.created_at) < APPROVAL_TTL);
        map.remove(&parsed.approval_id)?
    };
    shared.notify_event();

    if !parsed.allow {
        return Some(Json(json!({ "accepted": true, "status": "denied" })).into_response());
    }

    let result = run_tool(shared, &pending.server, &pending.tool, pending.arguments).await;
    Some(match result {
        Ok(result) => Json(json!({ "accepted": true, "status": "completed", "result": result }))
            .into_response(),
        Err(error) => error.into_response(),
    })
}
