import { create } from 'zustand';
import type {
  McpAppDescriptor,
  SessionInfoResponse,
  SessionSummaryItem,
  TimelineTurn,
  TranscriptEntry,
  WorktreeSummary,
} from '../lib/types';

export interface MountedMcpApp {
  desc: McpAppDescriptor;
  renderPayload: Record<string, unknown>;
}

export interface SessionState {
  sessions: SessionSummaryItem[];
  nextSessionsOffset: number | null;
  sessionSearch: string;
  showArchivedList: boolean;
  includeArchivedMessages: boolean;
  selectedSessionId: string | null;
  sessionInfo: SessionInfoResponse | null;
  entries: TranscriptEntry[];
  nextBeforeSeq: number | null;
  planMode: boolean;
  timelineTurns: TimelineTurn[];
  selectedTurnIndex: number;
  mountedMcpApps: MountedMcpApp[];
  selectedWorktreeId: string | null;
  worktreeCounts: Record<string, WorktreeSummary['changes']>;

  setSessions: (sessions: SessionSummaryItem[]) => void;
  setNextSessionsOffset: (offset: number | null) => void;
  setSessionSearch: (q: string) => void;
  setShowArchivedList: (archived: boolean) => void;
  setIncludeArchivedMessages: (include: boolean) => void;
  setSelectedSessionId: (id: string | null) => void;
  setSessionInfo: (info: SessionInfoResponse | null) => void;
  setEntries: (
    next:
      | TranscriptEntry[]
      | ((prev: TranscriptEntry[]) => TranscriptEntry[]),
  ) => void;
  setNextBeforeSeq: (seq: number | null) => void;
  setPlanMode: (on: boolean) => void;
  setTimelineTurns: (turns: TimelineTurn[]) => void;
  setSelectedTurnIndex: (idx: number | ((prev: number) => number)) => void;
  setMountedMcpApps: (apps: MountedMcpApp[]) => void;
  setSelectedWorktreeId: (id: string | null) => void;
  setWorktreeCounts: (counts: Record<string, WorktreeSummary['changes']>) => void;
  resetOnDisconnect: () => void;
}

export const useSessionStore = create<SessionState>((set) => ({
  sessions: [],
  nextSessionsOffset: null,
  sessionSearch: '',
  showArchivedList: false,
  includeArchivedMessages: false,
  selectedSessionId: null,
  sessionInfo: null,
  entries: [],
  nextBeforeSeq: null,
  planMode: false,
  timelineTurns: [],
  selectedTurnIndex: 0,
  mountedMcpApps: [],
  selectedWorktreeId: null,
  worktreeCounts: {},

  setSessions: (sessions) => set({ sessions }),
  setNextSessionsOffset: (nextSessionsOffset) => set({ nextSessionsOffset }),
  setSessionSearch: (sessionSearch) => set({ sessionSearch }),
  setShowArchivedList: (showArchivedList) => set({ showArchivedList }),
  setIncludeArchivedMessages: (includeArchivedMessages) =>
    set({ includeArchivedMessages }),
  setSelectedSessionId: (selectedSessionId) => set({ selectedSessionId }),
  setSessionInfo: (sessionInfo) => set({ sessionInfo }),
  setEntries: (next) =>
    set((s) => ({
      entries: typeof next === 'function' ? next(s.entries) : next,
    })),
  setNextBeforeSeq: (nextBeforeSeq) => set({ nextBeforeSeq }),
  setPlanMode: (planMode) => set({ planMode }),
  setTimelineTurns: (timelineTurns) => set({ timelineTurns }),
  setSelectedTurnIndex: (idx) =>
    set((s) => ({
      selectedTurnIndex:
        typeof idx === 'function' ? idx(s.selectedTurnIndex) : idx,
    })),
  setMountedMcpApps: (mountedMcpApps) => set({ mountedMcpApps }),
  setSelectedWorktreeId: (selectedWorktreeId) => set({ selectedWorktreeId }),
  setWorktreeCounts: (worktreeCounts) => set({ worktreeCounts }),
  resetOnDisconnect: () =>
    set({
      sessions: [],
      nextSessionsOffset: null,
      selectedSessionId: null,
      sessionInfo: null,
      entries: [],
      nextBeforeSeq: null,
      planMode: false,
      timelineTurns: [],
      selectedTurnIndex: 0,
      mountedMcpApps: [],
      selectedWorktreeId: null,
      worktreeCounts: {},
    }),
}));
