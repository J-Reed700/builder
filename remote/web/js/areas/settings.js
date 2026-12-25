// Model and session settings: overrides, profile switch, escalation and role routing.
import { api } from '../core/api.js';
import { $, button, card, el, empty, error, guard, notice, status, tag } from '../core/dom.js';
import { loadModels, syncComposerModels } from './models.js';
import { metadata, sessions } from './sessions.js';
import { setDrawer } from '../core/drawer.js';
import { app } from '../core/state.js';

let routing = null, routingVersion = 0;
const useModel = id => setOverrides({ model: id }, `This chat now uses ${id}.`);
export async function setOverrides(change, done) {
  const id = app.selected, epoch = app.epoch;
  await api(`sessions/${id}`, { action: 'set_overrides', ...change });
  if (epoch !== app.epoch) return;
  await Promise.all([metadata(), sessions()]);
  if (epoch !== app.epoch) return;
  renderSettings(); status('settings-status', done);
  if ($('settings-dialog').open && app.selected === id) await loadRouting(true).catch(e => routingStatus(e.message, true));
}
function renderSettings() {
  $('session-settings').hidden = !app.selected;
  if (!app.selected || !app.info) return;
  $('settings-profile').value = app.info.profile;
  const rows = app.info.overrides.map(o => card(`${o.key} = ${o.value}`, [], [button('Remove', guard(() => setOverrides({ unset: [o.key] }, `Removed ${o.key}.`)), 'quiet')]));
  $('overrides-list').replaceChildren(...(rows.length ? rows : [empty('No overrides.')]));
}
// Role routing: each role's target is an override of this chat, set through set_overrides.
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
  $('routing-cycles').disabled = !routing;
  if (!routing) { $('routing-roles').replaceChildren(); $('routing-stall').checked = false; $('routing-cycles').value = '3'; return; }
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
  $('routing-cycles').value = String(routing.max_review_cycles ?? 3);
}
async function loadRouting(keepStatus, expectedVersion) {
  const id = app.selected, version = expectedVersion ?? ++routingVersion, epoch = app.epoch;
  if (!keepStatus) routingStatus('');
  const data = await api(`sessions/${id}/routing`);
  if (version !== routingVersion || epoch !== app.epoch) return false;
  routing = data; renderRouting();
  return true;
}
// A refusal comes back as an error from the host: show it beside the roles and put the controls back to what is stored.
// Only the newest of several quick changes reloads the roles, and it waits for the ones before it, so what it shows has them all: also when it is refused, as they may have been stored.
let routingChange = null;
function changeRouting(change, done) {
  const mine = sendRoutingChange(change, done, routingChange).finally(() => { if (routingChange === mine) routingChange = null; });
  routingChange = mine;
  return mine;
}
async function sendRoutingChange(change, done, earlier) {
  const id = app.selected, version = ++routingVersion, epoch = app.epoch;
  try {
    await api(`sessions/${id}`, { action: 'set_overrides', ...change });
    await earlier;
    if (version !== routingVersion || epoch !== app.epoch) return;
    await Promise.all([metadata(), sessions()]);
    if (version !== routingVersion || epoch !== app.epoch) return;
    renderSettings();
    if (await loadRouting(false, version)) routingStatus(done, false);
  } catch (e) {
    if (version !== routingVersion || epoch !== app.epoch) return;
    routingStatus(e.message, true); renderRouting();
    if (earlier) { await earlier; await loadRouting(true, version).catch(() => {}); }
  }
}
// An unset role is a setting of this chat (`key=unset`, as `/routing <role> unset` writes it), not a return to config.toml, so what the host then shows is what was chosen.
const setRole = (role, value) => changeRouting({ set: [`${role.key}=${value || 'unset'}`] }, value ? `${role.role} now goes to ${value}.` : `${role.role} is unset for this chat.`);
$('routing-stall').onchange = () => changeRouting({ set: [`routing.escalate_on_stall=${$('routing-stall').checked}`] }, `Stall escalation is ${$('routing-stall').checked ? 'on' : 'off'}.`);
$('routing-cycles').onchange = () => {
  const raw = $('routing-cycles').value.trim();
  const n = raw ? Number(raw) : NaN;
  if (!Number.isInteger(n) || n < 1) {
    routingStatus('Automated review cycles must be a whole number of at least 1.', true);
    renderRouting();
    return;
  }
  changeRouting({ set: [`routing.max_review_cycles=${n}`] }, `Automated review cycles set to ${n}.`);
};
export async function openSettings() {
  // The roles on screen belong to the chat that was open before: take them away at once, and make a load still on its way for that chat unwelcome, so nothing of it can be clicked while the models load.
  const id = app.selected, epoch = app.epoch;
  setDrawer(false); $('settings-status').hidden = true; renderSettings();
  routingVersion++; routing = null; renderRouting(); $('routing-section').hidden = !id;
  if (!$('settings-dialog').open) $('settings-dialog').showModal();
  try { await loadModels(useModel); } catch (e) { error(e.message); }
  if (id && epoch === app.epoch && $('settings-dialog').open) try { await loadRouting(); } catch (e) { routingStatus(e.message, true); }
}
export async function escalate() {
  const id = app.selected, epoch = app.epoch;
  if (!id) { notice('Open a chat to escalate it.'); return; }
  try {
    const result = await api(`sessions/${id}`, { action: 'escalate' });
    notice(`Escalated to ${result.profile} (${result.model})${result.overrides_cleared ? '; this chat\'s overrides were cleared.' : '.'}`);
    if (epoch !== app.epoch) return;
    await Promise.all([metadata(), sessions()]);
    if (epoch !== app.epoch) return;
    syncComposerModels();
    if ($('settings-dialog').open) {
      renderSettings(); await loadModels(useModel);
      if (epoch === app.epoch && $('settings-dialog').open) await loadRouting();
    }
  } catch (e) {
    if (epoch !== app.epoch) return;
    error(e.message);
  }
}
$('settings-open').onclick = () => openSettings();
$('settings-close').onclick = () => $('settings-dialog').close();
$('switch-profile').onclick = guard(async () => {
  const id = app.selected, profile = $('settings-profile').value, epoch = app.epoch;
  const result = await api(`sessions/${id}`, { action: 'switch_profile', profile });
  if (epoch !== app.epoch) return;
  app.info = result; await Promise.all([metadata(), sessions()]);
  if (epoch !== app.epoch) return;
  syncComposerModels(); renderSettings(); await loadModels(useModel);
  if (epoch !== app.epoch) return;
  if ($('settings-dialog').open) await loadRouting();
  if (epoch !== app.epoch) return;
  status('settings-status', `Switched to ${profile}. Overrides and approval grants were cleared.`);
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
