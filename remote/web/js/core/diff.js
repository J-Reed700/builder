// Unified diff parser, line-diff synthesizer for edit/write tools, and pure-DOM renderer.
import { el } from './dom.js';

const HUNK = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/;

// What each line of a unified diff is: 'meta', 'hunk', 'add', 'del' or 'ctx'.
// Inside a hunk a line starting with '--- ' or '+++ ' is a change to a line
// that itself starts with dashes or pluses, so it must never pass for a header.
function classifyLines(lines) {
  let inHunk = false, oldLeft = 0, newLeft = 0;
  return lines.map((line, i) => {
    if (line.startsWith('@@')) {
      const m = line.match(HUNK);
      inHunk = true;
      oldLeft = m ? Number(m[2] ?? 1) : 0;
      newLeft = m ? Number(m[4] ?? 1) : 0;
      return 'hunk';
    }
    const filled = oldLeft <= 0 && newLeft <= 0;
    const nextFile = line.startsWith('diff --git ')
      || (line.startsWith('--- ') && lines[i + 1]?.startsWith('+++ ') && lines[i + 2]?.startsWith('@@'));
    if (inHunk && filled && nextFile) inHunk = false;
    if (!inHunk) return /^(?:diff --git|index |new file|deleted file|old mode|new mode|similarity |rename |copy |--- |\+\+\+ )/.test(line) ? 'meta' : line.startsWith('+') ? 'add' : line.startsWith('-') ? 'del' : 'ctx';
    if (line.startsWith('+')) { newLeft--; return 'add'; }
    if (line.startsWith('-')) { oldLeft--; return 'del'; }
    if (!line.startsWith('\\')) { oldLeft--; newLeft--; }
    return 'ctx';
  });
}

export function countDiffStats(diffText) {
  const kinds = classifyLines(String(diffText || '').split('\n'));
  return { added: kinds.filter(k => k === 'add').length, removed: kinds.filter(k => k === 'del').length };
}

// Compute a concise unified diff between two text snippets (bounded to stay fast in browser).
export function buildLineDiff(path, oldText, newText) {
  const a = String(oldText ?? '').replace(/\r\n/g, '\n').split('\n');
  const b = String(newText ?? '').replace(/\r\n/g, '\n').split('\n');
  const ops = [];
  if (a.length * b.length <= 40000) {
    const m = a.length, n = b.length;
    const dp = Array.from({ length: m + 1 }, () => new Uint16Array(n + 1));
    for (let i = m - 1; i >= 0; i--) {
      for (let j = n - 1; j >= 0; j--) {
        dp[i][j] = a[i] === b[j] ? dp[i + 1][j + 1] + 1 : Math.max(dp[i + 1][j], dp[i][j + 1]);
      }
    }
    let i = 0, j = 0;
    while (i < m && j < n) {
      if (a[i] === b[j]) { ops.push([' ', a[i]]); i++; j++; }
      else if (dp[i + 1][j] >= dp[i][j + 1]) { ops.push(['-', a[i]]); i++; }
      else { ops.push(['+', b[j]]); j++; }
    }
    while (i < m) { ops.push(['-', a[i]]); i++; }
    while (j < n) { ops.push(['+', b[j]]); j++; }
  } else {
    for (const line of a) ops.push(['-', line]);
    for (const line of b) ops.push(['+', line]);
  }
  const head = [`--- a/${path}`, `+++ b/${path}`, `@@ -1,${a.length} +1,${b.length} @@`];
  return [...head, ...ops.map(([sig, text]) => sig + text)].join('\n');
}

function diffEdits(defaultPath, edits) {
  const chunks = edits
    .map(e => {
      const oldText = e.old ?? e.old_text ?? e.old_string;
      const newText = e.new ?? e.new_text ?? e.new_string;
      return typeof oldText === 'string' && typeof newText === 'string'
        ? buildLineDiff(e.path || defaultPath || 'file', oldText, newText)
        : null;
    })
    .filter(Boolean);
  if (!chunks.length) return null;
  const diff = chunks.join('\n');
  return { path: defaultPath || 'file', diff, ...countDiffStats(diff) };
}

