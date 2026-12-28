// The folder chooser for new chats, workspace file attachments, and the Inspector's Files tab viewer.
import { api } from '../core/api.js';
import { controls } from '../core/composer.js';
import { $, copyText, el, error, fmtBytes, folderLabel, joinPath, notice, parentOf, tag } from '../core/dom.js';
import { highlightCode, langFromPath } from '../core/highlight.js';
import { icon } from '../core/icons.js';
import { onInspectorTab } from '../core/inspector.js';
import { app, workspaceQuery } from '../core/state.js';

let browsePath = '', browseVersion = 0, fileVersion = 0, drawerDir = '', drawerVersion = 0, viewedFile = null;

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
    const chip = el('span', 'chip'), remove = el('button', 'quiet');
    remove.type = 'button'; remove.setAttribute('aria-label', `Remove ${path}`);
    remove.append(icon('close'));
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

// Inspector Files tab: browse workspace directories and open syntax-highlighted files via GET /api/file.
export async function loadDrawerFiles(path = drawerDir) {
  const version = ++drawerVersion, query = workspaceQuery();
  $('drawer-file-viewer').hidden = true;
  $('drawer-file-list').hidden = false;
  try {
    const listing = await api(`files?path=${encodeURIComponent(path)}${query ? '&' + query : ''}`);
    if (version !== drawerVersion) return;
    drawerDir = listing.path;
    $('drawer-file-path').textContent = folderLabel(listing.path);
    $('drawer-file-up').disabled = !listing.path;
    $('drawer-file-up').onclick = () => loadDrawerFiles(parentOf(listing.path));
    const rows = listing.entries.map(entry => {
      const full = joinPath(listing.path, entry.name), btn = el('button'); btn.type = 'button';
      if (entry.kind === 'dir') {
        btn.append(el('span', '', entry.name + '/'));
        btn.onclick = () => loadDrawerFiles(full);
      } else {
        btn.append(el('span', '', entry.name), el('small', 'muted', entry.size == null ? '' : fmtBytes(entry.size)));
        btn.onclick = () => openDrawerFile(full);
      }
      return btn;
    });
    $('drawer-file-list').replaceChildren(...(rows.length ? rows : [el('p', '', 'No files or subfolders here.')]));
  } catch (e) { if (version === drawerVersion) error(e.message); }
}

async function openDrawerFile(path) {
  const version = ++drawerVersion, query = workspaceQuery();
  try {
    const file = await api(`file?path=${encodeURIComponent(path)}${query ? '&' + query : ''}`);
    if (version !== drawerVersion) return;
    viewedFile = file;
    $('drawer-file-name').textContent = file.path;
    $('drawer-file-truncated').hidden = !file.truncated;
    const code = $('drawer-file-code');
    code.replaceChildren(highlightCode(file.content, langFromPath(file.path)));
    $('drawer-file-list').hidden = true;
    $('drawer-file-viewer').hidden = false;
  } catch (e) { if (version === drawerVersion) error(e.message); }
}

$('attach-open').onclick = () => browseFiles('');
$('file-close').onclick = () => { fileVersion++; $('file-dialog').close(); };
$('file-dialog').oncancel = () => { fileVersion++; };
$('drawer-file-refresh').onclick = () => loadDrawerFiles(drawerDir);
$('drawer-file-back').onclick = () => { viewedFile = null; $('drawer-file-viewer').hidden = true; $('drawer-file-list').hidden = false; };
$('drawer-file-copy').onclick = () => { if (viewedFile) copyText(viewedFile.content, $('drawer-file-copy'), 'Clipboard unavailable. Select the file text and copy it manually.'); };
$('drawer-file-attach').onclick = () => {
  if (!viewedFile) return;
  if (!app.attachments.includes(viewedFile.path)) { app.attachments = [...app.attachments, viewedFile.path]; renderAttachments(); }
  notice(`Attached ${viewedFile.path}.`);
};
onInspectorTab('files', () => loadDrawerFiles(drawerDir));

export function resetDrawerFiles() {
  drawerVersion++; drawerDir = ''; viewedFile = null;
  $('drawer-file-path').textContent = 'workspace root';
  $('drawer-file-up').disabled = true;
  $('drawer-file-list').replaceChildren();
  $('drawer-file-viewer').hidden = true;
  $('drawer-file-list').hidden = false;
}

export function resetFiles() {
  browseVersion++; fileVersion++;
  resetDrawerFiles();
}
