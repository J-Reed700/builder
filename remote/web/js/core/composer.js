// The composer's state and the controls that follow the chat's state: drafts, queued messages, the approval card and the todo board.
import { desktop } from './desktop.js';
import { $, el, error, folderLabel, setText } from './dom.js';
import { icon } from './icons.js';
import { renderInspector } from './inspector.js';
import { prose } from './markdown.js';
import { isActiveTurn } from './messages.js';
import { active, app, busy, compacting, draftKey, phaseLabel, state } from './state.js';

export const drafts = new Map();
export const queued = new Map();
export const posting = new Set();

export function autoGrowPrompt() {
  const input = $('prompt');
  if (!input.style) return;
  input.style.height = 'auto';
  input.style.height = `${Math.min(240, Math.max(44, input.scrollHeight || 44))}px`;
}

export function saveDraft() {
  const key = draftKey(), value = $('prompt').value;
  if (value && !drafts.has(key) && drafts.size >= 64) { error('64 unsent chat drafts are open. Send or clear a draft before opening another.'); return false; }
  if (value) drafts.set(key, value); else drafts.delete(key);
  return true;
}

// Comments on lines of a diff, and elements picked in the desktop app's preview, waiting to go with the next message of their chat.
const diffComments = new Map();
export const attachedComments = () => diffComments.get(draftKey()) || [];

export function setDiffComments(comments, key = draftKey()) {
  if (comments.length) diffComments.set(key, comments); else diffComments.delete(key);
  renderDiffComments();
}

export function clearDiffComments() {
  diffComments.clear();
  renderDiffComments();
}

/** A comment as the agent reads it: which line, of which version of the file. */
function commentText({ path, line, removed, text, worktree, comment }) {
  const quoted = removed ? ` (removed line, was \`${text.trim().slice(0, 200)}\`)` : '';
  const place = worktree ? ` in the worktree of subagent "${worktree}"` : '';
  return `${path}:${line}${quoted}${place}: ${comment}`;
}

/** A picked element as the agent reads it: what it is, and where to find it in the code. */
function elementText({ element, url }) {
  const { tag, text, component, source, selector, size } = element;
  const facts = [text && `text "${text}"`, component && `component ${component}`, source && `written in ${source}`, `selector \`${selector}\``, `${size} px`, `on ${url}`];
  return `\`${tag}\`: ${facts.filter(Boolean).join(', ')}`;
}
const elementLabel = ({ element }) => [element.component || element.tag.replace(/[\s>].*/s, '>'), element.text && `“${element.text}”`].filter(Boolean).join(' ');

/** Everything attached to a message, as the text that follows it. */
export function attachedText(items) {
  const elements = items.filter(item => item.element), comments = items.filter(item => !item.element);
  const list = (title, lines) => lines.length ? [`${title}\n${lines.map(line => `- ${line}`).join('\n')}`] : [];
  return [...list('Inline diff review comments:', comments.map(commentText)), ...list('Elements picked in the preview of the running app:', elements.map(elementText))].join('\n\n');
}

export function renderDiffComments() {
  const box = $('attached-comments'), comments = attachedComments();
  box.hidden = !comments.length;
  box.replaceChildren(...comments.map(item => {
    const chip = el('span', 'comment-chip');
    const remove = el('button', 'quiet');
    remove.type = 'button';
    remove.setAttribute('aria-label', item.element ? `Remove element ${elementLabel(item)}` : `Remove comment ${item.path}:${item.line}`);
    remove.append(icon('close'));
    remove.onclick = () => setDiffComments(attachedComments().filter(c => c.id !== item.id));
    chip.append(el('span', '', item.element ? elementLabel(item) : commentText(item)), remove);
    if (item.element) chip.title = elementText(item);
    return chip;
  }));
}

const previewCache = new WeakMap(), todoCache = new WeakMap();

