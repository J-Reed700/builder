// The run the composer starts, inline `/` command & `@file` mention popovers, Stop/Send toggle, approvals, plan mode and queued sends.
import { api } from '../core/api.js';
import { attachedComments, attachedText, autoGrowPrompt, controls, drafts, posting, queued, saveDraft, setDiffComments } from '../core/composer.js';
import { $, el, error, fmtBytes, guard, requestId } from '../core/dom.js';
import { active, app, busy, compacting, draftKey, state, workspaceQuery } from '../core/state.js';
import { refresh, resetIdle } from './connection.js';
import { renderAttachments } from './files.js';
import { notifyMcpAppApproval } from './mcp_apps.js';
import { openSession, planModeSent, renderSessions, savePlanModes, sessions, setPlanMode } from './sessions.js';
import { getCommands, runHostCommand } from './shell.js';

let popoverItems = [], popoverIndex = 0, fileSearchTimer = null, fileSearchVersion = 0;

function closePopover() {
  clearTimeout(fileSearchTimer); fileSearchTimer = null; fileSearchVersion++;
  popoverItems = []; popoverIndex = 0;
  $('composer-popover').hidden = true;
  $('composer-popover').replaceChildren();
}

function renderPopover() {
  const box = $('composer-popover');
  if (!popoverItems.length) { box.hidden = true; box.replaceChildren(); return; }
  popoverIndex = Math.min(popoverIndex, popoverItems.length - 1);
  const frag = document.createDocumentFragment();
  popoverItems.forEach((item, idx) => {
    const btn = el('button', 'popover-item');
    btn.type = 'button'; btn.setAttribute('role', 'option');
    btn.setAttribute('aria-selected', String(idx === popoverIndex));
    btn.append(el('span', '', item.label), el('small', '', item.detail || ''));
    btn.onmousedown = event => { event.preventDefault(); item.pick(); };
    frag.append(btn);
  });
  box.replaceChildren(frag);
  box.hidden = false;
}

function updatePopover() {
  const prompt = $('prompt'), value = prompt.value;
  const slash = value.match(/^\/([^\s]*)$/);
  if (slash) {
    const q = slash[1].toLowerCase();
    popoverItems = getCommands()
      .filter(c => !q || c.name.slice(1).toLowerCase().includes(q) || c.summary.toLowerCase().includes(q))
      .slice(0, 10)
      .map(c => ({
        label: c.usage, detail: c.summary,
        pick: () => { prompt.value = ''; autoGrowPrompt(); saveDraft(); closePopover(); runHostCommand(c); },
      }));
    popoverIndex = 0;
    renderPopover();
    return;
  }
  const mention = value.match(/(?:^|\s)@([^\s]*)$/);
  if (mention && app.token) {
    const q = mention[1], matchStart = value.length - q.length - 1;
    clearTimeout(fileSearchTimer);
    fileSearchTimer = setTimeout(async () => {
      const version = ++fileSearchVersion, ws = workspaceQuery();
      try {
        const res = await api(`files/search?q=${encodeURIComponent(q)}${ws ? '&' + ws : ''}`);
        if (version !== fileSearchVersion) return;
        popoverItems = (res.files || []).slice(0, 10).map(file => ({
          label: `@${file.path}`, detail: fmtBytes(file.size || 0),
          pick: () => {
            prompt.value = prompt.value.slice(0, matchStart) + `@${file.path} `;
            autoGrowPrompt(); saveDraft(); closePopover();
            if (!app.attachments.includes(file.path)) { app.attachments = [...app.attachments, file.path]; renderAttachments(); }
            prompt.focus();
          },
        }));
        popoverIndex = 0;
        renderPopover();
      } catch { if (version === fileSearchVersion) closePopover(); }
    }, 120);
    return;
  }
  closePopover();
}

$('prompt').oninput = () => {
  const key = draftKey();
  if (queued.has(key)) { if ($('prompt').value.trim()) queued.set(key, $('prompt').value); else queued.delete(key); }
  autoGrowPrompt(); saveDraft(); renderSessions(); updatePopover();
};

export async function run(action, options = {}) {
  const id = app.selected, key = draftKey(), version = app.connection, request_id = requestId();
  const submittedDraft = action.action === 'message' && typeof action.prompt === 'string' ? action.prompt : $('prompt').value;
  if (posting.has(key) || app.info?.archived) return;
  const sendsMessage = action.action === 'message';
  const comments = sendsMessage ? attachedComments() : [];
  // What the user wrote comes first: a chat is named after its first message.
  const attached = attachedText(comments);
  const effectiveOperation = attached
    ? { action: 'message', prompt: [submittedDraft.trim() && submittedDraft, attached].filter(Boolean).join('\n\n') }
    : action;
  // The textarea's maxlength counts UTF-16 units; the host limits bytes.
  if (effectiveOperation.action === 'message') {
    const bytes = new Blob([effectiveOperation.prompt]).size;
    if (bytes > 65536) { error(`Message is ${bytes.toLocaleString()} bytes (limit: 65,536). Shorten it before sending.`); return; }
  }
  if (compacting(state()) && action.action === 'message') {
    if (!submittedDraft.trim() || !saveDraft()) return;
    queued.set(key, submittedDraft);
    controls();
    return;
  }
  if (busy()) return;
  const queuedSend = action.action === 'message' && queued.get(key) === submittedDraft;
  if (!saveDraft()) return; closePopover(); posting.add(key); controls(); $('error').hidden = true; resetIdle();
  async function accepted(result) {
    if (action.action === 'message' && drafts.get(key) === submittedDraft) { drafts.delete(key); if (draftKey() === key) { $('prompt').value = ''; autoGrowPrompt(); } }
    if (comments.length) setDiffComments([], key);
    if (queuedSend && queued.get(key) === submittedDraft) queued.delete(key);
    // A new chat keeps the plan mode it was sent with: the host saves it when the run ends.
    if (!id) app.planFor = result.session;
    if (app.selected === id) await openSession(result.session);
    await sessions(); await refresh();
  }
  const runBody = {
    request_id, session: id, profile: id ? null : $('profile').value, workspace: id ? null : app.newFolder,
    approval: $('approval-mode').value, operation: effectiveOperation,
    ...(!id && app.newModel ? { model: app.newModel } : {}),
    plan_mode: app.planMode,
    ...(options.auto_execute ? { auto_execute: true } : {}),
    ...(sendsMessage && app.attachments.length ? { attachments: [...app.attachments] } : {}),
  };
  try {
    // A change of the chat still on its way would refuse the run.
    await savePlanModes();
    if (version !== app.connection) return;
    planModeSent(id);
    await accepted(await api('run', runBody));
  }
  catch (e) {
    if (version !== app.connection) return;
    if (queuedSend) queued.delete(key);
    error(e.message + ' · Check this chat before sending again.');
    // A lost acknowledgement is recovered only by its exact request ID. Never replay a write.
    try { const { states } = await api('status'); if (states.find(s => s.run_id === request_id)) { await sessions(); await refresh(); } } catch { /* The original error remains visible. */ }
  } finally { if (version === app.connection) { posting.delete(key); controls(); } }
}

