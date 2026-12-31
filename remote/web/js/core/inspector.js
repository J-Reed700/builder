// The tabbed developer drawer: Activity (with context-window meter), Files, Changes, and Subagents.
import { $, el, empty, fmtTokens, folderLabel } from './dom.js';
import { active, app, folderOf, phaseLabel, state } from './state.js';

const TABS = ['activity', 'files', 'changes', 'subagents'];
const tabCallbacks = new Map();

export function onInspectorTab(tab, callback) {
  tabCallbacks.set(tab, callback);
}

export function setInspectorTab(tab) {
  if (!TABS.includes(tab)) return;
  app.inspectorTab = tab;
  for (const name of TABS) {
    const active = name === tab;
    $(`tab-${name}`).setAttribute('aria-selected', String(active));
    $(`panel-${name}`).hidden = !active;
  }
  if (app.inspectorOpen) tabCallbacks.get(tab)?.();
}

export function setInspector(open, tab) {
  app.inspectorOpen = open;
  $('app').setAttribute('data-inspector', String(open));
  $('inspector').hidden = !open;
  $('inspector-toggle').setAttribute('aria-expanded', String(open));
  if (tab) setInspectorTab(tab);
  else if (open) {
    renderInspector();
    tabCallbacks.get(app.inspectorTab)?.();
  }
}

export function describeToolCall(call) {
  const name = call.function.name;
  let args = {};
  try { args = JSON.parse(call.function.arguments || '{}') || {}; } catch { /* Keep the raw fallback. */ }
  const request = name === 'research' && args.request && typeof args.request === 'object' ? args.request : null;
  // These research operations run commands, so they read as shell, not as a read.
  const runsCommands = /^(verify|recheck|candidate_)/.test(request?.operation || '');
  const kind = runsCommands ? 'shell' : /^(write_file|edit_file|multi_edit|apply_patch)$/.test(name) ? 'write'
    : /^(shell|shell_bg|shell_stop|mcp__)/.test(name) ? 'shell'
    : /^(subagent|read_skill)$/.test(name) ? 'agent' : 'read';
  const verb = { read_file: 'read', list_files: 'list', search: 'search', code_search: 'code', write_file: 'write', edit_file: 'edit', multi_edit: 'edit', apply_patch: 'patch', shell: 'shell', shell_bg: 'bg', shell_logs: 'logs', shell_stop: 'stop', subagent: 'agent', read_skill: 'skill', todo_write: 'steps' }[name] || name.replace(/^mcp__/, 'mcp:');
  // Mirrors the host's `call_summary`: `research` nests its arguments under `request`.
  const detail = request && [request.criterion, request.query, request.command, request.claim, request.question, request.key, request.outcome].find(v => typeof v === 'string');
  const target = request ? [request.operation || '?', detail?.trim()].filter(Boolean).join(' · ') : args.path || args.key || args.command || args.query || args.pattern || args.description || args.name || args.id || '';
  const suffix = args.start_line ? `:${args.start_line}${args.end_line ? '-' + args.end_line : ''}` : '';
  return { name, kind, verb, target: String(target) + suffix };
}

export function toolVerb(desc) { const verb = el('span', 'tool-verb', desc.verb); verb.setAttribute('data-kind', desc.kind); return verb; }

function collectActivity() {
  const feed = [];
  for (const entry of app.items) {
    for (const call of entry.message.role === 'assistant' ? entry.message.tool_calls || [] : []) feed.push({ seq: entry.seq, ...describeToolCall(call) });
  }
  return feed;
}

// Between runs the server counts against the window the profile sets, without asking the model's
// server. The model list has what that server reports, and the last run what it used.
function idleContext(ctx, model, lastRun) {
  const reported = app.modelContextWindows.get(model) || 0;
  const window = ctx.window_known === false
    ? reported || lastRun?.window || 0
    : reported > 0 && ctx.window > 0 ? Math.min(ctx.window, reported) : (ctx.window || reported);
  return { ...ctx, window, reserved_output: Math.min(ctx.reserved_output || 0, Math.floor(window / 4)) };
}

