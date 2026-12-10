// The composer and the run it starts: drafts, queued messages, the controls that follow the chat's state, approvals, plan mode and the prompt shortcuts.
import { api } from './api.js';
import { refresh, resetIdle } from './connection.js';
import { $, el, error, folderLabel, guard, requestId } from './dom.js';
import { showDialog } from './manage.js';
import { prose } from './markdown.js';
import { openSession, renderSessions, sessions } from './sessions.js';
import { active, app, busy, compacting, draftKey, phaseLabel, state } from './state.js';
import { renderInspector } from './transcript.js';

export const drafts = new Map();
export const queued = new Map();
export const posting = new Set();
export function saveDraft() {
  const key = draftKey(), value = $('prompt').value;
  if (value && !drafts.has(key) && drafts.size >= 64) { error('64 unsent chat drafts are open. Send or clear a draft before opening another.'); return false; }
  if (value) drafts.set(key, value); else drafts.delete(key);
  return true;
}
export function controls() {
  const s = state(), key = draftKey(), pending = posting.has(key), queuedPrompt = queued.get(key), archived = app.info?.archived;
  $('send').disabled = pending || archived || (busy() && !compacting(s));
  $('prompt').disabled = !!archived;
  $('retry').hidden = !app.selected || busy() || !app.info?.pending || archived; $('retry').disabled = pending;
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
  $('archive-option').hidden = !app.selected;
  $('empty').hidden = app.items.length > 0 || busy(); $('chat-tools').hidden = !app.selected;
  for (const id of ['rename', 'archive-chat', 'rewind', 'undo', 'compact']) $(id).disabled = pending || busy() || s.phase === 'maintaining' || !app.info;
  const noUserTurn = !!archived || !app.items.some(e => e.active && e.message.role === 'user');
  $('rewind').disabled ||= noUserTurn;
  $('undo').disabled ||= noUserTurn;
  $('compact').disabled ||= !!archived || !!app.info?.pending;
  $('archive-chat').textContent = archived ? 'Restore chat' : 'Archive';
  $('profile').disabled = !!app.selected || pending;
  $('folder').disabled = !!app.selected || pending;
  $('folder').textContent = folderLabel(app.selected ? (app.info ? app.info.folder : '…') : app.newFolder); $('folder').title = app.selected ? 'Saved chats keep their folder' : 'Choose the folder this chat works in';
  if (app.info?.profile) $('profile').value = app.info.profile;
  $('plan-toggle').setAttribute('aria-pressed', String(app.planMode));
  $('plan-banner').hidden = !app.planMode;
  $('attach-open').disabled = pending || !!archived;
  const count = app.states.filter(r => active(r) || r.phase === 'maintaining').length;
  $('running-count').textContent = `${count} of 4 chats running · drafts stay in this tab`;
  if (app.inspectorOpen) renderInspector();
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
$('prompt').oninput = () => { const key = draftKey(); if (queued.has(key)) { if ($('prompt').value.trim()) queued.set(key, $('prompt').value); else queued.delete(key); } saveDraft(); renderSessions(); };
export async function run(action) {
  const id = app.selected, key = draftKey(), version = app.connection, request_id = requestId();
  const submittedDraft = action.action === 'message' && typeof action.prompt === 'string' ? action.prompt : $('prompt').value;
  if (posting.has(key) || app.info?.archived) return;
  if (compacting(state()) && action.action === 'message') {
    if (!submittedDraft.trim() || !saveDraft()) return;
    queued.set(key, submittedDraft);
    controls();
    return;
  }
  if (busy()) return;
  const queuedSend = action.action === 'message' && queued.get(key) === submittedDraft;
  if (!saveDraft()) return; posting.add(key); controls(); $('error').hidden = true; resetIdle();
  async function accepted(result) {
    if (action.action === 'message' && drafts.get(key) === submittedDraft) { drafts.delete(key); if (draftKey() === key) $('prompt').value = ''; }
    if (queuedSend && queued.get(key) === submittedDraft) queued.delete(key);
    if (app.selected === id) await openSession(result.session);
    await sessions(); await refresh();
  }
  const sendsMessage = action.action === 'message';
  const runBody = {
    request_id, session: id, profile: id ? null : $('profile').value, workspace: id ? null : app.newFolder,
    approval: $('approval-mode').value, operation: action,
    ...(app.planMode ? { plan_mode: true } : {}),
    ...(sendsMessage && app.attachments.length ? { attachments: [...app.attachments] } : {}),
  };
  try { await accepted(await api('run', runBody)); }
  catch (e) {
    if (version !== app.connection) return;
    if (queuedSend) queued.delete(key);
    error(e.message + ' · Check this chat before sending again.');
    // A lost acknowledgement is recovered only by its exact request ID. Never replay a write.
    try { const result = await api('status'); app.states = result.states; if (app.states.find(s => s.run_id === request_id)) { await sessions(); await refresh(); } } catch { /* The original error remains visible. */ }
  } finally { if (version === app.connection) { posting.delete(key); controls(); } }
}
export function maybeSendQueued() {
  const key = draftKey(), prompt = queued.get(key), s = state();
  if (!prompt || !app.selected || posting.has(key) || app.info?.archived || s.phase !== 'complete' || s.compacting) return;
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
document.querySelectorAll('[data-prompt]').forEach(button => { button.onclick = () => { $('prompt').value = button.dataset.prompt; saveDraft(); $('prompt').focus(); }; });
// Plan mode is a flag on each run from this tab; the host keeps no plan state.
$('plan-toggle').onclick = () => { app.planMode = !app.planMode; controls(); };
$('execute-plan').onclick = () => { app.planMode = false; controls(); };
