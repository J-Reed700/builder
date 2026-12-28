// The page's frame: the phone drawer, the command palette and the keys that reach both.
import { api } from '../core/api.js';
import { openDoctor } from './doctor.js';
import { $, el, empty, folderLabel, notice } from '../core/dom.js';
import { isDrawerOpen, setDrawer } from '../core/drawer.js';
import { browse } from './files.js';
import { openMemory } from './memories.js';
import { openSchedules } from './schedules.js';
import { openSession } from './sessions.js';
import { escalate, openSettings } from './settings.js';
import { openTasks } from './subagents.js';
import { app } from '../core/state.js';
import { setInspector } from '../core/inspector.js';

let commands = [], paletteItems = [], paletteIndex = 0;
function press(id) {
  const button = $(id);
  if (button.hidden || button.disabled) notice('That command is not available for this chat right now.');
  else button.click();
}
// The slash commands come from GET /api/commands; each one the host lists maps to an action here.
const COMMAND_ACTIONS = {
  '/status': () => setInspector(true), '/todo': () => setInspector(true),
  '/model': () => openSettings(), '/profile': () => openSettings(), '/routing': () => openSettings(),
  '/plan': () => press('plan-toggle'), '/escalate': () => escalate(),
  '/schedule': () => openSchedules(), '/memory': () => openMemory(), '/tasks': () => openTasks(),
  '/clear': () => press('clear-chat'), '/retry': () => press('retry'),
  '/compact': () => press('compact'), '/cancel': () => press('cancel-turn'),
  '/undo': () => press('undo'), '/rewind': () => press('rewind'), '/attach': () => press('attach-open'),
};
export async function loadCommands() {
  try { commands = (await api('commands')).commands; } catch { commands = []; /* An older host has no command list; local actions still work. */ }
  if (!$('palette-dialog').open) return;
  // Opened before the list arrived: the commands go in above what it showed, so
  // an entry the person had already moved to stays the selected one.
  const chosen = paletteIndex ? paletteItems[paletteIndex].label : null;
  renderPalette();
  if (chosen) movePalette(paletteItems.findIndex(entry => entry.label === chosen) - paletteIndex);
}
function buildPaletteEntries(query) {
  const q = query.trim().toLowerCase();
  const local = [
    { label: app.inspectorOpen ? 'Hide activity panel' : 'Show activity panel', detail: 'View', run: () => setInspector(!app.inspectorOpen) },
    { label: 'Host diagnostics', detail: 'Doctor', run: () => openDoctor() },
  ];
  if (!app.selected) local.push({ label: 'Choose workspace folder', detail: 'Workspace', run: () => browse(app.newFolder) });
  if (app.selected && app.info && !app.info.archived) local.push({ label: 'Export transcript', detail: 'Chat', run: () => $('export').click() });
  // An older host has no options; the palette works the same without them.
  const fromHost = commands.map(c => {
    const options = Array.isArray(c.options) ? c.options : [];
    const entry = { label: c.usage, detail: c.summary, run: COMMAND_ACTIONS[c.name] || (() => notice(`${c.name} is only available in the terminal.`)) };
    if (options.length) {
      entry.hint = options.map(o => o.term).filter(Boolean).join(' · ');
      entry.title = options.map(o => `${o.term} — ${o.description}`).join('\n');
    }
    return entry;
  });
  const chats = app.sessionItems.map(s => ({ label: s.title, detail: folderLabel(s.folder), run: () => openSession(s.id, s.title) }));
  return [...fromHost, ...local, ...chats].filter(entry => !q || entry.label.toLowerCase().includes(q) || entry.detail.toLowerCase().includes(q) || (entry.hint || '').toLowerCase().includes(q));
}
function renderPalette() {
  paletteItems = buildPaletteEntries($('palette-input').value);
  paletteIndex = Math.min(paletteIndex, Math.max(0, paletteItems.length - 1));
  const fragment = document.createDocumentFragment();
  paletteItems.forEach((entry, index) => {
    const button = el('button', 'palette-item');
    button.type = 'button'; button.setAttribute('role', 'option'); button.setAttribute('aria-selected', String(index === paletteIndex));
    if (entry.title) button.title = entry.title;
    button.append(el('span', '', entry.label), el('small', '', entry.hint ? `${entry.hint} — ${entry.detail}` : entry.detail));
    button.onclick = () => runPaletteEntry(entry);
    fragment.append(button);
  });
  if (!paletteItems.length) fragment.append(empty('No matching commands or chats.'));
  $('palette-list').replaceChildren(fragment);
}
function runPaletteEntry(entry) { $('palette-dialog').close(); entry.run(); }
function openPalette() {
  if ($('app').hidden) return;
  $('palette-input').value = ''; paletteIndex = 0; renderPalette();
  $('palette-dialog').showModal(); $('palette-input').focus();
}
function movePalette(step) {
  if (!paletteItems.length) return;
  paletteIndex = (paletteIndex + step + paletteItems.length) % paletteItems.length; renderPalette();
}
$('palette-open').onclick = () => openPalette();
$('palette-input').oninput = () => { paletteIndex = 0; renderPalette(); };
$('palette-input').onkeydown = event => {
  if (event.key === 'ArrowDown') { event.preventDefault(); movePalette(1); }
  else if (event.key === 'ArrowUp') { event.preventDefault(); movePalette(-1); }
  else if (event.key === 'Enter' && paletteItems[paletteIndex]) { event.preventDefault(); runPaletteEntry(paletteItems[paletteIndex]); }
};
document.addEventListener('keydown', event => {
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'k') {
    event.preventDefault();
    if ($('palette-dialog').open) $('palette-dialog').close(); else openPalette();
    return;
  }
  if (event.key === 'Escape') {
    if (isDrawerOpen()) setDrawer(false);
    if ($('chat-tools').open) { $('chat-tools').open = false; $('chat-tools').querySelector('summary').focus(); }
  }
  if (!isDrawerOpen() || event.key !== 'Tab') return;
  const focusable = [...$('drawer').querySelectorAll('button, input, select')].filter(item => !item.disabled && item.getClientRects().length);
  const first = focusable[0], last = focusable.at(-1);
  if (event.shiftKey && document.activeElement === first) { event.preventDefault(); last?.focus(); }
  else if (!event.shiftKey && document.activeElement === last) { event.preventDefault(); first?.focus(); }
});
document.addEventListener('pointerdown', event => {
  const menu = $('chat-tools');
  if (menu.open && !menu.contains(event.target)) menu.open = false;
});
document.addEventListener('click', event => {
  if ($('chat-tools').contains(event.target) && event.target.closest('button')) $('chat-tools').open = false;
});
document.addEventListener('close', event => {
  if (['manage-dialog', 'export-dialog'].includes(event.target.id) && !$('app').hidden && !$('chat-tools').hidden) {
    $('chat-tools').querySelector('summary').focus();
  }
}, true);
if (typeof matchMedia === 'function') matchMedia('(min-width: 561px)').addEventListener('change', event => {
  if (event.matches && isDrawerOpen()) { setDrawer(false); $('search').focus(); }
});
$('menu').onclick = () => setDrawer(true); $('drawer-close').onclick = () => setDrawer(false);

const THEME_KEY = 'builder-remote-theme';
function applyTheme(theme) {
  const light = theme === 'light';
  document.documentElement.dataset.theme = light ? 'light' : 'dark';
  $('theme-toggle').textContent = light ? '☾' : '☀';
  $('theme-toggle').setAttribute('aria-pressed', String(light));
}
try { const saved = localStorage.getItem(THEME_KEY); if (saved === 'light') applyTheme('light'); } catch { /* Storage disabled. */ }
$('theme-toggle').onclick = () => {
  const next = document.documentElement.dataset.theme === 'light' ? 'dark' : 'light';
  applyTheme(next);
  try { localStorage.setItem(THEME_KEY, next); } catch { /* Storage disabled. */ }
};

export function clearCommands() { commands = []; }
