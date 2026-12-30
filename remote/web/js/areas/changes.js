// The Inspector's Changes tab: workspace & worktree git diff with unified/split toggle and inline comments.
import { api } from '../core/api.js';
import { renderDiffComments } from '../core/composer.js';
import { renderDiff, renderSplitDiff } from '../core/diff.js';
import { $, el, empty, error, notice, requestId, setText } from '../core/dom.js';
import { icon } from '../core/icons.js';
import { onInspectorTab } from '../core/inspector.js';
import { app, workspaceQuery } from '../core/state.js';

let changesVersion = 0, lastData = null;

function renderChangesList(data) {
  const list = $('changes-list');
  const count = data.files.length;
  $('changes-count').textContent = String(count);
  $('changes-count').hidden = !count;
  if (!data.is_git) {
    $('changes-summary').textContent = 'Not a git repository';
    list.replaceChildren(empty('This workspace is not a git repository.'));
    return;
  }
  if (!count) {
    $('changes-summary').textContent = app.selectedWorktree ? 'Worktree clean' : 'Working tree clean';
    list.replaceChildren(empty('No uncommitted changes in this workspace.'));
    return;
  }
  const { added, removed } = data.summary;
  const prefix = app.selectedWorktree ? 'Worktree · ' : '';
  $('changes-summary').textContent = `${prefix}${count} ${count === 1 ? 'file' : 'files'} · +${added} -${removed}${data.truncated ? ' (truncated)' : ''}`;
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

    const commentBox = el('div', 'inline-comment-box');
    commentBox.hidden = true;
    const lineTag = el('span', 'comment-line-tag', 'L1');
    const input = el('input', 'inline-comment-input');
    input.type = 'text';
    input.placeholder = 'Leave inline feedback for agent…';
    const attachBtn = el('button', 'inline-comment-attach', 'Attach');
    attachBtn.type = 'button';
    const cancelBtn = el('button', 'quiet inline-comment-cancel', 'Cancel');
    cancelBtn.type = 'button';
    let pendingLine = 1;
    const submitComment = () => {
      const comment = input.value.trim();
      if (!comment) return;
      app.diffComments = [...app.diffComments, { id: requestId(), path: file.path, line: pendingLine, comment }];
      renderDiffComments();
      input.value = '';
      commentBox.hidden = true;
      notice(`Attached comment on ${file.path}:${pendingLine}`);
    };
    attachBtn.onclick = submitComment;
    cancelBtn.onclick = () => { commentBox.hidden = true; input.value = ''; };
    input.onkeydown = event => { if (event.key === 'Enter') { event.preventDefault(); submitComment(); } };
    commentBox.append(lineTag, input, attachBtn, cancelBtn);

    const diffEl = app.diffMode === 'split'
      ? renderSplitDiff(file.diff, {
          header: false,
          path: file.path,
          onLineClick: info => {
            pendingLine = info.line;
            lineTag.textContent = `L${info.line}`;
            commentBox.hidden = false;
            input.focus();
          },
        })
      : renderDiff(file.diff, { header: false, path: file.path });
    card.append(summary, diffEl, commentBox);
    return card;
  }));
}

export async function loadChanges(worktreeId = app.selectedWorktree) {
  const version = ++changesVersion, query = workspaceQuery();
  const list = $('changes-list');
  $('changes-worktree-back').hidden = !worktreeId;
  try {
    const path = worktreeId
      ? `worktrees/${encodeURIComponent(worktreeId)}/diff`
      : 'changes' + (query ? '?' + query : '');
    const data = await api(path);
    if (version !== changesVersion) return;
    lastData = data;
    renderChangesList(data);
  } catch (e) {
    if (version !== changesVersion) return;
    lastData = null;
    error(e.message);
    list.replaceChildren(empty('Could not load workspace changes.'));
  }
}

$('changes-diff-mode').onclick = () => {
  app.diffMode = app.diffMode === 'split' ? 'unified' : 'split';
  const isSplit = app.diffMode === 'split';
  setText($('changes-diff-mode'), isSplit ? 'Split' : 'Unified');
  $('changes-diff-mode').setAttribute('aria-pressed', String(isSplit));
  if (lastData) renderChangesList(lastData);
};
$('changes-worktree-back').onclick = () => {
  app.selectedWorktree = null;
  document.querySelectorAll('.wt-card.selected').forEach(node => node.classList.remove('selected'));
  loadChanges(null);
};
$('changes-refresh').onclick = () => loadChanges();
onInspectorTab('changes', () => loadChanges());

export function resetChanges() {
  changesVersion++;
  lastData = null;
  app.selectedWorktree = null;
  $('changes-worktree-back').hidden = true;
  $('changes-count').hidden = true;
  $('changes-summary').textContent = 'Workspace diff';
  $('changes-list').replaceChildren();
}
