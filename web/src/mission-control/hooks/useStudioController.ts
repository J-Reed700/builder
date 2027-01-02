import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useToast } from '../../components/ui';
import {
  clearSessionCache,
  getCachedSession,
  getMemoryCachedSession,
  putCachedSession,
} from '../../engine/sessionCache';
import { playStudioSound } from '../../engine/soundscape';
import {
  ApiError,
  answerApproval,
  callMcpAppTool,
  connectEventStream,
  createRequestId,
  forkSession,
  getCommands,
  getConnectionEpoch,
  getGatewayStatus,
  getMcpAppResource,
  getMcpApps,
  getModels,
  getProfiles,
  getSessionHistory,
  getSessionInfo,
  getSessions,
  getStatus,
  getTimeline,
  getWorktrees,
  manageSession,
  pauseRun,
  rememberToken,
  resolveServerFirstModels,
  savedToken,
  searchFiles,
  setAuthToken,
  startRun,
} from '../../lib/api';
import {
  clampApproval,
  rememberApproval,
  savedApproval,
} from '../../lib/approvalMemory';
import {
  getDesktopToken,
  isDesktopPage,
  pageActivity,
  pageProjects,
  pageReady,
  pageReveal,
  previewClose,
  previewDetectPorts,
  previewPick,
  previewReload,
  subscribeDesktopEvents,
} from '../../lib/desktop';
import { approvalResult } from '../../lib/mcpApps';
import { PlanModeSaver } from '../../lib/planMode';
import {
  formatAttachedCommentsBlock,
  isElementAttachment,
  isRunActive,
  isRunCompacting,
} from '../../lib/recovery';
import { parseSlash, rankCommands } from '../../lib/slash';
import type { StudioTheme } from '../../lib/theme';
import type {
  ApprovalMode,
  HostStatusResponse,
  InlineImageDraft,
  McpAppCallResponse,
  ModelCatalogEntry,
  ProfileEntry,
  RemoteCommandSpec,
  RunOperation,
  RunSnapshot,
  SessionInfoResponse,
  SessionSummaryItem,
  TranscriptEntry,
  WorktreeSummary,
} from '../../lib/types';
import { useComposerStore } from '../../stores/composerStore';
import { useConnectionStore } from '../../stores/connectionStore';
import { useHostStatusStore } from '../../stores/hostStatusStore';
import {
  useSessionStore,
  type MountedMcpApp,
} from '../../stores/sessionStore';
import {
  ingestStreamDelta,
  ingestStreamTelemetry,
  syncStreamFromStatus,
  useStreamStore,
} from '../../stores/streamBuffer';
import { useUiStore } from '../../stores/uiStore';
import { isSubagentLive, type ManageDialogKind } from '../WorkspaceDialogs';

const ACCEPTED_IMAGE_TYPES = new Set([
  'image/png',
  'image/jpeg',
  'image/webp',
  'image/gif',
]);
const MAX_IMAGE_BYTES = 5 * 1024 * 1024;
const MAX_INLINE_IMAGES = 4;
const OFFLINE_NOTE = 'No action is automatically resubmitted.';
const CHAT_COMMANDS = new Set([
  '/escalate',
  '/tasks',
  '/retry',
  '/compact',
  '/clear',
  '/cancel',
  '/undo',
  '/rewind',
]);

export function errorText(error: unknown, fallback: string): string {
  return error instanceof Error && error.message ? error.message : fallback;
}

export function normalizeOverridesMap(
  raw: SessionInfoResponse['overrides'],
): Record<string, string> {
  if (!raw) return {};
  if (Array.isArray(raw)) {
    const map: Record<string, string> = {};
    for (const item of raw) {
      if (item && typeof item.key === 'string') {
        map[item.key] = String(item.value ?? '');
      }
    }
    return map;
  }
  return { ...raw };
}

