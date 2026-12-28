// The chat list, and opening a chat.
import { api } from '../core/api.js';
import { controls, drafts, saveDraft } from '../core/composer.js';
import { $, el, error, guard, notice, setChildren, setText } from '../core/dom.js';
import { setDrawer } from '../core/drawer.js';
import { renderAttachments } from './files.js';
import { syncComposerModels } from './models.js';
import { active, app, draftKey, phaseLabel } from '../core/state.js';
import { history, renderMessages, scrollToEnd } from './transcript.js';

let listVersion = 0, nextSessions = null, searchTimer;
const sessionsCache = new WeakMap();
// Each chat keeps its button from one redraw to the next (see `setChildren`).
const rowButtons = new Map();
function rowButton(id) {
  if (!rowButtons.has(id)) { const button = el('button'); button.append(el('span', 'chat-name'), el('small')); rowButtons.set(id, button); }
  return rowButtons.get(id);
}
export function renderSessions() {
  const container = $('sessions');
  const rows = app.sessionItems.map(s => ({ s, run: app.states.find(r => r.session === s.id), hasDraft: drafts.has(s.id) }));
  const key = JSON.stringify([app.selected, nextSessions, rows.map(({ s, run, hasDraft }) => [s.id, s.title, s.folder, s.profile, hasDraft, run?.phase, Boolean(run?.approval)])]);
  if (sessionsCache.get(container) === key) return;
  sessionsCache.set(container, key);
  const nodes = rows.map(({ s, run, hasDraft }) => {
    const button = rowButton(s.id), [name, detail] = button.children;
    setText(name, s.title);
    setText(detail, (run ? phaseLabel(run.phase) : (s.folder ? s.folder + ' · ' : '') + s.profile) + (hasDraft ? ' · Draft' : ''));
    button.title = s.title;
    button.className = [s.id === app.selected ? 'selected' : '', run && active(run) ? 'running' : '', run?.approval ? 'attention' : ''].filter(Boolean).join(' ');
    button.setAttribute('aria-current', s.id === app.selected ? 'page' : 'false');
    button.onclick = () => openSession(s.id, s.title);
    return button;
  });
  for (const id of rowButtons.keys()) if (!rows.some(({ s }) => s.id === id)) rowButtons.delete(id);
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
export async function metadata() {
  if (!app.selected) return;
  const id = app.selected, version = app.epoch, result = await api(`sessions/${id}`);
  if (id !== app.selected || version !== app.epoch) return;
  const first = app.info?.id !== id;
  app.info = result;
  // The chat's saved plan mode is taken when it opens; after that the toggle
  // is this tab's, and every run sends it.
  if (app.planFor !== id) { app.planFor = id; app.planMode = Boolean(result.plan_mode); }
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
  $('prompt').value = drafts.get(draftKey()) || ''; $('title').textContent = title || 'New conversation';
  renderMessages(); renderSessions();
  try {
    if (id) {
      const version = app.epoch; await Promise.all([history(), metadata()]); if (version !== app.epoch) return;
      if (app.info?.draft && !drafts.has(id) && !$('prompt').value && drafts.size < 64) { drafts.set(id, app.info.draft); $('prompt').value = app.info.draft; }
      if (app.info?.draft_too_large) error('The saved composer draft exceeds the browser limit. Recover it on the host CLI.');
      scrollToEnd();
    }
    syncComposerModels();
  } catch (e) { error(e.message); }
  if (!id) $('prompt').focus();
}
$('new').onclick = () => openSession(null);
$('more-sessions').onclick = guard(() => sessions(true));
$('search').oninput = () => { clearTimeout(searchTimer); searchTimer = setTimeout(guard(() => sessions()), 250); };
$('chat-filter').onchange = guard(() => sessions());

export function resetSessions() { clearTimeout(searchTimer); searchTimer = null; listVersion++; sessionsCache.delete($('sessions')); rowButtons.clear(); }
