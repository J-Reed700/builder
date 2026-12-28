// Helpers every part of the page shares: element lookup and building, the error and stacked notice bars, and plain formatters.
export const $ = id => document.getElementById(id);
export const folderLabel = folder => folder || 'workspace root';
export const fmtTokens = n => n >= 1000 ? `${(n / 1000).toFixed(1)}k` : String(n);
export const fmtBytes = n => n >= 1048576 ? `${(n / 1048576).toFixed(1)} MB` : n >= 1024 ? `${(n / 1024).toFixed(1)} KB` : `${n} B`;
export const parentOf = path => path.split('/').slice(0, -1).join('/');
export const joinPath = (dir, name) => dir ? `${dir}/${name}` : name;
export function el(tagName, className, text) {
  const node = document.createElement(tagName);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}
// The page redraws while people click. A click is lost when the button under it
// is replaced, or put back, between the press and the release; WebKit loses it
// even when only the button's text node is. So what stays on screen keeps its nodes.
export function setText(node, text) { if (node.firstChild) node.firstChild.data = text; else node.append(text); }
export function setChildren(parent, nodes) {
  if (nodes.length !== parent.childNodes.length || nodes.some((node, index) => node !== parent.childNodes[index])) parent.replaceChildren(...nodes);
}
export function tag(text, tone) {
  const node = el('span', 'tag', text);
  if (tone) node.setAttribute('data-tone', tone);
  return node;
}
export function empty(text) { return el('p', 'empty', text); }
// Run one async UI action, reporting its failure instead of leaving a rejected promise.
export const guard = work => async (...args) => { try { await work(...args); } catch (e) { error(e.message); } };
export function requestId() {
  const b = crypto.getRandomValues(new Uint8Array(16)); b[6] = (b[6] & 15) | 64; b[8] = (b[8] & 63) | 128;
  const h = [...b].map(x => x.toString(16).padStart(2, '0')).join('');
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`;
}
export function error(message) { $('error').textContent = message; $('error').hidden = false; }
$('error').onclick = () => { $('error').hidden = true; };

const toastTimers = new Map();
function removeToast(item) {
  clearTimeout(toastTimers.get(item));
  toastTimers.delete(item);
  item.remove();
  const host = $('toast');
  if (!host.childElementCount) host.hidden = true;
}
export function clearNotices() {
  for (const timer of toastTimers.values()) clearTimeout(timer);
  toastTimers.clear();
  const host = $('toast');
  host.replaceChildren();
  host.hidden = true;
}
export function notice(message) {
  const host = $('toast');
  const item = el('div', 'toast-item', message);
  item.onclick = event => { event.stopPropagation(); removeToast(item); };
  while (host.childElementCount >= 4) removeToast(host.firstElementChild);
  host.append(item);
  host.hidden = false;
  toastTimers.set(item, setTimeout(() => removeToast(item), 4000));
}
$('toast').onclick = () => clearNotices();

export const status = (id, message) => { $(id).textContent = message; $(id).hidden = false; };
export function card(title, tags, actions, text) {
  const node = el('div', 'card'), row = el('div', 'card-row'), head = el('div', 'card-title');
  head.append(el('strong', '', title), ...tags);
  const buttons = el('div', 'card-actions'); buttons.append(...actions); row.append(head, buttons); node.append(row);
  if (text) node.append(el('p', '', text));
  return node;
}
export function button(label, onclick, extra = '') { const b = el('button', extra, label); b.type = 'button'; b.onclick = onclick; return b; }

const copyTimers = new WeakMap();
export async function copyText(text, trigger, fallback, onFailure) {
  try {
    await navigator.clipboard.writeText(text);
    const original = trigger.dataset.copyLabel || trigger.textContent;
    trigger.dataset.copyLabel = original;
    trigger.textContent = 'Copied';
    clearTimeout(copyTimers.get(trigger));
    copyTimers.set(trigger, setTimeout(() => { trigger.textContent = original; }, 1500));
  } catch { onFailure?.(); error(fallback); }
}
