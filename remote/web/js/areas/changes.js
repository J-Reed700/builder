// The Inspector's Changes tab: workspace git diff backed by GET /api/changes.
import { api } from '../core/api.js';
import { renderDiff } from '../core/diff.js';
import { $, el, empty, error } from '../core/dom.js';
import { icon } from '../core/icons.js';
import { onInspectorTab } from '../core/inspector.js';
import { workspaceQuery } from '../core/state.js';

let changesVersion = 0;

export async function loadChanges() {
  const version = ++changesVersion, query = workspaceQuery();
  const list = $('changes-list');
  try {
    const data = await api('changes' + (query ? '?' + query : ''));
    if (version !== changesVersion) return;
    const count = data.files.length;
    $('changes-count').textContent = String(count);
    $('changes-count').hidden = !count;
    if (!data.is_git) {
      $('changes-summary').textContent = 'Not a git repository';
      list.replaceChildren(empty('This workspace is not a git repository.'));
      return;
    }
    if (!count) {
      $('changes-summary').textContent = 'Working tree clean';
      list.replaceChildren(empty('No uncommitted changes in this workspace.'));
      return;
    }
    const { added, removed } = data.summary;
    $('changes-summary').textContent = `${count} ${count === 1 ? 'file' : 'files'} · +${added} -${removed}${data.truncated ? ' (truncated)' : ''}`;
    list.replaceChildren(...data.files.map((file, idx) => {
      const card = el('details', 'change-card');
      card.open = idx === 0;
      const summary = el('summary');
      const badge = el('span', 'change-status', file.status);
      badge.setAttribute('data-status', file.status);
      const stats = el('span', 'diff-stats');
      if (file.added) stats.append(el('span', 'diff-stat-add', `+${file.added}`));
      if (file.removed) stats.append(el('span', 'diff-stat-del', `-${file.removed}`));
      summary.append(icon('chevronRight', 'fold-chevron'), badge, el('span', 'diff-file-path', file.path), stats);
      card.append(summary, renderDiff(file.diff, { header: false, path: file.path }));
      return card;
    }));
  } catch (e) {
    if (version !== changesVersion) return;
    error(e.message);
    list.replaceChildren(empty('Could not load workspace changes.'));
  }
}

$('changes-refresh').onclick = () => loadChanges();
onInspectorTab('changes', () => loadChanges());

export function resetChanges() {
  changesVersion++;
  $('changes-count').hidden = true;
  $('changes-summary').textContent = 'Workspace diff';
  $('changes-list').replaceChildren();
}
