// Schedules.
import { api } from '../core/api.js';
import { $, button, card, empty, error, guard, requestId, tag } from '../core/dom.js';
import { setDrawer } from '../core/drawer.js';
import { folderOf, workspaceQuery } from '../core/state.js';

let scheduleRequest = '';
const forgettingSchedules = new Set();
async function loadSchedules() {
  const workspace = workspaceQuery();
  const data = await api('schedules' + (workspace ? '?' + workspace : ''));
  const rows = data.schedules.map(s => {
    const paused = s.state === 'paused';
    const tags = [tag(s.state, paused ? 'amber' : s.state === 'active' ? 'green' : null), tag(s.cadence, 'accent'), tag(`profile ${s.profile}`), tag(`access ${String(s.access).replace('_', '-')}`, s.access === 'trust' ? 'rose' : null)];
    if (s.next_due) tags.push(tag(`next ${new Date(s.next_due * 1000).toLocaleString()}`));
    if (s.last_status) tags.push(tag(`last ${s.last_status}`, s.last_status === 'succeeded' ? 'green' : 'rose'));
    const change = (action, label) => button(label, guard(async () => { await api(`schedules/${s.id}`, { action }); forgettingSchedules.delete(s.id); await loadSchedules(); }));
    const remove = forgettingSchedules.has(s.id) ? change('delete', 'Confirm delete') : button('Delete', guard(() => { forgettingSchedules.add(s.id); return loadSchedules(); }));
    // A completed schedule has nothing left to pause or resume; it can only be deleted.
    const toggle = paused ? [change('resume', 'Resume')] : s.state === 'active' ? [change('pause', 'Pause')] : [];
    return card(s.prompt, tags, [...toggle, remove]);
  });
  $('schedules-list').replaceChildren(...(rows.length ? rows : [empty('No schedules in this workspace.')]));
}
export async function openSchedules() {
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