function renderContextMeter(ctx, usage) {
  const meter = $('context-meter');
  let used, win, pct, level;
  if (ctx && ctx.window > 0) {
    win = ctx.window;
    used = (ctx.conversation || 0) + (ctx.images || 0) + (ctx.overhead || 0) + (ctx.reserved_output || 0);
    pct = Math.floor((used * 100) / win);
    const compactAt = ctx.compact_at_percent ?? 80;
    const threshold = Math.floor((win * compactAt) / 100);
    level = (threshold > 0 && used >= threshold) ? 'crit'
      : pct >= Math.max(0, compactAt - 15) ? 'warn' : 'ok';
  } else {
    used = usage?.prompt_tokens;
    const activeModel = app.info?.model || $('model').value;
    win = app.modelContextWindows.get(activeModel) || 0;
    if (used == null || win <= 0) {
      meter.hidden = true;
      return;
    }
    pct = Math.round((used / win) * 100);
    level = pct >= 90 ? 'crit' : pct >= 70 ? 'warn' : 'ok';
  }
  meter.hidden = false;
  $('context-label').textContent = `${fmtTokens(used)} / ${fmtTokens(win)} (${pct}%)`;
  const fill = $('context-fill');
  if (fill.style) fill.style.width = `${Math.min(100, pct)}%`;
  fill.setAttribute('data-level', level);
}

const inspectorCache = new WeakMap();
export function renderInspector() {
  const feed = collectActivity(), s = state();
  const rows = [
    ['Folder', folderLabel(folderOf())], ['Profile', app.info?.profile || $('profile').value || '—'],
    ['Status', phaseLabel(s.phase)], ['Messages', String(app.items.length)],
  ];
  if (app.info?.model) rows.push(['Model', app.info.model]);
  if (app.planMode) rows.push(['Mode', 'Plan (read-only)']);
  const u = s.usage;
  if (u) {
    if (u.prompt_tokens != null) rows.push(['Prompt', `${fmtTokens(u.prompt_tokens)} tokens`]);
    if (u.completion_tokens != null) rows.push(['Output', `${fmtTokens(u.completion_tokens)} tokens`]);
    if (u.prompt_tokens > 0 && u.cached_tokens != null) rows.push(['Cached', `${Math.round((u.cached_tokens / u.prompt_tokens) * 100)}%`]);
    if (u.tok_per_sec > 0) rows.push(['Speed', `${Number(u.tok_per_sec).toFixed(1)} tok/s`]);
  }
  const activeModel = app.info?.model || $('model').value;
  const liveRun = active(s) || s.phase === 'maintaining';
  const idleCtx = app.info?.context && idleContext(app.info.context, activeModel, s.context);
  const liveCtx = liveRun ? (s.context || idleCtx) : (idleCtx || s.context);
  const legacyLive = !s.context && u?.prompt_tokens != null && (app.modelContextWindows.get(activeModel) || 0) > 0;
  renderContextMeter(legacyLive ? null : liveCtx, u);
  const list = s.todos || app.info?.todos || [], recent = feed.slice(-40).reverse();
  const panel = $('inspector'), key = JSON.stringify([feed.length, rows, list, recent]);
  if (inspectorCache.get(panel) === key) return;
  inspectorCache.set(panel, key);
  $('inspector-badge').textContent = String(feed.length); $('inspector-badge').hidden = !feed.length;
  $('inspector-tools-count').textContent = `${feed.length} calls`;
  $('inspector-meta').replaceChildren(...rows.flatMap(([k, v]) => { const dd = el('dd', '', v); dd.title = v; return [el('dt', '', k), dd]; }));
  $('inspector-steps-card').hidden = !list.length;
  $('inspector-steps-count').textContent = `${list.filter(t => t.status === 'completed').length}/${list.length}`;
  $('inspector-steps').replaceChildren(...list.map(t => el('li', t.status, t.content)));
  const buttons = recent.map(item => {
    const button = el('button', 'activity-item'); button.type = 'button';
    button.append(toolVerb(item), el('span', 'tool-target', item.target || item.name));
    button.onclick = () => $('messages').querySelector(`article[data-seq="${item.seq}"]`)?.scrollIntoView?.({ behavior: 'smooth', block: 'center' });
    return button;
  });
  $('inspector-activity').replaceChildren(...(buttons.length ? buttons : [empty('No tool activity in this conversation yet.')]));
}

for (const name of TABS) {
  $(`tab-${name}`).onclick = () => setInspectorTab(name);
}
$('inspector-toggle').onclick = () => setInspector(!app.inspectorOpen);
$('inspector-close').onclick = () => setInspector(false);
