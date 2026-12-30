//! Sandboxed MCP App widgets over the remote API:
//! - `GET /api/mcp/apps`
//! - `GET /api/mcp/apps/resource?server=<name>&uri=<ui://...>`
//! - `GET /api/mcp/apps/frame` (static, unauthenticated, token-free sandbox shell)
//! - `POST /api/mcp/apps/call` (approval-gated tool invocation)

use super::{Shared, auth::problem, catalog::scoped_session, error::ApiError, locked};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use builder_app::agent::{
    ApprovalMode,
    permissions::{ApprovalChoice, PolicyDecision},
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
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;

const MAX_RESOURCE_BYTES: usize = 128 * 1024;
const MAX_PENDING_MCP_APPROVALS: usize = 32;
const APPROVAL_TTL: Duration = Duration::from_secs(120);
const MCP_CALL_TIMEOUT: Duration = Duration::from_secs(9);

pub(super) struct CachedMcpManager {
    manager: Arc<McpManager>,
    trusted: bool,
}

impl CachedMcpManager {
    pub(super) async fn shutdown(&self) {
        self.manager.shutdown_all().await;
    }
}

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
<title>Builder MCP App</title>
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

async fn get_mcp_manager(shared: &Arc<Shared>) -> Result<Arc<McpManager>, ApiError> {
    let config = Config::load(&shared.options.config_home)?;
    let gate = Gate::read(&shared.options.workspace, &config.trusted_workspaces)?;
    let is_trusted = gate.is_trusted();

    let mut slot = shared.mcp_manager.lock().await;
    if let Some(cached) = slot.as_ref()
        && cached.trusted == is_trusted
    {
        return Ok(Arc::clone(&cached.manager));
    }
    if let Some(old) = slot.take() {
        old.shutdown().await;
    }

    let manager = Arc::new(McpManager::from_paths(
        Some(&shared.options.config_home),
        &shared.options.workspace,
        gate.honored(MCP_FILE),
    )?);
    *slot = Some(CachedMcpManager {
        manager: Arc::clone(&manager),
        trusted: is_trusted,
    });
    Ok(manager)
}

async fn list_apps(State(shared): State<Arc<Shared>>) -> Response {
    let manager = match get_mcp_manager(&shared).await {
        Ok(manager) => manager,
        Err(error) => return error.into_response(),
    };
    if !manager.has_enabled_servers() {
        return Json(json!({ "apps": [], "errors": [] })).into_response();
    }

    let (resources, errors) = manager.discover_ui_apps().await;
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
    if shared.options.approval == ApprovalMode::ReadOnly {
        return problem(
            StatusCode::FORBIDDEN,
            "MCP app tool calls are disabled in read-only mode",
        );
    }

    let shared_for_check = Arc::clone(&shared);
    let session_opt = body.session.clone();
    let server_name = body.server.clone();
    let tool_name = tool.clone();
    let args_clone = arguments.clone();

    let decision =
        tokio::task::spawn_blocking(move || -> Result<(PolicyDecision, String), ApiError> {
            let store = Store::open(&shared_for_check.options.home)?;
            if let Some(ref sid) = session_opt {
                scoped_session(&store, &shared_for_check.options, sid)?;
                if SessionStateRepository::approval(&store, sid)?.is_some_and(|saved| saved.locked)
                {
                    return Err(ApiError::forbidden(
                        "MCP app tool calls are disabled in a read-only session",
                    ));
                }
            }
            let config = Config::load(&shared_for_check.options.config_home)?;
            let gate = Gate::read(
                &shared_for_check.options.workspace,
                &config.trusted_workspaces,
            )?;
            let (stack, _) = builder_app::bootstrap::startup::open_stack(
                &config,
                &gate,
                shared_for_check.options.profile.as_deref(),
            )?;
            let permissions = &stack.config().permissions;
            let canonical_ws = dunce::canonicalize(&shared_for_check.options.workspace)
                .unwrap_or_else(|_| shared_for_check.options.workspace.clone());
            let action = Action::McpTool {
                name: format!("mcp__{server_name}__{tool_name}"),
                arguments: args_clone,
            };
            if ToolRuleMatcher::from_entries(&permissions.deny_tools)
                .matches(&action, Some(&canonical_ws))
                .is_some()
            {
                return Err(ApiError::forbidden(
                    "MCP tool is denied by permissions policy",
                ));
            }
            let ask_forced = ToolRuleMatcher::from_entries(&permissions.ask_tools)
                .matches(&action, Some(&canonical_ws))
                .is_some();
            let eval = if let Some(ref sid) = session_opt {
                let policy = shared_for_check.policy(sid, permissions);
                locked(&policy).evaluate(shared_for_check.options.approval, &action)
            } else {
                builder_app::agent::permissions::PermissionPolicy::from_config(permissions)
                    .with_workspace_root(canonical_ws)
                    .evaluate(shared_for_check.options.approval, &action)
            };
            let decision = if ask_forced && eval == PolicyDecision::Allow {
                PolicyDecision::Prompt
            } else {
                eval
            };
            Ok((decision, action.description()))
        })
        .await;

    let (decision, description) = match decision {
        Ok(Ok(pair)) => pair,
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
        PolicyDecision::Allow => execute_mcp_call(&shared, &body.server, &tool, arguments).await,
    }
}

async fn execute_mcp_call(
    shared: &Arc<Shared>,
    server: &str,
    tool: &str,
    arguments: Value,
) -> Response {
    let manager = match get_mcp_manager(shared).await {
        Ok(manager) => manager,
        Err(error) => return error.into_response(),
    };
    let outcome =
        tokio::time::timeout(MCP_CALL_TIMEOUT, manager.call_tool(server, tool, arguments)).await;
    match outcome {
        Ok(Ok(output)) => Json(json!({
            "status": "completed",
            "server": server,
            "tool": tool,
            "text": redact_secrets(&output.text),
            "is_error": output.is_error,
            "spilled_path": output.spilled_path,
        }))
        .into_response(),
        Ok(Err(error)) => {
            ApiError::conflict(redact_secrets(&format!("{error:#}")).into_owned()).into_response()
        }
        Err(_) => problem(StatusCode::GATEWAY_TIMEOUT, "MCP app tool call timed out"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpApprovalReply {
    #[allow(dead_code)]
    #[serde(default)]
    run_id: String,
    approval_id: String,
    allow: bool,
    #[serde(default)]
    scope: Option<String>,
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

    if parsed.scope.as_deref() == Some("grant")
        && let Some(sid) = pending.session_id.clone()
    {
        let shared_for_grant = Arc::clone(shared);
        let server_name = pending.server.clone();
        let tool_name = pending.tool.clone();
        let args_clone = pending.arguments.clone();
        let _ = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let config = Config::load(&shared_for_grant.options.config_home)?;
            let gate = Gate::read(
                &shared_for_grant.options.workspace,
                &config.trusted_workspaces,
            )?;
            let (stack, _) = builder_app::bootstrap::startup::open_stack(
                &config,
                &gate,
                shared_for_grant.options.profile.as_deref(),
            )?;
            let action = Action::McpTool {
                name: format!("mcp__{server_name}__{tool_name}"),
                arguments: args_clone,
            };
            let policy = shared_for_grant.policy(&sid, &stack.config().permissions);
            locked(&policy).ask_with(&action, |_, _| ApprovalChoice::Always);
            Ok(())
        })
        .await;
    }

    let manager = match get_mcp_manager(shared).await {
        Ok(manager) => manager,
        Err(error) => return Some(error.into_response()),
    };
    let outcome = tokio::time::timeout(
        MCP_CALL_TIMEOUT,
        manager.call_tool(&pending.server, &pending.tool, pending.arguments),
    )
    .await;
    Some(match outcome {
        Ok(Ok(output)) => Json(json!({
            "accepted": true,
            "status": "completed",
            "result": {
                "server": pending.server,
                "tool": pending.tool,
                "text": redact_secrets(&output.text),
                "is_error": output.is_error,
                "spilled_path": output.spilled_path,
            }
        }))
        .into_response(),
        Ok(Err(error)) => {
            ApiError::conflict(redact_secrets(&format!("{error:#}")).into_owned()).into_response()
        }
        Err(_) => problem(StatusCode::GATEWAY_TIMEOUT, "MCP app tool call timed out"),
    })
}
