// Sandboxed MCP App widgets (ui://) with strict iframe sandbox and postMessage host.
import { api } from '../core/api.js';
import { controls } from '../core/composer.js';
import { $, el, error, notice } from '../core/dom.js';
import { app, onSessionOpen } from '../core/state.js';
import { savePlanModes } from './sessions.js';

let appsVersion = 0;
const mountedFrames = new Set();

function parseResourcePayload(appDesc, resourceData) {
  const item = (resourceData?.contents || [])[0] || {};
  const text = typeof item.text === 'string' ? item.text : '';
  if (appDesc.kind === 'json' || String(item.mime_type || '').includes('mcp-app+json')) {
    try {
      return { kind: 'json', data: JSON.parse(text) };
    } catch {
      return { kind: 'text', text };
    }
  }
  return { kind: 'html', html: text };
}

function mountAppCard(appDesc, resourceData) {
  const card = el('div', 'mcp-app-card');
  const head = el('div', 'mcp-app-head');
  head.append(el('span', 'mcp-app-title', `⚡ ${appDesc.name}`), el('span', 'mcp-app-uri', appDesc.uri));

  const iframe = el('iframe', 'mcp-app-frame');
  iframe.setAttribute('sandbox', 'allow-scripts');
  iframe.src = '/api/mcp/apps/frame';
  iframe.title = appDesc.name;

  const entry = {
    iframe,
    server: appDesc.server,
    uri: appDesc.uri,
    defaultTool: (appDesc.tools || [])[0] || '',
    pendingApprovalIds: new Set(),
    renderPayload: {
      type: 'mcp_app_render',
      server: appDesc.server,
      uri: appDesc.uri,
      defaultTool: (appDesc.tools || [])[0] || '',
      ...parseResourcePayload(appDesc, resourceData),
    },
  };
  card.append(head, iframe);
  return { card, entry };
}

if (typeof window !== 'undefined') {
  window.addEventListener('message', async event => {
    const entry = [...mountedFrames].find(item => item.iframe.contentWindow === event.source);
    if (!entry) return;
    const msg = event.data;
    if (!msg || typeof msg !== 'object') return;
    if (msg.type === 'mcp_app_ready') {
      entry.iframe.contentWindow?.postMessage(entry.renderPayload, '*');
      return;
    }
    if (msg.type === 'mcp_app_action') {
      const tool = String(msg.tool || entry.defaultTool || '').trim();
      if (!tool) return;
      try {
        const args = msg.arguments && typeof msg.arguments === 'object' && !Array.isArray(msg.arguments)
          ? msg.arguments
          : {};
        const call = {
          server: entry.server,
          tool,
          arguments: args,
          session: app.selected,
          approval: $('approval-mode').value,
          plan_mode: app.planMode,
        };
        // The host goes by the chat's saved plan mode too.
        await savePlanModes();
        const res = await api('mcp/apps/call', call);
        if (res.status === 'awaiting_approval') {
          entry.pendingApprovalIds.add(res.approval_id);
          app.mcpAppApprovals = [
            ...app.mcpAppApprovals.filter(a => a.id !== res.approval_id),
            { id: res.approval_id, session_id: call.session, server: res.server, tool: res.tool, description: res.description },
          ];
          controls();
          entry.iframe.contentWindow?.postMessage({ type: 'mcp_app_result', ok: true, text: 'Awaiting approval…' }, '*');
          notice(`Approval needed for MCP App tool ${res.tool}`);
        } else {
          entry.iframe.contentWindow?.postMessage({ type: 'mcp_app_result', ok: !res.is_error, text: res.text || 'Done' }, '*');
        }
      } catch (e) {
        error(e.message);
        entry.iframe.contentWindow?.postMessage({ type: 'mcp_app_result', ok: false, text: e.message }, '*');
      }
    }
  });
}

export async function loadMcpApps() {
  if (!app.token) return;
  const version = ++appsVersion;
  try {
    const data = await api('mcp/apps');
    if (version !== appsVersion) return;
    const apps = Array.isArray(data?.apps) ? data.apps : [];
    if (!apps.length) {
      resetMcpApps();
      return;
    }
    const built = await Promise.all(apps.map(async item => {
      const resource = await api(`mcp/apps/resource?server=${encodeURIComponent(item.server)}&uri=${encodeURIComponent(item.uri)}`).catch(() => ({ contents: [] }));
      return mountAppCard(item, resource);
    }));
    if (version !== appsVersion) return;
    mountedFrames.clear();
    for (const item of built) mountedFrames.add(item.entry);
    const panel = $('mcp-apps-panel');
    panel.replaceChildren(...built.map(item => item.card));
    panel.hidden = false;
  } catch {
    if (version === appsVersion) resetMcpApps();
  }
}

export function notifyMcpAppApproval(target, allow, response, failure) {
  const targets = [...mountedFrames].filter(
    entry => entry.pendingApprovalIds.delete(target.id) || entry.server === target.server,
  );
  const result = response?.result;
  const payload = failure
    ? { type: 'mcp_app_result', ok: false, text: failure }
    : !allow || response?.status === 'denied'
      ? { type: 'mcp_app_result', ok: false, text: 'Denied' }
      : result
        ? { type: 'mcp_app_result', ok: !result.is_error, text: result.text || 'Done' }
        : { type: 'mcp_app_result', ok: true, text: 'Done' };
  for (const entry of targets) entry.iframe.contentWindow?.postMessage(payload, '*');
}

export function resetMcpApps() {
  appsVersion++;
  mountedFrames.clear();
  const panel = $('mcp-apps-panel');
  panel.replaceChildren();
  panel.hidden = true;
}

onSessionOpen(() => loadMcpApps());
