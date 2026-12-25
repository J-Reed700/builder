// The folder chooser for new chats, and the workspace files attached to the next message.
import { api } from '../core/api.js';
import { controls } from '../core/composer.js';
import { $, el, error, fmtBytes, folderLabel, joinPath, parentOf, tag } from '../core/dom.js';
import { app, workspaceQuery } from '../core/state.js';

let browsePath = '', browseVersion = 0, fileVersion = 0;
export async function browse(path) {
  const version = ++browseVersion;
  // Until the listing arrives, the button would still pick the folder before it.
  $('folder-use').disabled = true;
  try {
    const listing = await api('folders?path=' + encodeURIComponent(path));
    if (version !== browseVersion) return;
    browsePath = listing.path; $('folder-path').textContent = folderLabel(listing.path); $('folder-up').disabled = listing.parent === null;
    $('folder-up').onclick = () => browse(listing.parent ?? '');
    const buttons = listing.folders.map(name => { const button = el('button', '', name + '/'); button.type = 'button'; button.onclick = () => browse(joinPath(listing.path, name)); return button; });
    if (!listing.folders.length) buttons.push(el('p', '', 'No subfolders here.'));
    if (listing.limited) buttons.push(el('p', '', 'Only the first 500 folders are shown.'));
    $('folder-list').replaceChildren(...buttons);
    if (!$('folder-dialog').open) $('folder-dialog').showModal();
  } catch (e) { if (version !== browseVersion) return; error(e.message); if (!$('folder-dialog').open) app.newFolder = ''; }
  $('folder-use').disabled = false;
}
$('folder').onclick = () => browse(app.newFolder);
$('folder-cancel').onclick = () => { browseVersion++; $('folder-dialog').close(); };
$('folder-dialog').oncancel = () => { browseVersion++; };
$('folder-use').onclick = () => { app.newFolder = browsePath; $('folder-dialog').close(); controls(); $('prompt').focus(); };
export function renderAttachments() {
  $('attachments').hidden = !app.attachments.length;
  $('attachments').replaceChildren(...app.attachments.map(path => {
    const chip = el('span', 'chip'), remove = el('button', 'quiet', '✕'); remove.type = 'button'; remove.setAttribute('aria-label', `Remove ${path}`);
    remove.onclick = () => { app.attachments = app.attachments.filter(p => p !== path); renderAttachments(); };
    chip.append(el('span', '', path), remove); return chip;
  }));
}
async function browseFiles(path) {
  const version = ++fileVersion, query = workspaceQuery();
  try {
    const listing = await api(`files?path=${encodeURIComponent(path)}${query ? '&' + query : ''}`);
    if (version !== fileVersion) return;
    $('file-path').textContent = folderLabel(listing.path);
    $('file-up').disabled = !listing.path; $('file-up').onclick = () => browseFiles(parentOf(listing.path));
    const rows = listing.entries.map(entry => {
      const full = joinPath(listing.path, entry.name), button = el('button'); button.type = 'button';
      if (entry.kind === 'dir') { button.textContent = entry.name + '/'; button.onclick = () => browseFiles(full); return button; }
      const attached = app.attachments.includes(full);
      button.setAttribute('aria-pressed', String(attached));
      button.append(el('span', '', entry.name), tag(attached ? 'Attached' : entry.size == null ? 'Attach' : fmtBytes(entry.size), attached ? 'accent' : ''));
      button.onclick = () => { app.attachments = attached ? app.attachments.filter(p => p !== full) : [...app.attachments, full]; renderAttachments(); browseFiles(listing.path); };
      return button;
    });
    if (listing.truncated) rows.push(el('p', '', 'This list was cut short; not every entry is shown.'));
    $('file-list').replaceChildren(...(rows.length ? rows : [el('p', '', 'No files or subfolders here.')]));
    if (!$('file-dialog').open) $('file-dialog').showModal();
  } catch (e) { if (version === fileVersion) error(e.message); }
}
$('attach-open').onclick = () => browseFiles('');
$('file-close').onclick = () => { fileVersion++; $('file-dialog').close(); };
$('file-dialog').oncancel = () => { fileVersion++; };

export function resetFiles() { browseVersion++; fileVersion++; }
