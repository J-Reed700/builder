// The chat list (date-grouped with hover quick actions), and opening a chat.
import { api } from '../core/api.js';
import { autoGrowPrompt, controls, drafts, renderDiffComments, saveDraft } from '../core/composer.js';
import { $, el, error, guard, notice, setChildren, setText } from '../core/dom.js';
import { setDrawer } from '../core/drawer.js';
import { icon } from '../core/icons.js';
import { setInspectorTab } from '../core/inspector.js';
import { resetChanges } from './changes.js';
import { renderAttachments, resetDrawerFiles } from './files.js';
import { syncComposerModels } from './models.js';
import { active, app, draftKey, notifySessionOpen, phaseLabel } from '../core/state.js';
import { history, renderMessages, scrollToEnd } from './transcript.js';

let listVersion = 0, nextSessions = null, searchTimer, sessionActionHandler = null;
const sessionsCache = new WeakMap();
// Each chat keeps its row and button from one redraw to the next (see `setChildren`).
const rowNodes = new Map();

export function onSessionAction(handler) { sessionActionHandler = handler; }

function parseTimestamp(raw) {
  if (typeof raw === 'number' && raw > 0) return new Date(raw > 1e12 ? raw : raw * 1000);
  if (typeof raw !== 'string' || !raw.trim()) return null;
  const normalized = /^\d{4}-\d{2}-\d{2} \d{2}:\d{2}/.test(raw) ? raw.replace(' ', 'T') + 'Z' : raw;
  const date = new Date(normalized);
  return Number.isNaN(date.getTime()) ? null : date;
}

function dateBucket(raw) {
  const date = parseTimestamp(raw);
  if (!date) return null;
  const now = new Date();
  const startToday = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
  const startDay = new Date(date.getFullYear(), date.getMonth(), date.getDate()).getTime();
  const diffDays = Math.round((startToday - startDay) / 86400000);
  if (diffDays <= 0) return 'Today';
  if (diffDays === 1) return 'Yesterday';
  return 'Older';
}

function sessionRow(id) {
  if (!rowNodes.has(id)) {
    const row = el('div', 'session-row');
    const button = el('button', 'session-btn');
    button.type = 'button';
    const name = el('span', 'chat-name'), detail = el('small');
    button.append(name, detail);

    const actions = el('div', 'session-actions');
    const rename = el('button', 'quiet session-action-btn');
    rename.type = 'button'; rename.title = 'Rename chat'; rename.setAttribute('aria-label', 'Rename chat');
    rename.append(icon('edit'));
    const archive = el('button', 'quiet session-action-btn');
    archive.type = 'button'; archive.title = 'Archive chat'; archive.setAttribute('aria-label', 'Archive chat');
    archive.append(icon('archive'));
    actions.append(rename, archive);
    row.append(button, actions);
    rowNodes.set(id, { row, button, name, detail, rename, archive });
  }
  return rowNodes.get(id);
}

const groupLabels = new Map();
function groupHeader(label) {
  if (!groupLabels.has(label)) groupLabels.set(label, el('div', 'session-group-label', label));
  return groupLabels.get(label);
}

export function renderSessions() {
  const container = $('sessions');
  const rows = app.sessionItems.map(s => ({ s, run: app.states.find(r => r.session === s.id), hasDraft: drafts.has(s.id), bucket: dateBucket(s.updated_at) }));
  const key = JSON.stringify([app.selected, nextSessions, rows.map(({ s, run, hasDraft, bucket }) => [s.id, s.title, s.folder, s.profile, s.archived, hasDraft, run?.phase, Boolean(run?.approval), bucket])]);
  if (sessionsCache.get(container) === key) return;
  sessionsCache.set(container, key);
  const hasBuckets = rows.some(r => r.bucket);
  const nodes = [];
  let lastBucket = null;
  for (const { s, run, hasDraft, bucket } of rows) {
    if (hasBuckets) {
      const label = bucket || 'Older';
      if (label !== lastBucket) { lastBucket = label; nodes.push(groupHeader(label)); }
    }
    const { row, button, name, detail, rename, archive } = sessionRow(s.id);
    setText(name, s.title);
    setText(detail, (run ? phaseLabel(run.phase) : (s.folder ? s.folder + ' · ' : '') + s.profile) + (hasDraft ? ' · Draft' : ''));
    button.title = s.title;
    button.className = ['session-btn', s.id === app.selected ? 'selected' : '', run && active(run) ? 'running' : '', run?.approval ? 'attention' : ''].filter(Boolean).join(' ');
    button.setAttribute('aria-current', s.id === app.selected ? 'page' : 'false');
    button.onclick = () => openSession(s.id, s.title);
    const archived = Boolean(s.archived) || $('chat-filter').value === 'true';
    archive.title = archived ? 'Restore chat' : 'Archive chat';
    archive.setAttribute('aria-label', archive.title);
    rename.onclick = event => { event.stopPropagation(); sessionActionHandler?.('rename', s); };
    archive.onclick = event => { event.stopPropagation(); sessionActionHandler?.('archive', { ...s, archived }); };
    nodes.push(row);
  }
  for (const id of rowNodes.keys()) if (!rows.some(({ s }) => s.id === id)) rowNodes.delete(id);
  if (!nodes.length) nodes.push(el('p', '', 'No matching chats.'));
  setChildren(container, nodes); $('more-sessions').hidden = nextSessions === null;
}

