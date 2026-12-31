// Connecting to the host (or its gateway), live SSE streaming with polling fallback, and disconnecting.
import { api, gatewayStatus, rememberToken, savedToken } from '../core/api.js';
import { clearDiffComments, controls, drafts, posting, queued } from '../core/composer.js';
import { desktop } from '../core/desktop.js';
import { $, clearNotices, copyText, el, error } from '../core/dom.js';
import { setDrawer } from '../core/drawer.js';
import { setInspector } from '../core/inspector.js';
import { active, app, state } from '../core/state.js';
import { resetChanges } from './changes.js';
import { renderAttachments, resetFiles } from './files.js';
import { loadMcpApps, resetMcpApps } from './mcp_apps.js';
import { resetMemories } from './memories.js';
import { resetModels, syncComposerModels } from './models.js';
import { metadata, openSession, renderSessions, resetSessions, savePlanModes, sessions } from './sessions.js';
import { clearCommands, loadCommands } from './shell.js';
import { isSubagentActive, renderSubagents, resetSubagents } from './subagents.js';
import { refreshTimeline, resetTimeline } from './timeline.js';
import { history } from './transcript.js';
import { loadWorktrees, renderWorktrees, resetWorktrees } from './worktrees.js';

let polling = false, gatewayPoll = false, gatewayTimer = null, runsKey = '', subagentVer = null, afterRefresh;
let sseAbort = null, sseActive = false, sseRetryTimer = null, sseWatchdog = null;
// The host sends a comment every 15 s; a stream silent for longer than this is
// a dead connection that no error will ever report.
const SSE_SILENCE_MS = 40000, SSE_RETRY_MS = 3000, SSE_RETRY_MAX_MS = 60000;
let sseWorked = false, sseRetryDelay = SSE_RETRY_MS;
// How many statuses the host has pushed. See `refresh`.
let pushes = 0;
// A pushed status is not pushed again, so one that could not be shown (its
// history request failed) is asked for until it is.
const CATCH_UP_MS = 2000, CATCH_UP_MAX_MS = 30000;
let catchUpTimer = null, catchUpDelay = CATCH_UP_MS;
function shown() { clearTimeout(catchUpTimer); catchUpTimer = null; catchUpDelay = CATCH_UP_MS; }
function catchUp() {
  clearTimeout(catchUpTimer);
  catchUpTimer = setTimeout(() => { catchUpTimer = null; refresh(); }, catchUpDelay);
  catchUpDelay = Math.min(CATCH_UP_MAX_MS, catchUpDelay * 2);
}

function stopGatewayPoll() { clearInterval(gatewayTimer); gatewayTimer = null; }
function startGatewayPoll() {
  if (gatewayTimer) return;
  gatewayTimer = setInterval(async () => {
    if (gatewayPoll || document.hidden) return;
    gatewayPoll = true;
    try { const result = await gatewayStatus(); if (result?.connected) await connect('gateway', false); else if (result) showGatewaySetup(result); } catch (e) { error(e.message); }
    finally { gatewayPoll = false; }
  }, 1500);
}
function showGatewaySetup(status) {
  app.gatewayMode = true; app.token = 'gateway'; $('login').hidden = true; $('app').hidden = true; $('gateway-setup').hidden = false;
  const name = status?.device?.name;
  $('gateway-state').textContent = status?.paired ? `${name || 'Your computer'} is offline. Start Buildog there, or generate a fresh pairing command.` : 'Buildog is waiting for a computer.';
  startGatewayPoll();
}

// `afterRefresh` runs when a status update has brought the chat up to date; the entry module passes it, so this module never imports the composer's run.
export async function initialize(onRefreshed) {
  afterRefresh = onRefreshed;
  if (desktop) { await connect(desktop.token, false); return; }
  try {
    const status = await gatewayStatus();
    if (status) {
      app.gatewayMode = true; app.token = 'gateway';
      if (status.connected) { $('gateway-setup').hidden = true; await connect('gateway', false); }
      else showGatewaySetup(status);
      return;
    }
  } catch (e) { error(e.message); if (e.gateway) { showGatewaySetup(); return; } }
  if (savedToken()) connect(savedToken(), true); else $('login').hidden = false;
}

