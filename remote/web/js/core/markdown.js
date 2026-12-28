// Markdown, built from text nodes and pure DOM elements only (zero innerHTML).
import { renderDiff } from './diff.js';
import { copyText, el } from './dom.js';
import { highlightCode } from './highlight.js';

// A link whose text names one host while pointing at another is the classic
// disguise. Such a link, one with credentials in it, and one that is not
// http(s) are shown as plain text with the real target spelled out. Any other
// link shows its host beside it unless its own text already is the address.
function appendLink(parent, text, href) {
  let url = null;
  try { url = new URL(href); } catch { /* Not a URL: shown as text below. */ }
  const named = text.trim().match(/^(?:https?:\/\/)?([^\s/:?#]+\.[^\s/:?#]+)/i);
  const unsafe = !url || !/^https?:$/.test(url.protocol) || url.username || url.password;
  if (unsafe || (named && named[1].toLowerCase() !== url.hostname)) {
    parent.append(document.createTextNode(`${text} (${unsafe ? 'link removed: ' : 'not linked, it points to '}${href})`));
    return;
  }
  const a = el('a', '', text);
  a.href = url.href; a.target = '_blank'; a.rel = 'noopener noreferrer';
  parent.append(a);
  if (!named) parent.append(el('span', 'link-host', ` (${url.host})`));
}
function appendInline(parent, text) {
  const pattern = /(`[^`\n]+`|\*\*[^*\n]+\*\*|~~[^~\n]+~~|\*[^*\n]+\*|\[[^\]\n]+\]\((https?:\/\/[^\s)]+)\))/g;
  const wrap = (name, inner) => { const node = document.createElement(name); appendInline(node, inner); parent.append(node); };
  let last = 0, match;
  while ((match = pattern.exec(text)) !== null) {
    if (match.index > last) parent.append(document.createTextNode(text.slice(last, match.index)));
    const piece = match[0];
    if (piece.startsWith('`')) parent.append(el('code', '', piece.slice(1, -1)));
    else if (piece.startsWith('**')) wrap('strong', piece.slice(2, -2));
    else if (piece.startsWith('~~')) wrap('del', piece.slice(2, -2));
    else if (piece.startsWith('*')) wrap('em', piece.slice(1, -1));
    else appendLink(parent, piece.slice(1, piece.indexOf('](')), match[2]);
    last = pattern.lastIndex;
  }
  if (last < text.length) parent.append(document.createTextNode(text.slice(last)));
}
function renderCodeBlock(lang, code) {
  const block = el('div', 'code-block'), heading = el('div', 'code-heading');
  const copy = el('button', 'quiet', 'Copy'); copy.type = 'button';
  copy.onclick = () => copyText(code, copy, 'Clipboard unavailable. Select the code and copy it manually.');
  heading.append(el('span', 'code-lang', lang || 'code'), copy);
  if (/^(diff|patch)$/i.test(lang)) {
    block.append(heading, renderDiff(code, { header: false }));
  } else {
    const pre = document.createElement('pre');
    pre.append(highlightCode(code, lang));
    block.append(heading, pre);
  }
  return block;
}
function renderMarkdownBlocks(div, text) {
  const lines = text.replace(/\r\n/g, '\n').split('\n');
  let i = 0, para = [];
  const block = (name, content) => { const node = document.createElement(name); appendInline(node, content); div.append(node); return node; };
  const flush = () => { const joined = para.join('\n').trim(); para = []; if (joined) block('p', joined); };
  while (i < lines.length) {
    const line = lines[i];
    const heading = line.match(/^(#{1,4})\s+(.+)$/);
    if (heading) { flush(); block('h' + heading[1].length, heading[2].trim()); i++; continue; }
    if (/^\s*(?:---|\*\*\*|___)\s*$/.test(line)) { flush(); div.append(document.createElement('hr')); i++; continue; }
    if (/^\s*>\s?/.test(line)) {
      flush();
      const quoted = [];
      while (i < lines.length && /^\s*>\s?/.test(lines[i])) { quoted.push(lines[i].replace(/^\s*>\s?/, '')); i++; }
      const quote = document.createElement('blockquote'); appendInline(quote, quoted.join('\n')); div.append(quote); continue;
    }
    const ordered = /^\s*\d+\.\s+/.test(line);
    if (ordered || /^\s*[-*]\s+/.test(line)) {
      flush();
      const list = document.createElement(ordered ? 'ol' : 'ul'), itemPattern = ordered ? /^\s*\d+\.\s+(.+)$/ : /^\s*[-*]\s+(.+)$/;
      while (i < lines.length && itemPattern.test(lines[i])) { const li = document.createElement('li'); appendInline(li, lines[i].match(itemPattern)[1]); list.append(li); i++; }
      div.append(list); continue;
    }
    if (line.includes('|') && i + 1 < lines.length && /^\s*\|?[\s:-]+\|[\s|:-]*$/.test(lines[i + 1])) {
      flush();
      const cells = row => row.trim().replace(/^\|/, '').replace(/\|$/, '').split('|').map(c => c.trim());
      const table = document.createElement('table'), head = document.createElement('tr'), body = document.createElement('tbody');
      for (const cell of cells(line)) { const th = document.createElement('th'); appendInline(th, cell); head.append(th); }
      const thead = document.createElement('thead'); thead.append(head); table.append(thead); i += 2;
      while (i < lines.length && lines[i].includes('|') && lines[i].trim()) {
        const row = document.createElement('tr');
        for (const cell of cells(lines[i])) { const td = document.createElement('td'); appendInline(td, cell); row.append(td); }
        body.append(row); i++;
      }
      table.append(body); div.append(table); continue;
    }
    if (!line.trim()) flush(); else para.push(line);
    i++;
  }
  flush();
}
// Auto-close an unclosed triple-backtick fence (common while streaming live output)
// so code inside it never spills out as broken headings or lists.
function closeOpenFence(content) {
  const normalized = content.replace(/\r\n/g, '\n');
  const fences = normalized.match(/^```/gm);
  return fences && fences.length % 2 === 1 ? normalized + '\n```' : normalized;
}
export function prose(content) {
  const div = el('div', 'prose');
  for (const part of closeOpenFence(content).split(/(^```[^\n]*\n[\s\S]*?^```\s*$)/gm)) {
    if (!part) continue;
    if (part.startsWith('```')) {
      const first = part.indexOf('\n');
      div.append(renderCodeBlock(part.slice(3, first).trim(), part.slice(first + 1).replace(/\n```\s*$/, '')));
    } else renderMarkdownBlocks(div, part);
  }
  return div;
}
