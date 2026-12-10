'use strict';
const $ = id => document.getElementById(id);
let token = '', selected = null, states = [], info = null, nextBefore = null, nextSessions = null;
let polling = false, epoch = 0, connection = 0, historyKey = '', metaKey = '', items = [], sessionItems = [], viewLimited = false;
let exportUrl = null, newFolder = '', browsePath = '', browseVersion = 0;
let gatewayMode = false, gatewayPoll = false;
let drawerOpen = false, inspectorOpen = false, commands = [], paletteItems = [], paletteIndex = 0;
let planMode = false, attachments = [], fileVersion = 0, modelsVersion = 0, scheduleRequest = '';
const folderLabel = folder => folder || 'workspace root';
const fmtTokens = n => n >= 1000 ? `${(n / 1000).toFixed(1)}k` : String(n);
const fmtBytes = n => n >= 1048576 ? `${(n / 1048576).toFixed(1)} MB` : n >= 1024 ? `${(n / 1024).toFixed(1)} KB` : `${n} B`;
const parentOf = path => path.split('/').slice(0, -1).join('/');
const joinPath = (dir, name) => dir ? `${dir}/${name}` : name;
const folderOf = () => selected ? info?.folder ?? '' : newFolder;
const workspaceQuery = () => folderOf() ? `workspace=${encodeURIComponent(folderOf())}` : '';

function el(tagName, className, text) {
  const node = document.createElement(tagName);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}
function tag(text, tone) {
  const node = el('span', 'tag', text);
  if (tone) node.setAttribute('data-tone', tone);
  return node;
}
function empty(text) { return el('p', 'empty', text); }

// Run one async UI action, reporting its failure instead of leaving a rejected promise.
const guard = work => async (...args) => { try { await work(...args); } catch (e) { error(e.message); } };

function setInspector(open) {
  inspectorOpen = open;
  $('app').setAttribute('data-inspector', String(open));
  $('inspector').hidden = !open;
  $('inspector-toggle').setAttribute('aria-expanded', String(open));
  if (open) renderInspector();
}

// Keep keyboard focus in the phone drawer while the workspace is covered.
function setDrawer(open) {
  const wasOpen = drawerOpen; drawerOpen = open;
  $('side').setAttribute('data-open', String(open)); $('menu').setAttribute('aria-expanded', String(open));
  for (const id of ['workspace-main', 'side-top', 'new']) $(id).inert = open;
  if (open) $('search').focus(); else if (wasOpen) $('menu').focus();
}

// ---- Command palette: the slash commands come from GET /api/commands ----
function press(id) {
  const button = $(id);
  if (button.hidden || button.disabled) notice('That command is not available for this chat right now.');
  else button.click();
}
const COMMAND_ACTIONS = {
  '/status': () => setInspector(true), '/todo': () => setInspector(true),
  '/model': () => openSettings(), '/profile': () => openSettings(), '/routing': () => openSettings(),
  '/plan': () => press('plan-toggle'), '/escalate': () => escalate(),
  '/schedule': () => openSchedules(), '/memory': () => openMemory(),
  '/clear': () => openSession(null), '/retry': () => press('retry'),
  '/compact': () => press('compact'), '/cancel': () => press('cancel-turn'),
  '/undo': () => press('undo'), '/rewind': () => press('rewind'), '/attach': () => press('attach-open'),
};
async function loadCommands() {
  try { commands = (await api('commands')).commands; } catch { commands = []; /* An older host has no command list; local actions still work. */ }
}
function buildPaletteEntries(query) {
  const q = query.trim().toLowerCase();
  const local = [
    { label: inspectorOpen ? 'Hide activity panel' : 'Show activity panel', detail: 'View', run: () => setInspector(!inspectorOpen) },
    { label: 'Host diagnostics', detail: 'Doctor', run: () => openDoctor() },
  ];
  if (!selected) local.push({ label: 'Choose workspace folder', detail: 'Workspace', run: () => browse(newFolder) });
  if (selected && info && !info.archived) local.push({ label: 'Export transcript', detail: 'Chat', run: () => $('export').click() });
  const fromHost = commands.map(c => ({ label: c.usage, detail: c.summary, run: COMMAND_ACTIONS[c.name] || (() => notice(`${c.name} is only available in the terminal.`)) }));
  const chats = sessionItems.map(s => ({ label: s.title, detail: folderLabel(s.folder), run: () => openSession(s.id, s.title) }));
  return [...fromHost, ...local, ...chats].filter(entry => !q || entry.label.toLowerCase().includes(q) || entry.detail.toLowerCase().includes(q));
}
function renderPalette() {
  paletteItems = buildPaletteEntries($('palette-input').value);
  paletteIndex = Math.min(paletteIndex, Math.max(0, paletteItems.length - 1));
  const fragment = document.createDocumentFragment();
  paletteItems.forEach((entry, index) => {
    const button = el('button', 'palette-item');
    button.type = 'button'; button.setAttribute('role', 'option'); button.setAttribute('aria-selected', String(index === paletteIndex));
    button.append(el('span', '', entry.label), el('small', '', entry.detail));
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
    if (drawerOpen) setDrawer(false);
    if ($('chat-tools').open) { $('chat-tools').open = false; $('chat-tools').querySelector('summary').focus(); }
  }
  if (!drawerOpen || event.key !== 'Tab') return;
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
  if (event.matches && drawerOpen) { setDrawer(false); $('search').focus(); }
});

// Desktop scrolls the conversation pane; phones scroll the page itself, so keep both at the latest message.
function atEnd() {
  const pane = document.querySelector('.conversation'), page = document.scrollingElement;
  return pane.scrollHeight - pane.scrollTop - pane.clientHeight < 90 && (!page || page.scrollHeight - page.scrollTop - page.clientHeight < 90);
}
function scrollToEnd() {
  const pane = document.querySelector('.conversation'), page = document.scrollingElement;
  pane.scrollTop = pane.scrollHeight; if (page) page.scrollTop = page.scrollHeight;
  $('jump-latest').hidden = true;
}
function updateJumpButton() { $('jump-latest').hidden = !items.length || atEnd(); }

