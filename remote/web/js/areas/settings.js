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
  await api(`sessions/${app.selected}`, { action: 'set_overrides', ...change });
  await Promise.all([metadata(), sessions()]); renderSettings(); status('settings-status', done);
  if ($('settings-dialog').open && app.selected) await loadRouting(true).catch(e => routingStatus(e.message, true));
}
function renderSettings() {
  $('session-settings').hidden = !app.selected;
  if (!app.selected || !app.info) return;
  $('settings-profile').value = app.info.profile;
  const rows = app.info.overrides.map(o => card(`${o.key} = ${o.value}`, [], [button('Remove', guard(() => setOverrides({ unset: [o.key] }, `Removed ${o.key}.`)), 'quiet')]));
  $('overrides-list').replaceChildren(...(rows.length ? rows : [empty('No overrides: this chat uses its profile as configured.')]));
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
async function loadRouting(keepStatus) {
  const version = ++routingVersion;
  if (!keepStatus) routingStatus('');
  const data = await api(`sessions/${app.selected}/routing`);
  if (version !== routingVersion) return;
  routing = data; renderRouting();
}
// A refusal comes back as an error from the host: show it beside the roles and put the controls back to what is stored.
async function changeRouting(change, done) {
  try {
    await api(`sessions/${app.selected}`, { action: 'set_overrides', ...change });
    await Promise.all([metadata(), sessions()]); renderSettings(); await loadRouting(); routingStatus(done, false);
  } catch (e) { routingStatus(e.message, true); renderRouting(); }
}
// An unset role is a setting of this chat (`key=unset`, as `/routing <role> unset` writes it), not a return to config.toml, so what the host then shows is what was chosen.
const setRole = (role, value) => changeRouting({ set: [`${role.key}=${value || 'unset'}`] }, value ? `${role.role} now goes to ${value}.` : `${role.role} is unset for this chat.`);
$('routing-stall').onchange = () => changeRouting({ set: [`routing.escalate_on_stall=${$('routing-stall').checked}`] }, `Stall escalation is ${$('routing-stall').checked ? 'on' : 'off'}.`);
$('routing-cycles').onchange = () => {
  const n = Number($('routing-cycles').value);
  changeRouting({ set: [`routing.max_review_cycles=${n}`] }, `Automated review cycles set to ${n}.`);
};
export async function openSettings() {
  // The roles on screen belong to the chat that was open before: take them away at once, and make a load still on its way for that chat unwelcome, so nothing of it can be clicked while the models load.
  setDrawer(false); $('settings-status').hidden = true; renderSettings();
  routingVersion++; routing = null; renderRouting(); $('routing-section').hidden = !app.selected;
  if (!$('settings-dialog').open) $('settings-dialog').showModal();
  try { await loadModels(useModel); } catch (e) { error(e.message); }
  if (app.selected) try { await loadRouting(); } catch (e) { routingStatus(e.message, true); }
}
export async function escalate() {
  if (!app.selected) { notice('Open a chat to escalate it.'); return; }
  try {
    const result = await api(`sessions/${app.selected}`, { action: 'escalate' });
    await Promise.all([metadata(), sessions()]);
    syncComposerModels();
    notice(`Escalated to ${result.profile} (${result.model})${result.overrides_cleared ? '; this chat\'s overrides were cleared.' : '.'}`);
    if ($('settings-dialog').open) { renderSettings(); await loadModels(useModel); await loadRouting(); }
  } catch (e) { error(e.message); }
}
$('settings-open').onclick = () => openSettings();
$('settings-close').onclick = () => $('settings-dialog').close();
$('switch-profile').onclick = guard(async () => {
  const result = await api(`sessions/${app.selected}`, { action: 'switch_profile', profile: $('settings-profile').value });
  app.info = result; await Promise.all([metadata(), sessions()]); syncComposerModels(); renderSettings(); await loadModels(useModel); await loadRouting();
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
