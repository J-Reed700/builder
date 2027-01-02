import { create } from 'zustand';
import { clampApproval } from '../lib/approvalMemory';
import type {
  ApprovalMode,
  HostStatusResponse,
  McpAppApprovalView,
  ModelCatalogEntry,
  ModelSource,
  ProfileEntry,
  RemoteCommandSpec,
  RunSnapshot,
  SseNoticeEvent,
  SseRunStateEvent,
  SseSubagentsEvent,
} from '../lib/types';

const TERMINAL_PHASES = new Set(['idle', 'complete', 'paused', 'failed']);

export interface HostStatusState {
  hostStatus: HostStatusResponse | null;
  workspacePath: string;
  approvalCeiling: ApprovalMode;
  approvalMode: ApprovalMode;
  profiles: ProfileEntry[];
  defaultProfile: string;
  newChatProfile: string;
  newFolder: string;
  newModel: string;
  models: ModelCatalogEntry[];
  modelSource: ModelSource;
  newOverrides: Record<string, string>;
  remoteCommands: RemoteCommandSpec[];
  localMcpApprovals: McpAppApprovalView[];

  setHostStatus: (status: HostStatusResponse | null) => void;
  setWorkspacePath: (path: string) => void;
  setApprovalCeiling: (mode: ApprovalMode) => void;
  setApprovalMode: (
    mode: ApprovalMode | ((prev: ApprovalMode) => ApprovalMode),
  ) => void;
  setProfiles: (profiles: ProfileEntry[]) => void;
  setDefaultProfile: (name: string) => void;
  setNewChatProfile: (name: string) => void;
  setNewFolder: (folder: string) => void;
  setNewModel: (model: string) => void;
  setModels: (models: ModelCatalogEntry[]) => void;
  setModelSource: (source: ModelSource) => void;
  setNewOverrides: (
    next:
      | Record<string, string>
      | ((prev: Record<string, string>) => Record<string, string>),
  ) => void;
  setRemoteCommands: (commands: RemoteCommandSpec[]) => void;
  setLocalMcpApprovals: (
    next:
      | McpAppApprovalView[]
      | ((prev: McpAppApprovalView[]) => McpAppApprovalView[]),
  ) => void;

  /** Apply typed `run_state` SSE update without clobbering streaming preview/thinking/notices. */
  mergeRunStateEvent: (evt: SseRunStateEvent) => HostStatusResponse | null;
  /** Apply typed `notice` SSE update. */
  mergeNoticeEvent: (evt: SseNoticeEvent) => HostStatusResponse | null;
  /** Apply typed `subagents` SSE update. */
  mergeSubagentsEvent: (evt: SseSubagentsEvent) => HostStatusResponse | null;
  applyCeilingFromStatus: (status: HostStatusResponse) => ApprovalMode;
  resetOnDisconnect: () => void;
}

export const useHostStatusStore = create<HostStatusState>((set, get) => ({
  hostStatus: null,
  workspacePath: '',
  approvalCeiling: 'ask',
  approvalMode: 'ask',
  profiles: [],
  defaultProfile: 'local',
  newChatProfile: 'local',
  newFolder: '',
  newModel: '',
  models: [],
  modelSource: 'server',
  newOverrides: {},
  remoteCommands: [],
  localMcpApprovals: [],

  setHostStatus: (hostStatus) => set({ hostStatus }),
  setWorkspacePath: (workspacePath) => set({ workspacePath }),
  setApprovalCeiling: (approvalCeiling) => set({ approvalCeiling }),
  setApprovalMode: (mode) =>
    set((s) => ({
      approvalMode: typeof mode === 'function' ? mode(s.approvalMode) : mode,
    })),
  setProfiles: (profiles) => set({ profiles }),
  setDefaultProfile: (defaultProfile) => set({ defaultProfile }),
  setNewChatProfile: (newChatProfile) => set({ newChatProfile }),
  setNewFolder: (newFolder) => set({ newFolder }),
  setNewModel: (newModel) => set({ newModel }),
  setModels: (models) => set({ models }),
  setModelSource: (modelSource) => set({ modelSource }),
  setNewOverrides: (next) =>
    set((s) => ({
      newOverrides: typeof next === 'function' ? next(s.newOverrides) : next,
    })),
  setRemoteCommands: (remoteCommands) => set({ remoteCommands }),
  setLocalMcpApprovals: (next) =>
    set((s) => ({
      localMcpApprovals:
        typeof next === 'function' ? next(s.localMcpApprovals) : next,
    })),

  applyCeilingFromStatus: (result) => {
    const ceiling =
      result.approval_ceiling ||
      (result.approval_locked ? 'read-only' : result.approval_mode) ||
      'ask';
    set((s) => ({
      hostStatus: result,
      workspacePath: result.workspace,
      approvalCeiling: ceiling,
      approvalMode: clampApproval(s.approvalMode, ceiling),
    }));
    return ceiling;
  },

  mergeRunStateEvent: (evt) => {
    const current = get().hostStatus;
    if (!current) return null;
    const states = [...(current.states ?? [])];
    const idx = states.findIndex(
      (s) =>
        (evt.session && s.session === evt.session) ||
        (evt.run_id && s.run_id === evt.run_id),
    );
    const prev: RunSnapshot =
      idx >= 0
        ? states[idx]
        : {
            phase: 'running',
            session: evt.session,
            run_id: evt.run_id,
            notices: [],
          };
    const nextPhase = evt.state.phase ?? prev.phase;
    const isTerminal = TERMINAL_PHASES.has(nextPhase);
    const merged: RunSnapshot = {
      ...prev,
      ...evt.state,
      session: evt.state.session ?? evt.session ?? prev.session,
      run_id: evt.state.run_id ?? evt.run_id ?? prev.run_id,
      preview: isTerminal ? '' : (evt.state.preview ?? prev.preview),
      thinking: isTerminal ? '' : (evt.state.thinking ?? prev.thinking),
      notices: evt.state.notices ?? prev.notices,
    };
    if (idx >= 0) states[idx] = merged;
    else states.push(merged);
    const next: HostStatusResponse = { ...current, states };
    set({ hostStatus: next });
    return next;
  },

  mergeNoticeEvent: (evt) => {
    const current = get().hostStatus;
    if (!current) return null;
    const states = (current.states ?? []).map((s) =>
      s.session === evt.session ? { ...s, notices: evt.notices } : s,
    );
    const next: HostStatusResponse = { ...current, states };
    set({ hostStatus: next });
    return next;
  },

  mergeSubagentsEvent: (evt) => {
    const current = get().hostStatus;
    if (!current) return null;
    const next: HostStatusResponse = {
      ...current,
      subagents: evt.subagents,
      subagent_version: evt.subagent_version ?? current.subagent_version,
      subagent_approvals:
        evt.subagent_approvals ?? current.subagent_approvals,
      subagent_slots: evt.subagent_slots ?? current.subagent_slots,
      mcp_app_approvals: evt.mcp_app_approvals ?? current.mcp_app_approvals,
    };
    set({ hostStatus: next });
    return next;
  },

  resetOnDisconnect: () =>
    set({
      newOverrides: {},
      localMcpApprovals: [],
    }),
}));
