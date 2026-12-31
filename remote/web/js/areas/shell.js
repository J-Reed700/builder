// The page's frame: collapsible sidebar, phone drawer, command palette, theme, and global shortcuts.
import { api } from '../core/api.js';
import { $, el, empty, folderLabel, notice } from '../core/dom.js';
import { isDrawerOpen, setDrawer } from '../core/drawer.js';
import { icon } from '../core/icons.js';
import { setInspector } from '../core/inspector.js';
import { app } from '../core/state.js';
import { openDoctor } from './doctor.js';
import { browse } from './files.js';
import { openMemory } from './memories.js';
import { openSchedules } from './schedules.js';
import { openSession } from './sessions.js';
import { escalate, openSettings } from './settings.js';
import { openTasks } from './subagents.js';

let commands = [], paletteItems = [], paletteIndex = 0;

function press(id) {
  const button = $(id);
  if (button.hidden || button.disabled) notice('That command is not available for this chat right now.');
  else button.click();
}

// The slash commands come from GET /api/commands; each one the host lists maps to an action here.
const COMMAND_ACTIONS = {
  '/status': () => setInspector(true, 'activity'), '/todo': () => setInspector(true, 'activity'),
  '/model': () => openSettings(), '/profile': () => openSettings(), '/routing': () => openSettings(),
  '/plan': () => press('plan-toggle'), '/escalate': () => escalate(),
  '/schedule': () => openSchedules(), '/memory': () => openMemory(), '/tasks': () => openTasks(),
  '/clear': () => press('clear-chat'), '/retry': () => press('retry'),
  '/compact': () => press('compact'), '/cancel': () => press('cancel-turn'),
  '/undo': () => press('undo'), '/rewind': () => press('rewind'), '/attach': () => press('attach-open'),
};

export function getCommands() { return commands; }
export function runHostCommand(command) {
  const action = COMMAND_ACTIONS[command.name] || (() => notice(`${command.name} is only available in the terminal.`));
  action();
}

export async function loadCommands() {
  try { commands = (await api('commands')).commands; } catch { commands = []; /* An older host has no command list; local actions still work. */ }
  if (!$('palette-dialog').open) return;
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
  const fromHost = commands.map(c => {
    const options = Array.isArray(c.options) ? c.options : [];
    const entry = { label: c.usage, detail: c.summary, run: () => runHostCommand(c) };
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

const SIDEBAR_KEY = 'buildog-remote-sidebar';
export function setSidebarCollapsed(collapsed) {
  app.sidebarCollapsed = collapsed;
  $('app').setAttribute('data-sidebar-collapsed', String(collapsed));
  $('sidebar-toggle').setAttribute('aria-pressed', String(collapsed));
}
try { if (localStorage.getItem(SIDEBAR_KEY) === 'collapsed') setSidebarCollapsed(true); } catch { /* Storage disabled. */ }
$('sidebar-toggle').onclick = () => {
  const next = !app.sidebarCollapsed;
  setSidebarCollapsed(next);
  try { localStorage.setItem(SIDEBAR_KEY, next ? 'collapsed' : 'open'); } catch { /* Storage disabled. */ }
};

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
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'b' && !$('app').hidden) {
    event.preventDefault();
    $('sidebar-toggle').click();
    return;
  }
  if (event.key === 'Escape') {
    // Whatever took the key already (a popover it closed) was all it was for.
    if (event.defaultPrevented) return;
    if (isDrawerOpen()) { setDrawer(false); return; }
    if ($('chat-tools').open) { $('chat-tools').open = false; $('chat-tools').querySelector('summary').focus(); return; }
    if (!$('composer-popover').hidden) return;
    if (!document.querySelector('dialog[open]') && !$('pause').hidden) $('pause').click();
    return;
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

const THEME_KEY = 'buildog-remote-theme';
function applyTheme(theme) {
  const light = theme === 'light';
  document.documentElement.dataset.theme = light ? 'light' : 'dark';
  const btn = $('theme-toggle');
  btn.replaceChildren(icon(light ? 'moon' : 'sun'));
  btn.setAttribute('aria-pressed', String(light));
  btn.setAttribute('aria-label', light ? 'Switch to dark theme' : 'Switch to light theme');
}
(() => {
  let saved = null;
  try { saved = localStorage.getItem(THEME_KEY); } catch { /* Storage disabled. */ }
  const preferred = saved === 'light' || saved === 'dark' ? saved
    : typeof matchMedia === 'function' && matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark';
  applyTheme(preferred);
})();
$('theme-toggle').onclick = () => {
  const next = document.documentElement.dataset.theme === 'light' ? 'dark' : 'light';
  applyTheme(next);
  try { localStorage.setItem(THEME_KEY, next); } catch { /* Storage disabled. */ }
};

export function clearCommands() { commands = []; }
