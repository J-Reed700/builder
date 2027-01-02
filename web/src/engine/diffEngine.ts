// ============================================================================
// Buildog Studio — Linear-Space Patience/Myers Diff, Intra-Line Word Diff & Consensus Heatmap
// ============================================================================

import type { ConsensusFinding, TranscriptEntry } from '../lib/types';

export type DiffOp = [' ' | '-' | '+', string];

/**
 * Myers O(ND) shortest edit script for lines — fast up to thousands of lines
 * without any quadratic 36k-cell memory cliff.
 */
export function myersLineDiff(a: string[], b: string[]): DiffOp[] {
  let start = 0;
  let aEnd = a.length;
  let bEnd = b.length;
  while (start < aEnd && start < bEnd && a[start] === b[start]) {
    start += 1;
  }
  while (aEnd > start && bEnd > start && a[aEnd - 1] === b[bEnd - 1]) {
    aEnd -= 1;
    bEnd -= 1;
  }

  const prefix: DiffOp[] = [];
  for (let i = 0; i < start; i += 1) prefix.push([' ', a[i]]);

  const midA = a.slice(start, aEnd);
  const midB = b.slice(start, bEnd);
  const suffix: DiffOp[] = [];
  for (let i = aEnd; i < a.length; i += 1) suffix.push([' ', a[i]]);

  const n = midA.length;
  const m = midB.length;
  if (n === 0 && m === 0) return [...prefix, ...suffix];
  if (n === 0) {
    return [...prefix, ...midB.map((l): DiffOp => ['+', l]), ...suffix];
  }
  if (m === 0) {
    return [...prefix, ...midA.map((l): DiffOp => ['-', l]), ...suffix];
  }

  // Cap max edit distance so pathological 50k-line files never stall UI thread
  const maxD = Math.min(n + m, 2400);
  const offset = maxD;
  const v = new Int32Array(2 * maxD + 1);
  const trace: Int32Array[] = [];

  let foundD = -1;
  for (let d = 0; d <= maxD; d += 1) {
    trace.push(v.slice());
    for (let k = -d; k <= d; k += 2) {
      let x: number;
      if (k === -d || (k !== d && v[offset + k - 1] < v[offset + k + 1])) {
        x = v[offset + k + 1];
      } else {
        x = v[offset + k - 1] + 1;
      }
      let y = x - k;
      while (x < n && y < m && midA[x] === midB[y]) {
        x += 1;
        y += 1;
      }
      v[offset + k] = x;
      if (x >= n && y >= m) {
        foundD = d;
        break;
      }
    }
    if (foundD !== -1) break;
  }

  if (foundD === -1) {
    return [
      ...prefix,
      ...midA.map((l): DiffOp => ['-', l]),
      ...midB.map((l): DiffOp => ['+', l]),
      ...suffix,
    ];
  }

  const midOps: DiffOp[] = [];
  let x = n;
  let y = m;
  for (let d = foundD; d > 0; d -= 1) {
    const prevV = trace[d];
    const k = x - y;
    const prevK =
      k === -d || (k !== d && prevV[offset + k - 1] < prevV[offset + k + 1])
        ? k + 1
        : k - 1;
    const prevX = prevV[offset + prevK];
    const prevY = prevX - prevK;

    while (x > prevX && y > prevY) {
      midOps.push([' ', midA[x - 1]]);
      x -= 1;
      y -= 1;
    }
    if (x === prevX) {
      midOps.push(['+', midB[y - 1]]);
      y -= 1;
    } else {
      midOps.push(['-', midA[x - 1]]);
      x -= 1;
    }
  }
  while (x > 0 && y > 0) {
    midOps.push([' ', midA[x - 1]]);
    x -= 1;
    y -= 1;
  }
  midOps.reverse();
  return [...prefix, ...midOps, ...suffix];
}

export interface WordSpan {
  text: string;
  changed: boolean;
}

/**
 * Token-level intra-line word diff for paired deleted/added lines.
 * Highlights only the exact changed identifier/literal/expression spans.
 */