function applyApprovalCeiling(result) {
  const ceiling = result.approval_ceiling || (result.approval_locked ? 'read-only' : result.approval_mode) || 'ask';
  const rank = { 'read-only': 0, ask: 1, trust: 2 }, maxRank = rank[ceiling] ?? 1, select = $('approval-mode');
  for (const opt of Array.from(select.options || [])) opt.disabled = (rank[opt.value] ?? 0) > maxRank;
  if ((rank[select.value] ?? 0) > maxRank) select.value = ceiling;
  app.approvalCeiling = ceiling;
  select.disabled = maxRank === 0;
  // A read-only host still undoes a turn, but never restores files.
  app.readOnlyHost = maxRank === 0;
  select.title = maxRank === 0 ? 'The host was started read-only' : maxRank === 1 ? 'The host caps permissions at ask; restart with --approval trust to allow auto-approve' : '';
  app.approvalTitle = select.title;
}

// Polling backs off while nothing changes and while the page is hidden.
const POLL_MS = 1200, POLL_IDLE_MAX_MS = 10000, POLL_HIDDEN_MS = 30000;
let idleSteps = 0, pollTimer;
function pollDelay() {
  if (document.hidden) return POLL_HIDDEN_MS;
  return Math.min(POLL_IDLE_MAX_MS, POLL_MS * 2 ** Math.max(0, idleSteps - 2));
}
function schedulePoll() {
  clearTimeout(pollTimer);
  pollTimer = null;
  if (!app.token || $('app').hidden || sseActive) return;
  pollTimer = setTimeout(async () => { await refresh(); schedulePoll(); }, pollDelay());
}
// Anything the user does, or a run that is working, returns polling to full speed.
function wake() { if (idleSteps) { idleSteps = 0; schedulePoll(); } }
document.addEventListener('pointerdown', wake);
document.addEventListener('keydown', wake);
document.addEventListener('visibilitychange', () => { if (!document.hidden && app.token && !$('app').hidden) { idleSteps = 0; refresh().finally(schedulePoll); } });

// The host sends a status when something happens, not while a subagent waits for its
// model, so the page counts the time in between. The next status puts it right.
let countTimer = null, countedAt = 0;
function countOn() {
  clearTimeout(countTimer);
  countTimer = null; countedAt = Date.now();
  if (!app.subagents.some(sa => isSubagentActive(sa.status))) return;
  countTimer = setTimeout(() => {
    const passed = Date.now() - countedAt;
    app.subagents = app.subagents.map(sa => {
      if (sa.status === 'waiting_for_slot') return { ...sa, wait_elapsed_ms: sa.wait_elapsed_ms + passed };
      return isSubagentActive(sa.status) ? { ...sa, elapsed_ms: sa.elapsed_ms + passed } : sa;
    });
    renderSubagents(); renderWorktrees();
    countOn();
  }, 1000);
}

async function applyStatus(result) {
  if (!app.token) return;
  app.states = result.states; app.subagents = result.subagents || []; app.subagentApprovals = result.subagent_approvals || []; app.subagentSlots = result.subagent_slots || [];
  app.mcpAppApprovals = result.mcp_app_approvals || [];
  $('workspace').textContent = result.workspace; $('workspace').title = result.workspace;
  applyApprovalCeiling(result);
  // After `controls`, which sets the select for the open chat.
  controls();
  const current = state().approval_mode || $('approval-mode').value;
  $('permission').textContent = { ask: 'Changes need approval', 'read-only': 'Read only', trust: 'Auto · all tools approved' }[current];
  $('permission').setAttribute('data-mode', current);
  renderSessions(); renderSubagents(); renderWorktrees(); countOn(); savePlanModes();
  const allKey = app.states.map(s => s.run_id + ':' + s.phase).join('|');
  const activeSubagents = app.subagents.some(sa => isSubagentActive(sa.status));
  const quiet = allKey === runsKey && !activeSubagents && !app.states.some(s => active(s) || s.phase === 'maintaining');
  idleSteps = quiet ? idleSteps + 1 : 0;
  if (allKey !== runsKey || result.subagent_version !== subagentVer) {
    const runsMoved = allKey !== runsKey;
    runsKey = allKey;
    subagentVer = result.subagent_version;
    if (runsMoved) await sessions();
    loadWorktrees();
  }
  const s = state(), key = [s.run_id, s.phase, s.notices?.length, s.transcript_version, app.selected].join('|');
  // The chat's stored state changes with a run or a transcript, not with each notice.
  const stored = [s.run_id, s.phase, s.transcript_version, app.selected].join('|');
  if (app.selected && key !== app.historyKey) {
    const version = app.epoch;
    await Promise.all([history(), ...(stored !== app.metaKey ? [metadata()] : [])]);
    if (version === app.epoch) {
      app.historyKey = key;
      app.metaKey = stored;
      refreshTimeline();
    }
  }
  afterRefresh();
}

