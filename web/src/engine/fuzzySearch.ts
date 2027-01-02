// ============================================================================
// Buildog Studio — uFuzzy Sub-ms Search Engine + <mark> Ranges + Frecency
// ============================================================================

import uFuzzy from '@leeoniya/ufuzzy';

const FRECENCY_STORAGE_KEY = 'buildog-studio-frecency';
const MAX_FRECENCY_ENTRIES = 120;

interface FrecencyRecord {
  count: number;
  lastUsed: number;
}

const uf = new uFuzzy({
  intraMode: 1,
  intraIns: 1,
  intraSub: 1,
  intraTrn: 1,
  intraDel: 1,
});

function readFrecencyMap(): Record<string, FrecencyRecord> {
  try {
    const raw = localStorage.getItem(FRECENCY_STORAGE_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      return {};
    }
    return parsed as Record<string, FrecencyRecord>;
  } catch {
    return {};
  }
}

export function recordFrecency(itemId: string): void {
  if (!itemId) return;
  try {
    const map = readFrecencyMap();
    const prev = map[itemId];
    map[itemId] = {
      count: (prev?.count ?? 0) + 1,
      lastUsed: Date.now(),
    };
    const entries = Object.entries(map);
    if (entries.length > MAX_FRECENCY_ENTRIES) {
      entries.sort((a, b) => b[1].lastUsed - a[1].lastUsed);
      const pruned = Object.fromEntries(entries.slice(0, MAX_FRECENCY_ENTRIES));
      localStorage.setItem(FRECENCY_STORAGE_KEY, JSON.stringify(pruned));
    } else {
      localStorage.setItem(FRECENCY_STORAGE_KEY, JSON.stringify(map));
    }
  } catch {
    // Storage unavailable
  }
}

export function getFrecencyBoost(itemId: string, nowMs = Date.now()): number {
  const rec = readFrecencyMap()[itemId];
  if (!rec) return 0;
  const ageHours = Math.max(0, (nowMs - rec.lastUsed) / 3_600_000);
  const decay =
    ageHours < 4 ? 1 : ageHours < 24 ? 0.75 : ageHours < 168 ? 0.45 : 0.2;
  return Math.min(10, Math.log2(rec.count + 1) * 3 * decay);
}

export interface HighlightSegment {
  text: string;
  match: boolean;
}

/**
 * Splits `text` into matched/unmatched segments for `<mark>` highlighting.
 * Handles `/`-prefixed queries cleanly without killing fuzzy matches.
 */
export function buildHighlightSegments(
  text: string,
  rawQuery: string,
): HighlightSegment[] {
  const needle = rawQuery.trim();
  if (!needle || !text) return [{ text, match: false }];

  const lowerText = text.toLowerCase();
  const lowerNeedle = needle.toLowerCase();
  const exactIdx = lowerText.indexOf(lowerNeedle);
  if (exactIdx !== -1) {
    const out: HighlightSegment[] = [];
    if (exactIdx > 0) out.push({ text: text.slice(0, exactIdx), match: false });
    out.push({
      text: text.slice(exactIdx, exactIdx + needle.length),
      match: true,
    });
    if (exactIdx + needle.length < text.length) {
      out.push({ text: text.slice(exactIdx + needle.length), match: false });
    }
    return out;
  }

  // Strip leading `/` only if text doesn't start with `/`
  const effective =
    lowerNeedle.startsWith('/') && !lowerText.includes('/')
      ? lowerNeedle.slice(1)
      : lowerNeedle;
  if (!effective) return [{ text, match: false }];

  // Use uFuzzy ranges for optimal multi-character / word-boundary highlights
  const [idxs, info] = uf.search([text], effective);
  if (idxs && idxs.length > 0 && info && info.ranges?.[0]?.length) {
    const ranges = info.ranges[0];
    const out: HighlightSegment[] = [];
    let cursor = 0;
    for (let i = 0; i < ranges.length; i += 2) {
      const start = ranges[i];
      const end = ranges[i + 1];
      if (start > cursor) {
        out.push({ text: text.slice(cursor, start), match: false });
      }
      out.push({ text: text.slice(start, end), match: true });
      cursor = end;
    }
    if (cursor < text.length) {
      out.push({ text: text.slice(cursor), match: false });
    }
    return out;
  }

  return [{ text, match: false }];
}

export interface FuzzyScoredItem<T> {
  item: T;
  score: number;
}

/**
 * Ranks items via uFuzzy + frecency boost. Never drops `/`-prefixed queries.
 */
export function fuzzyFilterItems<T>(
  items: T[],
  rawQuery: string,
  getText: (item: T) => string,
  getId?: (item: T) => string,
): FuzzyScoredItem<T>[] {
  const query = rawQuery.trim();
  const now = Date.now();
  if (!query) {
    return items.map((item) => ({
      item,
      score: getId ? getFrecencyBoost(getId(item), now) : 0,
    }));
  }

  const haystack = items.map(getText);
  const lowerQuery = query.toLowerCase();
  const results = new Map<number, number>();

  // 1. Exact / substring fast-pass (ensures `/plan`, `/review`, etc. rank at top)
  for (let i = 0; i < haystack.length; i += 1) {
    const h = haystack[i].toLowerCase();
    if (h === lowerQuery) {
      results.set(i, 100);
    } else if (h.startsWith(lowerQuery)) {
      results.set(i, 90);
    } else if (h.includes(lowerQuery)) {
      results.set(i, 75);
    }
  }

  // 2. uFuzzy optimal subsequence / typo-tolerant match
  const ufQuery = lowerQuery.startsWith('/') ? lowerQuery.slice(1) : lowerQuery;
  if (ufQuery) {
    const [idxs, info, order] = uf.search(haystack, ufQuery);
    if (idxs && order) {
      for (let rank = 0; rank < order.length; rank += 1) {
        const idx = info.idx[order[rank]];
        const baseScore = Math.max(10, 65 - rank * 0.5);
        const existing = results.get(idx) ?? 0;
        if (baseScore > existing) results.set(idx, baseScore);
      }
    } else if (idxs) {
      for (let rank = 0; rank < idxs.length; rank += 1) {
        const idx = idxs[rank];
        const baseScore = Math.max(10, 60 - rank * 0.5);
        const existing = results.get(idx) ?? 0;
        if (baseScore > existing) results.set(idx, baseScore);
      }
    }
  }

  return Array.from(results.entries())
    .map(([idx, baseScore]) => {
      const item = items[idx];
      const boost = getId ? getFrecencyBoost(getId(item), now) : 0;
      return { item, score: baseScore + boost };
    })
    .sort((a, b) => b.score - a.score);
}
