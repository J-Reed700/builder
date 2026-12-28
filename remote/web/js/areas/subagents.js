// Live subagent panel below the composer, /tasks modal, and child transcript viewer.
import { api } from '../core/api.js';
import { $, button, card, el, empty, error, fmtTokens, notice, setChildren, setText, tag } from '../core/dom.js';
import { prose } from '../core/markdown.js';
import { app } from '../core/state.js';

let currentChild = null, tasksVersion = 0, transcriptVersion = 0;
const subagentsCache = new WeakMap();

export function formatContext(used, windowSize) {
  if (windowSize > 0) return `${fmtTokens(used)}/${fmtTokens(windowSize)}`;
  return used > 0 ? fmtTokens(used) : '';
}

export function formatElapsed(ms) {
  const secs = Math.floor(ms / 1000);
  return secs < 60 ? `${secs}s` : `${Math.floor(secs / 60)}m ${String(secs % 60).padStart(2, '0')}s`;
}

export function isSubagentActive(status) {
  return status === 'running' || status === 'waiting_approval';
}

function rowMeta(item) {
  const parts = [];
  if (item.activity) parts.push(item.activity);
  parts.push(`${item.actions} ${item.actions === 1 ? 'action' : 'actions'}`);
  const ctx = formatContext(item.context_used, item.context_window);
  if (ctx) parts.push(ctx);
  if (item.elapsed_ms > 0) parts.push(formatElapsed(item.elapsed_ms));
  return parts.join(' · ');
}

export function renderSubagents() {
  const panel = $('subagents-panel'), list = $('subagents-list');
  const rows = app.subagents.filter(s => !app.selected || s.parent_id === app.selected);
  panel.hidden = !rows.length;
  const key = JSON.stringify(rows.map(item => [
    item.session_id, item.parent_id, item.call_id, item.description,
    item.status, item.activity, item.actions, item.context_used, item.context_window, item.elapsed_ms,
  ]));
  if (subagentsCache.get(list) === key) return;
  subagentsCache.set(list, key);
  for (const id of rowNodes.keys()) if (!rows.some(item => item.session_id === id)) rowNodes.delete(id);
  setChildren(list, rows.map(subagentRow));
}
// A running subagent's times change on every refresh, so its row is updated in
// place and its buttons stay put under a click (see `setChildren`).
const rowNodes = new Map();
function subagentRow(item) {
  if (!rowNodes.has(item.session_id)) {
    const row = el('div'), info = el('div', 'subagent-info'), actions = el('div', 'subagent-actions');
    const desc = el('strong', 'subagent-desc'), meta = el('span', 'subagent-meta');
    info.append(desc, meta); row.append(info, actions);
    rowNodes.set(item.session_id, { row, desc, meta, actions, inspect: button('Inspect', null, 'quiet'), stop: button('Stop', null, 'quiet danger') });
  }
  const { row, desc, meta, actions, inspect, stop } = rowNodes.get(item.session_id);
  row.className = `subagent-row status-${item.status}`;
  setText(desc, item.description); setText(meta, rowMeta(item));
  inspect.onclick = () => openSubagentTranscript(item.session_id, item);
  stop.onclick = () => stopSubagent(item.parent_id, item.call_id);
  setChildren(actions, isSubagentActive(item.status) ? [inspect, stop] : [inspect]);
  return row;
}

async function stopSubagent(parentId, subagentId) {
  try {
    const result = await api(`sessions/${encodeURIComponent(parentId)}/subagents/${encodeURIComponent(subagentId)}/stop`, {});
    // The host answers 200 either way; `stopped: false` means nothing matched.
    // Each caller shows the change its own way: the list reloads it.
    notice(result?.stopped === false ? 'That subagent is no longer running; nothing was stopped.' : 'Stop requested for subagent.');
  } catch (e) { error(e.message); }
}

export async function openTasks() {
  if (!app.selected) { notice('Open a chat to view its subagent tasks.'); return; }
  $('tasks-dialog').showModal();
  await loadTasks();
}