export async function refresh() {
  if (polling || !app.token || $('app').hidden) return;
  polling = true;
  try {
    const before = pushes, result = await api('status');
    // A status pushed since the request can be newer than its answer, and is not
    // pushed again. Any later change is.
    if (pushes !== before) return;
    await applyStatus(result);
    shown();
  } catch (e) {
    if (app.token) error(e.message + ' · No action is automatically resubmitted.');
    if (sseActive) catchUp();
  } finally { polling = false; }
}

function stopEvents() {
  clearTimeout(sseRetryTimer); sseRetryTimer = null;
  clearTimeout(sseWatchdog); sseWatchdog = null;
  shown();
  sseActive = false;
  if (sseAbort) { sseAbort.abort(); sseAbort = null; }
}

async function startEvents() {
  stopEvents();
  if (app.gatewayMode || !app.token || $('app').hidden || typeof AbortController !== 'function') return;
  const version = app.connection;
  const controller = new AbortController();
  sseAbort = controller;
  const heard = () => { clearTimeout(sseWatchdog); sseWatchdog = setTimeout(() => controller.abort(), SSE_SILENCE_MS); };
  let answered = false;
  try {
    const res = await fetch('/api/events', {
      method: 'GET',
      headers: { 'X-Builder-Token': app.token, Accept: 'text/event-stream' },
      signal: controller.signal,
      cache: 'no-store',
    });
    answered = true;
    if (version !== app.connection) return;
    const contentType = res.headers?.get?.('content-type') || '';
    if (!res.ok || !contentType.includes('text/event-stream') || !res.body?.getReader) throw new Error('No event stream');
    sseActive = sseWorked = true; sseRetryDelay = SSE_RETRY_MS;
    heard();
    clearTimeout(pollTimer); pollTimer = null;
    const reader = res.body.getReader(), decoder = new TextDecoder();
    let buffer = '';
    while (version === app.connection) {
      const { value, done } = await reader.read();
      if (done) break;
      heard();
      buffer += decoder.decode(value, { stream: true }).replace(/\r\n/g, '\n');
      let boundary;
      while ((boundary = buffer.indexOf('\n\n')) !== -1) {
        const frame = buffer.slice(0, boundary);
        buffer = buffer.slice(boundary + 2);
        const dataLines = frame.split('\n').filter(line => line.startsWith('data:')).map(line => line.slice(5).trimStart());
        if (!dataLines.length) continue;
        try {
          const pushed = JSON.parse(dataLines.join('\n'));
          pushes++;
          await applyStatus(pushed); shown();
        } catch { catchUp(); }
      }
    }
  } catch { /* Stream closed or aborted; fallback below handles reconnection. */ }
  if (version !== app.connection || sseAbort !== controller) return;
  clearTimeout(sseWatchdog); sseWatchdog = null;
  const dropped = sseActive;
  sseActive = false;
  if (!app.token || $('app').hidden) return;
  if (dropped) { shown(); schedulePoll(); }
  // A host that answers without ever having had a stream has none to retry.
  if (answered && !sseWorked) return;
  sseRetryTimer = setTimeout(startEvents, sseRetryDelay);
  sseRetryDelay = Math.min(SSE_RETRY_MAX_MS, sseRetryDelay * 2);
}

