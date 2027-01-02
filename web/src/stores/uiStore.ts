import { create } from 'zustand';
import type {
  LauncherProject,
  PreviewConsoleEvent,
  PreviewNetworkErrorEvent,
  PreviewServiceInfo,
  PreviewViewportPreset,
  SubagentSnapshot,
  UpdateProgressEvent,
} from '../lib/types';
import type { InspectorTabName } from '../mission-control/InspectorDrawer';
import type { ManageDialogState } from '../mission-control/WorkspaceDialogs';

export type PreviewErrorRecord =
  | {
      id: string;
      kind: 'console';
      level: 'error' | 'warn';
      message: string;
      stack?: string | null;
      url: string;
      timestamp: number;
    }
  | {
      id: string;
      kind: 'network';
      method: string;
      status: number;
      url: string;
      message?: string | null;
      timestamp: number;
    };

export interface UiState {
  sidebarCollapsed: boolean;
  mobileDrawerOpen: boolean;
  chatOptionsOpen: boolean;
  inspectorOpen: boolean;
  inspectorTab: InspectorTabName;
  inspectorWidth: number;
  agentsCcOpen: boolean;
  timelineExpanded: boolean;

  // Modals
  schedulesOpen: boolean;
  settingsOpen: boolean;
  memoriesOpen: boolean;
  doctorOpen: boolean;
  paletteOpen: boolean;
  paletteView: 'palette' | 'shortcuts';
  folderModalOpen: boolean;
  attachModalOpen: boolean;
  exportModalOpen: boolean;
  exportJsonText: string;
  tasksModalOpen: boolean;
  inspectedSubagent: SubagentSnapshot | null;
  manageDialog: ManageDialogState;

  // Desktop Preview 2.0 & Updates
  desktopProjects: LauncherProject[];
  previewBarOpen: boolean;
  previewUrl: string | null;
  previewAddressInput: string;
  detectedPortUrls: string[];
  detectedServices: PreviewServiceInfo[];
  pickingElement: boolean;
  previewViewport: PreviewViewportPreset;
  previewErrors: PreviewErrorRecord[];
  availableUpdate: string | null;
  updateBody: string | null;
  updateProgress: UpdateProgressEvent | null;

  setSidebarCollapsed: (v: boolean | ((prev: boolean) => boolean)) => void;
  setMobileDrawerOpen: (v: boolean | ((prev: boolean) => boolean)) => void;
  setChatOptionsOpen: (v: boolean) => void;
  setInspectorOpen: (v: boolean | ((prev: boolean) => boolean)) => void;
  setInspectorTab: (tab: InspectorTabName) => void;
  setInspectorWidth: (px: number) => void;
  setAgentsCcOpen: (v: boolean | ((prev: boolean) => boolean)) => void;
  setTimelineExpanded: (v: boolean | ((prev: boolean) => boolean)) => void;

  setSchedulesOpen: (v: boolean) => void;
  setSettingsOpen: (v: boolean) => void;
  setMemoriesOpen: (v: boolean) => void;
  setDoctorOpen: (v: boolean) => void;
  setPaletteOpen: (v: boolean | ((prev: boolean) => boolean)) => void;
  setPaletteView: (view: 'palette' | 'shortcuts') => void;
  setFolderModalOpen: (v: boolean) => void;
  setAttachModalOpen: (v: boolean) => void;
  setExportModalOpen: (v: boolean) => void;
  setExportJsonText: (text: string) => void;
  setTasksModalOpen: (v: boolean) => void;
  setInspectedSubagent: (sa: SubagentSnapshot | null) => void;
  setManageDialog: (
    next:
      | ManageDialogState
      | ((prev: ManageDialogState) => ManageDialogState),
  ) => void;

  setDesktopProjects: (projects: LauncherProject[]) => void;
  setPreviewBarOpen: (v: boolean) => void;
  setPreviewUrl: (url: string | null) => void;
  setPreviewAddressInput: (
    v: string | ((prev: string) => string),
  ) => void;
  setDetectedPorts: (urls: string[], services?: PreviewServiceInfo[]) => void;
  setPickingElement: (v: boolean) => void;
  setPreviewViewport: (preset: PreviewViewportPreset) => void;
  pushPreviewConsoleError: (evt: PreviewConsoleEvent) => void;
  pushPreviewNetworkError: (evt: PreviewNetworkErrorEvent) => void;
  clearPreviewErrors: () => void;
  setAvailableUpdate: (version: string | null, body?: string | null) => void;
  setUpdateProgress: (progress: UpdateProgressEvent | null) => void;
  resetOnDisconnect: () => void;
}

