// The host's diagnostics.
import { api } from '../core/api.js';
import { $, card, empty, error, guard, tag } from '../core/dom.js';
import { setDrawer } from '../core/drawer.js';

async function loadDoctor() {
  const data = await api('diagnostics');
  const rows = data.checks.map(c => card(c.name, [tag(c.status, { ok: 'green', warn: 'amber', fail: 'rose' }[c.status])], [], c.detail));
  $('doctor-body').replaceChildren(...(rows.length ? rows : [empty('The host reported no checks.')]));
}
export async function openDoctor() {
  setDrawer(false);
  if (!$('doctor-dialog').open) $('doctor-dialog').showModal();
  try { await loadDoctor(); } catch (e) { error(e.message); }
}
$('doctor-open').onclick = () => openDoctor();
$('doctor-refresh').onclick = guard(() => loadDoctor());
$('doctor-close').onclick = () => $('doctor-dialog').close();