function syncSendControls(s, pending, queuedPrompt, archived) {
  // While memory is updated the answer is saved, and the next message can go.
  const canStop = !compacting(s) && active(s);
  const sendBtn = $('send');
  sendBtn.dataset.mode = canStop ? 'stop' : 'send';
  sendBtn.disabled = canStop ? false : (pending || archived || (busy() && !compacting(s)));
  setText($('send-label'), canStop ? 'Stop' : 'Send');
  const sendIcon = $('send-icon');
  if (sendIcon && sendIcon.dataset?.kind !== (canStop ? 'stop' : 'send')) {
    const replacement = icon(canStop ? 'stop' : 'arrowUp');
    replacement.id = 'send-icon';
    replacement.dataset.kind = canStop ? 'stop' : 'send';
    sendIcon.replaceWith?.(replacement);
  }
  $('prompt').disabled = !!archived;
  $('retry').hidden = !app.selected || busy() || !app.info?.pending || archived;
  $('retry').disabled = pending;
  $('cancel-turn').hidden = $('retry').hidden;
  $('cancel-turn').disabled = pending;
  $('pause').hidden = !active(s) && s.phase !== 'maintaining';
  $('phase').textContent = archived ? 'Archived · restore this chat to continue' : queuedPrompt ? 'Queued · sends after compaction' : pending ? 'Saving your request…' : phaseLabel(s.phase);
  $('phase').setAttribute('data-phase', s.phase || 'idle');
  $('activity').textContent = busy() ? s.notices?.at(-1) || '' : '';
}

function syncLivePreview(s) {
  const liveText = (s.preview || '') + (s.preview_limited ? '\n[Preview limit reached. The complete committed response will appear in history.]' : '');
  $('live').hidden = !s.preview && !s.thinking;
  $('thinking-live').hidden = !s.thinking;
  $('thinking').textContent = s.thinking || '';
  const previewEl = $('preview'), streaming = active(s) && !!liveText;
  const previewSig = `${liveText}|${streaming}`;
  if (previewCache.get(previewEl) !== previewSig) {
    previewCache.set(previewEl, previewSig);
    if (liveText) {
      const rendered = prose(liveText);
      if (streaming) rendered.append(el('span', 'stream-caret'));
      previewEl.replaceChildren(rendered);
    } else previewEl.replaceChildren();
  }
}

function syncChatActions(s, pending, archived) {
  $('chat-error').hidden = !s.error;
  $('chat-error').textContent = s.error || '';
  $('archive-option').hidden = !app.selected;
  $('empty').hidden = app.items.length > 0 || busy();
  $('chat-tools').hidden = !app.selected;
  for (const id of ['rename', 'archive-chat', 'rewind', 'undo', 'clear-chat', 'compact']) {
    $(id).disabled = pending || busy() || s.phase === 'maintaining' || !app.info;
  }
  const noUserTurn = !!archived || !app.items.some(isActiveTurn);
  $('rewind').disabled ||= noUserTurn;
  $('undo').disabled ||= noUserTurn;
  $('clear-chat').disabled ||= noUserTurn;
  $('compact').disabled ||= !!archived || !!app.info?.pending;
  setText($('archive-chat'), archived ? 'Restore chat' : 'Archive');
}

function syncApprovalSelect() {
  // A chat started `--approval read-only` stays read-only on every run. The
  // person's own choice comes back when they leave it, within the host's ceiling.
  const approvalSelect = $('approval-mode'), chatLocked = !!(app.selected && app.info?.approval_locked);
  if (chatLocked) {
    app.unlockedApproval ??= approvalSelect.value;
    approvalSelect.value = 'read-only';
  } else if (app.unlockedApproval !== undefined) {
    const choice = [...approvalSelect.options].find(option => option.value === app.unlockedApproval);
    approvalSelect.value = choice && !choice.disabled ? choice.value : app.approvalCeiling || 'ask';
    app.unlockedApproval = undefined;
  }
  approvalSelect.disabled = !!app.readOnlyHost || chatLocked;
  const keepsFiles = app.readOnlyHost || chatLocked;
  setText($('undo'), keepsFiles ? 'Undo last turn (read-only)' : 'Undo last turn and restore files');
  setText($('rewind'), keepsFiles ? 'Rewind last turn (read-only)' : 'Rewind last turn and restore files');
  approvalSelect.title = chatLocked ? 'Started with --approval read-only' : app.approvalTitle || '';
}