export const useUiStore = create<UiState>((set) => ({
  sidebarCollapsed: false,
  mobileDrawerOpen: false,
  chatOptionsOpen: false,
  inspectorOpen: false,
  inspectorTab: 'activity',
  inspectorWidth: 440,
  agentsCcOpen: false,
  timelineExpanded: true,

  schedulesOpen: false,
  settingsOpen: false,
  memoriesOpen: false,
  doctorOpen: false,
  paletteOpen: false,
  paletteView: 'palette',
  folderModalOpen: false,
  attachModalOpen: false,
  exportModalOpen: false,
  exportJsonText: '',
  tasksModalOpen: false,
  inspectedSubagent: null,
  manageDialog: {
    open: false,
    kind: 'rename',
    sessionId: null,
    title: '',
    description: '',
    confirmLabel: 'Save',
  },

  desktopProjects: [],
  previewBarOpen: false,
  previewUrl: null,
  previewAddressInput: '',
  detectedPortUrls: [],
  detectedServices: [],
  pickingElement: false,
  previewViewport: 'responsive',
  previewErrors: [],
  availableUpdate: null,
  updateBody: null,
  updateProgress: null,

  setSidebarCollapsed: (v) =>
    set((s) => ({
      sidebarCollapsed: typeof v === 'function' ? v(s.sidebarCollapsed) : v,
    })),
  setMobileDrawerOpen: (v) =>
    set((s) => ({
      mobileDrawerOpen: typeof v === 'function' ? v(s.mobileDrawerOpen) : v,
    })),
  setChatOptionsOpen: (chatOptionsOpen) => set({ chatOptionsOpen }),
  setInspectorOpen: (v) =>
    set((s) => ({
      inspectorOpen: typeof v === 'function' ? v(s.inspectorOpen) : v,
    })),
  setInspectorTab: (inspectorTab) => set({ inspectorTab }),
  setInspectorWidth: (px) =>
    set({ inspectorWidth: Math.max(320, Math.min(720, Math.round(px))) }),
  setAgentsCcOpen: (v) =>
    set((s) => ({
      agentsCcOpen: typeof v === 'function' ? v(s.agentsCcOpen) : v,
    })),
  setTimelineExpanded: (v) =>
    set((s) => ({
      timelineExpanded: typeof v === 'function' ? v(s.timelineExpanded) : v,
    })),

  setSchedulesOpen: (schedulesOpen) => set({ schedulesOpen }),
  setSettingsOpen: (settingsOpen) => set({ settingsOpen }),
  setMemoriesOpen: (memoriesOpen) => set({ memoriesOpen }),
  setDoctorOpen: (doctorOpen) => set({ doctorOpen }),
  setPaletteOpen: (v) =>
    set((s) => ({
      paletteOpen: typeof v === 'function' ? v(s.paletteOpen) : v,
    })),
  setPaletteView: (paletteView) => set({ paletteView }),
  setFolderModalOpen: (folderModalOpen) => set({ folderModalOpen }),
  setAttachModalOpen: (attachModalOpen) => set({ attachModalOpen }),
  setExportModalOpen: (exportModalOpen) => set({ exportModalOpen }),
  setExportJsonText: (exportJsonText) => set({ exportJsonText }),
  setTasksModalOpen: (tasksModalOpen) => set({ tasksModalOpen }),
  setInspectedSubagent: (inspectedSubagent) => set({ inspectedSubagent }),
  setManageDialog: (next) =>
    set((s) => ({
      manageDialog: typeof next === 'function' ? next(s.manageDialog) : next,
    })),

  setDesktopProjects: (desktopProjects) => set({ desktopProjects }),
  setPreviewBarOpen: (previewBarOpen) => set({ previewBarOpen }),
  setPreviewUrl: (previewUrl) => set({ previewUrl }),
  setPreviewAddressInput: (v) =>
    set((s) => ({
      previewAddressInput:
        typeof v === 'function' ? v(s.previewAddressInput) : v,
    })),
  setDetectedPorts: (detectedPortUrls, detectedServices = []) =>
    set({ detectedPortUrls, detectedServices }),
  setPickingElement: (pickingElement) => set({ pickingElement }),
  setPreviewViewport: (previewViewport) => set({ previewViewport }),
  pushPreviewConsoleError: (evt) =>
    set((s) => ({
      previewErrors: [
        ...s.previewErrors.slice(-24),
        {
          id: `c-${evt.timestamp}-${Math.random().toString(36).slice(2, 6)}`,
          kind: 'console',
          level: evt.level,
          message: evt.message,
          stack: evt.stack,
          url: evt.url,
          timestamp: evt.timestamp,
        },
      ],
    })),
  pushPreviewNetworkError: (evt) =>
    set((s) => ({
      previewErrors: [
        ...s.previewErrors.slice(-24),
        {
          id: `n-${evt.timestamp}-${Math.random().toString(36).slice(2, 6)}`,
          kind: 'network',
          method: evt.method,
          status: evt.status,
          url: evt.url,
          message: evt.message,
          timestamp: evt.timestamp,
        },
      ],
    })),
  clearPreviewErrors: () => set({ previewErrors: [] }),
  setAvailableUpdate: (availableUpdate, updateBody = null) =>
    set({ availableUpdate, updateBody }),
  setUpdateProgress: (updateProgress) => set({ updateProgress }),

  resetOnDisconnect: () =>
    set({
      inspectorOpen: false,
      mobileDrawerOpen: false,
      agentsCcOpen: false,
      previewErrors: [],
    }),
}));