export async function sessions(more = false) {
  const version = ++listVersion, search = $('search').value, archive = $('chat-filter').value;
  const page = await api(`sessions?offset=${more ? nextSessions : 0}&archived=${archive}&search=${encodeURIComponent(search)}`);
  if (version !== listVersion) return;
  nextSessions = page.next_offset;
  app.sessionItems = more ? [...app.sessionItems, ...page.sessions] : page.sessions;
  renderSessions();
}

// Plan modes chosen here that the host has not saved, by chat, and the requests
// that save them, one after the other so that the last choice wins.
const unsavedPlans = new Map(), PLAN_SAVE_TRIES = 5;
let planSaves = Promise.resolve();

/** The plan mode was chosen: it is saved with the chat at once, since what goes by the saved mode without a run (an MCP app's tool call) has to follow it. A new chat has no place for it until its first run. */
export function setPlanMode(on) {
  app.planMode = on; controls();
  if (app.selected) { unsavedPlans.set(app.selected, { on, tries: 0 }); savePlanModes(); }
}

/** Save what is not saved yet; resolves once that was tried. */
export function savePlanModes() {
  if (unsavedPlans.size) planSaves = planSaves.then(async () => { for (const id of [...unsavedPlans.keys()]) await savePlanMode(id); });
  return planSaves;
}

/** A run that carries the plan mode saves it itself. */
export function planModeSent(id) { unsavedPlans.delete(id); }

async function savePlanMode(id) {
  const version = app.connection;
  // A running turn keeps the mode it began in: the host takes no change until it ends, and the refresh that says so tries again.
  const working = () => ['running', 'awaiting_approval', 'maintaining'].includes(app.states.find(s => s.session === id)?.phase);
  for (let change; (change = unsavedPlans.get(id)) && !working();) {
    try {
      const result = await api(`sessions/${id}`, { action: 'plan_mode', on: change.on });
      if (id === app.selected) { app.info = result; controls(); }
    } catch (e) {
      if (version !== app.connection) return;
      // Also the answer while a run goes on that this page has not seen start, or is only just over.
      if (e.status === 409 && ++change.tries < PLAN_SAVE_TRIES) { setTimeout(savePlanModes, 1000); return; }
      error(`Plan mode was not saved: ${e.message}`);
    }
    if (unsavedPlans.get(id) === change) unsavedPlans.delete(id);
  }
}

export async function metadata() {
  if (!app.selected) return;
  const id = app.selected, version = app.epoch, result = await api(`sessions/${id}`);
  if (id !== app.selected || version !== app.epoch) return;
  const first = app.info?.id !== id;
  app.info = result;
  // The chat's saved plan mode is taken when it opens; after that the toggle
  // is this tab's, and every run sends it.
  if (app.planFor !== id) { app.planFor = id; app.planMode = unsavedPlans.get(id)?.on ?? Boolean(result.plan_mode); }
  $('title').textContent = app.info.title; controls();
  // Said when the chat opens, not on every refresh of its state; together,
  // since each notice replaces the one before.
  const warnings = result.override_warnings || [];
  if (first && warnings.length) notice(warnings.join(' · '));
}

export async function openSession(id, title) {
  if (!saveDraft()) return;
  setDrawer(false);
  $('chat-tools').open = false;
  if (!id) { app.planMode = false; app.planFor = ''; }
  app.selected = id; app.epoch++; app.info = null; app.newModel = ''; app.viewLimited = false; app.items = []; app.nextBefore = null; app.historyKey = ''; app.metaKey = ''; app.attachments = []; renderAttachments();
  resetDrawerFiles(); resetChanges(); renderDiffComments();
  $('prompt').value = drafts.get(draftKey()) || ''; autoGrowPrompt(); $('title').textContent = title || 'New conversation';
  renderMessages(); renderSessions();
  notifySessionOpen(id);
  try {
    if (id) {
      const version = app.epoch; await Promise.all([history(), metadata()]); if (version !== app.epoch) return;
      if (app.info?.draft && !drafts.has(id) && !$('prompt').value && drafts.size < 64) { drafts.set(id, app.info.draft); $('prompt').value = app.info.draft; autoGrowPrompt(); }
      if (app.info?.draft_too_large) error('The saved composer draft exceeds the browser limit. Recover it on the host CLI.');
      scrollToEnd();
    }
    if (app.inspectorOpen && (app.inspectorTab === 'files' || app.inspectorTab === 'changes')) setInspectorTab(app.inspectorTab);
    syncComposerModels();
  } catch (e) { error(e.message); }
  if (!id) $('prompt').focus();
}

$('new').onclick = () => openSession(null);
$('more-sessions').onclick = guard(() => sessions(true));
$('search').oninput = () => { clearTimeout(searchTimer); searchTimer = setTimeout(guard(() => sessions()), 250); };
$('chat-filter').onchange = guard(() => sessions());

export function resetSessions() { unsavedPlans.clear(); clearTimeout(searchTimer); searchTimer = null; listVersion++; sessionsCache.delete($('sessions')); rowNodes.clear(); }
