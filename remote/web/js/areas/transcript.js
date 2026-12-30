// The transcript: incremental seq-based DOM patching, history paging, scroll tracking, and turn rewind hook.
import { api } from '../core/api.js';
import { controls } from '../core/composer.js';
import { $, error, guard } from '../core/dom.js';
import { patchMessages } from '../core/messages.js';
import { app } from '../core/state.js';

let rewindHandler = null;
export function onRewindTurn(handler) { rewindHandler = handler; }

// Desktop scrolls the conversation pane; phones scroll the page itself, so keep both at the latest message.
function atEnd() {
  const pane = document.querySelector('.conversation'), page = document.scrollingElement;
  return pane.scrollHeight - pane.scrollTop - pane.clientHeight < 90 && (!page || page.scrollHeight - page.scrollTop - page.clientHeight < 90);
}
export function scrollToEnd() {
  const pane = document.querySelector('.conversation'), page = document.scrollingElement;
  pane.scrollTop = pane.scrollHeight; if (page) page.scrollTop = page.scrollHeight;
  $('jump-latest').hidden = true; following = true;
}
// Whether the latest message was in view when the reader last scrolled.
let following = true;
function updateJumpButton() { following = atEnd(); $('jump-latest').hidden = !app.items.length || following; }

export function renderMessages() {
  const bottom = following || atEnd();
  patchMessages($('messages'), app.items, { onRewind: rewindHandler });
  $('older').hidden = app.nextBefore === null || app.viewLimited;
  controls();
  if (bottom) scrollToEnd(); else updateJumpButton();
}

// Loads of the latest page can overlap; one that was overtaken is not shown.
let loads = 0, shownLoad = 0;
export async function history(older = false) {
  if (!app.selected || app.viewLimited) return;
  const id = app.selected, version = app.epoch, archive = $('archived').checked, load = older ? 0 : ++loads;
  const page = await api(`sessions/${id}/messages?include_archived=${archive}${older && app.nextBefore !== null ? '&before=' + app.nextBefore : ''}`);
  if (app.selected !== id || version !== app.epoch) return;
  if (!older) { if (load < shownLoad) return; shownLoad = load; }
  const merged = new Map((older ? app.items : app.items.filter(e => e.seq < (page.entries[0]?.seq ?? -Infinity))).map(e => [e.seq, e]));
  page.entries.forEach(e => merged.set(e.seq, e));
  const candidate = [...merged.values()].sort((a, b) => a.seq - b.seq);
  if (candidate.length > 500 || JSON.stringify(candidate).length > 8 * 1024 * 1024) { app.viewLimited = true; $('older').hidden = true; error('Transcript display limit reached. Reopen this chat for the latest page, or export it. All original messages remain saved.'); return; }
  const changed = candidate.length !== app.items.length || candidate.some((entry, i) => entry.seq !== app.items[i]?.seq || entry.active !== app.items[i]?.active);
  app.items = candidate;
  if (older || app.items.length === page.entries.length) app.nextBefore = page.next_before;
  if (changed) renderMessages(); else controls();
}

$('jump-latest').onclick = () => scrollToEnd();
document.querySelector('.conversation').addEventListener('scroll', updateJumpButton);
document.addEventListener('scroll', updateJumpButton);
// Whatever appears beside the chat, such as an approval or a longer message, takes its room from it.
const room = new ResizeObserver(() => { if (following) scrollToEnd(); });
for (const part of ['.conversation', 'footer']) room.observe(document.querySelector(part));
$('older').onclick = guard(() => history(true));
$('archived').onchange = () => { app.epoch++; app.viewLimited = false; app.items = []; app.nextBefore = null; renderMessages(); guard(() => history())(); };
