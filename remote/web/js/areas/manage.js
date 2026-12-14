// Chat management: rename, rewind, undo (with confirmation), cancel and compact, then archive and transcript export.
import { api } from '../core/api.js';
import { run } from './chat.js';
import { drafts } from '../core/composer.js';
import { $, el, error, guard, notice } from '../core/dom.js';
import { openSession, sessions } from './sessions.js';
import { app } from '../core/state.js';

let exportUrl = null, dialog = {};
export function showDialog(action, title, description, confirm) {
  dialog = { action, id: app.selected, tip: app.info?.tip, confirmed: false };
  $('dialog-title').textContent = title; $('dialog-description').textContent = description; $('dialog-confirm').textContent = confirm;
  $('chat-name').hidden = $('rename-label').hidden = action !== 'rename'; $('chat-name').required = action === 'rename'; $('chat-name').value = app.info?.title || '';
  $('dialog-files').hidden = true;
  $('manage-dialog').showModal(); if (action === 'rename') $('chat-name').select();
}
$('rename').onclick = () => showDialog('rename', 'Name this chat', 'Choose a name that makes this conversation easy to find.', 'Save name');
$('rewind').onclick = () => showDialog('rewind', 'Rewind the last turn?', 'The latest user turn and its replies will be archived. Its prompt returns to the composer, replacing any unsent draft in this chat. Files and commands already executed are not undone.', 'Rewind turn');
// Files are restored only where runs may write: not on a read-only host, nor
// in a chat started read-only.
const restoresFiles = () => !app.readOnlyHost && !app.info?.approval_locked;
$('undo').onclick = () => !restoresFiles()
  ? showDialog('undo', 'Undo the last turn?', `The latest user turn is archived. This ${app.readOnlyHost ? 'host' : 'chat'} is read-only, so the files it changed are not restored.`, 'Undo turn')
  : showDialog('undo', 'Undo the last turn and restore files?', 'The latest user turn is archived and the files it changed are restored from checkpoints. The host may ask you to confirm the list first.', 'Undo turn');
$('cancel-turn').onclick = () => showDialog('cancel', 'Cancel the saved turn?', 'Close this unfinished turn without replaying tools. Completed effects remain; uncertain tool execution still requires inspection on the host.', 'Cancel turn');
$('compact').onclick = () => showDialog('compact', 'Compact context?', 'Builder will summarize older context for this chat. The complete original transcript stays saved and exportable.', 'Compact');
$('dialog-cancel').onclick = () => $('manage-dialog').close();
// The host lists the files an undo would restore or delete and waits. The undo
// is sent again with `confirm: true` only when the person confirms that list.
function askToConfirmRestore(files) {
  dialog.confirmed = true;
  $('dialog-title').textContent = 'Confirm file restore';
  $('dialog-description').textContent = `Undoing this turn will restore or delete ${files.length} file(s) in the workspace:`;
  $('dialog-files').replaceChildren(...files.slice(0, 50).map(file => el('li', '', file)), ...(files.length > 50 ? [el('li', '', `…and ${files.length - 50} more`)] : []));
  $('dialog-files').hidden = false; $('dialog-confirm').textContent = 'Restore these files';
  $('chat-name').hidden = $('rename-label').hidden = true;
  $('manage-dialog').showModal();
}
async function changeChat(id, change) {
  const result = await api(`sessions/${id}`, change);
  app.states = app.states.filter(s => s.session !== id);
  if (change.action === 'rewind') {
    // An empty draft is a valid answer; only a missing one is over the limit.
    const draft = result.draft ?? null;
    if (draft) drafts.set(id, draft); else drafts.delete(id);
    if (app.selected === id) $('prompt').value = draft || '';
    if (draft === null) error('The rewound prompt exceeds the browser limit. Recover it with the host CLI.');
  }
  if (change.action === 'undo') notice(`Undid ${result.undone} turn(s); ${result.restored.length ? `restored ${result.restored.length} file(s)` : 'no files restored'}.`);
  if (result.uncertain) error(`${result.uncertain} uncertain tool execution(s) need inspection on the host before continuing.`);
  if (app.selected === id) await openSession(id);
  await sessions();
}
$('manage-form').onsubmit = async e => {
  e.preventDefault(); const { action, id, tip, confirmed } = dialog; $('manage-dialog').close();
  const extra = action === 'rename' ? { title: $('chat-name').value }
    : action === 'undo' ? { expected_tip: tip, turns: 1, restore_files: restoresFiles(), ...(confirmed ? { confirm: true } : {}) }
    : { expected_tip: tip };
  try { if (action === 'compact') { if (app.selected === id) await run({ action: 'compact' }); } else await changeChat(id, { action, ...extra }); }
  catch (failure) {
    if (failure.body?.needs_confirmation && action === 'undo') askToConfirmRestore(failure.body.files);
    else error(failure.message + ' · Refresh this chat before trying again.');
  }
};
$('archive-chat').onclick = guard(() => changeChat(app.selected, { action: 'archive', archived: !app.info.archived }));
$('export').onclick = async () => {
  const id = app.selected, title = app.info?.title || 'Builder chat', version = app.connection, include = $('archived').checked; $('export').disabled = true;
  try {
    let before = null, entries = [], bytes = 0;
    do {
      const page = await api(`sessions/${id}/messages?include_archived=${include}${before === null ? '' : '&before=' + before}`);
      entries = [...page.entries, ...entries]; bytes += JSON.stringify(page.entries).length;
      if (entries.length > 5000 || bytes > 32 * 1024 * 1024) throw new Error('Browser export limit reached (5,000 messages / 32 MiB). Use builder export on the host for the full transcript.');
      before = page.next_before;
    } while (before !== null);
    const text = JSON.stringify({ title, session: id, includes_rewound: include, entries }, null, 2);
    if (exportUrl) URL.revokeObjectURL(exportUrl);
    exportUrl = URL.createObjectURL(new Blob([text], { type: 'application/json' }));
    $('download-transcript').href = exportUrl; $('download-transcript').download = `builder-${id}.json`;
    $('export-text').value = text; $('copy-transcript').textContent = 'Copy transcript'; $('export-dialog').showModal();
  } catch (e) { if (version === app.connection) error(e.message); } finally { $('export').disabled = false; }
};
$('close-export').onclick = () => $('export-dialog').close();
$('export-dialog').onclose = () => { if (exportUrl) URL.revokeObjectURL(exportUrl); exportUrl = null; $('download-transcript').removeAttribute('href'); $('export-text').value = ''; };
$('copy-transcript').onclick = async () => { try { await navigator.clipboard.writeText($('export-text').value); $('copy-transcript').textContent = 'Copied'; } catch { $('export-text').select(); error('Clipboard unavailable. Copy the selected transcript text manually.'); } };