let listVersion = 0, runsKey = '', searchTimer, dialog = {};
const drafts = new Map(), queued = new Map(), posting = new Set();
const draftKey = () => selected || 'new';
const state = () => states.find(s => s.session === selected) || {};
const active = s => ['running', 'awaiting_approval'].includes(s.phase);
const busy = () => active(state());
const compacting = s => (s.compacting || s.operation === 'compact') && ['running', 'maintaining'].includes(s.phase);
function requestId() {
  const b = crypto.getRandomValues(new Uint8Array(16)); b[6] = (b[6] & 15) | 64; b[8] = (b[8] & 63) | 128;
  const h = [...b].map(x => x.toString(16).padStart(2, '0')).join('');
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`;
}
function error(message) { $('error').textContent = message; $('error').hidden = false; }
$('error').onclick = () => { $('error').hidden = true; };
function notice(message) { $('toast').textContent = message; $('toast').hidden = false; }
$('toast').onclick = () => { $('toast').hidden = true; };

// A failed request carries the HTTP status and the host's JSON body, so callers
// can act on a structured refusal such as a restore that needs confirmation.
class ApiError extends Error {
  constructor(message, status, body) { super(message); this.status = status; this.body = body; }
}
async function api(path, body) {
  const version = connection;
  const response = await fetch('/api/' + path, {
    method: body ? 'POST' : 'GET',
    headers: { 'X-Builder-Token': token, ...(body ? { 'Content-Type': 'application/json' } : {}) },
    body: body ? JSON.stringify(body) : undefined, signal: AbortSignal.timeout(12000), cache: 'no-store',
  });
  const value = await response.json().catch(() => ({ error: `Host returned HTTP ${response.status}` }));
  if (version !== connection) throw new Error('Connection changed');
  if (!response.ok) throw new ApiError(value.error || 'Request failed', response.status, value);
  return value;
}
async function gatewayStatus() {
  const response = await fetch('/api/gateway/status', { method: 'GET', signal: AbortSignal.timeout(12000), cache: 'no-store' });
  const value = await response.json().catch(() => null);
  if (response.status === 404) return null;
  if (!response.ok) { const failure = new Error(value?.error || 'Gateway is unavailable'); failure.gateway = true; throw failure; }
  if (value?.mode !== 'gateway') return null;
  return value;
}
function showGatewaySetup(status) {
  gatewayMode = true; token = 'gateway'; $('login').hidden = true; $('app').hidden = true; $('gateway-setup').hidden = false;
  const name = status?.device?.name;
  $('gateway-state').textContent = status?.paired ? `${name || 'Your computer'} is offline. Start Builder there, or generate a fresh pairing command.` : 'Builder is waiting for a computer.';
}
async function initialize() {
  try {
    const status = await gatewayStatus();
    if (status) {
      gatewayMode = true; token = 'gateway';
      if (status.connected) { $('gateway-setup').hidden = true; await connect('gateway', false); }
      else showGatewaySetup(status);
      return;
    }
  } catch (e) { error(e.message); if (e.gateway) { showGatewaySetup(); return; } }
  if (savedToken()) connect(savedToken(), true); else $('login').hidden = false;
}
function saveDraft() {
  const key = draftKey(), value = $('prompt').value;
  if (value && !drafts.has(key) && drafts.size >= 64) { error('64 unsent chat drafts are open. Send or clear a draft before opening another.'); return false; }
  if (value) drafts.set(key, value); else drafts.delete(key);
  return true;
}

const phaseLabel = phase => ({ idle: 'Ready', running: 'Working on your host', awaiting_approval: 'Waiting for approval', maintaining: 'Answer saved · updating memory', complete: 'Answer saved', paused: 'Paused · history saved', failed: 'Stopped · inspect history' })[phase] || 'Ready';

function controls() {
  const s = state(), key = draftKey(), pending = posting.has(key), queuedPrompt = queued.get(key), archived = info?.archived;
  $('send').disabled = pending || archived || (busy() && !compacting(s));
  $('prompt').disabled = !!archived;
  $('retry').hidden = !selected || busy() || !info?.pending || archived; $('retry').disabled = pending;
  $('cancel-turn').hidden = $('retry').hidden; $('cancel-turn').disabled = pending;
  $('pause').hidden = !active(s) && s.phase !== 'maintaining';
  $('phase').textContent = archived ? 'Archived · restore this chat to continue' : queuedPrompt ? 'Queued · sends after compaction' : pending ? 'Saving your request…' : phaseLabel(s.phase);
  $('phase').setAttribute('data-phase', s.phase || 'idle');
  $('activity').textContent = busy() ? s.notices?.at(-1) || '' : '';
  const liveText = (s.preview || '') + (s.preview_limited ? '\n[Preview limit reached. The complete committed response will appear in history.]' : '');
  $('live').hidden = !s.preview && !s.thinking; $('thinking-live').hidden = !s.thinking; $('thinking').textContent = s.thinking || '';
  $('preview').replaceChildren(...(liveText ? [prose(liveText)] : []));
  todoBoard(s);
  renderApproval(s.approval);
  $('chat-error').hidden = !s.error; $('chat-error').textContent = s.error || '';
  $('archive-option').hidden = !selected;
  $('empty').hidden = items.length > 0 || busy(); $('chat-tools').hidden = !selected;
  for (const id of ['rename', 'archive-chat', 'rewind', 'undo', 'compact']) $(id).disabled = pending || busy() || s.phase === 'maintaining' || !info;
  const noUserTurn = !!archived || !items.some(e => e.active && e.message.role === 'user');
  $('rewind').disabled ||= noUserTurn;
  $('undo').disabled ||= noUserTurn;
  $('compact').disabled ||= !!archived || !!info?.pending;
  $('archive-chat').textContent = archived ? 'Restore chat' : 'Archive';
  $('profile').disabled = !!selected || pending;
  $('folder').disabled = !!selected || pending;
  $('folder').textContent = folderLabel(selected ? (info ? info.folder : '…') : newFolder); $('folder').title = selected ? 'Saved chats keep their folder' : 'Choose the folder this chat works in';
  if (info?.profile) $('profile').value = info.profile;
  $('plan-toggle').setAttribute('aria-pressed', String(planMode));
  $('plan-banner').hidden = !planMode;
  $('attach-open').disabled = pending || !!archived;
  const count = states.filter(r => active(r) || r.phase === 'maintaining').length;
  $('running-count').textContent = `${count} of 4 chats running · drafts stay in this tab`;
  if (inspectorOpen) renderInspector();
}

// The card says what each choice grants, in the host's own words, as visible text.
function renderApproval(approval) {
  $('approval').hidden = !approval;
  if (!approval) return;
  $('action').textContent = approval.description;
  $('allow-grant').hidden = !approval.grant;
  if (approval.grant) $('allow-grant').textContent = `Allow ${approval.grant.label} for this chat`;
}

let todoKey = '';
function todoBoard(s) {
  const list = s.todos || [], done = list.filter(t => t.status === 'completed').length;
  $('todos').hidden = !list.length || (!busy() && done === list.length);
  $('todo-progress').textContent = `${done} of ${list.length} done`;
  const key = JSON.stringify(list);
  if (key === todoKey) return;
  todoKey = key;
  $('todo-list').replaceChildren(...list.map(t => el('li', t.status, t.content)));
}

// ---- Markdown, built from text nodes only ----
// A link whose text names one host while pointing at another is the classic
// disguise. Such a link, one with credentials in it, and one that is not
// http(s) are shown as plain text with the real target spelled out. Any other
// link shows its host beside it unless its own text already is the address.
function appendLink(parent, text, href) {
  let url = null;
  try { url = new URL(href); } catch { /* Not a URL: shown as text below. */ }
  const named = text.trim().match(/^(?:https?:\/\/)?([^\s/:?#]+\.[^\s/:?#]+)/i);
  const unsafe = !url || !/^https?:$/.test(url.protocol) || url.username || url.password;
  if (unsafe || (named && named[1].toLowerCase() !== url.hostname)) {
    parent.append(document.createTextNode(`${text} (${unsafe ? 'link removed: ' : 'not linked, it points to '}${href})`));
    return;
  }
  const a = el('a', '', text);
  a.href = url.href; a.target = '_blank'; a.rel = 'noopener noreferrer';
  parent.append(a);
  if (!named) parent.append(el('span', 'link-host', ` (${url.host})`));
}

function appendInline(parent, text) {
  const pattern = /(`[^`\n]+`|\*\*[^*\n]+\*\*|~~[^~\n]+~~|\*[^*\n]+\*|\[[^\]\n]+\]\((https?:\/\/[^\s)]+)\))/g;
  const wrap = (name, inner) => { const node = document.createElement(name); appendInline(node, inner); parent.append(node); };
  let last = 0, match;
  while ((match = pattern.exec(text)) !== null) {
    if (match.index > last) parent.append(document.createTextNode(text.slice(last, match.index)));
    const piece = match[0];
    if (piece.startsWith('`')) parent.append(el('code', '', piece.slice(1, -1)));
    else if (piece.startsWith('**')) wrap('strong', piece.slice(2, -2));
    else if (piece.startsWith('~~')) wrap('del', piece.slice(2, -2));
    else if (piece.startsWith('*')) wrap('em', piece.slice(1, -1));
    else appendLink(parent, piece.slice(1, piece.indexOf('](')), match[2]);
    last = pattern.lastIndex;
  }
  if (last < text.length) parent.append(document.createTextNode(text.slice(last)));
}

function renderCodeBlock(lang, code) {
  const block = el('div', 'code-block'), heading = el('div', 'code-heading'), pre = document.createElement('pre');
  const copy = el('button', 'quiet', 'Copy'); copy.type = 'button';
  if (/^(diff|patch)$/i.test(lang)) {
    code.split('\n').forEach((line, idx, all) => {
      const kind = line.startsWith('@@') ? 'diff-hunk' : line.startsWith('+') && !line.startsWith('+++') ? 'diff-add' : line.startsWith('-') && !line.startsWith('---') ? 'diff-del' : '';
      pre.append(el('span', kind ? `diff-line ${kind}` : 'diff-line', idx + 1 < all.length ? line + '\n' : line));
    });
  } else pre.textContent = code;
  copy.onclick = async () => { try { await navigator.clipboard.writeText(code); copy.textContent = 'Copied'; } catch { error('Clipboard unavailable. Select the code and copy it manually.'); } };
  heading.append(el('span', '', lang || 'code'), copy); block.append(heading, pre);
  return block;
}