export function diffFromToolCall(name, args) {
  const path = args.path || args.file_path || '';
  if (name === 'apply_patch') {
    if (Array.isArray(args.edits) && args.edits.length) return diffEdits(path || 'patch', args.edits);
    const patch = String(args.patch || args.diff || '');
    return patch ? { path: path || 'patch', diff: patch, ...countDiffStats(patch) } : null;
  }
  if (name === 'write_file' && typeof args.content === 'string') {
    const lines = args.content.replace(/\r\n/g, '\n').replace(/\n$/, '').split('\n');
    const diff = [`--- /dev/null`, `+++ b/${path || 'file'}`, `@@ -0,0 +1,${lines.length} @@`, ...lines.map(l => '+' + l)].join('\n');
    return { path: path || 'file', diff, added: lines.length, removed: 0 };
  }
  if (name === 'edit_file') {
    const oldText = args.old ?? args.old_text ?? args.old_string ?? args.search;
    const newText = args.new ?? args.new_text ?? args.new_string ?? args.replace;
    if (typeof oldText === 'string' && typeof newText === 'string') {
      const diff = buildLineDiff(path || 'file', oldText, newText);
      return { path: path || 'file', diff, ...countDiffStats(diff) };
    }
  }
  if (name === 'multi_edit' && Array.isArray(args.edits) && args.edits.length) {
    return diffEdits(path, args.edits);
  }
  return null;
}

export function renderDiff(diffText, options = {}) {
  const wrap = el('div', 'diff-view');
  const rawLines = String(diffText || '').replace(/\r\n/g, '\n').split('\n');
  if (rawLines.length > 1 && rawLines.at(-1) === '') rawLines.pop();
  if (options.header !== false) {
    const stats = countDiffStats(diffText);
    const fileMatch = rawLines.find(l => l.startsWith('+++ b/'))?.slice(6) || options.path || '';
    if (fileMatch || stats.added || stats.removed) {
      const head = el('div', 'diff-file-head');
      head.append(el('span', 'diff-file-path', fileMatch || 'diff'));
      const statBox = el('span', 'diff-stats');
      if (stats.added) statBox.append(el('span', 'diff-stat-add', `+${stats.added}`));
      if (stats.removed) statBox.append(el('span', 'diff-stat-del', `-${stats.removed}`));
      head.append(statBox);
      wrap.append(head);
    }
  }
  const body = el('div', 'diff-lines');
  let oldNum = 1, newNum = 1;
  const kinds = classifyLines(rawLines);
  for (const [i, line] of rawLines.entries()) {
    if (kinds[i] === 'meta') {
      if (line.startsWith('diff --git ')) {
        const row = el('div', 'diff-line diff-meta');
        row.append(el('span', 'diff-gutter'), el('span', 'diff-gutter'), el('span', 'diff-sign'), el('span', 'diff-code', line));
        body.append(row);
      }
      continue;
    }
    if (kinds[i] === 'hunk') {
      const hunk = line.match(HUNK);
      if (hunk) { oldNum = Number(hunk[1]); newNum = Number(hunk[3]); }
      const row = el('div', 'diff-line diff-hunk');
      row.append(el('span', 'diff-gutter', '···'), el('span', 'diff-gutter', '···'), el('span', 'diff-sign', '@'), el('span', 'diff-code', line));
      body.append(row);
      continue;
    }
    const isAdd = kinds[i] === 'add', isDel = kinds[i] === 'del';
    const kind = isAdd ? 'diff-add' : isDel ? 'diff-del' : 'diff-ctx';
    const row = el('div', `diff-line ${kind}`);
    row.append(
      el('span', 'diff-gutter', isAdd ? '' : String(oldNum++)),
      el('span', 'diff-gutter', isDel ? '' : String(newNum++)),
      el('span', 'diff-sign', isAdd ? '+' : isDel ? '-' : ' '),
      el('span', 'diff-code', isAdd || isDel || line.startsWith(' ') ? line.slice(1) : line),
    );
    body.append(row);
  }
  wrap.append(body);
  return wrap;
}