export function computeIntralineDiff(
  oldLine: string,
  newLine: string,
): { oldSpans: WordSpan[]; newSpans: WordSpan[] } {
  if (!oldLine && !newLine) {
    return { oldSpans: [], newSpans: [] };
  }
  if (oldLine === newLine) {
    return {
      oldSpans: [{ text: oldLine, changed: false }],
      newSpans: [{ text: newLine, changed: false }],
    };
  }
  if (oldLine.length > 600 || newLine.length > 600) {
    return {
      oldSpans: [{ text: oldLine, changed: false }],
      newSpans: [{ text: newLine, changed: false }],
    };
  }

  const tokenize = (s: string) =>
    s.match(/[A-Za-z0-9_]+|\s+|[^\sA-Za-z0-9_]/g) ?? [s];
  const a = tokenize(oldLine);
  const b = tokenize(newLine);
  const ops = myersLineDiff(a, b);

  const oldSpans: WordSpan[] = [];
  const newSpans: WordSpan[] = [];

  const pushSpan = (arr: WordSpan[], text: string, changed: boolean) => {
    const prev = arr.at(-1);
    if (prev && prev.changed === changed) {
      prev.text += text;
    } else {
      arr.push({ text, changed });
    }
  };

  for (const [op, tok] of ops) {
    if (op === ' ') {
      pushSpan(oldSpans, tok, false);
      pushSpan(newSpans, tok, false);
    } else if (op === '-') {
      pushSpan(oldSpans, tok, true);
    } else {
      pushSpan(newSpans, tok, true);
    }
  }
  return { oldSpans, newSpans };
}

/**
 * Extracts multi-model `/review --panel` consensus findings from transcript
 * messages so Inspector Changes can render per-file/hunk confidence badges.
 */
export function extractConsensusFindings(
  entries: TranscriptEntry[],
): Map<string, ConsensusFinding[]> {
  const byFile = new Map<string, ConsensusFinding[]>();
  const findingRx =
    /(?:^|\n)\s*[-*]?\s*(?:\*\*)?\[?(CRITICAL|HIGH|WARN|WARNING|MEDIUM|OK|SAFE|PASS)(?:\s+(\d+)\/(\d+))?\]?(?:\*\*)?\s*`?([A-Za-z0-9_./-]+\.[A-Za-z0-9]+)(?::(\d+))?`?\s*[:\-–—]\s*([^\n]+)/gi;

  for (const entry of entries) {
    if (!entry.active || entry.message.role !== 'assistant') continue;
    const text = entry.message.content ?? '';
    if (!text || (!/review|consensus|panel|flagged|agree/i.test(text))) {
      continue;
    }
    findingRx.lastIndex = 0;
    let m = findingRx.exec(text);
    while (m !== null) {
      const rawSev = m[1].toUpperCase();
      const severity: ConsensusFinding['severity'] =
        rawSev === 'CRITICAL' || rawSev === 'HIGH'
          ? 'critical'
          : rawSev === 'WARN' || rawSev === 'WARNING' || rawSev === 'MEDIUM'
            ? 'warn'
            : 'ok';
      const totalModels = m[3] ? Number(m[3]) : 3;
      const agreeCount = m[2]
        ? Number(m[2])
        : severity === 'critical'
          ? 2
          : severity === 'warn'
            ? 1
            : totalModels;
      const path = m[4];
      const line = m[5] ? Number(m[5]) : undefined;
      const summary = m[6].trim();
      const list = byFile.get(path) ?? [];
      list.push({ path, line, severity, agreeCount, totalModels, summary });
      byFile.set(path, list);
      m = findingRx.exec(text);
    }
  }
  return byFile;
}

/**
 * Formats a workspace path filename-first so long directory prefixes never hide
 * the actual filename in narrow inspector headers.
 */
export function splitFilePath(fullPath: string): {
  filename: string;
  dir: string;
} {
  const normalized = fullPath.replace(/\\/g, '/');
  const slash = normalized.lastIndexOf('/');
  if (slash < 0) return { filename: normalized, dir: '' };
  return {
    filename: normalized.slice(slash + 1),
    dir: normalized.slice(0, slash),
  };
}

export function middleTruncatePath(path: string, maxLen = 40): string {
  if (path.length <= maxLen) return path;
  const { filename, dir } = splitFilePath(path);
  if (!dir || filename.length + 4 >= maxLen) {
    const keep = Math.max(8, maxLen - 3);
    const head = Math.ceil(keep * 0.4);
    const tail = keep - head;
    return `${path.slice(0, head)}…${path.slice(-tail)}`;
  }
  const dirBudget = maxLen - filename.length - 4;
  if (dirBudget <= 4) return `…/${filename}`;
  return `${dir.slice(0, dirBudget)}…/${filename}`;
}
