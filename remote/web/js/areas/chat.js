// The run the composer starts, and the prompt shortcuts, approvals, plan mode and queued sends around it.
import { api } from '../core/api.js';
import { refresh, resetIdle } from './connection.js';
import { controls, drafts, posting, queued, saveDraft } from '../core/composer.js';
import { $, error, guard, requestId } from '../core/dom.js';
import { openSession, renderSessions, sessions } from './sessions.js';
import { app, busy, compacting, draftKey, state } from '../core/state.js';

$('prompt').oninput = () => { const key = draftKey(); if (queued.has(key)) { if ($('prompt').value.trim()) queued.set(key, $('prompt').value); else queued.delete(key); } saveDraft(); renderSessions(); };
export async function run(action, options = {}) {
  const id = app.selected, key = draftKey(), version = app.connection, request_id = requestId();
  const submittedDraft = action.action === 'message' && typeof action.prompt === 'string' ? action.prompt : $('prompt').value;
  if (posting.has(key) || app.info?.archived) return;
  // The textarea's maxlength counts UTF-16 units; the host limits bytes.
  if (action.action === 'message') {
    const bytes = new Blob([submittedDraft]).size;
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
  if (!saveDraft()) return; posting.add(key); controls(); $('error').hidden = true; resetIdle();
  async function accepted(result) {
    if (action.action === 'message' && drafts.get(key) === submittedDraft) { drafts.delete(key); if (draftKey() === key) $('prompt').value = ''; }
    if (queuedSend && queued.get(key) === submittedDraft) queued.delete(key);
    // A new chat keeps the plan mode it was sent with: the host saves it when the run ends.
    if (!id) app.planFor = result.session;
    if (app.selected === id) await openSession(result.session);
    await sessions(); await refresh();
  }
  const sendsMessage = action.action === 'message';
  const runBody = {
    request_id, session: id, profile: id ? null : $('profile').value, workspace: id ? null : app.newFolder,
    approval: $('approval-mode').value, operation: action,
    ...(!id && app.newModel ? { model: app.newModel } : {}),
    plan_mode: app.planMode,
    ...(options.auto_execute ? { auto_execute: true } : {}),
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
$('pause').onclick = guard(async () => { await api('pause', { run_id: state().run_id }); await refresh(); });
async function approve(allow, scope) {
  const card = $('approval'), renderedId = card.dataset.approvalId, isRun = card.dataset.isRunApproval === '1';
  const s = state(), target = isRun ? s.approval : app.subagentApprovals.find(a => a.session_id === app.selected);
  const runId = isRun ? (s.run_id || '') : '';
  if (!renderedId || !target || target.id !== renderedId || (isRun && runId !== card.dataset.runId)) return;
  const buttons = ['allow', 'deny', 'allow-grant'];
  buttons.forEach(id => { $(id).disabled = true; });
  try { await api('approval', { run_id: runId, approval_id: renderedId, allow, ...(allow && isRun ? { scope } : {}) }); await refresh(); }
  catch (e) { error(e.message); }
  finally { buttons.forEach(id => { $(id).disabled = false; }); }
}
$('allow').onclick = () => approve(true, 'once'); $('deny').onclick = () => approve(false);
$('allow-grant').onclick = () => approve(true, 'grant');
document.querySelectorAll('[data-prompt]').forEach(button => { button.onclick = () => { $('prompt').value = button.dataset.prompt; saveDraft(); $('prompt').focus(); }; });
// Plan mode is saved with the chat: the toggle starts from it, and each run sends it.
$('plan-toggle').onclick = () => { app.planMode = !app.planMode; controls(); };
$('execute-plan').onclick = () => { app.planMode = false; controls(); };
$('auto-execute-plan').onclick = () => {
  app.planMode = false; controls();
  const extra = $('prompt').value.trim();
  const prompt = extra ? `Execute the approved plan cleanly and verify your changes.\n\nAdditional instructions: ${extra}` : 'Execute the approved plan cleanly and verify your changes.';
  run({ action: 'message', prompt }, { auto_execute: true });
};