function splitCell(cell, path, onLineClick) {
  if (!cell) {
    const empty = el('div', 'diff-split-cell diff-empty');
    empty.append(el('span', 'diff-split-num', ''), el('span', 'diff-split-sign', ''), el('span', 'diff-split-code', ''));
    return empty;
  }
  const kindClass = cell.kind === 'add' ? 'diff-add' : cell.kind === 'del' ? 'diff-del' : 'diff-ctx';
  const clickable = typeof onLineClick === 'function';
  const node = el('button', `diff-split-cell ${kindClass}${clickable ? ' clickable' : ''}`);
  node.type = 'button';
  // An unchanged line is named by its place in the file as it is now.
  const line = cell.newNum ?? cell.num;
  node.dataset.line = `L${line}`;
  node.dataset.side = cell.kind === 'del' ? 'old' : 'new';
  node.append(
    el('span', 'diff-split-num', String(cell.num)),
    el('span', 'diff-split-sign', cell.sign),
    el('span', 'diff-split-code', cell.text),
  );
  if (clickable) {
    node.onclick = () => onLineClick({ path, line, side: node.dataset.side, text: cell.text });
  }
  return node;
}

export function renderSplitDiff(diffText, options = {}) {
  const wrap = el('div', 'diff-view');
  const rawLines = String(diffText || '').replace(/\r\n/g, '\n').split('\n');
  if (rawLines.length > 1 && rawLines.at(-1) === '') rawLines.pop();
  const filePath = rawLines.find(l => l.startsWith('+++ b/'))?.slice(6) || options.path || 'diff';
  if (options.header !== false) {
    const stats = countDiffStats(diffText);
    const head = el('div', 'diff-file-head');
    head.append(el('span', 'diff-file-path', filePath));
    const statBox = el('span', 'diff-stats');
    if (stats.added) statBox.append(el('span', 'diff-stat-add', `+${stats.added}`));
    if (stats.removed) statBox.append(el('span', 'diff-stat-del', `-${stats.removed}`));
    head.append(statBox);
    wrap.append(head);
  }
  const body = el('div', 'diff-split');
  let oldNum = 1, newNum = 1, dels = [], adds = [];
  const flushPairs = () => {
    const count = Math.max(dels.length, adds.length);
    for (let k = 0; k < count; k++) {
      const row = el('div', 'diff-split-row');
      row.append(
        splitCell(dels[k] || null, filePath, options.onLineClick),
        splitCell(adds[k] || null, filePath, options.onLineClick),
      );
      body.append(row);
    }
    dels = [];
    adds = [];
  };
  const kinds = classifyLines(rawLines);
  for (const [i, line] of rawLines.entries()) {
    if (kinds[i] === 'meta') continue;
    if (kinds[i] === 'hunk') {
      flushPairs();
      const hunk = line.match(HUNK);
      if (hunk) { oldNum = Number(hunk[1]); newNum = Number(hunk[3]); }
      body.append(el('div', 'diff-split-hunk', line));
      continue;
    }
    if (kinds[i] === 'del') {
      dels.push({ kind: 'del', num: oldNum++, sign: '-', text: line.slice(1) });
      continue;
    }
    if (kinds[i] === 'add') {
      adds.push({ kind: 'add', num: newNum++, sign: '+', text: line.slice(1) });
      continue;
    }
    flushPairs();
    const text = line.startsWith(' ') ? line.slice(1) : line;
    const row = el('div', 'diff-split-row');
    row.append(
      splitCell({ kind: 'ctx', num: oldNum++, newNum, sign: ' ', text }, filePath, options.onLineClick),
      splitCell({ kind: 'ctx', num: newNum++, sign: ' ', text }, filePath, options.onLineClick),
    );
    body.append(row);
  }
  flushPairs();
  wrap.append(body);
  return wrap;
}
