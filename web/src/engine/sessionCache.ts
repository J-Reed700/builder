// ============================================================================
// Buildog Studio — In-Memory LRU + IndexedDB SWR Session Cache (0ms Switching)
// ============================================================================

import { getSessionHistory, getSessionInfo, getTimeline } from '../lib/api';
import type {
  SessionInfoResponse,
  TimelineTurn,
  TranscriptEntry,
} from '../lib/types';

export interface CachedSessionBundle {
  sessionId: string;
  info: SessionInfoResponse | null;
  entries: TranscriptEntry[];
  nextBefore: number | null;
  turns: TimelineTurn[];
  updatedAt: number;
}

const MEMORY_LRU_MAX = 32;
const IDB_NAME = 'buildog-studio-swr';
const IDB_STORE = 'sessions';
const IDB_VERSION = 1;

const memoryCache = new Map<string, CachedSessionBundle>();
const prefetchControllers = new Map<string, AbortController>();
let dbPromise: Promise<IDBDatabase | null> | null = null;

function openDb(): Promise<IDBDatabase | null> {
  if (typeof indexedDB === 'undefined') return Promise.resolve(null);
  if (dbPromise) return dbPromise;
  dbPromise = new Promise((resolve) => {
    try {
      const req = indexedDB.open(IDB_NAME, IDB_VERSION);
      req.onupgradeneeded = () => {
        const db = req.result;
        if (!db.objectStoreNames.contains(IDB_STORE)) {
          db.createObjectStore(IDB_STORE, { keyPath: 'sessionId' });
        }
      };
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
  return dbPromise;
}

export function getMemoryCachedSession(
  sessionId: string,
): CachedSessionBundle | null {
  const hit = memoryCache.get(sessionId);
  if (!hit) return null;
  // Promote to MRU
  memoryCache.delete(sessionId);
  memoryCache.set(sessionId, hit);
  return hit;
}

export async function getCachedSession(
  sessionId: string,
): Promise<CachedSessionBundle | null> {
  const mem = getMemoryCachedSession(sessionId);
  if (mem) return mem;

  const db = await openDb();
  if (!db) return null;
  return new Promise((resolve) => {
    try {
      const tx = db.transaction(IDB_STORE, 'readonly');
      const req = tx.objectStore(IDB_STORE).get(sessionId);
      req.onsuccess = () => {
        const result = req.result as CachedSessionBundle | undefined;
        if (result && result.sessionId === sessionId) {
          putMemoryCache(result);
          resolve(result);
        } else {
          resolve(null);
        }
      };
      req.onerror = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
}

function putMemoryCache(bundle: CachedSessionBundle): void {
  if (memoryCache.has(bundle.sessionId)) {
    memoryCache.delete(bundle.sessionId);
  }
  memoryCache.set(bundle.sessionId, bundle);
  if (memoryCache.size > MEMORY_LRU_MAX) {
    const oldest = memoryCache.keys().next().value;
    if (oldest !== undefined) memoryCache.delete(oldest);
  }
}

export function putCachedSession(bundle: CachedSessionBundle): void {
  putMemoryCache(bundle);
  void openDb().then((db) => {
    if (!db) return;
    try {
      const tx = db.transaction(IDB_STORE, 'readwrite');
      tx.objectStore(IDB_STORE).put(bundle);
    } catch {
      // Ignore quota / private browsing errors
    }
  });
}

export function clearSessionCache(): void {
  memoryCache.clear();
  for (const ctrl of prefetchControllers.values()) {
    ctrl.abort();
  }
  prefetchControllers.clear();
}

/**
 * Hover-prefetch a sidebar session with automatic AbortController dedup &
 * freshness TTL (8s) so switching feels instantaneous (0ms).
 */
export function prefetchSession(sessionId: string): void {
  if (!sessionId) return;
  const cached = memoryCache.get(sessionId);
  if (cached && Date.now() - cached.updatedAt < 8_000) return;
  if (prefetchControllers.has(sessionId)) return;

  const controller = new AbortController();
  prefetchControllers.set(sessionId, controller);

  void Promise.all([
    getSessionHistory(sessionId, { before: null, includeArchived: false }),
    getSessionInfo(sessionId),
    getTimeline(sessionId).catch(() => null),
  ])
    .then(([page, info, tl]) => {
      if (controller.signal.aborted) return;
      putCachedSession({
        sessionId,
        info,
        entries: page.entries ?? [],
        nextBefore: page.next_before ?? null,
        turns: tl?.turns ?? [],
        updatedAt: Date.now(),
      });
    })
    .catch(() => {
      // Silently ignore speculative prefetch errors
    })
    .finally(() => {
      prefetchControllers.delete(sessionId);
    });
}
