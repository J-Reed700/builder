// The composer's state and the controls that follow the chat's state: drafts, queued messages, the approval card and the todo board.
import { $, el, error, folderLabel } from './dom.js';
import { prose } from './markdown.js';
import { renderInspector } from './inspector.js';
import { active, app, busy, compacting, draftKey, phaseLabel, state } from './state.js';

export const drafts = new Map();
export const queued = new Map();
export const posting = new Set();
export function saveDraft() {
  const key = draftKey(), value = $('prompt').value;
  if (value && !drafts.has(key) && drafts.size >= 64) { error('64 unsent chat drafts are open. Send or clear a draft before opening another.'); return false; }
  if (value) drafts.set(key, value); else drafts.delete(key);
  return true;
}
const previewCache = new WeakMap(), todoCache = new WeakMap();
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
  const previewEl = $('preview');
  if (previewCache.get(previewEl) !== liveText) {
    previewCache.set(previewEl, liveText);
    previewEl.replaceChildren(...(liveText ? [prose(liveText)] : []));
  }
  todoBoard(s);
  renderApproval(s.approval, s.run_id);
  $('chat-error').hidden = !s.error; $('chat-error').textContent = s.error || '';
  $('archive-option').hidden = !app.selected;
  $('empty').hidden = app.items.length > 0 || busy(); $('chat-tools').hidden = !app.selected;
  for (const id of ['rename', 'archive-chat', 'rewind', 'undo', 'clear-chat', 'compact']) $(id).disabled = pending || busy() || s.phase === 'maintaining' || !app.info;
  const noUserTurn = !!archived || !app.items.some(e => e.active && e.message.role === 'user');
  $('rewind').disabled ||= noUserTurn;
  $('undo').disabled ||= noUserTurn;
  $('clear-chat').disabled ||= noUserTurn;
  $('compact').disabled ||= !!archived || !!app.info?.pending;
  $('archive-chat').textContent = archived ? 'Restore chat' : 'Archive';
  // A chat started `--approval read-only` stays read-only on every run. The
  // person's own choice comes back when they leave it, within the host's ceiling.
  const approvalSelect = $('approval-mode'), chatLocked = !!(app.selected && app.info?.approval_locked);
  if (chatLocked) {
    app.unlockedApproval ??= approvalSelect.value;
    approvalSelect.value = 'read-only';
  } else if (app.unlockedApproval !== undefined) {
    // A choice the host no longer allows comes back as the most it allows, as
    // the ceiling would have clamped it, not as the locked chat's read-only.
    const choice = [...approvalSelect.options].find(option => option.value === app.unlockedApproval);
    approvalSelect.value = choice && !choice.disabled ? choice.value : app.approvalCeiling || 'ask';
    app.unlockedApproval = undefined;
  }
  approvalSelect.disabled = !!app.readOnlyHost || chatLocked;
  const keepsFiles = app.readOnlyHost || chatLocked;
  $('undo').textContent = keepsFiles ? 'Undo last turn (read-only)' : 'Undo last turn and restore files';
  $('rewind').textContent = keepsFiles ? 'Rewind last turn (read-only)' : 'Rewind last turn and restore files';
  approvalSelect.title = chatLocked ? 'Started with --approval read-only' : app.approvalTitle || '';
  $('profile').disabled = !!app.selected || pending;
  $('model').disabled = pending || busy() || !!archived;
  $('folder').disabled = !!app.selected || pending;
  $('folder').textContent = folderLabel(app.selected ? (app.info ? app.info.folder : '…') : app.newFolder); $('folder').title = app.selected ? 'Saved chats keep their folder' : 'Choose the folder this chat works in';
  if (app.info?.profile) $('profile').value = app.info.profile;
  if (app.info?.model && [...$('model').options].some(o => o.value === app.info.model)) $('model').value = app.info.model;
  $('plan-toggle').setAttribute('aria-pressed', String(app.planMode));
  $('plan-banner').hidden = !app.planMode;
  $('attach-open').disabled = pending || !!archived;
  const count = app.states.filter(r => active(r) || r.phase === 'maintaining').length;
  $('running-count').textContent = `${count} of 4 chats running · drafts stay in this tab`;
  if (app.inspectorOpen) renderInspector();
}
// The card says what each choice grants, in the host's own words, as visible text.
function renderApproval(approval, runId) {
  const activeApproval = approval || app.subagentApprovals.find(a => a.session_id === app.selected);
  const card = $('approval');
  card.hidden = !activeApproval;
  if (!activeApproval) {
    delete card.dataset.approvalId;
    delete card.dataset.runId;
    delete card.dataset.isRunApproval;
    return;
  }
  card.dataset.approvalId = activeApproval.id;
  card.dataset.runId = approval ? (runId || '') : '';
  card.dataset.isRunApproval = approval ? '1' : '';
  const source = $('approval-source');
  source.hidden = !activeApproval.subagent_description;
  source.textContent = activeApproval.subagent_description ? `Subagent: ${activeApproval.subagent_description}` : '';
  $('action').textContent = activeApproval.description;
  $('allow-grant').hidden = !activeApproval.grant;
  if (activeApproval.grant) $('allow-grant').textContent = `Allow ${activeApproval.grant.label} for this chat`;
}
function todoBoard(s) {
  const list = s.todos || app.info?.todos || [], done = list.filter(t => t.status === 'completed').length;
  $('todos').hidden = !list.length || (!busy() && done === list.length);
  $('todo-progress').textContent = `${done} of ${list.length} done`;
  const todoEl = $('todo-list'), key = JSON.stringify(list);
  if (todoCache.get(todoEl) === key) return;
  todoCache.set(todoEl, key);
  todoEl.replaceChildren(...list.map(t => el('li', t.status, t.content)));
}
