// What the subagents of the open chat are doing: a card for each one that works in a worktree of its own, and a panel with all of them.
import { api } from '../core/api.js';
import { $, button, el, empty, fmtTokens, setChildren, setText } from '../core/dom.js';
import { setInspector } from '../core/inspector.js';
import { app, onSessionOpen } from '../core/state.js';
import { loadChanges } from './changes.js';
import { formatPreciseElapsed, isSubagentActive, openSubagentTranscript, stopSubagent } from './subagents.js';

const STATUS = {
  waiting_for_slot: 'Waiting for slot',
  running: 'Working',
  waiting_approval: 'Needs approval',
  failed: 'Failed',
  stopped: 'Stopped',
};

let panelOpen = false, loading = false, again = false;
// How much each worktree has changed, by its subagent's session.
const changes = new Map();
const cardNodes = new Map(), rowNodes = new Map();

const subagents = () => app.subagents.filter(s => s.parent_id === app.selected);
// A worktree exists only while its subagent works.
const inWorktrees = () => subagents().filter(s => s.isolation === 'worktree' && isSubagentActive(s.status));

function statusBadge(className) {
  const node = el('span', className), dot = el('span', 'pulse-dot'), text = el('span');
  node.append(dot, text);
  return { node, dot, text };
}

function setStatus({ node, dot, text }, status) {
  node.setAttribute('data-status', status);
  dot.hidden = !isSubagentActive(status);
  setText(text, STATUS[status] || status);
}

function progress(item) {
  const parts = [];
  if (item.status === 'waiting_for_slot') {
    if (item.slot_limit > 0) parts.push(`${item.slot_in_use ?? 0}/${item.slot_limit} slots busy`);
    if (item.queue_position) parts.push(`#${item.queue_position}`);
    if (item.wait_elapsed_ms > 0) parts.push(`wait ${formatPreciseElapsed(item.wait_elapsed_ms)}`);
    return parts;
  }
  if (item.elapsed_ms > 0) parts.push(formatPreciseElapsed(item.elapsed_ms));
  if (item.total_tokens > 0) parts.push(`${fmtTokens(item.total_tokens)} tok`);
  if (item.activity) parts.push(item.activity);
  return parts;
}

function worktreeCard(item) {
  const id = item.session_id;
  if (!cardNodes.has(id)) {
    const card = el('button'), top = el('div', 'wt-card-top'), label = el('span', 'wt-card-label');
    const status = statusBadge('wt-card-status'), meta = el('div', 'wt-card-meta');
    card.type = 'button';
    top.append(label, status.node);
    card.append(top, meta);
    card.onclick = () => {
      app.selectedWorktree = app.selectedWorktree === id ? null : id;
      renderWorktrees();
      setInspector(true, 'changes');
      loadChanges(app.selectedWorktree);
    };
    cardNodes.set(id, { card, label, status, meta });
  }
  const { card, label, status, meta } = cardNodes.get(id);
  card.className = `wt-card${app.selectedWorktree === id ? ' selected' : ''}`;
  setText(label, item.description);
  setStatus(status, item.status);
  const { files = 0, added = 0, removed = 0 } = changes.get(id) || {};
  const counts = files ? [`${files} ${files === 1 ? 'file' : 'files'} · +${added} -${removed}`] : [];
  setText(meta, [...counts, ...progress(item)].join(' · '));
  return card;
}

// Kept from one refresh to the next, so that a button stays put under a click.
function agentRow(item) {
  if (!rowNodes.has(item.session_id)) {
    const row = el('div', 'agent-cc-row'), main = el('div', 'agent-cc-main'), top = el('div', 'agent-cc-top');
    const status = statusBadge('agent-cc-badge'), label = el('strong'), model = el('span', 'agent-cc-model');
    const meta = el('div', 'agent-cc-meta'), actions = el('div', 'agent-cc-actions');
    top.append(status.node, label, model);
    main.append(top, meta);
    row.append(main, actions);
    rowNodes.set(item.session_id, { row, status, label, model, meta, actions, inspect: button('Inspect', null, 'quiet'), stop: button('Stop', null, 'quiet danger') });
  }
  const { row, status, label, model, meta, actions, inspect, stop } = rowNodes.get(item.session_id);
  setStatus(status, item.status);
  setText(label, item.description);
  setText(model, item.model); model.hidden = !item.model;
  setText(meta, progress(item).join(' · '));
  inspect.onclick = () => openSubagentTranscript(item.session_id, item);
  stop.onclick = () => stopSubagent(item.parent_id, item.call_id);
  setChildren(actions, isSubagentActive(item.status) ? [inspect, stop] : [inspect]);
  return row;
}

function forget(map, items) {
  for (const id of map.keys()) if (!items.some(item => item.session_id === id)) map.delete(id);
}

export function renderWorktrees() {
  const items = subagents(), cards = inWorktrees();
  const total = key => app.subagentSlots.reduce((sum, slots) => sum + slots[key], 0);
  const busy = total('in_use'), limit = total('limit'), queued = total('queued');
  const waiting = queued ? ` · ${queued} waiting` : '';

  // The slots are the host's: another chat's subagents can hold them.
  const badge = $('mc-worktrees-badge');
  badge.hidden = !items.length && !busy && !queued;
  if (badge.hidden) panelOpen = false;
  badge.setAttribute('data-waiting', String(queued > 0));
  badge.setAttribute('aria-expanded', String(panelOpen));
  setText($('mc-worktrees-count'), limit ? `${busy}/${limit} slots${waiting}` : `${items.length} ${items.length === 1 ? 'subagent' : 'subagents'}`);

  for (const map of [changes, cardNodes]) forget(map, cards);
  if (!cards.some(item => item.session_id === app.selectedWorktree)) app.selectedWorktree = null;
  $('worktree-swimlanes').hidden = !cards.length;
  setChildren($('worktree-swimlanes'), cards.map(worktreeCard));

  forget(rowNodes, items);
  $('agents-control-center').hidden = !panelOpen;
  const tokens = items.reduce((sum, item) => sum + item.total_tokens, 0);
  setText($('agents-slot-summary'), [limit ? `${busy} / ${limit} slots busy${waiting}` : '', `${fmtTokens(tokens)} tok`].filter(Boolean).join(' · '));
  setChildren($('agents-cc-list'), items.length ? items.map(agentRow) : [empty('No subagents are working for this chat.')]);
}

/** Count the changes in the worktrees again. The host runs git for each one,
 * so there is one request at a time, and none without a worktree. */
export async function loadWorktrees() {
  again = true;
  if (loading) return;
  loading = true;
  while (again && app.token && inWorktrees().length) {
    again = false;
    try {
      const { worktrees } = await api(`worktrees?session=${encodeURIComponent(app.selected)}`);
      for (const worktree of worktrees) changes.set(worktree.session_id, worktree.changes);
      renderWorktrees();
    } catch { /* The last counts stay, and the subagent's next step asks again. */ }
  }
  loading = false;
}

export function resetWorktrees() {
  panelOpen = false;
  app.selectedWorktree = null;
  renderWorktrees();
}

$('mc-worktrees-badge').onclick = () => { panelOpen = !panelOpen; renderWorktrees(); };
$('agents-cc-close').onclick = () => { panelOpen = false; renderWorktrees(); };

onSessionOpen(() => { renderWorktrees(); loadWorktrees(); });
