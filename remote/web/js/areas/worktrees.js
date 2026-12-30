// Multi-agent worktree swimlanes & Active Agents Control Center backed by GET /api/worktrees and /api/status.
import { api } from '../core/api.js';
import { $, button, el, empty, fmtTokens, setChildren, setText } from '../core/dom.js';
import { setInspector } from '../core/inspector.js';
import { app, onSessionOpen } from '../core/state.js';
import { loadChanges } from './changes.js';
import { formatPreciseElapsed, isSubagentActive, openSubagentTranscript, stopSubagent } from './subagents.js';

let worktreeVersion = 0, lanes = [], slotSummaries = [], controlCenterOpen = false;
const cardNodes = new Map();

function normalizedStatus(status) {
  return { waiting_approval: 'review', completed: 'ready' }[status] || status;
}

function statusText(status) {
  return {
    waiting_for_slot: 'Waiting for slot',
    running: 'Running',
    review: 'Review',
    ready: '✓ Ready',
    failed: 'Failed',
    stopped: 'Stopped',
  }[status] || status;
}

function controlStatusText(status) {
  const norm = normalizedStatus(status);
  return norm === 'running' ? 'Working' : statusText(norm);
}

function worktreeCard(wt) {
  if (!cardNodes.has(wt.id)) {
    const card = el('button', 'wt-card');
    card.type = 'button';
    const top = el('div', 'wt-card-top');
    const label = el('span', 'wt-card-label');
    const st = el('span', 'wt-card-status');
    const dot = el('span', 'pulse-dot');
    const stText = el('span');
    st.append(dot, stText);
    top.append(label, st);
    const meta = el('div', 'wt-card-meta');
    card.append(top, meta);
    cardNodes.set(wt.id, { card, label, st, dot, stText, meta });
  }
  const { card, label, st, dot, stText, meta } = cardNodes.get(wt.id);
  card.className = `wt-card${app.selectedWorktree === wt.id ? ' selected' : ''}`;
  card.dataset.wt = wt.id;
  setText(label, wt.label);
  st.setAttribute('data-status', wt.status);
  dot.hidden = !isSubagentActive(wt.status) && wt.status !== 'review';
  setText(stText, statusText(wt.status));
  const parts = [`${wt.files_changed} ${wt.files_changed === 1 ? 'file' : 'files'}`];
  if (wt.added || wt.removed) parts.push(`+${wt.added} -${wt.removed}`);
  if (wt.total_tokens) parts.push(`${fmtTokens(wt.total_tokens)} tok`);
  else if (wt.activity) parts.push(wt.activity);
  if (wt.status === 'waiting_for_slot') {
    if (wt.slot_limit > 0) parts.push(`${wt.slot_in_use ?? 0}/${wt.slot_limit} busy`);
    if (wt.wait_elapsed_ms > 0) parts.push(`wait ${formatPreciseElapsed(wt.wait_elapsed_ms)}`);
  } else if (wt.elapsed_ms > 0) {
    parts.push(formatPreciseElapsed(wt.elapsed_ms));
  }
  setText(meta, parts.join(' · '));
  card.onclick = () => {
    app.selectedWorktree = app.selectedWorktree === wt.id ? null : wt.id;
    renderWorktrees();
    setInspector(true, 'changes');
    loadChanges(app.selectedWorktree);
  };
  return card;
}

function mergedControlEntries() {
  const bySession = new Map();
  for (const sa of app.subagents) {
    if (!app.selected || sa.parent_id === app.selected) bySession.set(sa.session_id, sa);
  }
  const seen = new Set();
  const entries = lanes.map(lane => {
    const live = lane.session_id ? bySession.get(lane.session_id) : null;
    if (live) seen.add(live.session_id);
    return live ? { ...lane, ...live, id: lane.id, label: live.description, status: normalizedStatus(live.status) } : lane;
  });
  for (const sa of bySession.values()) {
    if (!seen.has(sa.session_id)) {
      entries.push({ ...sa, id: sa.session_id, label: sa.description, status: normalizedStatus(sa.status), files_changed: 0, added: 0, removed: 0 });
    }
  }
  return entries;
}

function computeSlotTotals(entries) {
  let inUse = 0, limit = 0, queued = 0;
  for (const s of slotSummaries) {
    inUse += s.in_use;
    limit += s.limit;
    queued += s.queued;
  }
  if (!slotSummaries.length) {
    inUse = entries.filter(e => e.status === 'running' || e.status === 'review').length;
    queued = entries.filter(e => e.status === 'waiting_for_slot').length;
    limit = entries.reduce((max, e) => Math.max(max, e.slot_limit || 0), 0) || inUse;
  }
  const totalTokens = entries.reduce((sum, e) => sum + (e.total_tokens || 0), 0);
  return { inUse, limit, queued, totalTokens };
}