function renderMarkdownBlocks(div, text) {
  const lines = text.replace(/\r\n/g, '\n').split('\n');
  let i = 0, para = [];
  const block = (name, content) => { const node = document.createElement(name); appendInline(node, content); div.append(node); return node; };
  const flush = () => { const joined = para.join('\n').trim(); para = []; if (joined) block('p', joined); };
  while (i < lines.length) {
    const line = lines[i];
    const heading = line.match(/^(#{1,4})\s+(.+)$/);
    if (heading) { flush(); block('h' + heading[1].length, heading[2].trim()); i++; continue; }
    if (/^\s*(?:---|\*\*\*|___)\s*$/.test(line)) { flush(); div.append(document.createElement('hr')); i++; continue; }
    if (/^\s*>\s?/.test(line)) {
      flush();
      const quoted = [];
      while (i < lines.length && /^\s*>\s?/.test(lines[i])) { quoted.push(lines[i].replace(/^\s*>\s?/, '')); i++; }
      const quote = document.createElement('blockquote'); appendInline(quote, quoted.join('\n')); div.append(quote); continue;
    }
    const ordered = /^\s*\d+\.\s+/.test(line);
    if (ordered || /^\s*[-*]\s+/.test(line)) {
      flush();
      const list = document.createElement(ordered ? 'ol' : 'ul'), itemPattern = ordered ? /^\s*\d+\.\s+(.+)$/ : /^\s*[-*]\s+(.+)$/;
      while (i < lines.length && itemPattern.test(lines[i])) { const li = document.createElement('li'); appendInline(li, lines[i].match(itemPattern)[1]); list.append(li); i++; }
      div.append(list); continue;
    }
    if (line.includes('|') && i + 1 < lines.length && /^\s*\|?[\s:-]+\|[\s|:-]*$/.test(lines[i + 1])) {
      flush();
      const cells = row => row.trim().replace(/^\|/, '').replace(/\|$/, '').split('|').map(c => c.trim());
      const table = document.createElement('table'), head = document.createElement('tr'), body = document.createElement('tbody');
      for (const cell of cells(line)) { const th = document.createElement('th'); appendInline(th, cell); head.append(th); }
      const thead = document.createElement('thead'); thead.append(head); table.append(thead); i += 2;
      while (i < lines.length && lines[i].includes('|') && lines[i].trim()) {
        const row = document.createElement('tr');
        for (const cell of cells(lines[i])) { const td = document.createElement('td'); appendInline(td, cell); row.append(td); }
        body.append(row); i++;
      }
      table.append(body); div.append(table); continue;
    }
    if (!line.trim()) flush(); else para.push(line);
    i++;
  }
  flush();
}

function prose(content) {
  const div = el('div', 'prose');
  for (const part of content.split(/(^```[^\n]*\n[\s\S]*?^```\s*$)/gm)) {
    if (!part) continue;
    if (part.startsWith('```')) {
      const first = part.indexOf('\n');
      div.append(renderCodeBlock(part.slice(3, first).trim(), part.slice(first + 1).replace(/\n```\s*$/, '')));
    } else renderMarkdownBlocks(div, part);
  }
  return div;
}

// ---- Tool calls and the activity inspector ----
function describeToolCall(call) {
  const name = call.function.name;
  let args = {};
  try { args = JSON.parse(call.function.arguments || '{}') || {}; } catch { /* Keep the raw fallback. */ }
  const kind = /^(write_file|edit_file|multi_edit|apply_patch)$/.test(name) ? 'write'
    : /^(shell|shell_bg|shell_stop|mcp__)/.test(name) ? 'shell'
    : /^(subagent|read_skill)$/.test(name) ? 'agent' : 'read';
  const verb = { read_file: 'read', list_files: 'list', search: 'search', code_search: 'code', write_file: 'write', edit_file: 'edit', multi_edit: 'edit', apply_patch: 'patch', shell: 'shell', shell_bg: 'bg', shell_logs: 'logs', shell_stop: 'stop', subagent: 'agent', read_skill: 'skill', todo_write: 'steps' }[name] || name.replace(/^mcp__/, 'mcp:');
  const target = args.path || args.command || args.query || args.pattern || args.description || args.name || args.id || '';
  const suffix = args.start_line ? `:${args.start_line}${args.end_line ? '-' + args.end_line : ''}` : '';
  return { name, kind, verb, target: String(target) + suffix };
}
function toolVerb(desc) { const verb = el('span', 'tool-verb', desc.verb); verb.setAttribute('data-kind', desc.kind); return verb; }
function toolPill(desc) {
  const pill = el('span', 'tool-pill'); pill.append(toolVerb(desc));
  if (desc.target) pill.append(el('span', 'tool-target', desc.target));
  return pill;
}
function collectActivity() {
  const feed = [];
  for (const entry of items) {
    for (const call of entry.message.role === 'assistant' ? entry.message.tool_calls || [] : []) feed.push({ seq: entry.seq, ...describeToolCall(call) });
  }
  return feed;
}

function renderInspector() {
  const feed = collectActivity(), s = state();
  $('inspector-badge').textContent = String(feed.length); $('inspector-badge').hidden = !feed.length;
  $('inspector-tools-count').textContent = `${feed.length} calls`;
  const rows = [
    ['Folder', folderLabel(folderOf())], ['Profile', info?.profile || $('profile').value || '—'],
    ['Status', phaseLabel(s.phase)], ['Messages', String(items.length)],
  ];
  if (info?.model) rows.push(['Model', info.model]);
  if (planMode) rows.push(['Mode', 'Plan (read-only)']);
  const u = s.usage;
  if (u) {
    if (u.prompt_tokens != null) rows.push(['Prompt', `${fmtTokens(u.prompt_tokens)} tokens`]);
    if (u.completion_tokens != null) rows.push(['Output', `${fmtTokens(u.completion_tokens)} tokens`]);
    if (u.prompt_tokens > 0 && u.cached_tokens != null) rows.push(['Cached', `${Math.round((u.cached_tokens / u.prompt_tokens) * 100)}%`]);
    if (u.tok_per_sec > 0) rows.push(['Speed', `${Number(u.tok_per_sec).toFixed(1)} tok/s`]);
  }
  $('inspector-meta').replaceChildren(...rows.flatMap(([k, v]) => { const dd = el('dd', '', v); dd.title = v; return [el('dt', '', k), dd]; }));
  const list = s.todos || [];
  $('inspector-steps-card').hidden = !list.length;
  $('inspector-steps-count').textContent = `${list.filter(t => t.status === 'completed').length}/${list.length}`;
  $('inspector-steps').replaceChildren(...list.map(t => el('li', t.status, t.content)));
  const buttons = feed.slice(-40).reverse().map(item => {
    const button = el('button', 'activity-item'); button.type = 'button';
    button.append(toolVerb(item), el('span', 'tool-target', item.target || item.name));
    button.onclick = () => $('messages').querySelector(`article[data-seq="${item.seq}"]`)?.scrollIntoView?.({ behavior: 'smooth', block: 'center' });
    return button;
  });
  $('inspector-activity').replaceChildren(...(buttons.length ? buttons : [empty('No tool activity in this conversation yet.')]));
}

function renderMessages() {
  const bottom = atEnd();
  const expanded = new Set([...$('messages').querySelectorAll('details[open]')].map(node => node.dataset.key));
  const fragment = document.createDocumentFragment();
  // Collapsed sections remember their open state across polls by seq and kind.
  const fold = (seq, kind, title, text, extraClass = '') => {
    const details = el('details', extraClass ? `${kind} ${extraClass}` : kind);
    details.dataset.key = seq + ':' + kind; details.open = expanded.has(details.dataset.key);
    details.append(el('summary', '', title), el('pre', '', text)); return details;
  };
  for (const entry of items) {
    const m = entry.message, article = el('article', 'message ' + m.role); article.dataset.seq = String(entry.seq);
    article.append(el('div', 'message-label', (m.role === 'assistant' ? 'BUILDER' : m.role.toUpperCase()) + (entry.active ? '' : ' · REWOUND')));
    if (!entry.active) article.setAttribute('aria-disabled', 'true');
    if (m.role === 'assistant') {
      if (m.reasoning) article.append(fold(entry.seq, 'thinking', 'Thought process', m.reasoning));
      if (m.content?.trim()) article.append(prose(m.content));
      if (m.tool_calls?.length) {
        const pills = el('div', 'tool-pills');
        m.tool_calls.map(describeToolCall).forEach(d => pills.append(toolPill(d)));
        article.append(pills, fold(entry.seq, 'calls', m.tool_calls.map(c => c.function.name).join(', '), m.tool_calls.map(c => c.function.name + '\n' + c.function.arguments).join('\n\n')));
      }
    } else if (m.role === 'tool' || m.role === 'system') {
      const content = m.content || '', lineCount = content ? content.split('\n').length : 0;
      const failed = m.role === 'tool' && /^(NOT RUN:|Error:|Blocked|Failed|exit [1-9])/i.test(content.trim());
      const summary = m.role === 'system' ? 'Workspace instructions' : failed ? 'Tool blocked / error' : `Tool result · ${lineCount} ${lineCount === 1 ? 'line' : 'lines'}`;
      article.append(fold(entry.seq, 'result', summary, content, failed ? 'result-err' : ''));
    } else {
      // Pictures sent with a message show by name, size and dimensions, never as bytes;
      // one whose bytes expired shows the server's marker (the text the model was sent) instead.
      if (m.images?.length) { const list = el('ul', 'message-images'); list.append(...m.images.map(image => el('li', '', entry.image_markers?.[image.hash] ?? `${image.name} · ${fmtBytes(image.bytes)}${image.width && image.height ? ` · ${image.width}×${image.height}` : ''}`))); article.append(list); }
      article.append(el('pre', '', m.content || ''));
    }
    fragment.append(article);
  }
  $('messages').replaceChildren(fragment); $('older').hidden = nextBefore === null || viewLimited;
  controls();
  if (bottom) scrollToEnd(); else updateJumpButton();
}

async function history(older = false) {
  if (!selected || viewLimited) return;
  const id = selected, version = epoch, archive = $('archived').checked;
  const page = await api(`sessions/${id}/messages?include_archived=${archive}${older && nextBefore !== null ? '&before=' + nextBefore : ''}`);
  if (selected !== id || version !== epoch) return;
  const merged = new Map((older ? items : items.filter(e => e.seq < (page.entries[0]?.seq ?? Infinity))).map(e => [e.seq, e]));
  page.entries.forEach(e => merged.set(e.seq, e));
  const candidate = [...merged.values()].sort((a, b) => a.seq - b.seq);
  if (candidate.length > 500 || JSON.stringify(candidate).length > 8 * 1024 * 1024) { viewLimited = true; $('older').hidden = true; error('Transcript display limit reached. Reopen this chat for the latest page, or export it. All original messages remain saved.'); return; }
  const changed = candidate.length !== items.length || candidate.some((entry, i) => entry.seq !== items[i]?.seq || entry.active !== items[i]?.active);
  items = candidate;
  if (older || items.length === page.entries.length) nextBefore = page.next_before;
  if (changed) renderMessages(); else controls();
}

function renderSessions() {
  const fragment = document.createDocumentFragment();
  for (const s of sessionItems) {
    const button = el('button'), run = states.find(r => r.session === s.id), detail = el('small', '', run ? phaseLabel(run.phase) : (s.folder ? s.folder + ' · ' : '') + s.profile);
    if (drafts.has(s.id)) detail.textContent += ' · Draft';
    button.title = s.title;
    button.className = [s.id === selected ? 'selected' : '', run && active(run) ? 'running' : '', run?.approval ? 'attention' : ''].filter(Boolean).join(' ');
    button.setAttribute('aria-current', s.id === selected ? 'page' : 'false');
    button.append(el('span', 'chat-name', s.title), detail); button.onclick = () => openSession(s.id, s.title); fragment.append(button);
  }
  if (!sessionItems.length) fragment.append(el('p', '', 'No matching chats.'));
  $('sessions').replaceChildren(fragment); $('more-sessions').hidden = nextSessions === null;
}

async function sessions(more = false) {
  const version = ++listVersion, search = $('search').value, archive = $('chat-filter').value;
  const page = await api(`sessions?offset=${more ? nextSessions : 0}&archived=${archive}&search=${encodeURIComponent(search)}`);
  if (version !== listVersion) return;
  nextSessions = page.next_offset;
  sessionItems = more ? [...sessionItems, ...page.sessions] : page.sessions;
  renderSessions();
}
async function metadata() {
  if (!selected) return;
  const id = selected, version = epoch, result = await api(`sessions/${id}`);
  if (id !== selected || version !== epoch) return;
  info = result; $('title').textContent = info.title; controls();
}
async function openSession(id, title) {
  if (!saveDraft()) return;
  setDrawer(false);
  $('chat-tools').open = false;
  selected = id; epoch++; info = null; viewLimited = false; items = []; nextBefore = null; historyKey = ''; metaKey = ''; attachments = []; renderAttachments();
  $('prompt').value = drafts.get(draftKey()) || ''; $('title').textContent = title || 'New conversation';
  renderMessages(); renderSessions();
  try {
    if (id) {
      const version = epoch; await Promise.all([history(), metadata()]); if (version !== epoch) return;
      if (info?.draft && !drafts.has(id) && !$('prompt').value && drafts.size < 64) { drafts.set(id, info.draft); $('prompt').value = info.draft; }
      if (info?.draft_too_large) error('The saved composer draft exceeds the browser limit. Recover it on the host CLI.');
      scrollToEnd();
    }
  } catch (e) { error(e.message); }
  if (!id) $('prompt').focus();
}

function applyApprovalCeiling(result) {
  const ceiling = result.approval_ceiling || (result.approval_locked ? 'read-only' : result.approval_mode) || 'ask';
  const rank = { 'read-only': 0, ask: 1, trust: 2 }, maxRank = rank[ceiling] ?? 1, select = $('approval-mode');
  for (const opt of Array.from(select.options || [])) opt.disabled = (rank[opt.value] ?? 0) > maxRank;
  if ((rank[select.value] ?? 0) > maxRank) select.value = ceiling;
  select.disabled = maxRank === 0;
  select.title = maxRank === 0 ? 'The host was started read-only' : maxRank === 1 ? 'The host caps permissions at ask; restart with --approval trust to allow auto-approve' : '';
}

// ---- Polling backs off while nothing changes and while the page is hidden ----
const POLL_MS = 1200, POLL_IDLE_MAX_MS = 10000, POLL_HIDDEN_MS = 30000;
let idleSteps = 0, pollTimer;
function pollDelay() {
  if (document.hidden) return POLL_HIDDEN_MS;
  return Math.min(POLL_IDLE_MAX_MS, POLL_MS * 2 ** Math.max(0, idleSteps - 2));
}
function schedulePoll() {
  clearTimeout(pollTimer);
  pollTimer = setTimeout(async () => { await refresh(); schedulePoll(); }, pollDelay());
}
// Anything the user does, or a run that is working, returns polling to full speed.
function wake() { if (idleSteps) { idleSteps = 0; schedulePoll(); } }
document.addEventListener('pointerdown', wake);
document.addEventListener('keydown', wake);
document.addEventListener('visibilitychange', () => { if (!document.hidden) { idleSteps = 0; refresh().finally(schedulePoll); } });

async function refresh() {
  if (polling || !token || $('app').hidden) return;
  polling = true;
  try {
    const result = await api('status'); if (!token) return;
    states = result.states; $('workspace').textContent = result.workspace; $('workspace').title = result.workspace;
    applyApprovalCeiling(result);
    const current = state().approval_mode || $('approval-mode').value;
    $('permission').textContent = { ask: 'Changes need approval', 'read-only': 'Read only', trust: 'Auto · all tools approved' }[current];
    $('permission').setAttribute('data-mode', current);
    controls(); renderSessions();
    const allKey = states.map(s => s.run_id + ':' + s.phase).join('|');
    const quiet = allKey === runsKey && !states.some(s => active(s) || s.phase === 'maintaining');
    idleSteps = quiet ? idleSteps + 1 : 0;
    if (allKey !== runsKey) { runsKey = allKey; await sessions(); }
    const s = state(), key = [s.run_id, s.phase, s.notices?.length, s.transcript_version, selected].join('|');
    // The chat's stored state changes with a run or a transcript, not with each notice.
    const stored = [s.run_id, s.phase, s.transcript_version, selected].join('|');
    if (selected && key !== historyKey) {
      const version = epoch;
      await Promise.all([history(), ...(stored !== metaKey ? [metadata()] : [])]);
      if (version === epoch) { historyKey = key; metaKey = stored; }
    }
    maybeSendQueued();
  } catch (e) { if (token) error(e.message + ' · No action is automatically resubmitted.'); } finally { polling = false; }
}

const TOKEN_KEY = 'builder-remote-token';
function rememberToken(value) { try { if (value) localStorage.setItem(TOKEN_KEY, value); else localStorage.removeItem(TOKEN_KEY); } catch { /* Storage unavailable: the token stays in tab memory only. */ } }
function savedToken() { try { return localStorage.getItem(TOKEN_KEY) || ''; } catch { return ''; } }

async function connect(value, remember) {
  const version = ++connection; token = value;
  try {
    const [result, profiles] = await Promise.all([api('status'), api('profiles')]); states = result.states;
    if (!gatewayMode) rememberToken(remember ? token : '');
    $('approval-mode').value = result.approval_locked ? 'read-only' : result.approval_mode; applyApprovalCeiling(result);
    const options = () => profiles.profiles.map(p => { const option = el('option', '', `${p.name} · ${p.model}`); option.value = p.name; return option; });
    $('profile').replaceChildren(...options()); $('profile').value = profiles.default_profile;
    $('settings-profile').replaceChildren(...options()); $('settings-profile').value = profiles.default_profile;
    const schedulable = options(); schedulable.unshift($('sched-profile').firstElementChild); $('sched-profile').replaceChildren(...schedulable);
    $('login').hidden = true; $('gateway-setup').hidden = true; $('app').hidden = false; $('error').hidden = true;
    await Promise.all([sessions(), loadCommands()]);
    const latest = states.at(-1); if (latest?.session) await openSession(latest.session); else await openSession(null);
    await refresh(); idleSteps = 0; schedulePoll();
  } catch (e) {
    if (version !== connection) return;
    if (gatewayMode) showGatewaySetup(); else { token = ''; if (remember && /token/i.test(e.message)) rememberToken(''); $('app').hidden = true; $('login').hidden = false; }
    error(e.message);
  }
}

const DIALOGS = ['folder-dialog', 'palette-dialog', 'manage-dialog', 'export-dialog', 'file-dialog', 'settings-dialog', 'memory-dialog', 'schedules-dialog', 'doctor-dialog'];
$('connect').onsubmit = event => { event.preventDefault(); const value = $('token').value.trim(); $('token').value = ''; connect(value, $('remember').checked); };
$('disconnect').onclick = () => {
  token = gatewayMode ? 'gateway' : ''; rememberToken(''); newFolder = ''; planMode = false; attachments = []; commands = []; renderAttachments(); setDrawer(false); setInspector(false);
  browseVersion++; fileVersion++; modelsVersion++;
  for (const id of DIALOGS) $(id).close();
  connection++; epoch++; listVersion++; selected = null; items = []; states = []; info = null; sessionItems = []; drafts.clear(); queued.clear(); posting.clear();
  $('app').hidden = true; if (gatewayMode) showGatewaySetup(); else $('login').hidden = false;
  $('messages').replaceChildren(); $('sessions').replaceChildren(); $('prompt').value = ''; $('error').hidden = true; $('toast').hidden = true;
};
$('create-invitation').onclick = async () => {
  $('create-invitation').disabled = true; $('error').hidden = true;
  try {
    const response = await fetch('/api/gateway/invitations', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}', signal: AbortSignal.timeout(12000), cache: 'no-store' });
    const value = await response.json().catch(() => ({}));
    if (!response.ok) throw new Error(value.error || 'Could not create a pairing command');
    $('connect-command').textContent = value.command; $('invitation').hidden = false;
  } catch (e) { error(e.message); } finally { $('create-invitation').disabled = false; }
};
$('copy-connect').onclick = async () => { try { await navigator.clipboard.writeText($('connect-command').textContent); $('copy-connect').textContent = 'Copied'; } catch { error('Clipboard unavailable. Select the command and copy it manually.'); } };
$('new').onclick = () => openSession(null);
$('menu').onclick = () => setDrawer(true); $('drawer-close').onclick = () => setDrawer(false);
$('inspector-toggle').onclick = () => setInspector(!inspectorOpen);
$('inspector-close').onclick = () => setInspector(false);
$('jump-latest').onclick = () => scrollToEnd();
document.querySelector('.conversation').addEventListener('scroll', updateJumpButton);

$('more-sessions').onclick = guard(() => sessions(true));
$('search').oninput = () => { clearTimeout(searchTimer); searchTimer = setTimeout(guard(() => sessions()), 250); };
$('chat-filter').onchange = guard(() => sessions());
$('older').onclick = guard(() => history(true));
$('archived').onchange = () => { epoch++; viewLimited = false; items = []; nextBefore = null; renderMessages(); guard(() => history())(); };
$('prompt').oninput = () => { const key = draftKey(); if (queued.has(key)) { if ($('prompt').value.trim()) queued.set(key, $('prompt').value); else queued.delete(key); } saveDraft(); renderSessions(); };

async function run(action) {
  const id = selected, key = draftKey(), version = connection, request_id = requestId();
  const submittedDraft = action.action === 'message' && typeof action.prompt === 'string' ? action.prompt : $('prompt').value;
  if (posting.has(key) || info?.archived) return;
  if (compacting(state()) && action.action === 'message') {
    if (!submittedDraft.trim() || !saveDraft()) return;
    queued.set(key, submittedDraft);
    controls();
    return;
  }
  if (busy()) return;
  const queuedSend = action.action === 'message' && queued.get(key) === submittedDraft;
  if (!saveDraft()) return; posting.add(key); controls(); $('error').hidden = true; idleSteps = 0;
  async function accepted(result) {
    if (action.action === 'message' && drafts.get(key) === submittedDraft) { drafts.delete(key); if (draftKey() === key) $('prompt').value = ''; }
    if (queuedSend && queued.get(key) === submittedDraft) queued.delete(key);
    if (selected === id) await openSession(result.session);
    await sessions(); await refresh();
  }
  const sendsMessage = action.action === 'message';
  const runBody = {
    request_id, session: id, profile: id ? null : $('profile').value, workspace: id ? null : newFolder,
    approval: $('approval-mode').value, operation: action,
    ...(planMode ? { plan_mode: true } : {}),
    ...(sendsMessage && attachments.length ? { attachments: [...attachments] } : {}),
  };
  try { await accepted(await api('run', runBody)); }
  catch (e) {
    if (version !== connection) return;
    if (queuedSend) queued.delete(key);
    error(e.message + ' · Check this chat before sending again.');
    // A lost acknowledgement is recovered only by its exact request ID. Never replay a write.
    try { const result = await api('status'); states = result.states; if (states.find(s => s.run_id === request_id)) { await sessions(); await refresh(); } } catch { /* The original error remains visible. */ }
  } finally { if (version === connection) { posting.delete(key); controls(); } }
}
function maybeSendQueued() {
  const key = draftKey(), prompt = queued.get(key), s = state();
  if (!prompt || !selected || posting.has(key) || info?.archived || s.phase !== 'complete' || s.compacting) return;
  run({ action: 'message', prompt });
}

$('composer').onsubmit = e => { e.preventDefault(); const prompt = $('prompt').value; if (prompt.trim()) run({ action: 'message', prompt }); };
const touch = () => typeof matchMedia === 'function' && matchMedia('(pointer: coarse)').matches;
$('prompt').onkeydown = e => { if (e.key === 'Enter' && !e.shiftKey && !e.isComposing && !touch()) { e.preventDefault(); $('composer').requestSubmit(); } };
$('retry').onclick = () => run({ action: 'retry' });
$('compact').onclick = () => showDialog('compact', 'Compact context?', 'Builder will summarize older context for this chat. The complete original transcript stays saved and exportable.', 'Compact');
$('pause').onclick = guard(async () => { await api('pause', { run_id: state().run_id }); await refresh(); });
async function approve(allow, scope) {
  const s = state(); if (!s.approval) return;
  const buttons = ['allow', 'deny', 'allow-grant'];
  buttons.forEach(id => { $(id).disabled = true; });
  try { await api('approval', { run_id: s.run_id, approval_id: s.approval.id, allow, ...(allow ? { scope } : {}) }); await refresh(); }
  catch (e) { error(e.message); }
  finally { buttons.forEach(id => { $(id).disabled = false; }); }
}
$('allow').onclick = () => approve(true, 'once'); $('deny').onclick = () => approve(false);
$('allow-grant').onclick = () => approve(true, 'grant');

// ---- Chat management: rename, rewind, undo (with confirmation), cancel, compact ----
function showDialog(action, title, description, confirm) {
  dialog = { action, id: selected, tip: info?.tip, confirmed: false };
  $('dialog-title').textContent = title; $('dialog-description').textContent = description; $('dialog-confirm').textContent = confirm;
  $('chat-name').hidden = $('rename-label').hidden = action !== 'rename'; $('chat-name').required = action === 'rename'; $('chat-name').value = info?.title || '';
  $('dialog-files').hidden = true;
  $('manage-dialog').showModal(); if (action === 'rename') $('chat-name').select();
}
$('rename').onclick = () => showDialog('rename', 'Name this chat', 'Choose a name that makes this conversation easy to find.', 'Save name');
$('rewind').onclick = () => showDialog('rewind', 'Rewind the last turn?', 'The latest user turn and its replies will be archived. Its prompt returns to the composer, replacing any unsent draft in this chat. Files and commands already executed are not undone.', 'Rewind turn');
$('undo').onclick = () => showDialog('undo', 'Undo the last turn and restore files?', 'The latest user turn is archived and the files it changed are restored from checkpoints. The host may ask you to confirm the list first.', 'Undo turn');
$('cancel-turn').onclick = () => showDialog('cancel', 'Cancel the saved turn?', 'Close this unfinished turn without replaying tools. Completed effects remain; uncertain tool execution still requires inspection on the host.', 'Cancel turn');
$('dialog-cancel').onclick = () => $('manage-dialog').close();
// The host lists the files an undo would restore or delete and waits. The undo
// is sent again with `confirm: true` only when the person confirms that list.
function askToConfirmRestore(files) {
  dialog.confirmed = true;
  $('dialog-title').textContent = 'Confirm file restore';
  $('dialog-description').textContent = `Undoing this turn will restore or delete ${files.length} file(s) in the workspace:`;
  $('dialog-files').replaceChildren(...files.slice(0, 50).map(file => el('li', '', file)), ...(files.length > 50 ? [el('li', '', `…and ${files.length - 50} more`)] : []));
  $('dialog-files').hidden = false; $('dialog-confirm').textContent = 'Restore these files';
  $('chat-name').hidden = $('rename-label').hidden = true;
  $('manage-dialog').showModal();
}
async function changeChat(id, change) {
  const result = await api(`sessions/${id}`, change);
  states = states.filter(s => s.session !== id);
  if (change.action === 'rewind') {
    if (result.draft) drafts.set(id, result.draft); else drafts.delete(id);
    if (selected === id) $('prompt').value = result.draft || '';
    if (!result.draft) error('The rewound prompt exceeds the browser limit. Recover it with the host CLI.');
  }
  if (change.action === 'undo') notice(`Undid ${result.undone} turn(s); restored ${result.restored.length} file(s).`);
  if (result.uncertain) error(`${result.uncertain} uncertain tool execution(s) need inspection on the host before continuing.`);
  if (selected === id) await openSession(id);
  await sessions();
}
$('manage-form').onsubmit = async e => {
  e.preventDefault(); const { action, id, tip, confirmed } = dialog; $('manage-dialog').close();
  const extra = action === 'rename' ? { title: $('chat-name').value }
    : action === 'undo' ? { expected_tip: tip, turns: 1, restore_files: true, ...(confirmed ? { confirm: true } : {}) }
    : { expected_tip: tip };
  try { if (action === 'compact') { if (selected === id) await run({ action: 'compact' }); } else await changeChat(id, { action, ...extra }); }
  catch (failure) {
    if (failure.body?.needs_confirmation && action === 'undo') askToConfirmRestore(failure.body.files);
    else error(failure.message + ' · Refresh this chat before trying again.');
  }
};
$('archive-chat').onclick = guard(() => changeChat(selected, { action: 'archive', archived: !info.archived }));
$('export').onclick = async () => {
  const id = selected, title = info?.title || 'Builder chat', version = connection, include = $('archived').checked; $('export').disabled = true;
  try {
    let before = null, entries = [], bytes = 0;
    do {
      const page = await api(`sessions/${id}/messages?include_archived=${include}${before === null ? '' : '&before=' + before}`);
      entries = [...page.entries, ...entries]; bytes += JSON.stringify(page.entries).length;
      if (entries.length > 5000 || bytes > 32 * 1024 * 1024) throw new Error('Browser export limit reached (5,000 messages / 32 MiB). Use builder export on the host for the full transcript.');
      before = page.next_before;
    } while (before !== null);
    const text = JSON.stringify({ title, session: id, includes_rewound: include, entries }, null, 2);
    if (exportUrl) URL.revokeObjectURL(exportUrl);
    exportUrl = URL.createObjectURL(new Blob([text], { type: 'application/json' }));
    $('download-transcript').href = exportUrl; $('download-transcript').download = `builder-${id}.json`;
    $('export-text').value = text; $('copy-transcript').textContent = 'Copy transcript'; $('export-dialog').showModal();
  } catch (e) { if (version === connection) error(e.message); } finally { $('export').disabled = false; }
};
$('close-export').onclick = () => $('export-dialog').close();
$('export-dialog').onclose = () => { if (exportUrl) URL.revokeObjectURL(exportUrl); exportUrl = null; $('download-transcript').removeAttribute('href'); $('export-text').value = ''; };
$('copy-transcript').onclick = async () => { try { await navigator.clipboard.writeText($('export-text').value); $('copy-transcript').textContent = 'Copied'; } catch { $('export-text').select(); error('Clipboard unavailable. Copy the selected transcript text manually.'); } };

// ---- Folder chooser for new chats ----
async function browse(path) {
  const version = ++browseVersion;
  try {
    const listing = await api('folders?path=' + encodeURIComponent(path));
    if (version !== browseVersion) return;
    browsePath = listing.path; $('folder-path').textContent = folderLabel(listing.path); $('folder-up').disabled = listing.parent === null;
    $('folder-up').onclick = () => browse(listing.parent ?? '');
    const buttons = listing.folders.map(name => { const button = el('button', '', name + '/'); button.type = 'button'; button.onclick = () => browse(joinPath(listing.path, name)); return button; });
    if (!listing.folders.length) buttons.push(el('p', '', 'No subfolders here.'));
    if (listing.limited) buttons.push(el('p', '', 'Only the first 500 folders are shown.'));
    $('folder-list').replaceChildren(...buttons);
    if (!$('folder-dialog').open) $('folder-dialog').showModal();
  } catch (e) { if (version !== browseVersion) return; error(e.message); if (!$('folder-dialog').open) newFolder = ''; }
}
$('folder').onclick = () => browse(newFolder);
$('folder-cancel').onclick = () => { browseVersion++; $('folder-dialog').close(); };
$('folder-dialog').oncancel = () => { browseVersion++; };
$('folder-use').onclick = () => { browseVersion++; newFolder = browsePath; $('folder-dialog').close(); controls(); $('prompt').focus(); };
document.querySelectorAll('[data-prompt]').forEach(button => { button.onclick = () => { $('prompt').value = button.dataset.prompt; saveDraft(); $('prompt').focus(); }; });

// ---- Plan mode: a flag on each run from this tab; the host keeps no plan state ----
$('plan-toggle').onclick = () => { planMode = !planMode; controls(); };
$('execute-plan').onclick = () => { planMode = false; controls(); };

// ---- Attachments: workspace files sent with the next message ----
function renderAttachments() {
  $('attachments').hidden = !attachments.length;
  $('attachments').replaceChildren(...attachments.map(path => {
    const chip = el('span', 'chip'), remove = el('button', 'quiet', '✕'); remove.type = 'button'; remove.setAttribute('aria-label', `Remove ${path}`);
    remove.onclick = () => { attachments = attachments.filter(p => p !== path); renderAttachments(); };
    chip.append(el('span', '', path), remove); return chip;
  }));
}
async function browseFiles(path) {
  const version = ++fileVersion, query = workspaceQuery();
  try {
    const listing = await api(`files?path=${encodeURIComponent(path)}${query ? '&' + query : ''}`);
    if (version !== fileVersion) return;
    $('file-path').textContent = folderLabel(listing.path);
    $('file-up').disabled = !listing.path; $('file-up').onclick = () => browseFiles(parentOf(listing.path));
    const rows = listing.entries.map(entry => {
      const full = joinPath(listing.path, entry.name), button = el('button'); button.type = 'button';
      if (entry.kind === 'dir') { button.textContent = entry.name + '/'; button.onclick = () => browseFiles(full); return button; }
      const attached = attachments.includes(full);
      button.setAttribute('aria-pressed', String(attached));
      button.append(el('span', '', entry.name), tag(attached ? 'Attached' : entry.size == null ? 'Attach' : fmtBytes(entry.size), attached ? 'accent' : ''));
      button.onclick = () => { attachments = attached ? attachments.filter(p => p !== full) : [...attachments, full]; renderAttachments(); browseFiles(listing.path); };
      return button;
    });
    $('file-list').replaceChildren(...(rows.length ? rows : [el('p', '', 'No files or subfolders here.')]));
    if (!$('file-dialog').open) $('file-dialog').showModal();
  } catch (e) { if (version === fileVersion) error(e.message); }
}
$('attach-open').onclick = () => browseFiles('');
$('file-close').onclick = () => { fileVersion++; $('file-dialog').close(); };
$('file-dialog').oncancel = () => { fileVersion++; };

// ---- Model and session settings ----
const status = (id, message) => { $(id).textContent = message; $(id).hidden = false; };
async function setOverrides(change, done) {
  await api(`sessions/${selected}`, { action: 'set_overrides', ...change });
  await Promise.all([metadata(), sessions()]); renderSettings(); status('settings-status', done);
  if ($('settings-dialog').open && selected) await loadRouting(true).catch(e => routingStatus(e.message, true));
}
function card(title, tags, actions, text) {
  const node = el('div', 'card'), row = el('div', 'card-row'), head = el('div', 'card-title');
  head.append(el('strong', '', title), ...tags);
  const buttons = el('div', 'card-actions'); buttons.append(...actions); row.append(head, buttons); node.append(row);
  if (text) node.append(el('p', '', text));
  return node;
}
function button(label, onclick, extra = '') { const b = el('button', extra, label); b.type = 'button'; b.onclick = onclick; return b; }
function renderSettings() {
  $('session-settings').hidden = !selected;
  if (!selected || !info) return;
  $('settings-profile').value = info.profile;
  const rows = info.overrides.map(o => card(`${o.key} = ${o.value}`, [], [button('Remove', guard(() => setOverrides({ unset: [o.key] }, `Removed ${o.key}.`)), 'quiet')]));
  $('overrides-list').replaceChildren(...(rows.length ? rows : [empty('No overrides: this chat uses its profile as configured.')]));
}
// ---- Role routing: each role's target is an override of this chat, set through set_overrides ----
let routing = null, routingVersion = 0;
const routingStatus = (message, refused) => { const node = $('routing-status'); node.textContent = message; node.hidden = !message; if (refused) node.setAttribute('data-tone', 'refused'); else node.removeAttribute('data-tone'); };
function routingOptions(data, current) {
  const options = [new Option('unset', '')];
  for (const t of data.targets) {
    options.push(new Option(`${t.profile}: profile default model`, `${t.profile}/`));
    for (const m of t.models) options.push(new Option(`${t.profile}/${m}`, `${t.profile}/${m}`));
  }
  if (current && !options.some(o => o.value === current)) options.push(new Option(current, current));
  return options;
}
function renderRouting() {
  // Without a stored answer there is nothing to toggle: never leave a control showing a state the host did not give.
  $('routing-stall').disabled = !routing;
  if (!routing) { $('routing-roles').replaceChildren(); $('routing-stall').checked = false; return; }
  const rows = routing.roles.map(role => {
    const node = el('div', 'card'), select = el('select'), label = el('label', '', role.role);
    select.id = `routing-${role.role}`; label.setAttribute('for', select.id);
    select.append(...routingOptions(routing, role.target)); select.value = role.target ?? '';
    select.onchange = () => setRole(role, select.value);
    const head = el('div', 'card-row'), title = el('div', 'card-title');
    title.append(label);
    if (role.model) title.append(tag(`${role.profile} · ${role.model}`));
    head.append(title, select); node.append(head);
    if (role.refusal) { const why = el('p', 'routing-refusal', `Refused: ${role.refusal}`); why.setAttribute('role', 'alert'); node.append(why); }
    return node;
  });
  $('routing-roles').replaceChildren(...rows);
  $('routing-stall').checked = routing.escalate_on_stall;
}
async function loadRouting(keepStatus) {
  const version = ++routingVersion;
  if (!keepStatus) routingStatus('');
  const data = await api(`sessions/${selected}/routing`);
  if (version !== routingVersion) return;
  routing = data; renderRouting();
}
// A refusal comes back as an error from the host: show it beside the roles and put the controls back to what is stored.
async function changeRouting(change, done) {
  try {
    await api(`sessions/${selected}`, { action: 'set_overrides', ...change });
    await Promise.all([metadata(), sessions()]); renderSettings(); await loadRouting(); routingStatus(done, false);
  } catch (e) { routingStatus(e.message, true); renderRouting(); }
}
// An unset role is a setting of this chat (`key=unset`, as `/routing <role> unset` writes it), not a return to config.toml, so what the host then shows is what was chosen.
const setRole = (role, value) => changeRouting({ set: [`${role.key}=${value || 'unset'}`] }, value ? `${role.role} now goes to ${value}.` : `${role.role} is unset for this chat.`);
$('routing-stall').onchange = () => changeRouting({ set: [`routing.escalate_on_stall=${$('routing-stall').checked}`] }, `Stall escalation is ${$('routing-stall').checked ? 'on' : 'off'}.`);

async function loadModels() {
  const version = ++modelsVersion;
  const data = await api('models' + (selected ? `?session=${encodeURIComponent(selected)}` : ''));
  if (version !== modelsVersion) return;
  $('models-meta').textContent = selected ? `Profile ${data.profile} · active model ${info?.model ?? '…'}` : `Profile ${data.profile} (open a chat to choose its model)`;
  const rows = data.models.map(m => {
    const current = !!info && m.id === info.model;
    const use = selected ? [button(current ? 'Active' : 'Use this model', guard(() => setOverrides({ model: m.id }, `This chat now uses ${m.id}.`)))] : [];
    if (use[0]) use[0].disabled = current;
    return card(m.id, m.context_window ? [tag(`${fmtTokens(m.context_window)} context`)] : [], use);
  });
  $('models-list').replaceChildren(...(rows.length ? rows : [empty('The profile reports no models.')]));
}
async function openSettings() {
  // The roles on screen belong to the chat that was open before: take them away at once, and make a load still on its way for that chat unwelcome, so nothing of it can be clicked while the models load.
  setDrawer(false); $('settings-status').hidden = true; renderSettings();
  routingVersion++; routing = null; renderRouting(); $('routing-section').hidden = !selected;
  if (!$('settings-dialog').open) $('settings-dialog').showModal();
  try { await loadModels(); } catch (e) { error(e.message); }
  if (selected) try { await loadRouting(); } catch (e) { routingStatus(e.message, true); }
}

async function escalate() {
  if (!selected) { notice('Open a chat to escalate it.'); return; }
  try {
    const result = await api(`sessions/${selected}`, { action: 'escalate' });
    await Promise.all([metadata(), sessions()]);
    notice(`Escalated to ${result.profile} (${result.model})${result.overrides_cleared ? '; this chat\'s overrides were cleared.' : '.'}`);
    if ($('settings-dialog').open) { renderSettings(); await loadModels(); await loadRouting(); }
  } catch (e) { error(e.message); }
}
$('settings-open').onclick = () => openSettings();
$('settings-close').onclick = () => $('settings-dialog').close();
$('switch-profile').onclick = guard(async () => {
  const result = await api(`sessions/${selected}`, { action: 'switch_profile', profile: $('settings-profile').value });
  info = result; await Promise.all([metadata(), sessions()]); renderSettings(); await loadModels(); await loadRouting();
  status('settings-status', `Switched to ${$('settings-profile').value}. Overrides and approval grants were cleared.`);
});
$('escalate-btn').onclick = () => escalate();
// The text stays in the field when the host refuses it, so it can be corrected.
$('overrides-form').onsubmit = guard(async event => {
  event.preventDefault();
  const value = $('ovr-set').value.trim();
  if (!value) return;
  await setOverrides({ set: [value] }, `Set ${value}.`);
  $('ovr-set').value = '';
});
$('overrides-clear').onclick = guard(() => setOverrides({ clear: true }, 'Session overrides cleared.'));

// ---- Memories: project scope, real kinds only ----
// `finding` and `preference` are the only kinds the host stores; pinned and the
// evidence kind are shown as they are.
const KIND_TONES = { finding: 'accent', preference: 'violet' };
const kindTone = kind => KIND_TONES[kind] || '';
const forgettingMemories = new Set();
let memoriesVersion = 0, memoryTimer;
async function loadMemories() {
  const version = ++memoriesVersion;
  const query = $('memory-search').value.trim(), workspace = workspaceQuery();
  const data = await api('memories?' + [workspace, query ? `query=${encodeURIComponent(query)}` : ''].filter(Boolean).join('&'));
  if (version !== memoriesVersion) return;
  $('memory-meta').textContent = `${data.memories.length} project ${data.memories.length === 1 ? 'memory' : 'memories'}${query ? ' match' : ''}`;
  const change = (action, key) => guard(async () => { await api('memories', { action, key, ...(workspace ? { workspace: folderOf() } : {}) }); forgettingMemories.delete(key); await loadMemories(); });
  const rows = data.memories.map(m => {
    const tags = [tag(m.kind, kindTone(m.kind))];
    if (m.pinned) tags.push(tag('pinned', 'amber'));
    if (m.stale) tags.push(tag('stale', 'rose'));
    if (m.evidence) tags.push(tag(m.evidence));
    tags.push(tag(`${Math.round(m.confidence * 100)}%`));
    const sure = forgettingMemories.has(m.key);
    const forget = button(sure ? 'Confirm forget' : 'Forget', sure ? change('forget', m.key) : guard(() => { forgettingMemories.add(m.key); return loadMemories(); }));
    const node = card(m.key, tags, [button(m.pinned ? 'Unpin' : 'Pin', change(m.pinned ? 'unpin' : 'pin', m.key)), forget], m.text);
    node.classList.toggle('stale', !!m.stale);
    return node;
  });
  $('memory-list').replaceChildren(...(rows.length ? rows : [empty('No memories match.')]));
}
async function openMemory() {
  setDrawer(false); $('memory-status').hidden = true; forgettingMemories.clear();
  if (!$('memory-dialog').open) $('memory-dialog').showModal();
  try { await loadMemories(); } catch (e) { error(e.message); }
}
$('memory-open').onclick = () => openMemory();
$('memory-close').onclick = () => $('memory-dialog').close();
// One search a pause in typing, and only the newest answer is shown.
$('memory-search').oninput = () => { clearTimeout(memoryTimer); memoryTimer = setTimeout(guard(() => loadMemories()), 250); };
$('memory-consolidate').onclick = guard(async () => {
  const { report } = await api('memories', { action: 'consolidate', ...(folderOf() ? { workspace: folderOf() } : {}) });
  status('memory-status', `Consolidated ${report.scanned} notes: merged ${report.merged_duplicates} duplicates, pruned ${report.pruned_stale} stale and ${report.pruned_capacity} over capacity, kept ${report.preserved_pins} pinned.`);
  await loadMemories();
});

// ---- Schedules ----
const forgettingSchedules = new Set();
async function loadSchedules() {
  const workspace = workspaceQuery();
  const data = await api('schedules' + (workspace ? '?' + workspace : ''));
  const rows = data.schedules.map(s => {
    const paused = s.state === 'paused';
    const tags = [tag(s.state, paused ? 'amber' : 'green'), tag(s.cadence, 'accent'), tag(`profile ${s.profile}`), tag(`access ${String(s.access).replace('_', '-')}`, s.access === 'trust' ? 'rose' : null)];
    if (s.next_due) tags.push(tag(`next ${new Date(s.next_due * 1000).toLocaleString()}`));
    if (s.last_status) tags.push(tag(`last ${s.last_status}`, s.last_status === 'succeeded' ? 'green' : 'rose'));
    const change = (action, label) => button(label, guard(async () => { await api(`schedules/${s.id}`, { action }); forgettingSchedules.delete(s.id); await loadSchedules(); }));
    const remove = forgettingSchedules.has(s.id) ? change('delete', 'Confirm delete') : button('Delete', guard(() => { forgettingSchedules.add(s.id); return loadSchedules(); }));
    return card(s.prompt, tags, [change(paused ? 'resume' : 'pause', paused ? 'Resume' : 'Pause'), remove]);
  });
  $('schedules-list').replaceChildren(...(rows.length ? rows : [empty('No schedules in this workspace.')]));
}
async function openSchedules() {
  setDrawer(false); forgettingSchedules.clear();
  if (!$('schedules-dialog').open) $('schedules-dialog').showModal();
  try { await loadSchedules(); } catch (e) { error(e.message); }
}
$('schedules-open').onclick = () => openSchedules();
$('schedules-close').onclick = () => $('schedules-dialog').close();
// An edited form is another schedule, so it gets its own request id; the host answers a reused id with another body as a conflict.
$('schedule-add-form').oninput = $('schedule-add-form').onchange = () => { scheduleRequest = ''; };
// One request id per creation attempt: a retry after a lost reply is answered
// with the schedule the first attempt made instead of creating a second.
$('schedule-add-form').onsubmit = guard(async event => {
  event.preventDefault();
  scheduleRequest ||= requestId();
  const profile = $('sched-profile').value;
  await api('schedules', {
    request_id: scheduleRequest, ...(folderOf() ? { workspace: folderOf() } : {}),
    cadence: $('sched-cadence').value.trim(), prompt: $('sched-prompt').value.trim(), ...(profile ? { profile } : {}),
  });
  scheduleRequest = ''; $('sched-cadence').value = ''; $('sched-prompt').value = '';
  await loadSchedules();
});

// ---- Doctor ----
async function loadDoctor() {
  const data = await api('diagnostics');
  const rows = data.checks.map(c => card(c.name, [tag(c.status, { ok: 'green', warn: 'amber', fail: 'rose' }[c.status])], [], c.detail));
  $('doctor-body').replaceChildren(...(rows.length ? rows : [empty('The host reported no checks.')]));
}
async function openDoctor() {
  setDrawer(false);
  if (!$('doctor-dialog').open) $('doctor-dialog').showModal();
  try { await loadDoctor(); } catch (e) { error(e.message); }
}
$('doctor-open').onclick = () => openDoctor();
$('doctor-refresh').onclick = guard(() => loadDoctor());
$('doctor-close').onclick = () => $('doctor-dialog').close();

setInterval(async () => {
  if (!gatewayMode || gatewayPoll || document.hidden || !$('app').hidden) return;
  gatewayPoll = true;
  try { const result = await gatewayStatus(); if (result?.connected) await connect('gateway', false); else if (result) showGatewaySetup(result); } catch (e) { error(e.message); }
  finally { gatewayPoll = false; }
}, 1500);
initialize();
