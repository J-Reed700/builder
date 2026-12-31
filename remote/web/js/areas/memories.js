// Memories: project scope, real kinds only.
import { api } from '../core/api.js';
import { $, button, card, empty, error, guard, status, tag } from '../core/dom.js';
import { setDrawer } from '../core/drawer.js';
import { folderOf, workspaceQuery } from '../core/state.js';

let memoriesVersion = 0, memoryTimer;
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
  setDrawer(false); $('memory-status').hidden = true; forgettingMemories.clear();
  if (!$('memory-dialog').open) $('memory-dialog').showModal();
  try { await loadMemories(); } catch (e) { error(e.message); }
}
export function resetMemories() { clearTimeout(memoryTimer); memoryTimer = null; memoriesVersion++; }
$('memory-open').onclick = () => openMemory();
$('memory-close').onclick = () => { resetMemories(); $('memory-dialog').close(); };
// One search a pause in typing, and only the newest answer is shown.
$('memory-search').oninput = () => { clearTimeout(memoryTimer); memoryTimer = setTimeout(guard(() => loadMemories()), 250); };
const notes = count => `${count} ${count === 1 ? 'note' : 'notes'}`;
// What a cleanup did, and why notes still tagged stale are still there. The
// host counts both; an older host sends no stale counts, so that line is left out.
function cleanupSummary(report) {
  const removed = [
    [report.merged_duplicates, 'merged into a near-duplicate'],
    [report.pruned_stale, 'expired'],
    [report.pruned_capacity, 'over the project limit'],
  ].filter(([count]) => count);
  const total = removed.reduce((sum, [count]) => sum + count, 0);
  const lines = [`Checked ${notes(report.scanned)}. ${total ? `Removed ${total}: ${removed.map(part => part.join(' ')).join(', ')}.` : 'Nothing to remove.'}`];
  const kept = [
    [report.kept_stale_changed, `whose source changed less than ${report.stale_file_ttl_days} days ago`],
    [report.kept_stale_unverifiable, `that can't be checked (removed after ${report.stale_ttl_days} days unconfirmed)`],
    [report.kept_stale_protected, 'pinned or protected'],
  ].filter(([count]) => count);
  if (kept.length) lines.push(`Kept ${kept.reduce((sum, [count]) => sum + count, 0)} stale: ${kept.map(part => part.join(' ')).join(', ')}. Use Forget to remove one now.`);
  return lines.join('\n');
}
// The result stays in the dialog: a toast or the error bar is behind it.
$('memory-consolidate').onclick = guard(async () => {
  const trigger = $('memory-consolidate'), result = $('memory-status');
  trigger.disabled = true; trigger.textContent = 'Consolidating…'; result.hidden = true;
  try {
    const { report } = await api('memories', { action: 'consolidate', ...(folderOf() ? { workspace: folderOf() } : {}) });
    result.removeAttribute('data-tone'); status('memory-status', cleanupSummary(report));
  } catch (e) {
    result.setAttribute('data-tone', 'refused'); status('memory-status', `Could not consolidate: ${e.message}`);
    throw e;
  } finally { trigger.disabled = false; trigger.textContent = 'Consolidate'; }
  await loadMemories();
});