async function loadTasks() {
  const chatId = app.selected;
  if (!chatId) return;
  const version = ++tasksVersion, epoch = app.epoch;
  const list = $('tasks-list');
  list.replaceChildren(empty('Loading subagent tasks…'));
  try {
    // Tasks a host restart cut short are still saved as running until the host
    // looks for them. It cannot while the chat is busy; the list is right then.
    await api(`sessions/${encodeURIComponent(chatId)}/subagents/recover`, {}).catch(() => {});
    const { subagents } = await api(`sessions/${encodeURIComponent(chatId)}/subagents`);
    if (version !== tasksVersion || epoch !== app.epoch || !$('tasks-dialog').open) return;
    if (!subagents.length) { list.replaceChildren(empty('No subagent tasks in this chat yet.')); return; }
    list.replaceChildren(...subagents.map(item => {
      const tags = [tag(item.status.replace('_', ' ')), ...(item.model ? [tag(item.model)] : []), tag(rowMeta(item))];
      const actions = [button('Transcript', () => { $('tasks-dialog').close(); openSubagentTranscript(item.session_id, item); }, 'quiet')];
      if (isSubagentActive(item.status)) {
        actions.push(button('Stop', async () => { await stopSubagent(chatId, item.call_id); await loadTasks(); }, 'quiet danger'));
      }
      return card(item.description, tags, actions, item.error || item.summary || '');
    }));
  } catch (e) {
    if (version !== tasksVersion || epoch !== app.epoch) return;
    error(e.message); list.replaceChildren(empty('Could not load tasks.'));
  }
}

export async function openSubagentTranscript(sessionId, meta) {
  currentChild = { sessionId, meta };
  $('subagent-title').textContent = meta.description;
  $('subagent-meta').textContent = [meta.status.replace('_', ' '), meta.model, rowMeta(meta)].filter(Boolean).join(' · ');
  $('subagent-stop').hidden = !isSubagentActive(meta.status);
  $('subagent-dialog').showModal();
  await loadTranscript();
}

async function loadTranscript() {
  const child = currentChild;
  if (!child) return;
  const version = ++transcriptVersion, epoch = app.epoch;
  const body = $('subagent-messages');
  body.replaceChildren(empty('Loading transcript…'));
  try {
    const page = await api(`sessions/${encodeURIComponent(child.sessionId)}/messages`);
    if (version !== transcriptVersion || epoch !== app.epoch || currentChild?.sessionId !== child.sessionId) return;
    const items = page.entries.filter(e => e.message.role !== 'system');
    if (!items.length) { body.replaceChildren(empty('No messages recorded yet.')); return; }
    body.replaceChildren(...items.map(entry => {
      const msg = entry.message;
      const block = el('article', `message ${msg.role}`);
      block.append(el('div', 'role', msg.role));
      if (msg.content) block.append(prose(msg.content));
      if (msg.tool_calls?.length) {
        block.append(el('pre', 'tool-calls', msg.tool_calls.map(c => `${c.function.name}(${c.function.arguments})`).join('\n')));
      }
      return block;
    }));
  } catch (e) {
    if (version !== transcriptVersion || epoch !== app.epoch) return;
    error(e.message); body.replaceChildren(empty('Could not load transcript.'));
  }
}

export function resetSubagents() {
  tasksVersion++;
  transcriptVersion++;
  currentChild = null;
  subagentsCache.delete($('subagents-list'));
  $('subagents-panel').hidden = true;
  $('subagents-list').replaceChildren(); rowNodes.clear();
}

$('tasks-close').onclick = () => { tasksVersion++; $('tasks-dialog').close(); };
$('tasks-refresh').onclick = () => loadTasks();
$('subagent-close').onclick = () => { transcriptVersion++; currentChild = null; $('subagent-dialog').close(); };
$('subagent-refresh').onclick = () => loadTranscript();
$('subagent-stop').onclick = async () => {
  if (!currentChild || !app.selected) return;
  await stopSubagent(app.selected, currentChild.meta.call_id);
  $('subagent-stop').hidden = true;
};
$('subagent-message-form').onsubmit = async event => {
  event.preventDefault();
  if (!currentChild || !app.selected) return;
  const input = $('subagent-message-input'), message = input.value.trim();
  if (!message) return;
  input.disabled = true;
  try {
    await api(`sessions/${encodeURIComponent(app.selected)}/subagents/${encodeURIComponent(currentChild.sessionId)}/message`, { message });
    input.value = '';
    notice('Follow-up sent to subagent.');
  } catch (e) { error(e.message); }
  finally { input.disabled = false; }
};
