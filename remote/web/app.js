'use strict';
const $ = id => document.getElementById(id);
let token = '', selected = null, states = [], info = null, nextBefore = null, nextSessions = null;
let polling = false, epoch = 0, connection = 0, historyKey = '', items = [], sessionItems = [], viewLimited = false;
let exportUrl = null;
let newFolder = '', browsePath = '', browseVersion = 0;
let gatewayMode = false, gatewayPoll = false;
const folderLabel = folder => folder || 'workspace root';
// Keep keyboard focus in the phone drawer while the workspace is covered.
let drawerOpen = false;
function setDrawer(open) {
  const wasOpen = drawerOpen; drawerOpen = open;
  $('side').setAttribute('data-open', String(open)); $('menu').setAttribute('aria-expanded', String(open));
  for (const id of ['workspace-main', 'side-top', 'new']) $(id).inert = open;
  if (open) $('search').focus(); else if (wasOpen) $('menu').focus();
}
document.addEventListener('keydown', event => {
  if (event.key === 'Escape') {
    if (drawerOpen) setDrawer(false);
    if ($('chat-tools').open) { $('chat-tools').open = false; $('chat-tools').querySelector('summary').focus(); }
  }
  if (!drawerOpen || event.key !== 'Tab') return;
  const focusable = [...$('drawer').querySelectorAll('button, input, select')].filter(el => !el.disabled && el.getClientRects().length);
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
function atEnd() { const pane = document.querySelector('.conversation'), page = document.scrollingElement; return pane.scrollHeight - pane.scrollTop - pane.clientHeight < 90 && (!page || page.scrollHeight - page.scrollTop - page.clientHeight < 90); }
function scrollToEnd() { const pane = document.querySelector('.conversation'), page = document.scrollingElement; pane.scrollTop = pane.scrollHeight; if (page) page.scrollTop = page.scrollHeight; }
let listVersion = 0, runsKey = '', searchTimer, dialogAction = null, dialogChat = null, dialogTip = null;
const drafts = new Map(), queued = new Map(), posting = new Set();
const draftKey = () => selected || 'new';
const state = () => states.find(s => s.session === selected) || {};
const active = s => ['running', 'awaiting_approval'].includes(s.phase);
const busy = () => active(state());
const compacting = s => (s.compacting || s.operation === 'compact') && ['running', 'maintaining'].includes(s.phase);
function requestId() { const b = crypto.getRandomValues(new Uint8Array(16)); b[6] = (b[6] & 15) | 64; b[8] = (b[8] & 63) | 128; const h = [...b].map(x => x.toString(16).padStart(2,'0')).join(''); return `${h.slice(0,8)}-${h.slice(8,12)}-${h.slice(12,16)}-${h.slice(16,20)}-${h.slice(20)}`; }
function error(message) { $('error').textContent = message; $('error').hidden = false; }
$('error').onclick = () => { $('error').hidden = true; };
async function api(path, body) {
  const version = connection;
  const response = await fetch('/api/' + path, { method: body ? 'POST' : 'GET', headers: { 'X-Builder-Token': token, ...(body ? { 'Content-Type': 'application/json' } : {}) }, body: body ? JSON.stringify(body) : undefined, signal: AbortSignal.timeout(12000), cache: 'no-store' });
  const value = await response.json().catch(() => ({ error: `Host returned HTTP ${response.status}` }));
  if (version !== connection) throw new Error('Connection changed');
  if (!response.ok) throw new Error(value.error || 'Request failed');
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
  $('activity').textContent = busy() ? s.notices?.at(-1) || '' : '';
  $('live').hidden = !s.preview && !s.thinking; $('thinking-live').hidden = !s.thinking; $('thinking').textContent = s.thinking || ''; $('preview').textContent = (s.preview || '') + (s.preview_limited ? '\n[Preview limit reached. The complete committed response will appear in history.]' : '');
  todoBoard(s);
  $('approval').hidden = !s.approval;
  if (s.approval) $('action').textContent = s.approval.description;
  $('chat-error').hidden = !s.error; $('chat-error').textContent = s.error || '';
  $('archive-option').hidden = !selected;
  $('empty').hidden = items.length > 0 || busy(); $('chat-tools').hidden = !selected;
  for (const id of ['rename', 'archive-chat', 'rewind', 'compact']) $(id).disabled = pending || busy() || s.phase === 'maintaining' || !info;
  $('rewind').disabled ||= !!archived || !items.some(e => e.active && e.message.role === 'user');
  $('compact').disabled ||= !!archived || !!info?.pending;
  $('archive-chat').textContent = archived ? 'Restore chat' : 'Archive';
  $('profile').disabled = !!selected || pending;
  $('folder').disabled = !!selected || pending;
  $('folder').textContent = folderLabel(selected ? (info ? info.folder : '…') : newFolder); $('folder').title = selected ? 'Saved chats keep their folder' : 'Choose the folder this chat works in';
  if (info?.session?.profile) $('profile').value = info.session.profile;
  const count = states.filter(s => active(s) || s.phase === 'maintaining').length;
  $('running-count').textContent = `${count} of 4 chats running · drafts stay in this tab`;
}
let todoKey = '';
function todoBoard(s) {
  const list = s.todos || [], done = list.filter(t => t.status === 'completed').length;
  $('todos').hidden = !list.length || (!busy() && done === list.length);
  $('todo-progress').textContent = `${done} of ${list.length} done`;
  const key = JSON.stringify(list);
  if (key === todoKey) return;
  todoKey = key;
  $('todo-list').replaceChildren(...list.map(t => { const li = document.createElement('li'); li.className = t.status; li.textContent = t.content; return li; }));
}
function prose(content) {
  const div = document.createElement('div'); div.className = 'prose';
  const parts = content.split(/(^```[^\n]*\n[\s\S]*?^```\s*$)/gm);
  for (const part of parts) {
    if (!part) continue;
    if (part.startsWith('```')) {
      const first = part.indexOf('\n'), code = part.slice(first + 1).replace(/\n```\s*$/, '');
      const block = document.createElement('div'), heading = document.createElement('div'), label = document.createElement('span'), copy = document.createElement('button'), pre = document.createElement('pre');
      block.className = 'code-block'; heading.className = 'code-heading'; label.textContent = part.slice(3, first) || 'code'; copy.className = 'quiet'; copy.textContent = 'Copy'; pre.textContent = code;
      copy.onclick = async () => { try { await navigator.clipboard.writeText(code); copy.textContent = 'Copied'; } catch { error('Clipboard unavailable. Select the code and copy it manually.'); } };
      heading.append(label, copy); block.append(heading, pre); div.append(block);
    } else { const p = document.createElement('p'); p.textContent = part.trim(); div.append(p); }
  }
  return div;
}
function renderMessages() {
  const bottom = atEnd();
  const expanded = new Set([...$('messages').querySelectorAll('details[open]')].map(el => el.dataset.key));
  const fragment = document.createDocumentFragment();
  // Collapsed sections remember their open state across polls by seq and kind.
  const fold = (seq, kind, title, text) => { const details = document.createElement('details'), summary = document.createElement('summary'), pre = document.createElement('pre'); details.dataset.key = seq + ':' + kind; details.className = kind; summary.textContent = title; pre.textContent = text; details.open = expanded.has(details.dataset.key); details.append(summary, pre); return details; };
  for (const entry of items) {
    const m = entry.message, article = document.createElement('article'); article.className = 'message ' + m.role; article.dataset.seq = String(entry.seq);
    const label = document.createElement('div'); label.className = 'message-label'; label.textContent = (m.role === 'assistant' ? 'BUILDER' : m.role.toUpperCase()) + (entry.active ? '' : ' · REWOUND'); article.append(label);
    if (!entry.active) article.setAttribute('aria-disabled', 'true');
    if (m.role === 'assistant') {
      // Reasoning stays folded; the explanation the model wrote alongside its tool calls stays visible so the transcript reads as a narrative, not a list of calls.
      if (m.reasoning) article.append(fold(entry.seq, 'thinking', 'Thinking', m.reasoning));
      if (m.content?.trim()) article.append(prose(m.content));
      if (m.tool_calls?.length) article.append(fold(entry.seq, 'calls', m.tool_calls.map(c => c.function.name).join(', '), m.tool_calls.map(c => c.function.name + '\n' + c.function.arguments).join('\n\n')));
    } else if (m.role === 'tool' || m.role === 'system') article.append(fold(entry.seq, 'result', m.role === 'system' ? 'Workspace instructions' : 'Tool result', m.content || ''));
    else { const pre = document.createElement('pre'); pre.textContent = m.content || ''; article.append(pre); }
    fragment.append(article);
  }
  $('messages').replaceChildren(fragment); $('older').hidden = nextBefore === null || viewLimited; controls();
  if (bottom) scrollToEnd();
}
async function history(older = false) {
  if (!selected || viewLimited) return;
  const id = selected, version = epoch, archive = $('archived').checked;
  const page = await api(`sessions/${id}/messages?include_archived=${archive}${older && nextBefore !== null ? '&before=' + nextBefore : ''}`);
  if (selected !== id || version !== epoch) return;
  const merged = new Map((older ? items : items.filter(e => e.seq < (page.entries[0]?.seq ?? Infinity))).map(e => [e.seq, e]));
  page.entries.forEach(e => merged.set(e.seq, e));
  const candidate = [...merged.values()].sort((a,b) => a.seq-b.seq);
  if (candidate.length > 500 || JSON.stringify(candidate).length > 8 * 1024 * 1024) { viewLimited = true; $('older').hidden = true; error('Transcript display limit reached. Reopen this chat for the latest page, or export it. All original messages remain saved.'); return; }
  const changed = candidate.length !== items.length || candidate.some((entry,i) => entry.seq !== items[i]?.seq || entry.active !== items[i]?.active);
  items = candidate;
  if (older || items.length === page.entries.length) nextBefore = page.next_before;
  if (changed) renderMessages(); else controls();
}
function renderSessions() {
  const fragment = document.createDocumentFragment();
  for (const s of sessionItems) {
    const button = document.createElement('button'), title = document.createElement('span'), detail = document.createElement('small'), run = states.find(r => r.session === s.id);
    title.className = 'chat-name'; title.textContent = s.title; button.title = s.title;
    detail.textContent = run ? phaseLabel(run.phase) : (s.folder ? s.folder + ' · ' : '') + s.profile;
    if (drafts.has(s.id)) detail.textContent += ' · Draft';
    button.className = (s.id === selected ? 'selected ' : '') + (run?.approval ? 'attention' : '');
    button.setAttribute('aria-current', s.id === selected ? 'page' : 'false');
    button.append(title, detail); button.onclick = () => openSession(s.id, s.title); fragment.append(button);
  }
  if (!sessionItems.length) { const p = document.createElement('p'); p.textContent = 'No matching chats.'; fragment.append(p); }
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
  info = result; $('title').textContent = info.session.title; controls();
}
async function openSession(id, title) {
  if (!saveDraft()) return;
  setDrawer(false);
  $('chat-tools').open = false;
  selected = id; epoch++; info = null; viewLimited = false; items = []; nextBefore = null; historyKey = '';
  $('prompt').value = drafts.get(draftKey()) || ''; $('title').textContent = title || 'New conversation';
  renderMessages(); renderSessions();
  try {
    if (id) { const version = epoch; await Promise.all([history(), metadata()]); if (version !== epoch) return; if (info?.draft && !drafts.has(id) && !$('prompt').value && drafts.size < 64) { drafts.set(id, info.draft); $('prompt').value = info.draft; } if (info?.draft_too_large) error('The saved composer draft exceeds the browser limit. Recover it on the host CLI.'); scrollToEnd(); }
  } catch (e) { error(e.message); }
  if (!id) $('prompt').focus();
}
function applyApprovalCeiling(result) {
  const ceiling = result.approval_ceiling || (result.approval_locked ? 'read-only' : result.approval_mode) || 'ask';
  const rank = { 'read-only': 0, ask: 1, trust: 2 };
  const maxRank = rank[ceiling] ?? 1;
  const select = $('approval-mode');
  if (select.options) {
    for (const opt of Array.from(select.options)) opt.disabled = (rank[opt.value] ?? 0) > maxRank;
  }
  if ((rank[select.value] ?? 0) > maxRank) select.value = ceiling;
  select.disabled = maxRank === 0;
  select.title = maxRank === 0
    ? 'The host was started read-only'
    : maxRank === 1
      ? 'The host caps permissions at ask; restart with --approval trust to allow auto-approve'
      : '';
}
async function refresh() {
  if (polling || !token || $('app').hidden) return;
  polling = true;
  try {
    const result = await api('status'); if (!token) return;
    states = result.states; $('workspace').textContent = result.workspace; $('workspace').title = result.workspace;
    applyApprovalCeiling(result);
    const current = state().approval_mode || $('approval-mode').value;
    $('permission').textContent = { ask: 'Changes need approval', 'read-only': 'Read only', trust: 'Auto · all tools approved' }[current];
    controls(); renderSessions();
    const allKey = states.map(s => s.run_id + ':' + s.phase).join('|');
    if (allKey !== runsKey) { runsKey = allKey; await sessions(); }
    // The live preview comes from the status snapshot; the saved transcript is
    // refetched only when the host says it moved, not on every poll while busy.
    const s = state(), key = [s.run_id, s.phase, s.notices?.length, s.transcript_version, selected].join('|');
    if (selected && key !== historyKey) { const version = epoch; await Promise.all([history(), metadata()]); if (version === epoch) historyKey = key; }
    maybeSendQueued();
  } catch (e) { if (token) error(e.message + ' · No action is automatically resubmitted.'); } finally { polling = false; }
}
// The token is a host credential. It is stored only when the user asks, in this browser's local storage, so a return visit reconnects without pasting it again.
const TOKEN_KEY = 'builder-remote-token';
function rememberToken(value) { try { if (value) localStorage.setItem(TOKEN_KEY, value); else localStorage.removeItem(TOKEN_KEY); } catch { /* Storage unavailable: the token stays in tab memory only. */ } }
function savedToken() { try { return localStorage.getItem(TOKEN_KEY) || ''; } catch { return ''; } }
async function connect(value, remember) {
  const version = ++connection; token = value;
  try {
    const [result, profiles] = await Promise.all([api('status'), api('profiles')]); states = result.states;
    if (!gatewayMode) rememberToken(remember ? token : '');
    $('approval-mode').value = result.approval_locked ? 'read-only' : result.approval_mode; applyApprovalCeiling(result);
    $('profile').replaceChildren(...profiles.profiles.map(p => { const option = document.createElement('option'); option.value = p.name; option.textContent = `${p.name} · ${p.model}`; return option; })); $('profile').value = profiles.default_profile;
    $('login').hidden = true; $('gateway-setup').hidden = true; $('app').hidden = false; $('error').hidden = true; await sessions();
    const latest = states.at(-1); if (latest?.session) await openSession(latest.session); else await openSession(null); await refresh();
  } catch (e) { if (version !== connection) return; if (gatewayMode) { showGatewaySetup(); } else { token = ''; if (remember && /token/i.test(e.message)) rememberToken(''); $('app').hidden = true; $('login').hidden = false; } error(e.message); }
}
$('connect').onsubmit = event => { event.preventDefault(); const value = $('token').value.trim(); $('token').value = ''; connect(value, $('remember').checked); };
$('disconnect').onclick = () => { token = gatewayMode ? 'gateway' : ''; rememberToken(''); newFolder = ''; setDrawer(false); browseVersion++; $('folder-dialog').close(); connection++; epoch++; listVersion++; selected = null; items = []; states = []; info = null; sessionItems = []; drafts.clear(); queued.clear(); posting.clear(); $('manage-dialog').close(); $('export-dialog').close(); $('app').hidden = true; if (gatewayMode) showGatewaySetup(); else $('login').hidden = false; $('messages').replaceChildren(); $('sessions').replaceChildren(); $('prompt').value = ''; $('error').hidden = true; };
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
$('more-sessions').onclick = () => sessions(true).catch(e => error(e.message));
$('search').oninput = () => { clearTimeout(searchTimer); searchTimer = setTimeout(() => sessions().catch(e => error(e.message)), 250); };
$('chat-filter').onchange = () => sessions().catch(e => error(e.message));
$('older').onclick = () => history(true).catch(e => error(e.message));
$('archived').onchange = () => { epoch++; viewLimited = false; items = []; nextBefore = null; renderMessages(); history().catch(e => error(e.message)); };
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
  if (!saveDraft()) return; posting.add(key); controls(); $('error').hidden = true;
  async function accepted(result) {
    if (action.action === 'message' && drafts.get(key) === submittedDraft) { drafts.delete(key); if (draftKey() === key) $('prompt').value = ''; }
    if (queuedSend && queued.get(key) === submittedDraft) queued.delete(key);
    if (selected === id) await openSession(result.session);
    await sessions(); await refresh();
  }
  try { await accepted(await api('run', { request_id, session: id, profile: id ? null : $('profile').value, workspace: id ? null : newFolder, approval: $('approval-mode').value, operation: action })); }
  catch (e) {
    if (version !== connection) return;
    if (queuedSend) queued.delete(key);
    error(e.message + ' · Check this chat before sending again.');
    // A lost acknowledgement is recovered only by its exact request ID. Never replay a write.
    try { const result = await api('status'); states = result.states; const found = states.find(s => s.run_id === request_id); if (found) { await sessions(); await refresh(); } /* Keep the draft until the user inspects durable history. */ } catch { /* Original error remains visible. */ }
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
$('pause').onclick = async () => { const run_id = state().run_id; try { await api('pause', { run_id }); await refresh(); } catch (e) { error(e.message); } };
async function approve(allow) { const s = state(); if (!s.approval) return; $('allow').disabled = $('deny').disabled = true; try { await api('approval', { run_id: s.run_id, approval_id: s.approval.id, allow }); await refresh(); } catch (e) { error(e.message); } finally { $('allow').disabled = $('deny').disabled = false; } }
$('allow').onclick = () => approve(true); $('deny').onclick = () => approve(false);
function showDialog(action, title, description, confirm) {
  dialogAction = action; dialogChat = selected; dialogTip = info?.tip;
  $('dialog-title').textContent = title; $('dialog-description').textContent = description; $('dialog-confirm').textContent = confirm;
  $('chat-name').hidden = $('rename-label').hidden = action !== 'rename'; $('chat-name').required = action === 'rename'; $('chat-name').value = info?.session.title || '';
  $('manage-dialog').showModal(); if (action === 'rename') $('chat-name').select();
}
$('rename').onclick = () => showDialog('rename', 'Name this chat', 'Choose a name that makes this conversation easy to find.', 'Save name');
$('rewind').onclick = () => showDialog('rewind', 'Rewind the last turn?', 'The latest user turn and its replies will be archived. Its prompt returns to the composer, replacing any unsent draft in this chat. Files and commands already executed are not undone.', 'Rewind turn');
$('cancel-turn').onclick = () => showDialog('cancel', 'Cancel the saved turn?', 'Close this unfinished turn without replaying tools. Completed effects remain; uncertain tool execution still requires inspection on the host.', 'Cancel turn');
$('dialog-cancel').onclick = () => $('manage-dialog').close();
async function changeChat(id, change) {
  const result = await api(`sessions/${id}`, change);
  states = states.filter(s => s.session !== id);
  if (change.action === 'rewind') { if (result.draft) drafts.set(id, result.draft); else drafts.delete(id); if (selected === id) $('prompt').value = result.draft || ''; if (!result.draft) error('The rewound prompt exceeds the browser limit. Recover it with the host CLI.'); }
  if (result.uncertain) error(`${result.uncertain} uncertain tool execution(s) need inspection on the host before continuing.`);
  if (selected === id) await openSession(id);
  await sessions();
}
$('manage-form').onsubmit = async e => {
  e.preventDefault(); const action = dialogAction, id = dialogChat, tip = dialogTip; $('manage-dialog').close();
  try { if (action === 'compact') { if (selected === id) await run({ action: 'compact' }); } else await changeChat(id, { action, ...(action === 'rename' ? { title: $('chat-name').value } : { expected_tip: tip }) }); } catch (e) { error(e.message + ' · Refresh this chat before trying again.'); }
};
$('archive-chat').onclick = async () => { const id = selected; try { await changeChat(id, { action: 'archive', archived: !info.archived }); } catch (e) { error(e.message); } };
$('export').onclick = async () => {
  const id = selected, title = info?.session.title || 'Builder chat', version = connection, include = $('archived').checked; $('export').disabled = true;
  try {
    let before = null, entries = [], bytes = 0;
    do { const page = await api(`sessions/${id}/messages?include_archived=${include}${before === null ? '' : '&before=' + before}`); entries = [...page.entries, ...entries]; bytes += JSON.stringify(page.entries).length; if (entries.length > 5000 || bytes > 32 * 1024 * 1024) throw new Error('Browser export limit reached (5,000 messages / 32 MiB). Use builder export on the host for the full transcript.'); before = page.next_before; } while (before !== null);
    const text = JSON.stringify({ title, session: id, includes_rewound: include, entries }, null, 2);
    if (exportUrl) URL.revokeObjectURL(exportUrl);
    exportUrl = URL.createObjectURL(new Blob([text], { type: 'application/json' }));
    $('download-transcript').href = exportUrl; $('download-transcript').download = `builder-${id}.json`;
    $('export-text').value = text; $('copy-transcript').textContent = 'Copy transcript'; $('export-dialog').showModal();
  } catch (e) { if (version === connection) error(e.message); } finally { $('export').disabled = false; }
};
$('close-export').onclick = () => $('export-dialog').close();
async function browse(path) {
  const version = ++browseVersion;
  try {
    const listing = await api('folders?path=' + encodeURIComponent(path));
    if (version !== browseVersion) return;
    browsePath = listing.path; $('folder-path').textContent = folderLabel(listing.path); $('folder-up').disabled = listing.parent === null;
    $('folder-up').onclick = () => browse(listing.parent ?? '');
    const fragment = document.createDocumentFragment();
    for (const name of listing.folders) { const button = document.createElement('button'); button.type = 'button'; button.textContent = name + '/'; button.onclick = () => browse(listing.path ? listing.path + '/' + name : name); fragment.append(button); }
    if (!listing.folders.length) { const p = document.createElement('p'); p.textContent = 'No subfolders here.'; fragment.append(p); }
    if (listing.limited) { const p = document.createElement('p'); p.textContent = 'Only the first 500 folders are shown.'; fragment.append(p); }
    $('folder-list').replaceChildren(fragment);
    if (!$('folder-dialog').open) $('folder-dialog').showModal();
  } catch (e) { if (version !== browseVersion) return; error(e.message); if (!$('folder-dialog').open) newFolder = ''; }
}
$('folder').onclick = () => browse(newFolder);
$('folder-cancel').onclick = () => { browseVersion++; $('folder-dialog').close(); };
$('folder-dialog').oncancel = () => { browseVersion++; };
$('folder-use').onclick = () => { browseVersion++; newFolder = browsePath; $('folder-dialog').close(); controls(); $('prompt').focus(); };
$('export-dialog').onclose = () => { if (exportUrl) URL.revokeObjectURL(exportUrl); exportUrl = null; $('download-transcript').removeAttribute('href'); $('export-text').value = ''; };
$('copy-transcript').onclick = async () => { try { await navigator.clipboard.writeText($('export-text').value); $('copy-transcript').textContent = 'Copied'; } catch { $('export-text').select(); error('Clipboard unavailable. Copy the selected transcript text manually.'); } };
document.querySelectorAll('[data-prompt]').forEach(button => { button.onclick = () => { $('prompt').value = button.dataset.prompt; saveDraft(); $('prompt').focus(); }; });
setInterval(refresh, 1200);
setInterval(async () => {
  if (!gatewayMode || gatewayPoll || !$('app').hidden) return;
  gatewayPoll = true;
  try { const status = await gatewayStatus(); if (status?.connected) await connect('gateway', false); else if (status) showGatewaySetup(status); } catch (e) { error(e.message); }
  finally { gatewayPoll = false; }
}, 1500);
initialize();
