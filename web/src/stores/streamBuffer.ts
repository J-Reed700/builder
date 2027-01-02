// ============================================================================
// Buildog Studio — rAF-Coalesced Streaming Delta Buffer
// Isolates 120fps token streaming so ONLY <LiveStreamingCard /> re-renders!
// ============================================================================

import { create } from 'zustand';
import type { HostStatusResponse, SseDeltaEvent } from '../lib/types';

export interface LiveSessionStream {
  preview: string;
  thinking: string;
  limited: boolean;
  tokPerSec: number | null;
  tokHistory: number[];
}

interface StreamStoreState {
  bySession: Record<string, LiveSessionStream>;
  clearSession: (sessionId: string) => void;
  clearAll: () => void;
}

const EMPTY_STREAM: LiveSessionStream = {
  preview: '',
  thinking: '',
  limited: false,
  tokPerSec: null,
  tokHistory: [],
};

// Mutable staging buffer flushed at display refresh rate (16ms / 8ms)
const staged = new Map<string, LiveSessionStream>();
let rafId: number | null = null;

function scheduleFlush(): void {
  if (rafId !== null) return;
  const run = () => {
    rafId = null;
    if (staged.size === 0) return;
    const updates = Array.from(staged.entries());
    staged.clear();
    useStreamStore.setState((state) => {
      const next = { ...state.bySession };
      for (const [sid, val] of updates) {
        next[sid] = { ...val };
      }
      return { bySession: next };
    });
  };
  if (typeof requestAnimationFrame === 'function') {
    rafId = requestAnimationFrame(run);
  } else {
    rafId = setTimeout(run, 16) as unknown as number;
  }
}

export const useStreamStore = create<StreamStoreState>((set) => ({
  bySession: {},
  clearSession: (sessionId) => {
    staged.delete(sessionId);
    set((s) => {
      if (!(sessionId in s.bySession)) return s;
      const copy = { ...s.bySession };
      delete copy[sessionId];
      return { bySession: copy };
    });
  },
  clearAll: () => {
    staged.clear();
    set({ bySession: {} });
  },
}));

function getMutable(sessionId: string): LiveSessionStream {
  const existing = staged.get(sessionId);
  if (existing) return existing;
  const committed = useStreamStore.getState().bySession[sessionId];
  const copy: LiveSessionStream = committed
    ? { ...committed, tokHistory: [...committed.tokHistory] }
    : { ...EMPTY_STREAM, tokHistory: [] };
  staged.set(sessionId, copy);
  return copy;
}

/** Ingest a typed SSE `delta` frame (coalesced in rAF, 0 React work per token). */
export function ingestStreamDelta(evt: SseDeltaEvent): void {
  if (!evt.session) return;
  const entry = getMutable(evt.session);
  if (evt.reset) {
    entry[evt.field] = evt.append ?? '';
  } else if (evt.append) {
    entry[evt.field] = `${entry[evt.field]}${evt.append}`;
  }
  if (evt.limited) {
    entry.limited = true;
  }
  scheduleFlush();
}

/** Sync preview/thinking/tok_per_sec from a full status snapshot into the rAF buffer. */
export function syncStreamFromStatus(status: HostStatusResponse): void {
  const activeSessions = new Set<string>();
  for (const run of status.states ?? []) {
    const sid = run.session;
    if (!sid) continue;
    const isTerminal =
      run.phase === 'complete' ||
      run.phase === 'failed' ||
      run.phase === 'paused' ||
      run.phase === 'idle';
    if (isTerminal) {
      if (sid in useStreamStore.getState().bySession || staged.has(sid)) {
        useStreamStore.getState().clearSession(sid);
      }
      continue;
    }
    activeSessions.add(sid);
    const entry = getMutable(sid);
    if (typeof run.preview === 'string') entry.preview = run.preview;
    if (typeof run.thinking === 'string') entry.thinking = run.thinking;
    if (typeof run.preview_limited === 'boolean') {
      entry.limited = run.preview_limited;
    }
    const tps = run.usage?.tok_per_sec;
    if (typeof tps === 'number' && Number.isFinite(tps) && tps > 0) {
      entry.tokPerSec = tps;
      entry.tokHistory = [...entry.tokHistory.slice(-23), tps];
    }
  }
  if (activeSessions.size > 0) {
    scheduleFlush();
  }
}

/** Update live tok/s sample from a `run_state` event. */
export function ingestStreamTelemetry(
  sessionId: string,
  phase: string | undefined,
  tokPerSec?: number | null,
): void {
  if (!sessionId) return;
  if (
    phase === 'complete' ||
    phase === 'failed' ||
    phase === 'paused' ||
    phase === 'idle'
  ) {
    useStreamStore.getState().clearSession(sessionId);
    return;
  }
  if (typeof tokPerSec === 'number' && Number.isFinite(tokPerSec) && tokPerSec > 0) {
    const entry = getMutable(sessionId);
    entry.tokPerSec = tokPerSec;
    entry.tokHistory = [...entry.tokHistory.slice(-23), tokPerSec];
    scheduleFlush();
  }
}
