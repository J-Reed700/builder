// The transcript: its messages, the history paging behind them, the scroll position, and the activity inspector that reads the tool calls in it.
import { api } from '../core/api.js';
import { controls } from '../core/composer.js';
import { $, el, error, fmtBytes, guard } from '../core/dom.js';
import { describeToolCall, toolVerb } from '../core/inspector.js';
import { prose } from '../core/markdown.js';
import { app } from '../core/state.js';

// Desktop scrolls the conversation pane; phones scroll the page itself, so keep both at the latest message.
function atEnd() {
  const pane = document.querySelector('.conversation'), page = document.scrollingElement;
  return pane.scrollHeight - pane.scrollTop - pane.clientHeight < 90 && (!page || page.scrollHeight - page.scrollTop - page.clientHeight < 90);
}
export function scrollToEnd() {
  const pane = document.querySelector('.conversation'), page = document.scrollingElement;
  pane.scrollTop = pane.scrollHeight; if (page) page.scrollTop = page.scrollHeight;
  $('jump-latest').hidden = true;
}
function updateJumpButton() { $('jump-latest').hidden = !app.items.length || atEnd(); }
function toolPill(desc) {
  const pill = el('span', 'tool-pill'); pill.append(toolVerb(desc));
  if (desc.target) pill.append(el('span', 'tool-target', desc.target));
  return pill;
}
export function renderMessages() {
  const bottom = atEnd();
  const expanded = new Set([...$('messages').querySelectorAll('details[open]')].map(node => node.dataset.key));
  const fragment = document.createDocumentFragment();
  // Collapsed sections remember their open state across polls by seq and kind.
  const fold = (seq, kind, title, text, extraClass = '') => {
    const details = el('details', extraClass ? `${kind} ${extraClass}` : kind);
    details.dataset.key = seq + ':' + kind; details.open = expanded.has(details.dataset.key);
    details.append(el('summary', '', title), el('pre', '', text)); return details;
  };
  for (const entry of app.items) {
    const m = entry.message, article = el('article', 'message ' + m.role); article.dataset.seq = String(entry.seq);
    article.append(el('div', 'message-label', (m.role === 'assistant' ? 'BUILDER' : m.role.toUpperCase()) + (entry.active ? '' : ' · REWOUND')));
    if (!entry.active) article.setAttribute('aria-disabled', 'true');
    if (m.role === 'assistant') {
      if (m.reasoning) article.append(fold(entry.seq, 'thinking', 'Thought process', m.reasoning));
      if (m.content?.trim()) article.append(prose(m.content));
      if (m.tool_calls?.length) {
        const pills = el('div', 'tool-pills');
        m.tool_calls.map(describeToolCall).forEach(d => pills.append(toolPill(d)));
        article.append(pills, fold(entry.seq, 'calls', m.tool_calls.map(c => c.function.name).join(', '), m.tool_calls.map(c => c.function.name + '\n' + c.function.arguments).join('\n\n')));
      }
    } else if (m.role === 'tool' || m.role === 'system') {
      const content = m.content || '', lineCount = content ? content.split('\n').length : 0;
      const failed = m.role === 'tool' && /^(NOT RUN:|Error:|Blocked|Failed|exit [1-9])/i.test(content.trim());
      const summary = m.role === 'system' ? 'Workspace instructions' : failed ? 'Tool blocked / error' : `Tool result · ${lineCount} ${lineCount === 1 ? 'line' : 'lines'}`;
      article.append(fold(entry.seq, 'result', summary, content, failed ? 'result-err' : ''));
    } else {
      // Pictures sent with a message show by name, size and dimensions, never as bytes;
      // one whose bytes expired shows the server's marker (the text the model was sent) instead.
      if (m.images?.length) { const list = el('ul', 'message-images'); list.append(...m.images.map((image, at) => el('li', '', entry.image_markers?.[at] ?? `${image.name} · ${fmtBytes(image.bytes)}${image.width && image.height ? ` · ${image.width}×${image.height}` : ''}`))); article.append(list); }
      article.append(el('pre', '', m.content || ''));
    }
    fragment.append(article);
  }
  $('messages').replaceChildren(fragment); $('older').hidden = app.nextBefore === null || app.viewLimited;
  controls();
  if (bottom) scrollToEnd(); else updateJumpButton();
}
export async function history(older = false) {
  if (!app.selected || app.viewLimited) return;
  const id = app.selected, version = app.epoch, archive = $('archived').checked;
  const page = await api(`sessions/${id}/messages?include_archived=${archive}${older && app.nextBefore !== null ? '&before=' + app.nextBefore : ''}`);
  if (app.selected !== id || version !== app.epoch) return;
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
$('older').onclick = guard(() => history(true));
$('archived').onchange = () => { app.epoch++; app.viewLimited = false; app.items = []; app.nextBefore = null; renderMessages(); guard(() => history())(); };