export function useStudioController(theme: StudioTheme) {
  const { pushToast } = useToast();
  const desktop = isDesktopPage();

  // DOM & Async Refs
  const promptRef = useRef<HTMLTextAreaElement | null>(null);
  const previewAddressRef = useRef<HTMLInputElement | null>(null);
  const searchChatsRef = useRef<HTMLInputElement | null>(null);
  const menuButtonRef = useRef<HTMLButtonElement | null>(null);
  const drawerRef = useRef<HTMLDivElement | null>(null);
  const conversationRef = useRef<HTMLElement | null>(null);
  const followEndRef = useRef(true);
  const keepFromEndRef = useRef<number | null>(null);
  const mcpIframeMapRef = useRef<
    Map<string, { iframe: HTMLIFrameElement | null; app: MountedMcpApp }>
  >(new Map());
  const mcpApprovalFramesRef = useRef<Map<string, HTMLIFrameElement>>(
    new Map(),
  );
  const [mcpIframeHeights, setMcpIframeHeights] = useState<
    Record<string, number>
  >({});
  const [answeringId, setAnsweringId] = useState<string | null>(null);

  const defaultApprovalRef = useRef<ApprovalMode>('ask');
  const selectedSessionRef = useRef<string | null>(null);
  const runStatesRef = useRef<RunSnapshot[]>([]);
  const statusAppliedRef = useRef(0);
  const planChoicesRef = useRef(0);
  const planSentRef = useRef({ session: '', on: false, at: 0 });
  const historySyncKeyRef = useRef('');
  const metaSyncKeyRef = useRef('');
  const runsKeyRef = useRef('');
  const postingRef = useRef<Set<string>>(new Set());
  const workingRunsRef = useRef<Set<string | null | undefined>>(new Set());
  const toldWaitingRef = useRef<number | null>(null);
  const sessionsShownRef = useRef({ list: '', count: 0 });
  const sessionsAskedRef = useRef(0);
  const openSessionAbortRef = useRef<AbortController | null>(null);
  const themeRef = useRef(theme);
  themeRef.current = theme;

  // Store selectors used in effects
  const connected = useConnectionStore((s) => s.connected);
  const demoMode = useConnectionStore((s) => s.demoMode);
  const gatewayMode = useConnectionStore((s) => s.gatewayMode);
  const gatewayPaused = useConnectionStore((s) => s.gatewayPaused);
  const selectedSessionId = useSessionStore((s) => s.selectedSessionId);
  const sessionSearch = useSessionStore((s) => s.sessionSearch);
  const showArchivedList = useSessionStore((s) => s.showArchivedList);
  const includeArchivedMessages = useSessionStore(
    (s) => s.includeArchivedMessages,
  );
  const sessionInfo = useSessionStore((s) => s.sessionInfo);
  const planMode = useSessionStore((s) => s.planMode);
  const hostStatus = useHostStatusStore((s) => s.hostStatus);
  const approvalCeiling = useHostStatusStore((s) => s.approvalCeiling);
  const approvalMode = useHostStatusStore((s) => s.approvalMode);
  const profiles = useHostStatusStore((s) => s.profiles);
  const newChatProfile = useHostStatusStore((s) => s.newChatProfile);
  const newFolder = useHostStatusStore((s) => s.newFolder);
  const newModel = useHostStatusStore((s) => s.newModel);
  const newOverrides = useHostStatusStore((s) => s.newOverrides);
  const remoteCommands = useHostStatusStore((s) => s.remoteCommands);
  const localMcpApprovals = useHostStatusStore((s) => s.localMcpApprovals);
  const mobileDrawerOpen = useUiStore((s) => s.mobileDrawerOpen);
  const previewBarOpen = useUiStore((s) => s.previewBarOpen);
  const pickingElement = useUiStore((s) => s.pickingElement);

  selectedSessionRef.current = selectedSessionId;

  const [planSaver] = useState(
    () =>
      new PlanModeSaver({
        save: (id, on) => manageSession(id, { action: 'plan_mode', on }),
        working: (id) => {
          const run = runStatesRef.current.find((s) => s.session === id);
          return isRunActive(run) || run?.phase === 'maintaining';
        },
        saved: (id, info) => {
          if (selectedSessionRef.current === id) {
            useSessionStore
              .getState()
              .setSessionInfo(info as SessionInfoResponse);
          }
        },
        failed: (msg) => useConnectionStore.getState().setBannerError(msg),
        isBusy: (err) => err instanceof ApiError && err.status === 409,
        epoch: getConnectionEpoch,
      }),
  );

  const activeProfile = selectedSessionId
    ? sessionInfo?.profile || newChatProfile
    : newChatProfile;
  const activeModel = selectedSessionId
    ? sessionInfo?.model || newModel
    : newModel;
  const activeFolder = selectedSessionId ? (sessionInfo?.folder ?? '') : newFolder;

  const activeRunState: RunSnapshot | null = useMemo(() => {
    if (!hostStatus || !selectedSessionId) return null;
    return hostStatus.states.find((s) => s.session === selectedSessionId) ?? null;
  }, [hostStatus, selectedSessionId]);

  const isBusy = isRunActive(activeRunState);
  const isCompacting = isRunCompacting(activeRunState);
  const readOnlyHost = approvalCeiling === 'read-only';
  const chatLockedReadOnly = Boolean(
    selectedSessionId && sessionInfo?.approval_locked,
  );
  const effectiveApprovalMode: ApprovalMode =
    readOnlyHost || chatLockedReadOnly ? 'read-only' : approvalMode;

  const currentDraftKey = selectedSessionId || 'new';
  const draftsByKey = useComposerStore((s) => s.draftsByKey);
  const queuedByKey = useComposerStore((s) => s.queuedByKey);
  const promptValue = draftsByKey[currentDraftKey] ?? '';
  const queuedPrompt = queuedByKey[currentDraftKey];

  const choosePlanMode = useCallback(
    (on: boolean) => {
      planChoicesRef.current += 1;
      useSessionStore.getState().setPlanMode(on);
      const sid = selectedSessionRef.current;
      if (sid && !useConnectionStore.getState().demoMode) {
        planSaver.choose(sid, on);
      }
    },
    [planSaver],
  );

  const chooseApprovalMode = useCallback((mode: ApprovalMode) => {
    useHostStatusStore.getState().setApprovalMode(mode);
    const sid = selectedSessionRef.current;
    if (sid && !useConnectionStore.getState().demoMode) {
      rememberApproval(sid, mode);
    }
  }, []);

  const togglePreview = useCallback(async () => {
    const ui = useUiStore.getState();
    if (!ui.previewBarOpen) {
      ui.setPreviewBarOpen(true);
      return;
    }
    ui.setPreviewBarOpen(false);
    ui.setPreviewUrl(null);
    ui.setPickingElement(false);
    await previewClose().catch(() => {});
  }, []);

  // Sync live theme to mounted MCP App iframes (`transport-core` #64)
  useEffect(() => {
    for (const item of mcpIframeMapRef.current.values()) {
      item.iframe?.contentWindow?.postMessage(
        { type: 'mcp_app_theme', theme },
        '*',
      );
    }
  }, [theme]);

  // Auto-pause ambient aura & sync document visibility
  useEffect(() => {
    const onHiddenSync = () => {
      document.documentElement.dataset.hidden = String(document.hidden);
    };
    onHiddenSync();
    document.addEventListener('visibilitychange', onHiddenSync);
    return () => document.removeEventListener('visibilitychange', onHiddenSync);
  }, []);

  // Focus search input when mobile drawer opens
  useEffect(() => {
    if (mobileDrawerOpen) {
      searchChatsRef.current?.focus();
    }
  }, [mobileDrawerOpen]);

  // --------------------------------------------------------------------------
  // Server-First Model Discovery Sync
  // --------------------------------------------------------------------------
  const syncModels = useCallback(
    async (opts?: {
      sessionId?: string | null;
      profileName?: string;
      pinnedModel?: string | null;
    }) => {
      if (useConnectionStore.getState().demoMode) return;
      const hs = useHostStatusStore.getState();
      const targetSession =
        opts?.sessionId !== undefined
          ? opts.sessionId
          : selectedSessionRef.current;
      const targetProfile =
        opts?.profileName ??
        (selectedSessionRef.current
          ? useSessionStore.getState().sessionInfo?.profile || hs.newChatProfile
          : hs.newChatProfile);
      const profileEntry = hs.profiles.find((p) => p.name === targetProfile);

      const stale = () =>
        selectedSessionRef.current !== (targetSession ?? null) ||
        (!targetSession &&
          opts?.profileName !== undefined &&
          useHostStatusStore.getState().newChatProfile !== targetProfile);

      try {
        const res = await getModels({
          session: targetSession,
          profile: targetSession ? undefined : targetProfile,
        });
        if (stale()) return;
        const resolved = resolveServerFirstModels({
          response: res,
          configuredFallback: profileEntry?.model,
          currentSelection: targetSession
            ? opts?.pinnedModel
            : useHostStatusStore.getState().newModel || null,
          pinnedSessionModel: targetSession ? opts?.pinnedModel : null,
        });
        useHostStatusStore.getState().setModels(resolved.models);
        useHostStatusStore.getState().setModelSource(resolved.source);
        if (!targetSession && resolved.selectedModel) {
          useHostStatusStore.getState().setNewModel(resolved.selectedModel);
        }
      } catch (err) {
        if (stale()) return;
        const resolved = resolveServerFirstModels({
          response: null,
          configuredFallback: profileEntry?.model,
          currentSelection: targetSession
            ? opts?.pinnedModel
            : useHostStatusStore.getState().newModel || null,
          pinnedSessionModel: targetSession ? opts?.pinnedModel : null,
          error: err instanceof Error ? err.message : 'Discovery failed',
        });
        useHostStatusStore.getState().setModels(resolved.models);
        useHostStatusStore.getState().setModelSource(resolved.source);
        if (!targetSession && resolved.selectedModel) {
          useHostStatusStore.getState().setNewModel(resolved.selectedModel);
        }
      }
    },
    [],
  );

  // --------------------------------------------------------------------------
  // Sessions List, Transcript History, Metadata, SWR Cache & Timeline Loaders
  // --------------------------------------------------------------------------
  const refreshSessionsList = useCallback(async (more = false) => {
    if (useConnectionStore.getState().demoMode) return;
    const { showArchivedList: arch, sessionSearch: search } =
      useSessionStore.getState();
    const asked = ++sessionsAskedRef.current;
    const list = `${arch}|${search}`;
    const shown =
      sessionsShownRef.current.list === list
        ? sessionsShownRef.current.count
        : 0;
    const wanted = more ? shown + 1 : shown;
    let found: SessionSummaryItem[] = [];
    let offset: number | null = 0;
    do {
      const page = await getSessions({
        offset,
        archived: arch,
        search,
      });
      found = [...found, ...(page.sessions ?? [])];
      offset = page.next_offset ?? null;
    } while (offset !== null && found.length < wanted);
    if (asked !== sessionsAskedRef.current) return;
    sessionsShownRef.current = { list, count: found.length };
    useSessionStore.getState().setNextSessionsOffset(offset);
    useSessionStore.getState().setSessions(found);
  }, []);

  const fetchHistoryAndMeta = useCallback(
    async (
      sessionId: string,
      opts?: {
        includeArchived?: boolean;
        older?: boolean;
        meta?: boolean;
        fresh?: boolean;
      },
    ) => {
      const ss = useSessionStore.getState();
      const includeArch = opts?.includeArchived ?? ss.includeArchivedMessages;
      const planChoices = planChoicesRef.current;
      const pagePromise = getSessionHistory(sessionId, {
        before: opts?.older ? ss.nextBeforeSeq : null,
        includeArchived: includeArch,
      });
      const metaPromise =
        opts?.meta !== false ? getSessionInfo(sessionId) : Promise.resolve(null);
      const timelinePromise = getTimeline(sessionId).catch(() => null);

      const [page, info, tl] = await Promise.all([
        pagePromise,
        metaPromise,
        timelinePromise,
      ]);
      if (selectedSessionRef.current !== sessionId) return null;

      let mergedEntries: TranscriptEntry[] = [];
      useSessionStore.getState().setEntries((prev) => {
        if (!opts?.older) {
          const firstSeq = page.entries?.[0]?.seq ?? -Infinity;
          const kept = opts?.fresh ? [] : prev.filter((e) => e.seq < firstSeq);
          const map = new Map(kept.map((e) => [e.seq, e]));
          for (const e of page.entries ?? []) map.set(e.seq, e);
          mergedEntries = [...map.values()].sort((a, b) => a.seq - b.seq);
          return mergedEntries;
        }
        const map = new Map(prev.map((e) => [e.seq, e]));
        for (const e of page.entries ?? []) map.set(e.seq, e);
        mergedEntries = [...map.values()].sort((a, b) => a.seq - b.seq);
        return mergedEntries;
      });
      const nextBefore = page.next_before ?? null;
      if (
        opts?.older ||
        opts?.fresh ||
        useSessionStore.getState().nextBeforeSeq === null
      ) {
        useSessionStore.getState().setNextBeforeSeq(nextBefore);
      }

      if (info) {
        useSessionStore.getState().setSessionInfo(info);
        const sent = planSentRef.current;
        if (sent.session === sessionId && Date.now() - sent.at < 3000) {
          useSessionStore.getState().setPlanMode(sent.on);
        } else if (planChoices === planChoicesRef.current) {
          useSessionStore
            .getState()
            .setPlanMode(planSaver.pending(sessionId) ?? Boolean(info.plan_mode));
        }
        if (info.draft) {
          useComposerStore.getState().setDraftsByKey((prev) =>
            sessionId in prev ? prev : { ...prev, [sessionId]: info.draft! },
          );
        }
        if (info.draft_too_large) {
          useConnectionStore
            .getState()
            .setBannerError(
              'The saved composer draft exceeds the browser limit. Recover it on the host CLI.',
            );
        }
      }

      if (tl && Array.isArray(tl.turns)) {
        useSessionStore.getState().setTimelineTurns(tl.turns);
        useSessionStore
          .getState()
          .setSelectedTurnIndex(Math.max(0, tl.turns.length - 1));
      }

      if (!includeArch && !opts?.older) {
        putCachedSession({
          sessionId,
          info: info ?? useSessionStore.getState().sessionInfo,
          entries: mergedEntries,
          nextBefore,
          turns: tl?.turns ?? useSessionStore.getState().timelineTurns,
          updatedAt: Date.now(),
        });
      }
      return info;
    },
    [planSaver],
  );

  const loadMcpWidgets = useCallback(async () => {
    if (useConnectionStore.getState().demoMode) return;
    try {
      const data = await getMcpApps();
      const apps = Array.isArray(data?.apps) ? data.apps : [];
      if (apps.length === 0) {
        useSessionStore.getState().setMountedMcpApps([]);
        return;
      }
      const hydrated: MountedMcpApp[] = await Promise.all(
        apps.map(async (desc) => {
          const res = await getMcpAppResource(desc.server, desc.uri).catch(
            () => ({ contents: [] }),
          );
          const first = res.contents?.[0] ?? {};
          const text = typeof first.text === 'string' ? first.text : '';
          let payloadBody: Record<string, unknown> = {
            kind: 'html',
            html: text,
          };
          if (
            desc.kind === 'json' ||
            String(first.mime_type || '').includes('mcp-app+json')
          ) {
            try {
              payloadBody = { kind: 'json', data: JSON.parse(text) };
            } catch {
              payloadBody = { kind: 'text', text };
            }
          }
          return {
            desc,
            renderPayload: {
              type: 'mcp_app_render',
              server: desc.server,
              uri: desc.uri,
              theme: themeRef.current,
              defaultTool: desc.tools?.[0] || '',
              ...payloadBody,
            },
          };
        }),
      );
      useSessionStore.getState().setMountedMcpApps(hydrated);
    } catch {
      useSessionStore.getState().setMountedMcpApps([]);
    }
  }, []);

  const openSession = useCallback(
    async (sessionId: string | null) => {
      useUiStore.getState().setMobileDrawerOpen(false);
      useUiStore.getState().setChatOptionsOpen(false);
      const switching = selectedSessionRef.current !== sessionId;
      selectedSessionRef.current = sessionId;
      useSessionStore.getState().setSelectedSessionId(sessionId);

      openSessionAbortRef.current?.abort();
      openSessionAbortRef.current = new AbortController();

      if (switching) {
        // 0ms SWR cache hydration when switching to a cached session
        const memHit =
          sessionId && !useSessionStore.getState().includeArchivedMessages
            ? getMemoryCachedSession(sessionId)
            : null;
        if (memHit) {
          useSessionStore.getState().setSessionInfo(memHit.info);
          useSessionStore.getState().setEntries(memHit.entries);
          useSessionStore.getState().setTimelineTurns(memHit.turns);
          useSessionStore
            .getState()
            .setSelectedTurnIndex(Math.max(0, memHit.turns.length - 1));
          useSessionStore.getState().setNextBeforeSeq(memHit.nextBefore);
        } else {
          useSessionStore.getState().setSessionInfo(null);
          useSessionStore.getState().setEntries([]);
          useSessionStore.getState().setTimelineTurns([]);
          useSessionStore.getState().setSelectedTurnIndex(0);
          useSessionStore.getState().setNextBeforeSeq(null);
        }
        useSessionStore.getState().setSelectedWorktreeId(null);
        useUiStore.getState().setAgentsCcOpen(false);
        followEndRef.current = true;
        keepFromEndRef.current = null;
        useHostStatusStore.getState().setApprovalMode((current) =>
          clampApproval(
            (sessionId && savedApproval(sessionId)) ||
              clampApproval(defaultApprovalRef.current, current),
            useHostStatusStore.getState().approvalCeiling,
          ),
        );
      }
      historySyncKeyRef.current = '';
      metaSyncKeyRef.current = '';
      useComposerStore.getState().setInlineSuggestions([]);

      if (!sessionId) {
        if (switching) useSessionStore.getState().setPlanMode(false);
        await syncModels({
          sessionId: null,
          profileName: useHostStatusStore.getState().newChatProfile,
        });
        queueMicrotask(() => promptRef.current?.focus());
        return;
      }

      if (useConnectionStore.getState().demoMode) return;

      // Also attempt fast IndexedDB warm hit if memory LRU missed
      if (
        switching &&
        !getMemoryCachedSession(sessionId) &&
        !useSessionStore.getState().includeArchivedMessages
      ) {
        void getCachedSession(sessionId).then((idbHit) => {
          if (
            idbHit &&
            selectedSessionRef.current === sessionId &&
            useSessionStore.getState().entries.length === 0
          ) {
            useSessionStore.getState().setSessionInfo(idbHit.info);
            useSessionStore.getState().setEntries(idbHit.entries);
            useSessionStore.getState().setTimelineTurns(idbHit.turns);
            useSessionStore
              .getState()
              .setSelectedTurnIndex(Math.max(0, idbHit.turns.length - 1));
            useSessionStore.getState().setNextBeforeSeq(idbHit.nextBefore);
          }
        });
      }

      try {
        const info = await fetchHistoryAndMeta(sessionId, {
          meta: true,
          fresh: switching,
        });
        if (!info || selectedSessionRef.current !== sessionId) return;
        await syncModels({
          sessionId,
          profileName: info.profile,
          pinnedModel: info.model,
        });
        void loadMcpWidgets();
      } catch (err) {
        useConnectionStore
          .getState()
          .setBannerError(
            err instanceof Error ? err.message : 'Could not open chat',
          );
      }
    },
    [syncModels, fetchHistoryAndMeta, loadMcpWidgets],
  );

  const openSessionRef = useRef(openSession);
  openSessionRef.current = openSession;

  // --------------------------------------------------------------------------
  // Host Status Application (SSE Full Snapshots, Typed Deltas & Poll)
  // --------------------------------------------------------------------------
  const notifyDesktopActivity = useCallback(
    (result: HostStatusResponse) => {
      if (!desktop) return;
      const waiting =
        (result.states ?? []).filter((s) => Boolean(s.approval)).length +
        (result.subagent_approvals?.length ?? 0) +
        (result.mcp_app_approvals?.length ?? 0);
      const working = new Set(
        (result.states ?? []).filter(isRunActive).map((s) => s.run_id),
      );
      const finished = [...workingRunsRef.current].some(
        (id) => !working.has(id),
      );
      workingRunsRef.current = working;
      if (finished || waiting !== toldWaitingRef.current) {
        toldWaitingRef.current = waiting;
        if (finished) playStudioSound('complete');
        void pageActivity(waiting, finished, {
          working: working.size > 0,
        }).catch(() => {});
      }
    },
    [desktop],
  );

  const applyStatusSnapshot = useCallback(
    async (result: HostStatusResponse) => {
      statusAppliedRef.current += 1;
      useHostStatusStore.getState().applyCeilingFromStatus(result);
      syncStreamFromStatus(result);
      runStatesRef.current = result.states ?? [];
      void planSaver.flush();
      useConnectionStore
        .getState()
        .setBannerError((prev) => (prev?.endsWith(OFFLINE_NOTE) ? null : prev));

      notifyDesktopActivity(result);

      const allRunsKey = (result.states ?? [])
        .map((s) => `${s.run_id ?? ''}:${s.phase}`)
        .join('|');
      if (allRunsKey !== runsKeyRef.current) {
        runsKeyRef.current = allRunsKey;
        void refreshSessionsList(false).catch(() => {});
      }

      const sid = selectedSessionRef.current;
      if (sid) {
        const s = (result.states ?? []).find((st) => st.session === sid);
        const hKey = [
          s?.run_id ?? '',
          s?.phase ?? '',
          s?.notices?.length ?? 0,
          s?.transcript_version ?? 0,
          sid,
        ].join('|');
        const mKey = [
          s?.run_id ?? '',
          s?.phase ?? '',
          s?.transcript_version ?? 0,
          sid,
        ].join('|');
        if (hKey !== historySyncKeyRef.current) {
          const needMeta = mKey !== metaSyncKeyRef.current;
          historySyncKeyRef.current = hKey;
          metaSyncKeyRef.current = mKey;
          await fetchHistoryAndMeta(sid, { meta: needMeta }).catch(() => {});
        }

        const activeWorktrees = (result.subagents ?? []).filter(
          (sa) =>
            sa.parent_id === sid &&
            sa.isolation === 'worktree' &&
            isSubagentLive(sa.status),
        );
        if (activeWorktrees.length > 0) {
          void getWorktrees(sid)
            .then((wt) => {
              const map: Record<string, WorktreeSummary['changes']> = {};
              for (const item of wt.worktrees ?? []) {
                map[item.session_id] = item.changes;
              }
              useSessionStore.getState().setWorktreeCounts(map);
            })
            .catch(() => {});
        }
      }
    },
    [notifyDesktopActivity, planSaver, refreshSessionsList, fetchHistoryAndMeta],
  );

  const refreshStatus = useCallback(
    async (wanted?: (snap: HostStatusResponse) => boolean) => {
      const applied = statusAppliedRef.current;
      const snap = await getStatus();
      if (wanted && !wanted(snap)) return false;
      if (applied === statusAppliedRef.current) await applyStatusSnapshot(snap);
      return true;
    },
    [applyStatusSnapshot],
  );

  // Stable refs so SSE stream NEVER reconnects on search/filter/pagination!
  const applyStatusRef = useRef(applyStatusSnapshot);
  applyStatusRef.current = applyStatusSnapshot;
  const refreshStatusRef = useRef(refreshStatus);
  refreshStatusRef.current = refreshStatus;
  const fetchHistoryRef = useRef(fetchHistoryAndMeta);
  fetchHistoryRef.current = fetchHistoryAndMeta;
  const refreshSessionsRef = useRef(refreshSessionsList);
  refreshSessionsRef.current = refreshSessionsList;
  const notifyDesktopRef = useRef(notifyDesktopActivity);
  notifyDesktopRef.current = notifyDesktopActivity;

  // --------------------------------------------------------------------------
  // Connect / Disconnect / Rich Demo Mode
  // --------------------------------------------------------------------------
  const connectWithToken = useCallback(
    async (tokenValue: string, remember: boolean) => {
      const epoch = setAuthToken(tokenValue);
      useConnectionStore.getState().setConnecting(true);
      useConnectionStore.getState().setBannerError(null);
      try {
        const [statusRes, profilesRes, commandsRes] = await Promise.all([
          getStatus(),
          getProfiles(),
          getCommands().catch(() => ({ commands: [] })),
        ]);
        if (epoch !== getConnectionEpoch()) return;

        if (tokenValue !== 'gateway') {
          rememberToken(remember ? tokenValue : '');
        }
        useConnectionStore.getState().setDemoMode(false);
        useConnectionStore.getState().setGatewayStateText(null);
        useConnectionStore.getState().setGatewayPaused(false);

        const hs = useHostStatusStore.getState();
        hs.setProfiles(profilesRes.profiles ?? []);
        const defProf =
          profilesRes.default_profile ||
          profilesRes.profiles?.[0]?.name ||
          'local';
        hs.setDefaultProfile(defProf);
        hs.setNewChatProfile(defProf);
        hs.setNewModel('');
        hs.setNewOverrides({});
        hs.setRemoteCommands(commandsRes.commands ?? []);

        const initialApproval: ApprovalMode = statusRes.approval_locked
          ? 'read-only'
          : desktop
            ? 'ask'
            : statusRes.approval_mode || 'ask';
        defaultApprovalRef.current = initialApproval;
        hs.setApprovalMode(initialApproval);

        await applyStatusSnapshot(statusRes);
        await refreshSessionsList(false);

        useConnectionStore.getState().setConnected(true);
        const latestSession = statusRes.states?.at(-1)?.session ?? null;
        const saved = latestSession && savedApproval(latestSession);
        if (saved) {
          useHostStatusStore
            .getState()
            .setApprovalMode(
              clampApproval(saved, useHostStatusStore.getState().approvalCeiling),
            );
        }
        await openSession(latestSession);
      } catch (err) {
        if (epoch !== getConnectionEpoch()) return;
        const msg =
          err instanceof Error ? err.message : 'Could not connect to host';
        setAuthToken('');
        if (remember && /token/i.test(msg)) {
          rememberToken('');
        }
        useConnectionStore.getState().setConnected(false);
        useConnectionStore.getState().setBannerError(msg);
      } finally {
        useConnectionStore.getState().setConnecting(false);
      }
    },
    [desktop, applyStatusSnapshot, openSession, refreshSessionsList],
  );

  const handleDisconnect = useCallback(() => {
    const isGw = useConnectionStore.getState().gatewayMode;
    setAuthToken(isGw ? 'gateway' : '');
    rememberToken('');
    selectedSessionRef.current = null;
    postingRef.current.clear();
    planSaver.clear();
    mcpApprovalFramesRef.current.clear();
    runStatesRef.current = [];
    workingRunsRef.current = new Set();
    toldWaitingRef.current = null;
    clearSessionCache();
    useStreamStore.getState().clearAll();
    useConnectionStore.getState().resetOnDisconnect(isGw);
    useHostStatusStore.getState().resetOnDisconnect();
    useSessionStore.getState().resetOnDisconnect();
    useComposerStore.getState().resetOnDisconnect();
    useUiStore.getState().resetOnDisconnect();
  }, [planSaver]);

  const enterDemoStudio = useCallback(() => {
    useConnectionStore.getState().setDemoMode(true);
    useConnectionStore.getState().setConnected(true);
    useConnectionStore.getState().setConnecting(false);
    useConnectionStore.getState().setBannerError(null);
    useConnectionStore.getState().setSseLive(true);

    const demoProfiles: ProfileEntry[] = [
      {
        name: 'local',
        model: 'Qwen/Qwen3-Coder-32B',
        api: 'openai',
        endpoint: '127.0.0.1:8080',
      },
      {
        name: 'anthropic',
        model: 'claude-sonnet-4-5',
        api: 'anthropic',
        endpoint: 'api.anthropic.com',
      },
    ];
    const demoModels: ModelCatalogEntry[] = [
      { id: 'Qwen/Qwen3-Coder-32B', context_window: 131072 },
      { id: 'claude-sonnet-4-5', context_window: 200000 },
      { id: 'gemini-2.5-pro', context_window: 1048576 },
    ];
    const hs = useHostStatusStore.getState();
    hs.setWorkspacePath('~/workspace/buildog');
    hs.setProfiles(demoProfiles);
    hs.setDefaultProfile('local');
    hs.setNewChatProfile('local');
    hs.setModels(demoModels);
    hs.setModelSource('server');
    hs.setNewModel(demoModels[0].id);
    hs.setApprovalCeiling('trust');
    hs.setApprovalMode('ask');
    hs.setRemoteCommands([
      {
        name: '/plan',
        usage: '/plan [on|off|execute]',
        summary: 'Toggle read-only planning mode or execute an approved plan',
        options: [],
      },
      {
        name: '/review',
        usage: '/review --panel',
        summary: 'Run multi-model consensus code review across workspace diff',
        options: [],
      },
      {
        name: '/compact',
        usage: '/compact',
        summary: 'Summarize older conversation turns while preserving pinned invariants',
        options: [],
      },
      {
        name: '/memory',
        usage: '/memory',
        summary: 'Inspect, pin, or consolidate project-scoped memories',
        options: [],
      },
    ]);
    hs.setHostStatus({
      workspace: '~/workspace/buildog',
      approval_mode: 'ask',
      approval_ceiling: 'trust',
      states: [
        {
          session: 'sess-demo-1',
          run_id: 'demo-run-1',
          phase: 'complete',
          usage: {
            prompt_tokens: 46200,
            completion_tokens: 1840,
            cached_tokens: 34800,
            tok_per_sec: 84.6,
          },
          context: {
            conversation: 32400,
            images: 1800,
            overhead: 6400,
            reserved_output: 8192,
            window: 131072,
            compact_at_percent: 80,
            calibrated: true,
          },
        },
      ],
      subagent_slots: [{ in_use: 2, limit: 4, queued: 0 }],
      subagents: [
        {
          session_id: 'sa-1',
          parent_id: 'sess-demo-1',
          role: 'implementer',
          isolation: 'worktree',
          description: 'Implement typed delta SSE hub',
          status: 'running',
          activity: 'Running cargo test -p builder-remote-protocol',
          actions: 14,
          elapsed_ms: 18400,
          wait_elapsed_ms: 600,
          slot_in_use: 2,
          slot_limit: 4,
          context_used: 38200,
          context_window: 131072,
          total_tokens: 44100,
          model: 'Qwen/Qwen3-Coder-32B',
        },
        {
          session_id: 'sa-2',
          parent_id: 'sess-demo-1',
          role: 'reviewer',
          isolation: 'shared',
          description: 'Audit OKLCH contrast & XSS boundaries',
          status: 'complete',
          actions: 7,
          elapsed_ms: 9200,
          wait_elapsed_ms: 1400,
          slot_in_use: 2,
          slot_limit: 4,
          context_used: 19400,
          context_window: 131072,
          total_tokens: 22800,
          model: 'claude-sonnet-4-5',
        },
      ],
    });

    const ss = useSessionStore.getState();
    ss.setSessions([
      {
        id: 'sess-demo-1',
        title: 'Anodized Obsidian Studio & 120fps Engine',
        profile: 'local',
        folder: 'web',
      },
      {
        id: 'sess-demo-2',
        title: 'Typed Delta SSE & SQLite WAL Pool',
        profile: 'local',
        folder: 'src/remote',
      },
      {
        id: 'sess-demo-3',
        title: 'Tauri 2 Live Preview & React 19 Picker',
        profile: 'anthropic',
        folder: 'desktop',
      },
    ]);
    ss.setSelectedSessionId('sess-demo-1');
    ss.setSessionInfo({
      id: 'sess-demo-1',
      title: 'Anodized Obsidian Studio & 120fps Engine',
      profile: 'local',
      model: 'Qwen/Qwen3-Coder-32B',
      folder: 'web',
      tip: 3,
      overrides: [],
      context: {
        conversation: 32400,
        images: 1800,
        overhead: 6400,
        reserved_output: 8192,
        window: 131072,
        compact_at_percent: 80,
        calibrated: true,
      },
    });
    ss.setEntries([
      {
        seq: 1,
        active: true,
        message: {
          role: 'user',
          content:
            'Upgrade Mission Control to our 120fps Zustand + rAF streaming architecture with Shiki JS syntax highlighting, OKLCH Ceramic/Obsidian tokens, and multi-model consensus diff badges.',
        },
      },
      {
        seq: 2,
        active: true,
        message: {
          role: 'assistant',
          reasoning:
            'Split 5,363-LOC MissionControlApp into 5 atomic Zustand slices + rAF delta buffer. Verified zero-WASM Shiki JS regex engine with lazy language chunks and OKLCH WCAG AA contrast >= 4.5:1 across both Dark and Light themes.',
          content: [
            'The Studio engine upgrade is live across the open-canvas transcript, Flight-Deck composer, and Inspector drawer.',
            '',
            '| Subsystem | Architecture | Latency |',
            '| --- | --- | --- |',
            '| State & Streaming | 5 Zustand slices + `rAF` coalescer | 120fps isolated |',
            '| Syntax & Diffs | Shiki JS regex + Myers intra-line | 0ms theme swap |',
            '| Session Switching | LRU + IndexedDB SWR + hover prefetch | 0ms warm switch |',
            '',
            '```typescript',
            'export function ingestStreamDelta(evt: SseDeltaEvent): void {',
            '  const entry = getMutable(evt.session);',
            '  entry[evt.field] = evt.reset ? (evt.append ?? "") : `${entry[evt.field]}${evt.append ?? ""}`;',
            '  scheduleFlush(); // Single rAF commit -> only <LiveStreamingCard /> re-renders',
            '}',
            '```',
            '',
            '### Multi-Model `/review --panel` Consensus',
            '- [PASS 3/3] `web/src/components/ui/SearchableCombobox.tsx:12` — Keyboard focus & ARIA roles verified across Chromium and WebKit.',
            '- [WARN 1/3] `src/remote/catalog/queries.rs:196` — Confirm 3s discovery timeout caches error responses briefly on offline LAN.',
          ].join('\n'),
          tool_calls: [
            {
              id: 'demo-edit-1',
              type: 'function',
              function: {
                name: 'edit_file',
                arguments: JSON.stringify({
                  path: 'src/remote/catalog/queries.rs',
                  old_text:
                    '    // Legacy static config model list\n    let catalog = load_config_models(profile);',
                  new_text:
                    '    // Server-first live discovery via Endpoint::discover_models()\n    let catalog = Endpoint::new(profile)?.discover_models().await;',
                }),
              },
            },
          ],
        },
      },
      {
        seq: 3,
        active: true,
        tool_outcome: 'ok',
        message: {
          role: 'tool',
          tool_call_id: 'demo-edit-1',
          content: 'Applied edit cleanly to src/remote/catalog/queries.rs (+2 -2)',
        },
      },
    ]);
    ss.setTimelineTurns([
      {
        turn_index: 1,
        user_seq: 1,
        end_seq: 2,
        label: '120fps Engine & OKLCH Upgrade',
        tokens: {
          system_tools: 6400,
          file_reads: 14200,
          reasoning: 3100,
          output: 1840,
          total: 25540,
        },
      },
      {
        turn_index: 2,
        user_seq: 2,
        end_seq: 3,
        label: 'Consensus Diff & Slot HUD',
        tokens: {
          system_tools: 6400,
          file_reads: 18900,
          reasoning: 4200,
          output: 2650,
          total: 32150,
        },
      },
    ]);
    ss.setSelectedTurnIndex(1);

    useUiStore.getState().setInspectorOpen(true);
    useUiStore.getState().setInspectorTab('changes');
  }, []);

  // Bootstrap once on mount
  const bootstrappedRef = useRef(false);
  const bootstrapFnsRef = useRef({ connectWithToken, enterDemoStudio });
  bootstrapFnsRef.current = { connectWithToken, enterDemoStudio };

  useEffect(() => {
    if (bootstrappedRef.current) return;
    bootstrappedRef.current = true;
    const initialEpoch = getConnectionEpoch();

    void (async () => {
      if (typeof window !== 'undefined') {
        const params = new URLSearchParams(window.location.search);
        if (params.get('demo') === '1') {
          bootstrapFnsRef.current.enterDemoStudio();
          return;
        }
      }

      const dToken = getDesktopToken();
      if (dToken) {
        await bootstrapFnsRef.current.connectWithToken(dToken, false);
        return;
      }

      try {
        const gw = await getGatewayStatus();
        if (getConnectionEpoch() !== initialEpoch) return;
        if (gw) {
          useConnectionStore.getState().setGatewayMode(true);
          if (gw.connected) {
            await bootstrapFnsRef.current.connectWithToken('gateway', false);
          } else {
            const devName = gw.device?.name;
            useConnectionStore
              .getState()
              .setGatewayStateText(
                gw.paired
                  ? `${devName || 'Your computer'} is offline. Start Buildog there, or generate a fresh pairing command.`
                  : 'Buildog is waiting for a computer.',
              );
            useConnectionStore.getState().setConnecting(false);
          }
          return;
        }
      } catch (err) {
        if (getConnectionEpoch() !== initialEpoch) return;
        if (err instanceof ApiError && Boolean(err.body?.gateway)) {
          useConnectionStore.getState().setGatewayMode(true);
          useConnectionStore
            .getState()
            .setGatewayStateText('Buildog is waiting for a computer.');
          useConnectionStore.getState().setBannerError(err.message);
          useConnectionStore.getState().setConnecting(false);
          return;
        }
      }

      if (getConnectionEpoch() !== initialEpoch) return;
      const remembered = savedToken();
      if (remembered) {
        await bootstrapFnsRef.current.connectWithToken(remembered, true);
      } else {
        useConnectionStore.getState().setConnecting(false);
      }
    })();
  }, []);

  // Gateway offline polling
  useEffect(() => {
    if (!gatewayMode || connected || gatewayPaused) return;
    const timer = setInterval(async () => {
      if (document.hidden) return;
      try {
        const gw = await getGatewayStatus();
        if (gw?.connected) {
          await connectWithToken('gateway', false);
        } else if (gw) {
          const devName = gw.device?.name;
          useConnectionStore
            .getState()
            .setGatewayStateText(
              gw.paired
                ? `${devName || 'Your computer'} is offline. Start Buildog there, or generate a fresh pairing command.`
                : 'Buildog is waiting for a computer.',
            );
        }
      } catch {
        // Retry on next tick
      }
    }, 1500);
    return () => clearInterval(timer);
  }, [gatewayMode, connected, gatewayPaused, connectWithToken]);

  // --------------------------------------------------------------------------
  // Live Typed Delta SSE Stream (ZERO reconnect on search/filter/pagination!)
  // --------------------------------------------------------------------------
  useEffect(() => {
    if (!connected || demoMode) return;
    let liveFlag = false;
    const sub = connectEventStream({
      onStatus: (snap) => {
        void applyStatusRef.current(snap);
      },
      onDelta: (delta) => {
        ingestStreamDelta(delta);
      },
      onRunState: (evt) => {
        statusAppliedRef.current += 1;
        const merged = useHostStatusStore.getState().mergeRunStateEvent(evt);
        ingestStreamTelemetry(
          evt.session,
          evt.state.phase,
          evt.state.usage?.tok_per_sec,
        );
        if (merged) {
          runStatesRef.current = merged.states ?? [];
          void planSaver.flush();
          notifyDesktopRef.current(merged);
          const allRunsKey = (merged.states ?? [])
            .map((s) => `${s.run_id ?? ''}:${s.phase}`)
            .join('|');
          if (allRunsKey !== runsKeyRef.current) {
            runsKeyRef.current = allRunsKey;
            void refreshSessionsRef.current(false).catch(() => {});
          }
          if (
            evt.session &&
            evt.session === selectedSessionRef.current &&
            (evt.state.phase === 'complete' ||
              evt.state.phase === 'paused' ||
              evt.state.phase === 'failed')
          ) {
            void fetchHistoryRef.current(evt.session, { meta: true }).catch(
              () => {},
            );
          }
        }
      },
      onTranscriptDirty: (dirty) => {
        if (dirty.session && dirty.session === selectedSessionRef.current) {
          void fetchHistoryRef.current(dirty.session, { meta: true }).catch(
            () => {},
          );
        }
      },
      onNotice: (evt) => {
        useHostStatusStore.getState().mergeNoticeEvent(evt);
      },
      onSubagents: (evt) => {
        const merged = useHostStatusStore.getState().mergeSubagentsEvent(evt);
        if (merged) notifyDesktopRef.current(merged);
      },
      onStreamStateChange: (isLive) => {
        liveFlag = isLive;
        useConnectionStore.getState().setSseLive(isLive);
      },
    });

    const pollTimer = setInterval(() => {
      if (!liveFlag && !document.hidden) {
        void refreshStatusRef.current().catch((err) => {
          useConnectionStore
            .getState()
            .setBannerError(
              `${errorText(err, 'Status check failed')} · ${OFFLINE_NOTE}`,
            );
        });
      }
    }, 1200);

    return () => {
      sub.close();
      clearInterval(pollTimer);
    };
  }, [connected, demoMode, planSaver]);

  // Reload sessions list on search or archived filter (decoupled from SSE!)
  useEffect(() => {
    if (!connected || demoMode) return;
    const timer = setTimeout(
      () => {
        void refreshSessionsList(false).catch(() => {});
      },
      sessionSearch ? 180 : 0,
    );
    return () => clearTimeout(timer);
  }, [connected, demoMode, showArchivedList, sessionSearch, refreshSessionsList]);

  // Reload transcript when archived-messages checkbox toggles
  useEffect(() => {
    if (!connected || demoMode || !selectedSessionId) return;
    void fetchHistoryAndMeta(selectedSessionId, {
      includeArchived: includeArchivedMessages,
      meta: false,
      fresh: true,
    });
  }, [includeArchivedMessages]);

  // Resync when tab returns to foreground
  useEffect(() => {
    const onVisible = () => {
      if (
        !useConnectionStore.getState().connected ||
        useConnectionStore.getState().demoMode ||
        document.hidden
      ) {
        return;
      }
      const sid = selectedSessionRef.current;
      if (sid) void fetchHistoryRef.current(sid, { meta: true }).catch(() => {});
      void refreshSessionsRef.current(false).catch(() => {});
    };
    document.addEventListener('visibilitychange', onVisible);
    return () => document.removeEventListener('visibilitychange', onVisible);
  }, []);

  const loadOlderMessages = useCallback(async () => {
    const view = conversationRef.current;
    const sid = selectedSessionRef.current;
    if (!sid) return;
    followEndRef.current = false;
    keepFromEndRef.current = view ? view.scrollHeight - view.scrollTop : null;
    try {
      await fetchHistoryAndMeta(sid, { older: true, meta: false });
    } catch (err) {
      keepFromEndRef.current = null;
      useConnectionStore
        .getState()
        .setBannerError(errorText(err, 'Could not load earlier messages'));
    }
  }, [fetchHistoryAndMeta]);

  // --------------------------------------------------------------------------
  // Run Execution (Fixes In-Flight Attachment/Comment/Image Wipe Race!)
  // --------------------------------------------------------------------------
  const executeRun = useCallback(
    async (
      operation: RunOperation,
      opts?: {
        autoExecute?: boolean;
        overridePrompt?: string;
        leavePlan?: boolean;
        composerText?: string;
      },
    ) => {
      const sid = selectedSessionRef.current;
      const key = sid || 'new';
      const ss = useSessionStore.getState();
      const cs = useComposerStore.getState();
      const hs = useHostStatusStore.getState();

      if (postingRef.current.has(key) || ss.sessionInfo?.archived) return;

      const epoch = getConnectionEpoch();
      const requestId = createRequestId();
      const sendsMessage = operation.action === 'message';
      const rawSubmitted =
        sendsMessage && typeof operation.prompt === 'string'
          ? operation.prompt
          : (opts?.overridePrompt ?? cs.draftsByKey[key] ?? '');

      const comments = sendsMessage ? (cs.commentsByKey[key] ?? []) : [];
      const imagesSnapshot = sendsMessage ? (cs.imagesByKey[key] ?? []) : [];
      const attachmentsSnapshot = sendsMessage
        ? (cs.attachmentsByKey[key] ?? [])
        : [];
      const attachedTextBlock = formatAttachedCommentsBlock(comments);
      const effectiveOperation: RunOperation =
        sendsMessage && attachedTextBlock
          ? {
              action: 'message',
              prompt: [rawSubmitted.trim() && rawSubmitted, attachedTextBlock]
                .filter(Boolean)
                .join('\n\n'),
            }
          : operation;

      if (effectiveOperation.action === 'message') {
        const byteLen = new Blob([effectiveOperation.prompt]).size;
        if (byteLen > 65536) {
          useConnectionStore
            .getState()
            .setBannerError(
              `Message is ${byteLen.toLocaleString()} bytes (limit: 65,536). Shorten it before sending.`,
            );
          return;
        }
      }

      if (isCompacting && operation.action === 'message') {
        if (!rawSubmitted.trim()) return;
        cs.setQueuedByKey((prev) => ({ ...prev, [key]: rawSubmitted }));
        return;
      }
      if (isBusy) return;

      if (sendsMessage && rawSubmitted.trim()) {
        cs.pushPromptHistory(rawSubmitted);
        playStudioSound('send');
      }

      if (useConnectionStore.getState().demoMode) {
        if (effectiveOperation.action === 'message') {
          const baseSeq = (ss.entries.at(-1)?.seq ?? 0) + 1;
          ss.setEntries((prev) => [
            ...prev,
            {
              seq: baseSeq,
              active: true,
              message: { role: 'user', content: effectiveOperation.prompt },
            },
            {
              seq: baseSeq + 1,
              active: true,
              message: {
                role: 'assistant',
                content: `Executed on **${activeProfile}** (\`${activeModel}\`).`,
              },
            },
          ]);
          cs.updateDraft(key, '');
          cs.setCommentsByKey((prev) => ({ ...prev, [key]: [] }));
          cs.setImagesByKey((prev) => ({ ...prev, [key]: [] }));
          cs.updateAttachments(key, () => []);
        }
        return;
      }

      const wasQueuedSend =
        operation.action === 'message' &&
        cs.queuedByKey[key]?.trim() === rawSubmitted.trim();

      // Snapshot exact submitted IDs so in-flight additions are NEVER wiped!
      const submittedCommentIds = new Set(comments.map((c) => c.id));
      const submittedImageIds = new Set(imagesSnapshot.map((i) => i.id));
      const submittedAttachmentSet = new Set(attachmentsSnapshot);

      postingRef.current.add(key);
      cs.setPostingKey(key, true);
      cs.setInlineSuggestions([]);
      useConnectionStore.getState().setBannerError(null);

      try {
        await planSaver.flush();
        if (epoch !== getConnectionEpoch()) return;
        const planToSend =
          opts?.autoExecute || opts?.leavePlan
            ? false
            : sid
              ? planSaver.pending(sid)
              : ss.planMode;
        if (sid) planSaver.sent(sid);
        const overrides = Object.entries(hs.newOverrides).map(
          ([name, value]) => `${name}=${value}`,
        );

        const res = await startRun({
          request_id: requestId,
          session: sid,
          profile: sid ? null : hs.newChatProfile,
          workspace: sid ? null : hs.newFolder,
          approval: effectiveApprovalMode,
          operation: effectiveOperation,
          ...(!sid && hs.newModel ? { model: hs.newModel } : {}),
          ...(!sid && overrides.length > 0 ? { overrides } : {}),
          ...(planToSend !== undefined ? { plan_mode: planToSend } : {}),
          ...(opts?.autoExecute ? { auto_execute: true } : {}),
          ...(sendsMessage && attachmentsSnapshot.length > 0
            ? { attachments: [...attachmentsSnapshot] }
            : {}),
          ...(sendsMessage && imagesSnapshot.length > 0
            ? {
                inline_images: imagesSnapshot.map(({ name, data }) => ({
                  name,
                  data,
                })),
              }
            : {}),
        });

        // Clear ONLY what was submitted — preserve any in-flight user edits/additions!
        if (sendsMessage) {
          useComposerStore.getState().setDraftsByKey((prev) => {
            const sent = opts?.composerText ?? rawSubmitted;
            if ((prev[key] ?? '').trim() !== sent.trim()) return prev;
            const copy = { ...prev };
            delete copy[key];
            return copy;
          });
          if (submittedCommentIds.size > 0) {
            useComposerStore.getState().setCommentsByKey((prev) => {
              const remaining = (prev[key] ?? []).filter(
                (c) => !submittedCommentIds.has(c.id),
              );
              const copy = { ...prev };
              if (remaining.length === 0) delete copy[key];
              else copy[key] = remaining;
              return copy;
            });
          }
          if (submittedImageIds.size > 0) {
            useComposerStore.getState().setImagesByKey((prev) => {
              const remaining = (prev[key] ?? []).filter(
                (img) => !submittedImageIds.has(img.id),
              );
              return { ...prev, [key]: remaining };
            });
          }
          if (submittedAttachmentSet.size > 0) {
            useComposerStore
              .getState()
              .updateAttachments(key, (prev) =>
                prev.filter((p) => !submittedAttachmentSet.has(p)),
              );
          }
        }
        if (wasQueuedSend) {
          useComposerStore.getState().setQueuedByKey((prev) => {
            if ((prev[key] ?? '').trim() !== rawSubmitted.trim()) return prev;
            const copy = { ...prev };
            delete copy[key];
            return copy;
          });
        }

        if (res.session) {
          rememberApproval(res.session, hs.approvalMode);
          if (planToSend !== undefined) {
            planSentRef.current = {
              session: res.session,
              on: planToSend,
              at: Date.now(),
            };
          }
        }
        if (!sid) hs.setNewOverrides({});
        followEndRef.current = true;
        if (selectedSessionRef.current === sid && res.session) {
          await openSession(res.session);
        }
        await refreshSessionsList(false);
        await refreshStatus();
      } catch (err) {
        if (epoch !== getConnectionEpoch()) return;
        if (wasQueuedSend) {
          useComposerStore.getState().setQueuedByKey((prev) => {
            const copy = { ...prev };
            delete copy[key];
            return copy;
          });
        }
        const message = err instanceof Error ? err.message : 'Request failed';
        useConnectionStore
          .getState()
          .setBannerError(
            `${message} · Check this chat before sending again.`,
          );
        try {
          const accepted = await refreshStatus((snap) =>
            Boolean(snap.states?.some((s) => s.run_id === requestId)),
          );
          if (accepted) await refreshSessionsList(false);
          else if (opts?.leavePlan) useSessionStore.getState().setPlanMode(true);
        } catch {
          // Keep original uncertain error banner
        }
      } finally {
        postingRef.current.delete(key);
        useComposerStore.getState().setPostingKey(key, false);
      }
    },
    [
      isCompacting,
      isBusy,
      activeProfile,
      activeModel,
      effectiveApprovalMode,
      planSaver,
      openSession,
      refreshSessionsList,
      refreshStatus,
    ],
  );

  // Auto-dispatch queued message once context compaction completes
  useEffect(() => {
    if (!selectedSessionId || !queuedPrompt) return;
    if (
      postingRef.current.has(selectedSessionId) ||
      sessionInfo?.archived ||
      activeRunState?.phase !== 'complete' ||
      activeRunState?.compacting
    ) {
      return;
    }
    void executeRun({ action: 'message', prompt: queuedPrompt });
  }, [
    selectedSessionId,
    queuedPrompt,
    sessionInfo?.archived,
    activeRunState?.phase,
    activeRunState?.compacting,
    executeRun,
  ]);

  // --------------------------------------------------------------------------
  // MCP App Sandboxed Iframe PostMessage Bridge (Theme + ResizeObserver + Tools)
  // --------------------------------------------------------------------------
  useEffect(() => {
    const onMessage = async (event: MessageEvent) => {
      let matched: {
        iframe: HTMLIFrameElement | null;
        app: MountedMcpApp;
      } | null = null;
      for (const item of mcpIframeMapRef.current.values()) {
        if (item.iframe && item.iframe.contentWindow === event.source) {
          matched = item;
          break;
        }
      }
      if (!matched) return;
      const msg = event.data;
      if (!msg || typeof msg !== 'object') return;
      if (msg.type === 'mcp_app_ready') {
        matched.iframe?.contentWindow?.postMessage(
          { ...matched.app.renderPayload, theme: themeRef.current },
          '*',
        );
        return;
      }
      if (
        msg.type === 'mcp_app_resize' &&
        typeof msg.height === 'number' &&
        Number.isFinite(msg.height)
      ) {
        const mapKey = `${matched.app.desc.server}:${matched.app.desc.uri}`;
        setMcpIframeHeights((prev) =>
          prev[mapKey] === msg.height ? prev : { ...prev, [mapKey]: msg.height },
        );
        return;
      }
      if (msg.type === 'mcp_app_action') {
        const tool = String(
          msg.tool || matched.app.desc.tools?.[0] || '',
        ).trim();
        if (!tool) return;
        try {
          const args =
            msg.arguments &&
            typeof msg.arguments === 'object' &&
            !Array.isArray(msg.arguments)
              ? (msg.arguments as Record<string, unknown>)
              : {};
          const session = selectedSessionRef.current;
          await planSaver.flush();
          const res = await callMcpAppTool({
            server: matched.app.desc.server,
            tool,
            arguments: args,
            session,
            approval: effectiveApprovalMode,
            plan_mode: useSessionStore.getState().planMode,
          });
          if (res.status === 'awaiting_approval' && res.approval_id) {
            if (matched.iframe) {
              mcpApprovalFramesRef.current.set(res.approval_id, matched.iframe);
            }
            useHostStatusStore
              .getState()
              .setLocalMcpApprovals((prev) => [
                ...prev.filter((a) => a.id !== res.approval_id),
                {
                  id: res.approval_id!,
                  session_id: session,
                  server: res.server || matched!.app.desc.server,
                  tool: res.tool || tool,
                  description: res.description || `${tool}`,
                },
              ]);
            matched.iframe?.contentWindow?.postMessage(
              { type: 'mcp_app_result', ok: true, text: 'Awaiting approval…' },
              '*',
            );
          } else {
            matched.iframe?.contentWindow?.postMessage(
              {
                type: 'mcp_app_result',
                ok: !res.is_error,
                text: res.text || 'Done',
              },
              '*',
            );
          }
        } catch (err) {
          const errMsg = err instanceof Error ? err.message : 'MCP call failed';
          useConnectionStore.getState().setBannerError(errMsg);
          matched.iframe?.contentWindow?.postMessage(
            { type: 'mcp_app_result', ok: false, text: errMsg },
            '*',
          );
        }
      }
    };
    window.addEventListener('message', onMessage);
    return () => window.removeEventListener('message', onMessage);
  }, [effectiveApprovalMode, planSaver]);

  // --------------------------------------------------------------------------
  // Desktop Native Bridge Events & Preview 2.0 Console/Network/Update Events
  // --------------------------------------------------------------------------
  useEffect(() => {
    if (!desktop || !connected) return;
    document.documentElement.dataset.desktop = '';
    void (async () => {
      try {
        const ready = await pageReady();
        if (ready.last_preview) {
          const last = ready.last_preview
            .replace(/^http:\/\//, '')
            .replace(/\/$/, '');
          useUiStore.getState().setPreviewAddressInput((typed) => typed || last);
        }
        if (ready.preview) {
          useUiStore.getState().setPreviewBarOpen(true);
          useUiStore.getState().setPreviewUrl(ready.preview);
        }
        if (ready.update) {
          useUiStore
            .getState()
            .setAvailableUpdate(ready.update, ready.update_body ?? null);
        }
      } catch {
        // Ignore if unavailable
      }
      try {
        const res = await pageProjects();
        useUiStore.getState().setDesktopProjects(res.projects ?? []);
      } catch {
        // Ignore if unavailable
      }
    })();

    return subscribeDesktopEvents((detail) => {
      const ui = useUiStore.getState();
      switch (detail.type) {
        case 'new-chat':
          void openSessionRef.current(null);
          break;
        case 'preview-toggle':
          void togglePreview();
          break;
        case 'preview-reload':
          void previewReload().catch((err) =>
            useConnectionStore
              .getState()
              .setBannerError(errorText(err, 'Could not reload the preview')),
          );
          break;
        case 'preview':
          ui.setPickingElement(false);
          ui.setPreviewUrl(detail.url);
          if (
            detail.url &&
            document.activeElement !== previewAddressRef.current
          ) {
            ui.setPreviewAddressInput(
              detail.url.replace(/^http:\/\//, '').replace(/\/$/, ''),
            );
          }
          break;
        case 'picked': {
          ui.setPickingElement(false);
          const key = selectedSessionRef.current || 'new';
          const pickedList =
            detail.elements && detail.elements.length > 0
              ? detail.elements
              : [detail.element];
          useComposerStore.getState().setCommentsByKey((prev) => {
            const existing = prev[key] ?? [];
            const additions = pickedList
              .filter(
                (el) =>
                  !existing.some(
                    (item) =>
                      isElementAttachment(item) &&
                      item.url === detail.url &&
                      item.element.selector === el.selector,
                  ),
              )
              .map((el) => ({
                id: createRequestId(),
                url: detail.url,
                element: el,
              }));
            if (additions.length === 0) return prev;
            return { ...prev, [key]: [...existing, ...additions] };
          });
          promptRef.current?.focus();
          break;
        }
        case 'pick-ended':
          ui.setPickingElement(false);
          promptRef.current?.focus();
          break;
        case 'preview-console':
          ui.pushPreviewConsoleError(detail);
          break;
        case 'preview-network-error':
          ui.pushPreviewNetworkError(detail);
          break;
        case 'notice':
          pushToast({ tone: 'info', title: detail.text });
          break;
        case 'update':
          ui.setAvailableUpdate(detail.version, detail.body ?? null);
          break;
        case 'update-progress':
          ui.setUpdateProgress(detail);
          if (detail.phase === 'ready') {
            ui.setAvailableUpdate(detail.version, detail.body ?? null);
          }
          break;
      }
    });
  }, [desktop, connected, togglePreview, pushToast]);

  useEffect(() => {
    if (!previewBarOpen || !desktop) return;
    void previewDetectPorts()
      .then((res) =>
        useUiStore
          .getState()
          .setDetectedPorts(res.urls ?? [], res.services ?? []),
      )
      .catch(() => useUiStore.getState().setDetectedPorts([], []));
  }, [previewBarOpen, desktop]);

  // --------------------------------------------------------------------------
  // Manage Dialogs, Slash Commands & Inline Suggestions
  // --------------------------------------------------------------------------
  const openManageModal = useCallback(
    (
      kind: ManageDialogKind,
      title: string,
      description: string,
      confirmLabel: string,
      extra?: {
        sessionId?: string | null;
        initialName?: string;
        turns?: number;
      },
    ) => {
      const restores = !readOnlyHost && !chatLockedReadOnly;
      useUiStore.getState().setManageDialog({
        open: true,
        kind,
        sessionId: extra?.sessionId ?? selectedSessionRef.current,
        title,
        description,
        confirmLabel,
        initialName:
          extra?.initialName ?? useSessionStore.getState().sessionInfo?.title ?? '',
        restoresFiles: restores,
        turns: extra?.turns ?? 1,
      });
    },
    [readOnlyHost, chatLockedReadOnly],
  );

  const handleConfirmManage = useCallback(
    async (params: {
      nameValue: string;
      keepFiles: boolean;
      confirmedRestore: boolean;
    }) => {
      const manageDialog = useUiStore.getState().manageDialog;
      const targetId = manageDialog.sessionId;
      if (!targetId) return;
      const tip = useSessionStore.getState().sessionInfo?.tip ?? 0;

      try {
        if (manageDialog.kind === 'compact') {
          useUiStore
            .getState()
            .setManageDialog((prev) => ({ ...prev, open: false }));
          if (selectedSessionRef.current === targetId) {
            await executeRun({ action: 'compact' });
          }
          return;
        }

        const restoreFiles =
          Boolean(manageDialog.restoresFiles) && !params.keepFiles;
        let res: Record<string, unknown>;

        switch (manageDialog.kind) {
          case 'rename':
            res = await manageSession(targetId, {
              action: 'rename',
              title: params.nameValue,
            });
            break;
          case 'rewind':
            res = await manageSession(targetId, {
              action: 'rewind',
              expected_tip: tip,
              restore_files: restoreFiles,
              ...(params.confirmedRestore ? { confirm: true } : {}),
            });
            break;
          case 'undo':
            res = await manageSession(targetId, {
              action: 'undo',
              expected_tip: tip,
              turns: manageDialog.turns ?? 1,
              restore_files: restoreFiles,
              ...(params.confirmedRestore ? { confirm: true } : {}),
            });
            break;
          case 'clear':
            res = await manageSession(targetId, {
              action: 'clear',
              expected_tip: tip,
            });
            break;
          case 'cancel':
            res = await manageSession(targetId, {
              action: 'cancel',
              expected_tip: tip,
            });
            break;
        }

        useUiStore.getState().setManageDialog((prev) => ({
          ...prev,
          open: false,
          confirmationFiles: undefined,
        }));

        if (manageDialog.kind === 'rewind') {
          const returnedDraft = typeof res.draft === 'string' ? res.draft : '';
          useComposerStore.getState().updateDraft(targetId, returnedDraft);
        }

        if (selectedSessionRef.current === targetId) {
          await openSession(targetId);
        }
        await refreshSessionsList(false);
      } catch (err) {
        if (
          err instanceof ApiError &&
          err.needsConfirmation &&
          (manageDialog.kind === 'rewind' || manageDialog.kind === 'undo')
        ) {
          useUiStore.getState().setManageDialog((prev) => ({
            ...prev,
            open: true,
            confirmationFiles: err.confirmationFiles,
          }));
          return;
        }
        useUiStore
          .getState()
          .setManageDialog((prev) => ({ ...prev, open: false }));
        useConnectionStore
          .getState()
          .setBannerError(
            `${err instanceof Error ? err.message : 'Action failed'} · Refresh this chat before trying again.`,
          );
      }
    },
    [executeRun, openSession, refreshSessionsList],
  );

  const handleExportTranscript = useCallback(async () => {
    const sid = selectedSessionRef.current;
    if (!sid) return;
    const includeArch = useSessionStore.getState().includeArchivedMessages;
    try {
      let before: number | null = null;
      let allEntries: TranscriptEntry[] = [];
      do {
        const page = await getSessionHistory(sid, {
          before,
          includeArchived: includeArch,
        });
        allEntries = [...(page.entries ?? []), ...allEntries];
        before = page.next_before ?? null;
      } while (before !== null);

      const formatted = JSON.stringify(
        {
          title: useSessionStore.getState().sessionInfo?.title || 'Buildog chat',
          session: sid,
          includes_rewound: includeArch,
          entries: allEntries,
        },
        null,
        2,
      );
      useUiStore.getState().setExportJsonText(formatted);
      useUiStore.getState().setExportModalOpen(true);
    } catch (err) {
      useConnectionStore
        .getState()
        .setBannerError(
          err instanceof Error ? err.message : 'Could not export transcript',
        );
    }
  }, []);

  const reportSettingError = useCallback(
    (err: unknown, fallback: string) => {
      const message = errorText(err, fallback);
      if (useUiStore.getState().settingsOpen) {
        pushToast({ tone: 'error', title: fallback, description: message });
      } else {
        useConnectionStore.getState().setBannerError(message);
      }
    },
    [pushToast],
  );

  const handleSwitchProfile = useCallback(
    async (nextProfile: string) => {
      const sid = selectedSessionRef.current;
      if (!sid || useConnectionStore.getState().demoMode) {
        useHostStatusStore.getState().setNewChatProfile(nextProfile);
        useHostStatusStore.getState().setNewModel('');
        await syncModels({ sessionId: null, profileName: nextProfile });
        return;
      }
      try {
        await manageSession(sid, {
          action: 'switch_profile',
          profile: nextProfile,
        });
        const info = await getSessionInfo(sid);
        useSessionStore.getState().setSessionInfo(info);
        await syncModels({
          sessionId: sid,
          profileName: info.profile,
          pinnedModel: info.model,
        });
      } catch (err) {
        reportSettingError(err, 'Could not switch profile');
      }
    },
    [syncModels, reportSettingError],
  );

  const handleSelectModel = useCallback(
    async (nextModel: string) => {
      const sid = selectedSessionRef.current;
      if (!sid || useConnectionStore.getState().demoMode) {
        useHostStatusStore.getState().setNewModel(nextModel);
        return;
      }
      try {
        await manageSession(sid, {
          action: 'set_overrides',
          model: nextModel,
        });
        const info = await getSessionInfo(sid);
        useSessionStore.getState().setSessionInfo(info);
      } catch (err) {
        reportSettingError(err, 'Could not set model');
      }
    },
    [reportSettingError],
  );

  const handleApplyOverride = useCallback(
    async (key: string, value: string | null): Promise<boolean> => {
      const sid = selectedSessionRef.current;
      if (!sid || useConnectionStore.getState().demoMode) {
        if (key === 'model') {
          useHostStatusStore.getState().setNewModel(value ?? '');
          return true;
        }
        useHostStatusStore.getState().setNewOverrides((prev) => {
          const next = { ...prev };
          delete next[key];
          delete next[key.replace(/^completion\./, '')];
          if (value !== null) next[key] = value;
          return next;
        });
        return true;
      }
      try {
        await manageSession(sid, {
          action: 'set_overrides',
          set: value !== null ? [`${key}=${value}`] : [],
          unset: value === null ? [key] : [],
        });
        const updated = await getSessionInfo(sid);
        useSessionStore.getState().setSessionInfo(updated);
        return true;
      } catch (err) {
        reportSettingError(err, 'Setting refused');
        return false;
      }
    },
    [reportSettingError],
  );

  const handleResetAllOverrides = useCallback(async (): Promise<boolean> => {
    const sid = selectedSessionRef.current;
    if (!sid || useConnectionStore.getState().demoMode) {
      useHostStatusStore.getState().setNewOverrides({});
      return true;
    }
    try {
      await manageSession(sid, { action: 'set_overrides', clear: true });
      const updated = await getSessionInfo(sid);
      useSessionStore.getState().setSessionInfo(updated);
      return true;
    } catch (err) {
      reportSettingError(err, 'Could not reset the settings');
      return false;
    }
  }, [reportSettingError]);

  const executePlan = useCallback(
    (auto: boolean, extra: string, composerText?: string) => {
      const text = extra.trim();
      const order = 'Execute the approved plan cleanly and verify your changes.';
      const prompt = text ? `${order}\n\nAdditional instructions: ${text}` : order;
      useSessionStore.getState().setPlanMode(false);
      void executeRun(
        { action: 'message', prompt },
        { autoExecute: auto, leavePlan: true, composerText },
      );
    },
    [executeRun],
  );

  const stopRun = useCallback(async () => {
    const runId = activeRunState?.run_id;
    if (!runId) return;
    try {
      await pauseRun({ run_id: runId });
      await refreshStatus();
    } catch (err) {
      useConnectionStore
        .getState()
        .setBannerError(errorText(err, 'Could not stop the run'));
    }
  }, [activeRunState?.run_id, refreshStatus]);

  const runSlashCommand = useCallback(
    (cmd: RemoteCommandSpec, args = '') => {
      const restores = !readOnlyHost && !chatLockedReadOnly;
      const sid = selectedSessionRef.current;
      const onlyInTerminal = (what: string) =>
        pushToast({
          tone: 'info',
          title: `${what} is only available in the terminal.`,
        });
      if (!sid && CHAT_COMMANDS.has(cmd.name)) {
        pushToast({
          tone: 'info',
          title: 'Start a conversation first',
          description: `${cmd.name} acts on the open chat.`,
        });
        return;
      }
      const ui = useUiStore.getState();
      switch (cmd.name) {
        case '/status':
        case '/todo':
          ui.setInspectorOpen(true);
          ui.setInspectorTab('activity');
          break;
        case '/model':
          if (/^[^\s-]\S*$/.test(args) && args !== 'reset' && args !== 'save') {
            void handleSelectModel(args);
          } else {
            ui.setSettingsOpen(true);
          }
          break;
        case '/profile':
          if (profiles.some((p) => p.name === args)) {
            void handleSwitchProfile(args);
          } else {
            if (args) {
              useConnectionStore
                .getState()
                .setBannerError(`There is no profile "${args}".`);
            }
            ui.setSettingsOpen(true);
          }
          break;
        case '/routing':
          ui.setSettingsOpen(true);
          break;
        case '/plan': {
          const [word = '', ...rest] = args.split(/\s+/);
          if (!args) choosePlanMode(!planMode);
          else if (args === 'on' || args === 'off') choosePlanMode(args === 'on');
          else if (args === 'status') {
            pushToast({
              tone: 'info',
              title: `Plan mode is ${planMode ? 'on' : 'off'}.`,
            });
          } else if (
            word === 'execute' &&
            (rest.length === 0 || rest[0] === '--auto') &&
            rest[1] !== '--max-cycles'
          ) {
            executePlan(rest[0] === '--auto', rest.slice(1).join(' '));
          } else onlyInTerminal(`/plan ${args}`);
          break;
        }
        case '/escalate':
          if (args) onlyInTerminal('Choosing who reviews');
          else if (sid) {
            void manageSession(sid, { action: 'escalate' })
              .then(() => openSession(sid))
              .catch((e) =>
                useConnectionStore
                  .getState()
                  .setBannerError(e instanceof Error ? e.message : 'Failed'),
              );
          }
          break;
        case '/schedule':
        case '/schedules':
          ui.setSchedulesOpen(true);
          break;
        case '/memory':
          ui.setMemoriesOpen(true);
          break;
        case '/doctor':
          ui.setDoctorOpen(true);
          break;
        case '/tasks':
          if (sid) ui.setTasksModalOpen(true);
          break;
        case '/attach':
          if (args) {
            useComposerStore
              .getState()
              .updateAttachments(sid || 'new', (prev) =>
                prev.includes(args) ? prev : [...prev, args],
              );
          } else {
            ui.setAttachModalOpen(true);
          }
          break;
        case '/retry':
          void executeRun({ action: 'retry' });
          break;
        case '/compact':
          if (sid) {
            openManageModal(
              'compact',
              'Compact context?',
              'Summarize older messages to free context? Full history stays saved.',
              'Compact',
            );
          }
          break;
        case '/clear':
          if (sid) {
            openManageModal(
              'clear',
              'Clear this conversation?',
              'Archive messages and start fresh in this chat? Approvals reset; workspace files stay as-is.',
              'Clear conversation',
            );
          }
          break;
        case '/cancel':
          if (sid) {
            openManageModal(
              'cancel',
              'Cancel the saved turn?',
              'Stop this unfinished turn without replaying tools? Completed changes stay.',
              'Cancel turn',
            );
          }
          break;
        case '/undo': {
          if (args && !/^[1-9]\d?$/.test(args)) {
            useConnectionStore
              .getState()
              .setBannerError('Use /undo or /undo N, with N from 1 to 99.');
            break;
          }
          const turns = Number(args || 1);
          const last = turns === 1 ? 'the last turn' : `the last ${turns} turns`;
          openManageModal(
            'undo',
            restores ? `Undo ${last} and restore files?` : `Undo ${last}?`,
            restores
              ? `Archive ${last} and restore the changed files?`
              : `Archive ${last}? Read-only: files will not be restored.`,
            turns === 1 ? 'Undo turn' : `Undo ${turns} turns`,
            { turns },
          );
          break;
        }
        case '/rewind':
          if (sid) {
            openManageModal(
              'rewind',
              restores
                ? 'Rewind the last turn and restore files?'
                : 'Rewind the last turn?',
              restores
                ? 'Archive the last turn and put its prompt back in the composer? Files it changed will be restored.'
                : 'Archive the last turn and put its prompt back in the composer? Read-only: files will not be restored.',
              'Rewind turn',
            );
          }
          break;
        default:
          onlyInTerminal(cmd.name);
      }
    },
    [
      planMode,
      profiles,
      readOnlyHost,
      chatLockedReadOnly,
      choosePlanMode,
      executePlan,
      handleSelectModel,
      handleSwitchProfile,
      openSession,
      executeRun,
      openManageModal,
      pushToast,
    ],
  );

  // Inline `/` Slash & `@file` Mention Composer Suggestions
  useEffect(() => {
    if (!connected) return;
    const cs = useComposerStore.getState();
    const slashMatch = promptValue.match(/^\/([^\s]*)$/);
    if (slashMatch) {
      const matches = rankCommands(slashMatch[1], remoteCommands).map((c) => ({
        label: c.usage,
        detail: c.summary,
        pick: () => {
          cs.updateDraft(currentDraftKey, '');
          cs.setInlineSuggestions([]);
          runSlashCommand(c);
        },
      }));
      cs.setInlineSuggestions(matches);
      cs.setSuggestionIndex(0);
      return;
    }

    const mentionMatch = promptValue.match(/(?:^|\s)@([^\s]*)$/);
    if (mentionMatch && !demoMode) {
      const q = mentionMatch[1];
      const matchStart = promptValue.length - q.length - 1;
      const controller = new AbortController();
      const timer = setTimeout(async () => {
        try {
          const res = await searchFiles({
            q,
            limit: 10,
            workspace: activeFolder || undefined,
            signal: controller.signal,
          });
          useComposerStore.getState().setInlineSuggestions(
            res.files.slice(0, 10).map((f) => ({
              label: `@${f.path}`,
              detail: `${Math.max(1, Math.round(f.size / 1024))} KB`,
              pick: () => {
                const updated = `${promptValue.slice(0, matchStart)}@${f.path} `;
                useComposerStore
                  .getState()
                  .updateDraft(currentDraftKey, updated);
                useComposerStore
                  .getState()
                  .updateAttachments(currentDraftKey, (prev) =>
                    prev.includes(f.path) ? prev : [...prev, f.path],
                  );
                useComposerStore.getState().setInlineSuggestions([]);
                promptRef.current?.focus();
              },
            })),
          );
          useComposerStore.getState().setSuggestionIndex(0);
        } catch {
          if (!controller.signal.aborted) {
            useComposerStore.getState().setInlineSuggestions([]);
          }
        }
      }, 100);
      return () => {
        clearTimeout(timer);
        controller.abort();
      };
    }

    cs.setInlineSuggestions([]);
  }, [
    connected,
    promptValue,
    remoteCommands,
    demoMode,
    activeFolder,
    currentDraftKey,
    runSlashCommand,
  ]);

  // Global Keyboard Shortcuts & Mobile Drawer Focus Trap
  useEffect(() => {
    if (!connected) return;
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      const ui = useUiStore.getState();
      if (pickingElement && event.key === 'Escape') {
        event.preventDefault();
        ui.setPickingElement(false);
        void previewPick(false).catch(() => {});
        return;
      }

      const mod = event.metaKey || event.ctrlKey;
      if (mod && event.key.toLowerCase() === 'k') {
        event.preventDefault();
        ui.setPaletteView('palette');
        ui.setPaletteOpen((v) => !v);
        return;
      }
      if (mod && event.key === '/') {
        event.preventDefault();
        ui.setPaletteView('shortcuts');
        ui.setPaletteOpen(true);
        return;
      }
      if (mod && event.key === ',') {
        event.preventDefault();
        ui.setSettingsOpen(true);
        return;
      }
      if (mod && event.key.toLowerCase() === 'b') {
        event.preventDefault();
        ui.setSidebarCollapsed((v) => !v);
        return;
      }
      if (mod && event.key.toLowerCase() === 'i') {
        event.preventDefault();
        ui.setInspectorOpen((v) => !v);
        return;
      }

      if (event.key === 'Escape') {
        if (event.defaultPrevented) return;
        if (ui.mobileDrawerOpen) {
          event.preventDefault();
          ui.setMobileDrawerOpen(false);
          queueMicrotask(() => menuButtonRef.current?.focus());
          return;
        }
        if (
          !ui.paletteOpen &&
          !ui.schedulesOpen &&
          !ui.settingsOpen &&
          !ui.memoriesOpen &&
          !ui.doctorOpen &&
          !ui.manageDialog.open &&
          !document.querySelector(
            '[role="dialog"][data-state="open"], [role="menu"][data-state="open"]',
          ) &&
          activeRunState?.run_id &&
          (isBusy || activeRunState.phase === 'maintaining')
        ) {
          void stopRun();
        }
        return;
      }

      if (ui.mobileDrawerOpen && event.key === 'Tab' && drawerRef.current) {
        const focusable = Array.from(
          drawerRef.current.querySelectorAll<HTMLElement>(
            'button, input, select, a[href]',
          ),
        ).filter(
          (el) =>
            !el.hasAttribute('disabled') &&
            !el.classList.contains('sr-only') &&
            el.getClientRects().length > 0,
        );
        if (focusable.length > 0) {
          const first = focusable[0];
          const last = focusable[focusable.length - 1];
          if (event.shiftKey && document.activeElement === first) {
            event.preventDefault();
            last.focus();
          } else if (!event.shiftKey && document.activeElement === last) {
            event.preventDefault();
            first.focus();
          }
        }
      }
    };

    document.addEventListener('keydown', onKeyDown);
    return () => document.removeEventListener('keydown', onKeyDown);
  }, [connected, pickingElement, activeRunState, isBusy, stopRun]);

  // Multimodal Image Ingestion with Toast on 5th+ Image!
  const ingestImageFiles = useCallback(
    (fileList: File[]) => {
      const key = selectedSessionRef.current || 'new';
      const images = fileList.filter((f) => ACCEPTED_IMAGE_TYPES.has(f.type));
      if (images.length === 0) return;

      const currentCount = (useComposerStore.getState().imagesByKey[key] ?? [])
        .length;
      if (currentCount >= MAX_INLINE_IMAGES) {
        pushToast({
          tone: 'warning',
          title: 'Image limit reached',
          description: `Up to ${MAX_INLINE_IMAGES} inline images can be attached per message.`,
        });
        return;
      }

      let droppedOverflow = false;
      for (const file of images) {
        if (file.size > MAX_IMAGE_BYTES) {
          useConnectionStore
            .getState()
            .setBannerError(`Image "${file.name}" exceeds the 5 MiB limit.`);
          continue;
        }
        const reader = new FileReader();
        reader.onload = () => {
          const dataUrl =
            typeof reader.result === 'string' ? reader.result : '';
          if (!dataUrl) return;
          useComposerStore.getState().setImagesByKey((prev) => {
            const held = prev[key] ?? [];
            if (held.length >= MAX_INLINE_IMAGES) {
              if (!droppedOverflow) {
                droppedOverflow = true;
                pushToast({
                  tone: 'warning',
                  title: 'Maximum 4 images attached',
                  description:
                    'Additional images were skipped (4 inline image limit).',
                });
              }
              return prev;
            }
            const nextImg: InlineImageDraft = {
              id: createRequestId(),
              name: file.name || `clipboard-${Date.now()}.png`,
              data: dataUrl,
              sizeBytes: file.size,
              mimeType: file.type,
            };
            return { ...prev, [key]: [...held, nextImg] };
          });
        };
        reader.readAsDataURL(file);
      }
    },
    [pushToast],
  );

  const attachSnapshotDataUrl = useCallback(
    (dataUrl: string) => {
      const key = selectedSessionRef.current || 'new';
      useComposerStore.getState().setImagesByKey((prev) => {
        const held = prev[key] ?? [];
        if (held.length >= MAX_INLINE_IMAGES) {
          pushToast({
            tone: 'warning',
            title: 'Image limit reached',
            description: `Remove an image before capturing another (max ${MAX_INLINE_IMAGES}).`,
          });
          return prev;
        }
        return {
          ...prev,
          [key]: [
            ...held,
            {
              id: createRequestId(),
              name: `preview-${Date.now()}.png`,
              data: dataUrl,
              sizeBytes: Math.round((dataUrl.length * 3) / 4),
              mimeType: 'image/png',
            },
          ],
        };
      });
    },
    [pushToast],
  );

  const submitComposer = useCallback(() => {
    const cs = useComposerStore.getState();
    const key = selectedSessionRef.current || 'new';
    const val = cs.draftsByKey[key] ?? '';
    const comments = cs.commentsByKey[key] ?? [];
    const imgs = cs.imagesByKey[key] ?? [];
    const files = cs.attachmentsByKey[key] ?? [];

    const slash = parseSlash(val, useHostStatusStore.getState().remoteCommands);
    if (slash.kind === 'command') {
      cs.updateDraft(key, '');
      cs.setInlineSuggestions([]);
      runSlashCommand(slash.command, slash.args);
      return;
    }
    if (slash.kind === 'unknown') {
      useConnectionStore
        .getState()
        .setBannerError(
          `There is no command ${slash.name} here. Type / to see the commands.`,
        );
      return;
    }
    const prompt =
      val.trim() ||
      (comments.some((item) => !isElementAttachment(item))
        ? 'Address the attached review comments.'
        : comments.length > 0
          ? 'Look at the attached page elements.'
          : imgs.length > 0
            ? 'Analyze the attached image.'
            : files.length > 0
              ? files.length === 1
                ? 'Look at the attached file.'
                : 'Look at the attached files.'
              : '');
    if (prompt) void executeRun({ action: 'message', prompt });
  }, [runSlashCommand, executeRun]);

  // Approval card reconciliation & answer handler
  const listedMcpApprovalsRef = useRef<Set<string>>(new Set());
  useEffect(() => {
    const listed = new Set(
      (hostStatus?.mcp_app_approvals ?? []).map((a) => a.id),
    );
    useHostStatusStore.getState().setLocalMcpApprovals((prev) => {
      const kept = prev.filter(
        (a) => listed.has(a.id) || !listedMcpApprovalsRef.current.has(a.id),
      );
      return kept.length === prev.length ? prev : kept;
    });
    for (const id of listed) listedMcpApprovalsRef.current.add(id);
  }, [hostStatus?.mcp_app_approvals]);

  const pendingSubagentApproval = useMemo(
    () =>
      (hostStatus?.subagent_approvals ?? []).find(
        (a) => a.session_id === selectedSessionId,
      ) ?? null,
    [hostStatus?.subagent_approvals, selectedSessionId],
  );

  const pendingMcpApproval = useMemo(() => {
    const merged = [
      ...(hostStatus?.mcp_app_approvals ?? []),
      ...localMcpApprovals,
    ];
    return (
      merged.find((a) => !a.session_id || a.session_id === selectedSessionId) ??
      null
    );
  }, [hostStatus?.mcp_app_approvals, localMcpApprovals, selectedSessionId]);

  const activeApproval =
    activeRunState?.approval ?? pendingSubagentApproval ?? pendingMcpApproval;
  const isMainRunApproval = Boolean(activeRunState?.approval);

  const handleDecision = useCallback(
    async (allow: boolean, scope?: 'once' | 'grant') => {
      if (!activeApproval || answeringId === activeApproval.id) return;
      setAnsweringId(activeApproval.id);
      const tellApp = (
        response: McpAppCallResponse | null,
        failure?: string,
      ) => {
        const app = mcpApprovalFramesRef.current.get(activeApproval.id);
        app?.contentWindow?.postMessage(
          approvalResult(allow, response, failure),
          '*',
        );
      };
      try {
        const answer = await answerApproval({
          run_id: isMainRunApproval ? activeRunState?.run_id || '' : '',
          approval_id: activeApproval.id,
          allow,
          ...(allow && isMainRunApproval && scope ? { scope } : {}),
        });
        tellApp(answer);
        mcpApprovalFramesRef.current.delete(activeApproval.id);
        if (!isMainRunApproval) {
          useHostStatusStore
            .getState()
            .setLocalMcpApprovals((prev) =>
              prev.filter((a) => a.id !== activeApproval.id),
            );
        }
        await refreshStatus();
      } catch (err) {
        const message = err instanceof Error ? err.message : 'Approval failed';
        useConnectionStore.getState().setBannerError(message);
        tellApp(null, message);
        if (err instanceof ApiError && err.status === 409) {
          mcpApprovalFramesRef.current.delete(activeApproval.id);
          useHostStatusStore
            .getState()
            .setLocalMcpApprovals((prev) =>
              prev.filter((a) => a.id !== activeApproval.id),
            );
          await refreshStatus().catch(() => {});
        }
      } finally {
        setAnsweringId(null);
      }
    },
    [activeApproval, answeringId, isMainRunApproval, activeRunState?.run_id, refreshStatus],
  );

  const handleForkTurn = useCallback(async () => {
    const sid = selectedSessionRef.current;
    const { timelineTurns, selectedTurnIndex } = useSessionStore.getState();
    const activeTurn = timelineTurns[selectedTurnIndex];
    if (!sid || !activeTurn) return;
    try {
      const forked = await forkSession(sid, { up_to_seq: activeTurn.end_seq });
      await refreshSessionsList(false);
      await openSession(forked.session_id);
    } catch (err) {
      useConnectionStore
        .getState()
        .setBannerError(err instanceof Error ? err.message : 'Fork failed');
    }
  }, [refreshSessionsList, openSession]);

  const handleToggleArchiveChat = useCallback(async () => {
    const sid = selectedSessionRef.current;
    const info = useSessionStore.getState().sessionInfo;
    if (!sid || !info) return;
    try {
      await manageSession(sid, { action: 'archive', archived: !info.archived });
      await openSession(sid);
      await refreshSessionsList(false);
    } catch (err) {
      useConnectionStore
        .getState()
        .setBannerError(err instanceof Error ? err.message : 'Archive failed');
    }
  }, [openSession, refreshSessionsList]);

  const desktopAction = useCallback((action: Promise<unknown>, fallback: string) => {
    void action.catch((err) =>
      useConnectionStore.getState().setBannerError(errorText(err, fallback)),
    );
  }, []);

  const revealWorkspace = useCallback(
    () => desktopAction(pageReveal(null), 'Could not show the folder'),
    [desktopAction],
  );

  const sessionOverrides = useMemo(
    () =>
      selectedSessionId && !demoMode
        ? normalizeOverridesMap(sessionInfo?.overrides)
        : newOverrides,
    [selectedSessionId, demoMode, sessionInfo?.overrides, newOverrides],
  );

  return {
    desktop,
    promptRef,
    previewAddressRef,
    searchChatsRef,
    menuButtonRef,
    drawerRef,
    conversationRef,
    followEndRef,
    keepFromEndRef,
    mcpIframeMapRef,
    mcpIframeHeights,
    answeringId,
    activeProfile,
    activeModel,
    activeFolder,
    activeRunState,
    activeApproval,
    isBusy,
    isCompacting,
    readOnlyHost,
    chatLockedReadOnly,
    effectiveApprovalMode,
    sessionOverrides,
    connectWithToken,
    handleDisconnect,
    openSession,
    refreshSessionsList,
    syncModels,
    loadOlderMessages,
    executeRun,
    executePlan,
    stopRun,
    choosePlanMode,
    chooseApprovalMode,
    togglePreview,
    openManageModal,
    handleConfirmManage,
    handleExportTranscript,
    handleToggleArchiveChat,
    handleSwitchProfile,
    handleSelectModel,
    handleApplyOverride,
    handleResetAllOverrides,
    runSlashCommand,
    ingestImageFiles,
    attachSnapshotDataUrl,
    submitComposer,
    handleDecision,
    handleForkTurn,
    desktopAction,
    revealWorkspace,
  };
}
