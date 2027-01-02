import type { ApprovalMode } from './types';

const STORE_KEY = 'buildog-approval-modes';
const MAX_CHATS = 200;

const RANK: Record<ApprovalMode, number> = {
  'read-only': 0,
  ask: 1,
  trust: 2,
};

/** The mode, or the ceiling when the mode allows more than the host does. */
export function clampApproval(
  mode: ApprovalMode,
  ceiling: ApprovalMode,
): ApprovalMode {
  return (RANK[mode] ?? 0) > (RANK[ceiling] ?? 1) ? ceiling : mode;
}

function load(): Array<[string, ApprovalMode]> {
  try {
    const raw: unknown = JSON.parse(localStorage.getItem(STORE_KEY) ?? '[]');
    if (!Array.isArray(raw)) return [];
    return raw.filter(
      (item): item is [string, ApprovalMode] =>
        Array.isArray(item) && typeof item[0] === 'string' && item[1] in RANK,
    );
  } catch {
    return [];
  }
}

/** The permission mode last chosen for a chat in this browser. */
export function savedApproval(sessionId: string): ApprovalMode | null {
  return load().find(([id]) => id === sessionId)?.[1] ?? null;
}

/** Keep a chat's permission mode across reloads, newest chats first. */
export function rememberApproval(sessionId: string, mode: ApprovalMode): void {
  try {
    const others = load().filter(([id]) => id !== sessionId);
    localStorage.setItem(
      STORE_KEY,
      JSON.stringify([[sessionId, mode], ...others].slice(0, MAX_CHATS)),
    );
  } catch {
    // Storage is full or blocked: the mode lasts as long as the page.
  }
}