export function maybeSendQueued() {
  const key = draftKey(), prompt = queued.get(key), s = state();
  if (!prompt || !app.selected || posting.has(key) || app.info?.archived || s.phase !== 'complete' || s.compacting) return;
  run({ action: 'message', prompt });
}

$('send').onclick = e => {
  if ($('send').dataset.mode === 'stop') {
    e.preventDefault();
    $('pause').click();
  }
};
$('composer').onsubmit = e => {
  e.preventDefault();
  if ($('send').dataset.mode === 'stop') return;
  const prompt = $('prompt').value;
  if (prompt.trim() || attachedComments().length) run({ action: 'message', prompt });
};

const touch = () => typeof matchMedia === 'function' && matchMedia('(pointer: coarse)').matches;
$('prompt').onkeydown = e => {
  if (!$('composer-popover').hidden && popoverItems.length) {
    if (e.key === 'ArrowDown') { e.preventDefault(); popoverIndex = (popoverIndex + 1) % popoverItems.length; renderPopover(); return; }
    if (e.key === 'ArrowUp') { e.preventDefault(); popoverIndex = (popoverIndex - 1 + popoverItems.length) % popoverItems.length; renderPopover(); return; }
    if (e.key === 'Enter' || e.key === 'Tab') { e.preventDefault(); popoverItems[popoverIndex].pick(); return; }
    if (e.key === 'Escape') { e.preventDefault(); closePopover(); return; }
  }
  if (e.key === 'Enter' && !e.shiftKey && !e.isComposing && !touch()) { e.preventDefault(); $('composer').requestSubmit(); }
};
$('retry').onclick = () => run({ action: 'retry' });
$('pause').onclick = guard(async () => {
  await api('pause', { run_id: state().run_id });
  await refresh();
});

async function approve(allow, scope) {
  const card = $('approval'), renderedId = card.dataset.approvalId, isRun = card.dataset.isRunApproval === '1';
  const s = state();
  const subagentTarget = isRun ? null : app.subagentApprovals.find(a => a.session_id === app.selected);
  const mcpTarget = isRun || subagentTarget
    ? null
    : app.mcpAppApprovals.find(a => !a.session_id || a.session_id === app.selected);
  const target = isRun ? s.approval : (subagentTarget || mcpTarget);
  const runId = isRun ? (s.run_id || '') : '';
  if (!renderedId || !target || target.id !== renderedId || (isRun && runId !== card.dataset.runId)) return;
  const buttons = ['allow', 'deny', 'allow-grant'];
  buttons.forEach(id => { $(id).disabled = true; });
  try {
    const response = await api('approval', { run_id: runId, approval_id: renderedId, allow, ...(allow && isRun ? { scope } : {}) });
    if (!isRun) app.mcpAppApprovals = app.mcpAppApprovals.filter(a => a.id !== renderedId);
    if (mcpTarget) notifyMcpAppApproval(mcpTarget, allow, response);
    await refresh();
  } catch (e) {
    error(e.message);
    if (mcpTarget) notifyMcpAppApproval(mcpTarget, allow, null, e.message);
  }
  finally { buttons.forEach(id => { $(id).disabled = false; }); }
}
$('allow').onclick = () => approve(true, 'once'); $('deny').onclick = () => approve(false);
$('allow-grant').onclick = () => approve(true, 'grant');
document.querySelectorAll('[data-prompt]').forEach(button => { button.onclick = () => { $('prompt').value = button.dataset.prompt; autoGrowPrompt(); saveDraft(); $('prompt').focus(); }; });
// Plan mode is saved with the chat: the toggle starts from it and saves it, and each run sends it.
$('plan-toggle').onclick = () => setPlanMode(!app.planMode);
$('execute-plan').onclick = () => setPlanMode(false);
$('auto-execute-plan').onclick = () => {
  app.planMode = false; controls();
  const extra = $('prompt').value.trim();
  const prompt = extra ? `Execute the approved plan cleanly and verify your changes.\n\nAdditional instructions: ${extra}` : 'Execute the approved plan cleanly and verify your changes.';
  run({ action: 'message', prompt }, { auto_execute: true });
};