async function connect(value, remember) {
  const version = ++app.connection; app.token = value; sseWorked = false; sseRetryDelay = SSE_RETRY_MS;
  try {
    const [result, profiles] = await Promise.all([api('status'), api('profiles')]); app.states = result.states;
    if (!app.gatewayMode) rememberToken(remember ? app.token : '');
    $('approval-mode').value = result.approval_locked ? 'read-only' : desktop ? 'ask' : result.approval_mode || 'ask'; applyApprovalCeiling(result);
    const options = (label = p => `${p.name} · ${p.model}`) => profiles.profiles.map(p => { const option = el('option', '', label(p)); option.value = p.name; option.dataset.model = p.model; return option; });
    // The composer's model picker is beside this one.
    $('profile').replaceChildren(...options(p => p.name)); $('profile').value = profiles.default_profile;
    $('settings-profile').replaceChildren(...options()); $('settings-profile').value = profiles.default_profile;
    const schedulable = options(); schedulable.unshift($('sched-profile').firstElementChild); $('sched-profile').replaceChildren(...schedulable);
    stopGatewayPoll();
    $('login').hidden = true; $('gateway-setup').hidden = true; $('desktop-error').hidden = true; $('app').hidden = false; $('error').hidden = true;
    await Promise.all([sessions(), loadCommands()]);
    const latest = app.states.at(-1); if (latest?.session) await openSession(latest.session); else await openSession(null);
    await refresh(); idleSteps = 0; schedulePoll(); startEvents();
  } catch (e) {
    if (version !== app.connection) return;
    if (app.gatewayMode) showGatewaySetup(); else { app.token = ''; if (remember && /token/i.test(e.message)) rememberToken(''); $('app').hidden = true; $(desktop ? 'desktop-error' : 'login').hidden = false; }
    error(e.message);
  }
}

const DIALOGS = ['folder-dialog', 'palette-dialog', 'manage-dialog', 'export-dialog', 'file-dialog', 'settings-dialog', 'memory-dialog', 'schedules-dialog', 'doctor-dialog', 'tasks-dialog', 'subagent-dialog'];
$('connect').onsubmit = event => { event.preventDefault(); const value = $('token').value.trim(); $('token').value = ''; connect(value, $('remember').checked); };
$('desktop-retry').onclick = () => connect(desktop.token, false);
$('profile').onchange = () => { app.newModel = ''; syncComposerModels(); };
$('disconnect').onclick = () => {
  clearTimeout(pollTimer); pollTimer = null; stopEvents();
  app.token = app.gatewayMode ? 'gateway' : ''; rememberToken(''); app.newFolder = ''; app.newModel = ''; app.planMode = false; app.planFor = ''; app.attachments = []; clearCommands(); renderAttachments(); setDrawer(false); setInspector(false);
  resetFiles(); resetChanges(); resetMemories(); resetModels(); resetSubagents(); resetTimeline(); resetMcpApps(); $('model').replaceChildren();
  for (const id of DIALOGS) $(id).close();
  app.connection++; app.epoch++; resetSessions(); app.selected = null; app.items = []; app.states = []; app.subagents = []; app.subagentApprovals = []; app.subagentSlots = []; app.mcpAppApprovals = []; app.info = null; app.sessionItems = []; drafts.clear(); clearDiffComments(); queued.clear(); posting.clear(); subagentVer = null; runsKey = ''; resetWorktrees();
  $('app').hidden = true; if (app.gatewayMode) showGatewaySetup(); else $('login').hidden = false;
  $('messages').replaceChildren(); $('sessions').replaceChildren(); $('prompt').value = ''; $('error').hidden = true; clearNotices();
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
$('copy-connect').onclick = () => copyText($('connect-command').textContent, $('copy-connect'), 'Clipboard unavailable. Select the command and copy it manually.');

export function resetIdle() { idleSteps = 0; }