function syncComposerPickers(pending, archived) {
  // Hide locked Profile & Folder pickers in the composer once a chat is open; show them in topbar/inspector.
  $('profile').disabled = !!app.selected || pending;
  $('folder').disabled = !!app.selected || pending;
  $('composer-profile-wrap').hidden = !!app.selected;
  $('composer-folder-wrap').hidden = !!app.selected;
  $('model').disabled = pending || busy() || !!archived;
  const currentFolder = folderLabel(app.selected ? (app.info ? app.info.folder : '…') : app.newFolder);
  setText($('folder'), currentFolder);
  $('folder').title = app.selected ? 'Saved chats keep their folder' : 'Choose the folder this chat works in';
  if (app.info?.profile) $('profile').value = app.info.profile;
  if (app.info?.model && [...$('model').options].some(o => o.value === app.info.model)) $('model').value = app.info.model;
  const ctx = $('chat-context');
  if (app.selected && app.info) {
    ctx.hidden = false;
    ctx.textContent = [app.info.profile, app.info.folder || 'root'].join(' · ');
  } else {
    ctx.hidden = true;
  }
  $('plan-toggle').setAttribute('aria-pressed', String(app.planMode));
  $('plan-banner').hidden = !app.planMode;
  $('attach-open').disabled = pending || !!archived;
}

export function controls() {
  const s = state(), key = draftKey(), pending = posting.has(key), queuedPrompt = queued.get(key), archived = app.info?.archived;
  syncSendControls(s, pending, queuedPrompt, archived);
  syncLivePreview(s);
  todoBoard(s);
  renderApproval(s.approval, s.run_id);
  syncChatActions(s, pending, archived);
  syncApprovalSelect();
  syncComposerPickers(pending, archived);
  const count = app.states.filter(r => active(r) || r.phase === 'maintaining').length;
  const maxRuns = app.maxConcurrentRuns || 4;
  $('running-count').textContent = `${count} of ${maxRuns} chats running · drafts stay in this ${desktop ? 'window' : 'tab'}`;
  if (app.inspectorOpen) renderInspector();
}

// The card says what each choice grants, in the host's own words, as visible text.
function renderApproval(approval, runId) {
  const activeApproval = approval
    || app.subagentApprovals.find(a => a.session_id === app.selected)
    || app.mcpAppApprovals.find(a => !a.session_id || a.session_id === app.selected);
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
  const sourceLabel = activeApproval.subagent_description
    ? `Subagent: ${activeApproval.subagent_description}`
    : activeApproval.server
      ? `MCP App: ${activeApproval.server}`
      : '';
  source.hidden = !sourceLabel;
  source.textContent = sourceLabel;
  $('action').textContent = activeApproval.description;
  $('allow-grant').hidden = !activeApproval.grant;
  if (activeApproval.grant) setText($('allow-grant'), `Allow ${activeApproval.grant.label} for this chat`);
}

function todoBoard(s) {
  const list = s.todos || app.info?.todos || [], done = list.filter(t => t.status === 'completed').length;
  $('todos').hidden = !list.length || (!busy() && done === list.length);
  $('todo-progress').textContent = `${done} of ${list.length} done`;
  const todoEl = $('todo-list'), key = JSON.stringify(list);
  if (todoCache.get(todoEl) === key) return;
  todoCache.set(todoEl, key);
  todoEl.replaceChildren(...list.map(t => {
    const li = el('li', t.status);
    li.append(icon(t.status === 'completed' ? 'check' : t.status === 'in_progress' ? 'chevronRight' : 'circle', 'todo-icon'), el('span', '', t.content));
    return li;
  }));
}