function controlCenterRow(entry, totals) {
  const row = el('div', 'agent-cc-row');
  const main = el('div', 'agent-cc-main');
  const top = el('div', 'agent-cc-top');
  const norm = normalizedStatus(entry.status);
  const badge = el('span', 'agent-cc-badge');
  badge.setAttribute('data-status', norm);
  if (isSubagentActive(entry.status) || norm === 'review') badge.append(el('span', 'pulse-dot'));
  badge.append(el('span', '', controlStatusText(entry.status)));
  top.append(badge, el('strong', '', entry.label));
  if (entry.model) top.append(el('span', 'agent-cc-model', entry.model));

  const metaParts = [];
  if (norm === 'waiting_for_slot') {
    const cap = entry.slot_limit || totals.limit;
    if (cap > 0) metaParts.push(`${entry.slot_in_use ?? totals.inUse}/${cap} slots busy`);
    if (entry.queue_position) metaParts.push(`#${entry.queue_position}`);
    if (entry.wait_elapsed_ms > 0) metaParts.push(`wait ${formatPreciseElapsed(entry.wait_elapsed_ms)}`);
    if (entry.activity) metaParts.push(entry.activity);
  } else {
    if (entry.elapsed_ms > 0) metaParts.push(formatPreciseElapsed(entry.elapsed_ms));
    if (entry.total_tokens > 0) metaParts.push(`${fmtTokens(entry.total_tokens)} tok`);
    if (entry.activity || entry.summary) metaParts.push(entry.activity || entry.summary);
  }
  main.append(top, el('div', 'agent-cc-meta', metaParts.join(' · ') || 'Active'));

  const actions = el('div', 'agent-cc-actions');
  actions.append(button('Inspect', () => {
    if (entry.session_id && entry.parent_id) {
      openSubagentTranscript(entry.session_id, { ...entry, description: entry.label, call_id: entry.call_id, actions: entry.actions || 0 });
    } else {
      app.selectedWorktree = entry.id;
      renderWorktrees();
      setInspector(true, 'changes');
      loadChanges(entry.id);
    }
  }, 'quiet'));
  if (isSubagentActive(entry.status) && entry.parent_id) {
    actions.append(button('Stop', async () => {
      await stopSubagent(entry.parent_id, entry.call_id);
      await loadWorktrees();
    }, 'quiet danger'));
  }
  row.append(main, actions);
  return row;
}

export function renderWorktrees() {
  const strip = $('worktree-swimlanes');
  const badge = $('mc-worktrees-badge');
  const panel = $('agents-control-center');
  const entries = mergedControlEntries();
  const totals = computeSlotTotals(entries);
  const hasSlotTraffic = slotSummaries.length > 0 && (totals.inUse > 0 || totals.queued > 0);
  const hasWaiting = totals.queued > 0 || entries.some(e => e.status === 'waiting_for_slot');

  badge.hidden = !lanes.length && !entries.length && !hasSlotTraffic;
  if (badge.hidden) controlCenterOpen = false;
  badge.setAttribute('data-waiting', String(hasWaiting));
  badge.setAttribute('aria-expanded', String(controlCenterOpen));

  if (hasSlotTraffic) {
    const label = `${totals.inUse}/${totals.limit} slots` + (totals.queued > 0 ? ` · ${totals.queued} waiting` : '');
    setText($('mc-worktrees-count'), label);
  } else {
    setText($('mc-worktrees-count'), `${lanes.length} ${lanes.length === 1 ? 'Worktree' : 'Worktrees'} Live`);
  }

  strip.hidden = !lanes.length;
  for (const id of cardNodes.keys()) if (!lanes.some(wt => wt.id === id)) cardNodes.delete(id);
  if (!lanes.length) {
    strip.replaceChildren();
  } else {
    setChildren(strip, lanes.map(worktreeCard));
  }

  panel.hidden = !controlCenterOpen;
  if (controlCenterOpen) {
    setText($('agents-slot-summary'), `${totals.inUse} / ${totals.limit} slots busy · ${totals.queued} waiting · ${fmtTokens(totals.totalTokens)} tok`);
    $('agents-cc-list').replaceChildren(...(entries.length ? entries.map(e => controlCenterRow(e, totals)) : [empty('No active agents right now.')]));
  }
}

export async function loadWorktrees() {
  if (!app.token) return;
  const version = ++worktreeVersion;
  try {
    const query = app.selected ? `?session=${encodeURIComponent(app.selected)}` : '';
    const data = await api(`worktrees${query}`);
    if (version !== worktreeVersion) return;
    lanes = Array.isArray(data?.worktrees) ? data.worktrees : [];
    slotSummaries = Array.isArray(data?.slot_summary) ? data.slot_summary : [];
    renderWorktrees();
  } catch {
    if (version === worktreeVersion) resetWorktrees();
  }
}

export function resetWorktrees() {
  worktreeVersion++;
  lanes = [];
  slotSummaries = [];
  controlCenterOpen = false;
  app.selectedWorktree = null;
  renderWorktrees();
}

$('mc-worktrees-badge').onclick = () => {
  controlCenterOpen = !controlCenterOpen;
  renderWorktrees();
};
$('agents-cc-close').onclick = () => {
  controlCenterOpen = false;
  renderWorktrees();
};

onSessionOpen(() => loadWorktrees());
