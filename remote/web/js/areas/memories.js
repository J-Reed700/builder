// Memories: project scope, real kinds only.
import { api } from '../core/api.js';
import { $, button, card, empty, error, guard, status, tag } from '../core/dom.js';
import { setDrawer } from '../core/drawer.js';
import { folderOf, workspaceQuery } from '../core/state.js';

let memoriesVersion = 0, memoryTimer;
// How many stale notes the host would remove, over the whole project whatever
// the search shows. An older host doesn't say, and can't remove them either.
let removable = 0, running = false;
// `finding` and `preference` are the only kinds the host stores; pinned and the
// evidence kind are shown as they are.
const KIND_TONES = { finding: 'accent', preference: 'violet' };
const kindTone = kind => KIND_TONES[kind] || '';
const forgettingMemories = new Set();
async function loadMemories() {
  const version = ++memoriesVersion;
  const query = $('memory-search').value.trim(), workspace = workspaceQuery();
  const data = await api('memories?' + [workspace, query ? `query=${encodeURIComponent(query)}` : ''].filter(Boolean).join('&'));
  if (version !== memoriesVersion) return;
  // A confirmation that names another number is no longer the right question.
  if (removable !== (data.removable_stale || 0)) $('memory-confirm').hidden = true;
  removable = data.removable_stale || 0;
  controls();
  $('memory-meta').textContent = `${data.memories.length} project ${data.memories.length === 1 ? 'memory' : 'memories'}${query ? ' match' : ''}`;
  const change = (action, key) => guard(async () => { await api('memories', { action, key, ...(workspace ? { workspace: folderOf() } : {}) }); forgettingMemories.delete(key); await loadMemories(); });
  const rows = data.memories.map(m => {
    const tags = [tag(m.kind, kindTone(m.kind))];
    if (m.pinned) tags.push(tag('pinned', 'amber'));
    if (m.stale) tags.push(tag('stale', 'rose'));
    if (m.evidence) tags.push(tag(m.evidence));
    tags.push(tag(`${Math.round(m.confidence * 100)}%`));
    const sure = forgettingMemories.has(m.key);
    const forget = button(sure ? 'Confirm forget' : 'Forget', sure ? change('forget', m.key) : guard(() => { forgettingMemories.add(m.key); return loadMemories(); }));
    const node = card(m.key, tags, [button(m.pinned ? 'Unpin' : 'Pin', change(m.pinned ? 'unpin' : 'pin', m.key)), forget], m.text);
    node.classList.toggle('stale', !!m.stale);
    return node;
  });
  $('memory-list').replaceChildren(...(rows.length ? rows : [empty('No memories match.')]));
}
export async function openMemory() {
  setDrawer(false); $('memory-status').hidden = $('memory-confirm').hidden = true; forgettingMemories.clear();
  removable = 0; controls();
  if (!$('memory-dialog').open) $('memory-dialog').showModal();
  try { await loadMemories(); } catch (e) { error(e.message); }
}
export function resetMemories() { clearTimeout(memoryTimer); memoryTimer = null; memoriesVersion++; }
$('memory-open').onclick = () => openMemory();
$('memory-close').onclick = () => { resetMemories(); $('memory-dialog').close(); };
// One search a pause in typing, and only the newest answer is shown.
$('memory-search').oninput = () => { clearTimeout(memoryTimer); memoryTimer = setTimeout(guard(() => loadMemories()), 250); };
const notes = count => `${count} ${count === 1 ? 'note' : 'notes'}`;
const stale = count => `${count} stale ${count === 1 ? 'note' : 'notes'}`;
// The stale notes that stayed, by reason: `[[count, reason], ...]`.
function keptLine(reasons, advice) {
  const kept = reasons.filter(([count]) => count);
  return kept.length ? [`Kept ${kept.reduce((sum, [count]) => sum + count, 0)} stale: ${kept.map(part => part.join(' ')).join(', ')}. ${advice}`] : [];
}
// What a cleanup did, and why notes still tagged stale are still there. The
// host counts both; an older host sends no stale counts, so that line is left out.
function cleanupSummary(report) {
  const removed = [
    [report.merged_duplicates, 'merged into a near-duplicate'],
    [report.pruned_stale, 'expired'],
    [report.pruned_capacity, 'over the project limit'],
  ].filter(([count]) => count);
  const total = removed.reduce((sum, [count]) => sum + count, 0);
  return [`Checked ${notes(report.scanned)}. ${total ? `Removed ${total}: ${removed.map(part => part.join(' ')).join(', ')}.` : 'Nothing to remove.'}`, ...keptLine([
    [report.kept_stale_changed, `whose source changed less than ${report.stale_file_ttl_days} days ago`],
    [report.kept_stale_unverifiable, `that can't be checked (removed after ${report.stale_ttl_days} days unconfirmed)`],
    [report.kept_stale_protected, 'pinned or protected'],
  ], 'To remove them sooner, use Remove stale notes, or Forget for one.')].join('\n');
}
// What removing stale notes did, and why the ones still tagged stale stayed.
function removalSummary(report) {
  const kept = [
    [report.kept_unreadable, "whose source can't be read right now, which may be temporary"],
    [report.kept_protected, 'pinned or protected'],
    [report.kept_changed, 'edited or pinned in the meantime'],
  ];
  return [report.removed ? `Removed ${stale(report.removed)}.` : 'Nothing to remove.', ...keptLine(kept, 'Use Forget to remove one anyway.')].join('\n');
}
function controls() {
  $('memory-consolidate').disabled = running;
  $('memory-remove-stale').disabled = running || !removable;
  $('memory-remove-stale').title = removable ? 'Remove notes whose source changed or is gone, without waiting' : 'No stale notes can be removed now';
}
// One change to the notes at a time. Its result stays in the dialog: a toast or
// the error bar is behind it. The list is read again even after a failure,
// which may have come part of the way through.
async function cleanUp(trigger, busy, failed, change, summary) {
  const result = $('memory-status'), label = trigger.textContent;
  running = true; controls(); trigger.textContent = busy; result.hidden = $('memory-confirm').hidden = true;
  try {
    const { report } = await api('memories', { ...change, ...(folderOf() ? { workspace: folderOf() } : {}) });
    result.removeAttribute('data-tone'); status('memory-status', summary(report));
  } catch (e) {
    result.setAttribute('data-tone', 'refused'); status('memory-status', `${failed}: ${e.message}`);
    if (!$('memory-dialog').open) error(e.message);
  }
  trigger.textContent = label;
  try { await loadMemories(); } finally { running = false; controls(); }
}
$('memory-consolidate').onclick = guard(() => cleanUp($('memory-consolidate'), 'Consolidating…', 'Could not consolidate', { action: 'consolidate' }, cleanupSummary));
$('memory-remove-stale').onclick = () => {
  $('memory-status').hidden = true;
  $('memory-confirm-text').textContent = `Remove ${stale(removable)} from this project? This can't be undone. Pinned notes and your corrections are kept.`;
  $('memory-confirm-remove').textContent = `Remove ${notes(removable)}`;
  $('memory-confirm').hidden = false; $('memory-confirm-cancel').focus();
};
$('memory-confirm-cancel').onclick = () => { $('memory-confirm').hidden = true; $('memory-remove-stale').focus(); };
// The host checks every note again, and refuses if more than this many would go.
$('memory-confirm-remove').onclick = guard(async () => {
  await cleanUp($('memory-remove-stale'), 'Removing…', 'Could not remove stale notes', { action: 'remove_stale', confirmed: removable }, removalSummary);
  $('memory-status').focus();
});
