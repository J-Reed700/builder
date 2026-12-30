// What only the desktop app has: a live preview of the user's own app beside the chat, commands from the menu bar, and notices on the app's icon. In a browser this module does nothing.
import { attachedComments, setDiffComments } from '../core/composer.js';
import { desktop } from '../core/desktop.js';
import { $, error, guard, notice, requestId } from '../core/dom.js';
import { active, app } from '../core/state.js';
import { setSidebarCollapsed } from './shell.js';

const bar = $('app-preview'), address = $('app-preview-address'), pickButton = $('app-preview-pick');
let open = false, picking = false, ready = false, hidSidebar = false;

/** An address as people type it: `localhost:3000`. */
const short = url => url.replace(/^http:\/\//, '').replace(/^([^/]+)\/$/, '$1');
function setOpen(url) {
  // The chat list makes room for the preview, and comes back after it.
  if (url && !open && !app.sidebarCollapsed) { hidSidebar = true; setSidebarCollapsed(true); }
  if (!url && hidSidebar) { hidSidebar = false; setSidebarCollapsed(false); }
  open = !!url;
  if (url) address.value = short(url);
  bar.hidden = !open && bar.hidden;
  for (const id of ['app-preview-pick', 'app-preview-reload', 'app-preview-divider']) $(id).hidden = !open;
  $('app-preview-open').hidden = open;
}
function setPicking(on) {
  picking = on;
  pickButton.setAttribute('aria-pressed', String(on));
  pickButton.textContent = on ? 'Click an element…' : 'Pick element';
}
function setBar(shown) {
  bar.hidden = !shown;
  $('app-preview-toggle').setAttribute('aria-pressed', String(shown));
}

// A command's refusal is a sentence for the user, not an `Error`.
const ask = async (command, args) => { try { return await desktop.invoke(command, args); } catch (reason) { throw new Error(String(reason)); } };
const pick = async on => { await ask('preview_pick', { on }); setPicking(on); };
const openPreview = async () => {
  $('error').hidden = true;
  setOpen(await ask('preview_open', { address: address.value }));
};
const closePreview = async () => { await ask('preview_close'); setPicking(false); setOpen(null); setBar(false); $('prompt').focus(); };
const togglePreview = async () => {
  if (!bar.hidden) return closePreview();
  setBar(true);
  address.focus(); address.select();
  if (address.value) await openPreview();
};

function addElement({ element, url }) {
  setPicking(false);
  const items = attachedComments();
  if (!items.some(item => item.url === url && item.element.selector === element.selector)) setDiffComments([...items, { id: requestId(), element, url }]);
  $('prompt').focus();
}

function showUpdate(version) {
  $('app-update').hidden = !version;
  $('app-update').title = `Builder ${version} is ready`;
}

// What the app tells the page, by type: the menu's commands and the preview's news.
const MESSAGES = {
  'new-chat': () => $('new').click(),
  'preview-toggle': () => togglePreview(),
  'preview-reload': () => (open ? ask('preview_reload') : undefined),
  preview: ({ url }) => { setPicking(false); setOpen(url); },
  picked: addElement,
  'pick-ended': () => { setPicking(false); $('prompt').focus(); },
  notice: ({ text }) => notice(text),
  update: ({ version }) => showUpdate(version),
};

// The app moves the divider, which resizes this page, so only the latest position is sent, one at a time.
let wantedX = null, moving = false;
async function moveDivider() {
  if (moving) return;
  moving = true;
  try {
    while (wantedX !== null) { const x = wantedX; wantedX = null; await ask('preview_split', { x }); }
  } catch (e) { error(e.message); } finally { moving = false; }
}

// Which runs were working when the app was last told, to notice the ones that ended.
let told = '', working = new Set();
/** Tell the app how many requests wait for an answer and whether a run ended. */
export const followRuns = guard(async () => {
  if (!desktop) return;
  if (!ready) {
    ready = true;
    const before = await ask('page_ready');
    address.value = short(before.last_preview || '');
    showUpdate(before.update);
    if (before.preview) { setBar(true); setOpen(before.preview); }
  }
  const now = new Set(app.states.filter(active).map(s => s.run_id));
  const finished = [...working].some(id => !now.has(id));
  const waiting = app.states.filter(s => s.approval).length + app.subagentApprovals.length + app.mcpAppApprovals.length;
  working = now;
  if (!finished && told === String(waiting)) return;
  told = String(waiting);
  await ask('page_activity', { waiting, finished });
});

function start() {
  const root = document.documentElement;
  root.dataset.desktop = '';
  $('approval-title').textContent = 'Allow this action?';
  $('empty-hint').textContent = 'Describe what you’d like to do.';
  $('app-preview-toggle').hidden = false;
  const tellTheme = chosen => guard(ask)('page_theme', { light: root.dataset.theme === 'light', chosen });
  tellTheme(false);
  new MutationObserver(() => tellTheme(true)).observe(root, { attributes: true, attributeFilter: ['data-theme'] });
  window.addEventListener('desktop', event => guard(async () => MESSAGES[event.detail.type]?.(event.detail))());
  // Before the page's own Escape, which would pause the run.
  document.addEventListener('keydown', event => {
    if (!picking || event.key !== 'Escape') return;
    event.preventDefault();
    guard(pick)(false);
  }, true);

  $('app-update').onclick = guard(() => ask('update_install'));
  $('app-preview-toggle').onclick = guard(togglePreview);
  bar.onsubmit = event => { event.preventDefault(); guard(openPreview)(); };
  pickButton.onclick = guard(() => pick(!picking));
  $('app-preview-reload').onclick = guard(() => ask('preview_reload'));
  $('app-preview-close').onclick = guard(closePreview);
  const divider = $('app-preview-divider');
  divider.onpointerdown = event => { event.preventDefault(); divider.setPointerCapture(event.pointerId); };
  divider.onpointermove = event => {
    if (!divider.hasPointerCapture(event.pointerId)) return;
    wantedX = event.clientX;
    moveDivider();
  };
}
if (desktop) start();
