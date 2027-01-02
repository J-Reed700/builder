import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ClipboardEvent,
  type DragEvent,
  type FormEvent,
  type KeyboardEvent as ReactKeyboardEvent,
} from 'react';
import {
  Activity,
  AlertCircle,
  ArrowLeft,
  ArrowRight,
  Brain,
  CalendarClock,
  Check,
  ChevronDown,
  ChevronLeft,
  ChevronRight,
  Command as CommandIcon,
  Copy,
  Cpu,
  Edit3,
  Folder,
  FolderOpen,
  FolderPlus,
  GitBranch,
  GitFork,
  Globe,
  ImagePlus,
  KeyRound,
  Layers,
  Menu,
  MessageSquarePlus,
  Moon,
  MousePointerClick,
  PanelLeft,
  Paperclip,
  RotateCcw,
  Search,
  Send,
  ShieldAlert,
  Sliders,
  Sparkles,
  Square,
  Stethoscope,
  Sun,
  X,
} from 'lucide-react';
import {
  Badge,
  BuildogMark,
  Button,
  Kbd,
  ModelProvenanceBadge,
  Popover,
  PopoverContent,
  PopoverTrigger,
  SearchableCombobox,
  SegmentedControl,
  Tooltip,
  TooltipProvider,
  cn,
  formatBytes,
  shortenHomePath,
  useToast,
  type ComboboxOption,
} from '../components/ui';
import {
  ApiError,
  answerApproval,
  callMcpAppTool,
  connectEventStream,
  createGatewayInvitation,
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
  stopSubagent,
} from '../lib/api';
import {
  getDesktopToken,
  isDesktopPage,
  pageActivity,
  pageOpenProject,
  pageProjects,
  pageReady,
  pageReveal,
  previewClose,
  previewDetectPorts,
  previewNavigate,
  previewOpen,
  previewPick,
  previewReload,
  previewSplit,
  subscribeDesktopEvents,
  updateInstall,
} from '../lib/desktop';
import {
  clampApproval,
  rememberApproval,
  savedApproval,
} from '../lib/approvalMemory';
import { copyText } from '../lib/clipboard';
import { approvalResult } from '../lib/mcpApps';
import { parseSlash, rankCommands } from '../lib/slash';
import { PlanModeSaver } from '../lib/planMode';
import {
  detectClientPlatform,
  formatShortcut,
  revealInFileManagerLabel,
} from '../lib/platform';
import {
  MarkdownProse,
  UnifiedDiffView,
  describeToolCall,
  diffFromToolCall,
} from '../lib/markdown';
import {
  computeEffectivePhaseText,
  formatAttachedCommentsBlock,
  formatDiffCommentLine,
  formatPhaseLabel,
  formatPickedElementChipLabel,
  formatPickedElementLine,
  isElementAttachment,
  isRunActive,
  isRunCompacting,
  type ComposerCommentItem,
} from '../lib/recovery';
import { useStudioTheme } from '../lib/theme';
import type {
  ApprovalMode,
  HostStatusResponse,
  InlineImageDraft,
  LauncherProject,
  McpAppApprovalView,
  McpAppCallResponse,
  McpAppDescriptor,
  ModelCatalogEntry,
  ModelSource,
  ProfileEntry,
  RemoteCommandSpec,
  RunOperation,
  RunSnapshot,
  SessionInfoResponse,
  SessionSummaryItem,
  SubagentApprovalView,
  SubagentSnapshot,
  TimelineTurn,
  TodoItem,
  TodoPayload,
  TranscriptEntry,
  WorktreeSummary,
} from '../lib/types';
import { CommandPaletteModal } from './CommandPaletteModal';
import { DoctorStudioModal } from './DoctorStudioModal';
import { InspectorDrawer, type InspectorTabName } from './InspectorDrawer';
import { MemoryStudioModal } from './MemoryStudioModal';
import { ScheduleStudioModal } from './ScheduleStudioModal';
import { serverProblem } from '../lib/servers';
import { SettingsStudioModal, type SettingsTab } from './SettingsStudioModal';
import {
  AttachFilesModal,
  ExportTranscriptModal,
  FolderChooserModal,
  ManageChatModal,
  SubagentTasksModal,
  SubagentTranscriptModal,
  isSubagentLive,
  type ManageDialogKind,
  type ManageDialogState,
} from './WorkspaceDialogs';

const ACCEPTED_IMAGE_TYPES = new Set([
  'image/png',
  'image/jpeg',
  'image/webp',
  'image/gif',
]);
// The host's own limit for one image.
const MAX_IMAGE_BYTES = 5 * 1024 * 1024;
const MAX_INLINE_IMAGES = 4;
const NO_IMAGES: InlineImageDraft[] = [];
const NO_ATTACHMENTS: string[] = [];
// For a host that does not say how a call ended.
const TOOL_FAIL_RX =
  /^(DENIED:|UNCERTAIN:|NOT RUN:|Error:|Blocked|Failed|CANCELLED:|exit [1-9])/i;

function toolFailed(entry: TranscriptEntry | null | undefined): boolean {
  if (!entry) return false;
  if (entry.tool_outcome) return entry.tool_outcome !== 'ok';
  return TOOL_FAIL_RX.test((entry.message.content ?? '').trim());
}

function normalizeOverridesMap(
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

function extractTodos(raw?: TodoPayload | null): TodoItem[] {
  if (!raw) return [];
  if (Array.isArray(raw)) return raw;
  return raw.items ?? raw.todos ?? [];
}

function isRuntimeNote(entry: TranscriptEntry): boolean {
  if (entry.message.role !== 'user') return false;
  if (typeof entry.is_from_user === 'boolean') return !entry.is_from_user;
  return /^\[(Buildog runtime|Builder runtime|Automated workflow)/.test(entry.message.content ?? '');
}

function isActiveUserTurn(entry: TranscriptEntry): boolean {
  return (
    entry.active &&
    entry.message.role === 'user' &&
    !isRuntimeNote(entry)
  );
}

/** Ends the notice of a lost host; the next good status takes it down. */
const OFFLINE_NOTE = 'No action is automatically resubmitted.';

/** Commands that act on the open chat. */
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

function errorText(error: unknown, fallback: string): string {
  return error instanceof Error && error.message ? error.message : fallback;
}

/** A failure that the settings of the model server may be the answer to. */
const SERVER_FAILURE =
  /error sending request|connect|\b40[134]\b|api key|unknown profile/i;

/** The advice after the dash is a command, where there are settings instead. */
function withoutTerminalAdvice(message: string): string {
  return message.replace(/ — no local model server is listening;.*$/s, '');
}

interface InlineSuggestionItem {
  label: string;
  detail: string;
  pick: () => void;
}

interface MountedMcpApp {
  desc: McpAppDescriptor;
  renderPayload: Record<string, unknown>;
}

export function MissionControlApp() {
  const { theme, toggleTheme } = useStudioTheme();
  const { pushToast } = useToast();
  const desktop = isDesktopPage();
  const platform = useMemo(() => detectClientPlatform(), []);
  const revealLabel = useMemo(
    () => revealInFileManagerLabel(platform),
    [platform],
  );
  const shortcutB = useMemo(() => formatShortcut('B', platform), [platform]);
  const shortcutK = useMemo(() => formatShortcut('K', platform), [platform]);
  const shortcutV = useMemo(() => formatShortcut('V', platform), [platform]);

  // --------------------------------------------------------------------------
  // Auth, Gateway & Banner Error State
  // --------------------------------------------------------------------------
  const [connected, setConnected] = useState(false);
  const [connecting, setConnecting] = useState(true);
  const [demoMode, setDemoMode] = useState(false);
  const [gatewayMode, setGatewayMode] = useState(false);
  const [gatewayStateText, setGatewayStateText] = useState<string | null>(null);
  /** Disconnected by hand: do not connect again until asked to. */
  const [gatewayPaused, setGatewayPaused] = useState(false);
  const [pairingCommand, setPairingCommand] = useState<string | null>(null);
  const [tokenInput, setTokenInput] = useState('');
  const [rememberChecked, setRememberChecked] = useState(true);
  const [bannerError, setBannerError] = useState<string | null>(null);
  const [sseLive, setSseLive] = useState(false);

  // --------------------------------------------------------------------------
  // Host Status, Profiles & Server-First Models State
  // --------------------------------------------------------------------------
  const [hostStatus, setHostStatus] = useState<HostStatusResponse | null>(null);
  const [workspacePath, setWorkspacePath] = useState('');
  const [approvalCeiling, setApprovalCeiling] = useState<ApprovalMode>('ask');
  const [approvalMode, setApprovalMode] = useState<ApprovalMode>('ask');
  /** What a chat gets whose mode was never chosen in this browser. */
  const defaultApprovalRef = useRef<ApprovalMode>('ask');
  const [profiles, setProfiles] = useState<ProfileEntry[]>([]);
  const [defaultProfile, setDefaultProfile] = useState('local');
  const [newChatProfile, setNewChatProfile] = useState('local');
  const [newFolder, setNewFolder] = useState('');
  const [newModel, setNewModel] = useState('');
  const [models, setModels] = useState<ModelCatalogEntry[]>([]);
  const [modelSource, setModelSource] = useState<ModelSource>('server');
  /** Why the chat's model server did not say which models it has. */
  const [modelProblem, setModelProblem] = useState<string | null>(null);
  const [hiddenProblem, setHiddenProblem] = useState<string | null>(null);
  const [editsServers, setEditsServers] = useState(false);
  /** Settings chosen for a chat that does not exist yet; its first run saves them. */
  const [newOverrides, setNewOverrides] = useState<Record<string, string>>({});
  // Connecting reads these before the page has drawn what it just set.
  const defaultProfileRef = useRef(defaultProfile);
  defaultProfileRef.current = defaultProfile;
  const profilesRef = useRef(profiles);
  profilesRef.current = profiles;
  const newChatProfileRef = useRef(newChatProfile);
  newChatProfileRef.current = newChatProfile;
  const newModelRef = useRef(newModel);
  newModelRef.current = newModel;

  // --------------------------------------------------------------------------
  // Conversations, Transcript, Plan Mode & Timeline State
  // --------------------------------------------------------------------------
  const [sessions, setSessions] = useState<SessionSummaryItem[]>([]);
  const [nextSessionsOffset, setNextSessionsOffset] = useState<number | null>(
    null,
  );
  const [sessionSearch, setSessionSearch] = useState('');
  const [showArchivedList, setShowArchivedList] = useState(false);
  const [includeArchivedMessages, setIncludeArchivedMessages] = useState(false);
  const [selectedSessionId, setSelectedSessionId] = useState<string | null>(
    null,
  );
  const [sessionInfo, setSessionInfo] = useState<SessionInfoResponse | null>(
    null,
  );
  const [entries, setEntries] = useState<TranscriptEntry[]>([]);
  const [nextBeforeSeq, setNextBeforeSeq] = useState<number | null>(null);
  const [planMode, setPlanMode] = useState(false);
  const [timelineTurns, setTimelineTurns] = useState<TimelineTurn[]>([]);
  const [selectedTurnIndex, setSelectedTurnIndex] = useState(0);
  const [remoteCommands, setRemoteCommands] = useState<RemoteCommandSpec[]>([]);
  const [mountedMcpApps, setMountedMcpApps] = useState<MountedMcpApp[]>([]);
  const [localMcpApprovals, setLocalMcpApprovals] = useState<
    McpAppApprovalView[]
  >([]);

  // --------------------------------------------------------------------------
  // Per-Chat Drafts, Compaction Queue, Posting Locks & Multimodal Attachments
  // --------------------------------------------------------------------------
  const [draftsByKey, setDraftsByKey] = useState<Record<string, string>>({});
  const [queuedByKey, setQueuedByKey] = useState<Record<string, string>>({});
  const [postingKeys, setPostingKeys] = useState<Record<string, boolean>>({});
  const [commentsByKey, setCommentsByKey] = useState<
    Record<string, ComposerCommentItem[]>
  >({});
  const [imagesByKey, setImagesByKey] = useState<
    Record<string, InlineImageDraft[]>
  >({});
  const [attachmentsByKey, setAttachmentsByKey] = useState<
    Record<string, string[]>
  >({});
  const [composerDragOver, setComposerDragOver] = useState(false);
  const [inlineSuggestions, setInlineSuggestions] = useState<
    InlineSuggestionItem[]
  >([]);
  const [suggestionIndex, setSuggestionIndex] = useState(0);

  // --------------------------------------------------------------------------
  // Shell Chrome, Responsive Drawer, Inspector, Desktop Preview & Modals
  // --------------------------------------------------------------------------
  const [sidebarCollapsed, setSidebarCollapsed] = useState(false);
  const [mobileDrawerOpen, setMobileDrawerOpen] = useState(false);

  useEffect(() => {
    if (mobileDrawerOpen) {
      searchChatsRef.current?.focus();
    }
  }, [mobileDrawerOpen]);
  const [chatOptionsOpen, setChatOptionsOpen] = useState(false);
  const [inspectorOpen, setInspectorOpen] = useState(false);
  const [inspectorTab, setInspectorTab] =
    useState<InspectorTabName>('activity');
  const [agentsCcOpen, setAgentsCcOpen] = useState(false);
  const [selectedWorktreeId, setSelectedWorktreeId] = useState<string | null>(
    null,
  );
  const [worktreeCounts, setWorktreeCounts] = useState<
    Record<string, WorktreeSummary['changes']>
  >({});

  // Modals
  const [schedulesOpen, setSchedulesOpen] = useState(false);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [settingsTab, setSettingsTab] = useState<SettingsTab | null>(null);
  const [memoriesOpen, setMemoriesOpen] = useState(false);
  const [doctorOpen, setDoctorOpen] = useState(false);
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [paletteView, setPaletteView] = useState<'palette' | 'shortcuts'>(
    'palette',
  );
  const [folderModalOpen, setFolderModalOpen] = useState(false);
  const [attachModalOpen, setAttachModalOpen] = useState(false);
  const [exportModalOpen, setExportModalOpen] = useState(false);
  const [exportJsonText, setExportJsonText] = useState('');
  const [tasksModalOpen, setTasksModalOpen] = useState(false);
  const [inspectedSubagent, setInspectedSubagent] =
    useState<SubagentSnapshot | null>(null);
  const [manageDialog, setManageDialog] = useState<ManageDialogState>({
    open: false,
    kind: 'rename',
    sessionId: null,
    title: '',
    description: '',
    confirmLabel: 'Save',
  });

  // Desktop Native State
  const [desktopProjects, setDesktopProjects] = useState<LauncherProject[]>([]);
  const [previewBarOpen, setPreviewBarOpen] = useState(false);
  const [previewUrl, setPreviewUrl] = useState<string | null>(null);
  const [previewAddressInput, setPreviewAddressInput] = useState('');
  const [detectedPortUrls, setDetectedPortUrls] = useState<string[]>([]);
  const [pickingElement, setPickingElement] = useState(false);
  const previewBarOpenRef = useRef(previewBarOpen);
  previewBarOpenRef.current = previewBarOpen;
  /** Hiding the bar closes the preview beside the chat with it. */
  const togglePreview = useCallback(async () => {
    if (!previewBarOpenRef.current) {
      setPreviewBarOpen(true);
      return;
    }
    setPreviewBarOpen(false);
    setPreviewUrl(null);
    setPickingElement(false);
    await previewClose().catch(() => {});
  }, []);
  const [availableUpdate, setAvailableUpdate] = useState<string | null>(null);

  // Refs for async event handlers & focus ergonomics
  const promptRef = useRef<HTMLTextAreaElement | null>(null);
  const previewAddressRef = useRef<HTMLInputElement | null>(null);
  const searchChatsRef = useRef<HTMLInputElement | null>(null);
  const menuButtonRef = useRef<HTMLButtonElement | null>(null);
  const drawerRef = useRef<HTMLDivElement | null>(null);
  const conversationRef = useRef<HTMLElement | null>(null);
  const conversationBodyRef = useRef<HTMLDivElement | null>(null);
  /** Whether the view follows the end of the chat. */
  const followEndRef = useRef(true);
  const lastScrollTopRef = useRef(0);
  /** Distance to the end to keep while older messages load above. */
  const keepFromEndRef = useRef<number | null>(null);
  const [answeringId, setAnsweringId] = useState<string | null>(null);
  const mcpIframeMapRef = useRef<
    Map<string, { iframe: HTMLIFrameElement | null; app: MountedMcpApp }>
  >(new Map());

  const selectedSessionRef = useRef<string | null>(null);
  selectedSessionRef.current = selectedSessionId;
  /** The app that waits for each approval. */
  const mcpApprovalFramesRef = useRef<Map<string, HTMLIFrameElement>>(
    new Map(),
  );
  const runStatesRef = useRef<RunSnapshot[]>([]);
  /** How many status snapshots the page has applied. */
  const statusAppliedRef = useRef(0);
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
            setSessionInfo(info as SessionInfoResponse);
          }
        },
        failed: setBannerError,
        isBusy: (err) => err instanceof ApiError && err.status === 409,
        epoch: getConnectionEpoch,
      }),
  );
  /** How often plan mode was chosen here, to ignore replies asked for before. */
  const planChoicesRef = useRef(0);
  /** The mode a run just carried, which the host saves only as it starts. */
  const planSentRef = useRef({ session: '', on: false, at: 0 });
  /** A new chat has no place to save it until its first run. */
  const choosePlanMode = (on: boolean) => {
    planChoicesRef.current += 1;
    setPlanMode(on);
    if (selectedSessionId && !demoMode) planSaver.choose(selectedSessionId, on);
  };
  const approvalCeilingRef = useRef(approvalCeiling);
  approvalCeilingRef.current = approvalCeiling;
  const includeArchivedRef = useRef(includeArchivedMessages);
  includeArchivedRef.current = includeArchivedMessages;
  const historySyncKeyRef = useRef('');
  const metaSyncKeyRef = useRef('');
  const runsKeyRef = useRef('');
  const postingRef = useRef<Set<string>>(new Set());
  // What the desktop app was last told, to notice a run that ended.
  const workingRunsRef = useRef<Set<string | null | undefined>>(new Set());
  const toldWaitingRef = useRef<number | null>(null);

  const currentDraftKey = selectedSessionId || 'new';
  const promptValue = draftsByKey[currentDraftKey] ?? '';
  const queuedPrompt = queuedByKey[currentDraftKey];
  const isPostingCurrent = Boolean(postingKeys[currentDraftKey]);
  const currentComments = commentsByKey[currentDraftKey] ?? [];
  const inlineImages = imagesByKey[currentDraftKey] ?? NO_IMAGES;
  const attachments = attachmentsByKey[currentDraftKey] ?? NO_ATTACHMENTS;

  const updateAttachmentsForKey = useCallback(
    (key: string, updater: (prev: string[]) => string[]) => {
      setAttachmentsByKey((prev) => {
        const nextList = updater(prev[key] ?? []);
        if (nextList.length === 0) {
          if (!(key in prev)) return prev;
          const copy = { ...prev };
          delete copy[key];
          return copy;
        }
        return { ...prev, [key]: nextList };
      });
    },
    [],
  );

  const activeProfile = selectedSessionId
    ? sessionInfo?.profile || newChatProfile
    : newChatProfile;
  const activeModel = selectedSessionId
    ? sessionInfo?.model || newModel
    : newModel;
  const activeFolder = selectedSessionId
    ? sessionInfo?.folder ?? ''
    : newFolder;

  const activeRunState: RunSnapshot | null = useMemo(() => {
    if (!hostStatus || !selectedSessionId) return null;
    return (
      hostStatus.states.find((s) => s.session === selectedSessionId) ?? null
    );
  }, [hostStatus, selectedSessionId]);

  const isBusy = isRunActive(activeRunState);
  const chatProblem = selectedSessionId ? sessionInfo?.profile_error : null;
  const serverNotice = chatProblem
    ? {
        title: `This chat can’t use its server “${activeProfile}”.`,
        detail: chatProblem,
      }
    : serverProblem(
        modelProblem,
        activeProfile,
        profiles.find((p) => p.name === activeProfile)?.endpoint,
      );
  const noticeKey = serverNotice && serverNotice.title + serverNotice.detail;
  // Not one that answers and only has no list of models.
  const serverDown =
    connected && serverProblem(modelProblem, activeProfile, null) !== null;
  const isCompacting = isRunCompacting(activeRunState);
  const readOnlyHost = approvalCeiling === 'read-only';
  const chatLockedReadOnly = Boolean(
    selectedSessionId && sessionInfo?.approval_locked,
  );
  const effectiveApprovalMode: ApprovalMode =
    readOnlyHost || chatLockedReadOnly ? 'read-only' : approvalMode;

  const chooseApprovalMode = (mode: ApprovalMode) => {
    setApprovalMode(mode);
    if (selectedSessionId && !demoMode) rememberApproval(selectedSessionId, mode);
  };

  const updateDraftForKey = useCallback((key: string, val: string) => {
    setDraftsByKey((prev) => {
      if (!val) {
        if (!(key in prev)) return prev;
        const copy = { ...prev };
        delete copy[key];
        return copy;
      }
      return { ...prev, [key]: val };
    });
    setQueuedByKey((prev) => {
      if (!(key in prev)) return prev;
      if (!val.trim()) {
        const copy = { ...prev };
        delete copy[key];
        return copy;
      }
      return { ...prev, [key]: val };
    });
  }, []);

  // --------------------------------------------------------------------------
  // Server-First Model Discovery Sync
  // --------------------------------------------------------------------------
  const modelsAskedRef = useRef(0);
  const syncModels = useCallback(
    async (opts?: {
      sessionId?: string | null;
      profileName?: string;
      pinnedModel?: string | null;
    }) => {
      if (demoMode) return;
      const targetSession =
        opts?.sessionId !== undefined
          ? opts.sessionId
          : selectedSessionRef.current;
      const targetProfile = opts?.profileName ?? activeProfile;
      const profileEntry = profilesRef.current.find(
        (p) => p.name === targetProfile,
      );
      const asked = ++modelsAskedRef.current;
      // A reply for a chat or profile that was left meanwhile is not shown, nor
      // one that a later question has overtaken.
      const stale = () =>
        asked !== modelsAskedRef.current ||
        selectedSessionRef.current !== (targetSession ?? null) ||
        (!targetSession &&
          opts?.profileName !== undefined &&
          newChatProfileRef.current !== targetProfile);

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
            : newModelRef.current || null,
          pinnedSessionModel: targetSession ? opts?.pinnedModel : null,
        });
        setModels(resolved.models);
        setModelSource(resolved.source);
        setModelProblem(resolved.discoveryError || null);
        // A model that was chosen stays, also when the server does not list it.
        if (!targetSession && !newModelRef.current) {
          setNewModel(resolved.selectedModel);
        }
      } catch (err) {
        if (stale()) return;
        const resolved = resolveServerFirstModels({
          response: null,
          configuredFallback: profileEntry?.model,
          currentSelection: targetSession
            ? opts?.pinnedModel
            : newModelRef.current || null,
          pinnedSessionModel: targetSession ? opts?.pinnedModel : null,
          error: err instanceof Error ? err.message : 'Discovery failed',
        });
        setModels(resolved.models);
        setModelSource(resolved.source);
        setModelProblem(resolved.discoveryError || null);
        // A model that was chosen stays, also when the server does not list it.
        if (!targetSession && !newModelRef.current) {
          setNewModel(resolved.selectedModel);
        }
      }
    },
    [demoMode, activeProfile],
  );

  /** Read the host's servers again, as after one is added or changed. */
  const refreshServers = useCallback(async () => {
    if (demoMode) return;
    const res = await getProfiles();
    const list = res.profiles ?? [];
    const before = profilesRef.current;
    const lastDefault = defaultProfileRef.current;
    const nextDefault = res.default_profile || list[0]?.name || 'local';
    setEditsServers(Boolean(res.edits_servers));
    setProfiles(list);
    profilesRef.current = list;
    setDefaultProfile(nextDefault);
    defaultProfileRef.current = nextDefault;

    // A new chat follows the default it was on, and leaves a server that is
    // gone. Its model goes too when the server was given another one.
    const chosen = newChatProfileRef.current;
    const entry = list.find((p) => p.name === chosen);
    const next = !entry || chosen === lastDefault ? nextDefault : chosen;
    if (
      next !== chosen ||
      entry?.model !== before.find((p) => p.name === chosen)?.model
    ) {
      setNewChatProfile(next);
      newChatProfileRef.current = next;
      setNewModel('');
      newModelRef.current = '';
    }

    const sid = selectedSessionRef.current;
    if (!sid) {
      await syncModels({ sessionId: null, profileName: next });
      return;
    }
    const info = await getSessionInfo(sid);
    if (selectedSessionRef.current !== sid) return;
    setSessionInfo(info);
    await syncModels({
      sessionId: sid,
      profileName: info.profile,
      pinnedModel: info.model,
    });
  }, [demoMode, syncModels]);

  // --------------------------------------------------------------------------
  // Sessions List, Transcript History, Metadata & Timeline Loaders
  // --------------------------------------------------------------------------
  const sessionsShownRef = useRef({ list: '', count: 0 });
  const sessionsAskedRef = useRef(0);
  const refreshSessionsList = useCallback(
    async (more = false) => {
      if (demoMode) return;
      const asked = ++sessionsAskedRef.current;
      const list = `${showArchivedList}|${sessionSearch}`;
      const shown =
        sessionsShownRef.current.list === list
          ? sessionsShownRef.current.count
          : 0;
      // A refresh keeps the pages that were opened with "More conversations".
      const wanted = more ? shown + 1 : shown;
      let found: SessionSummaryItem[] = [];
      let offset: number | null = 0;
      do {
        const page = await getSessions({
          offset,
          archived: showArchivedList,
          search: sessionSearch,
        });
        found = [...found, ...(page.sessions ?? [])];
        offset = page.next_offset ?? null;
      } while (offset !== null && found.length < wanted);
      if (asked !== sessionsAskedRef.current) return;
      sessionsShownRef.current = { list, count: found.length };
      setNextSessionsOffset(offset);
      setSessions(found);
    },
    [demoMode, showArchivedList, sessionSearch],
  );

  const fetchHistoryAndMeta = useCallback(
    async (
      sessionId: string,
      opts?: {
        includeArchived?: boolean;
        older?: boolean;
        meta?: boolean;
        /** Show only the latest page, not joined to what is loaded. */
        fresh?: boolean;
      },
    ) => {
      const includeArch =
        opts?.includeArchived ?? includeArchivedRef.current;
      const planChoices = planChoicesRef.current;
      const pagePromise = getSessionHistory(sessionId, {
        before: opts?.older ? nextBeforeSeq : null,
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

      setEntries((prev) => {
        if (!opts?.older) {
          const firstSeq = page.entries?.[0]?.seq ?? -Infinity;
          const kept = opts?.fresh
            ? []
            : prev.filter((e) => e.seq < firstSeq);
          const map = new Map(kept.map((e) => [e.seq, e]));
          for (const e of page.entries ?? []) map.set(e.seq, e);
          return [...map.values()].sort((a, b) => a.seq - b.seq);
        }
        const map = new Map(prev.map((e) => [e.seq, e]));
        for (const e of page.entries ?? []) map.set(e.seq, e);
        return [...map.values()].sort((a, b) => a.seq - b.seq);
      });
      if (opts?.older || opts?.fresh || nextBeforeSeq === null) {
        setNextBeforeSeq(page.next_before ?? null);
      }

      if (info) {
        setSessionInfo(info);
        // Another tab or the terminal may have changed it.
        const sent = planSentRef.current;
        if (sent.session === sessionId && Date.now() - sent.at < 3000) {
          setPlanMode(sent.on);
        } else if (planChoices === planChoicesRef.current) {
          setPlanMode(planSaver.pending(sessionId) ?? Boolean(info.plan_mode));
        }
        if (info.draft) {
          setDraftsByKey((prev) =>
            sessionId in prev ? prev : { ...prev, [sessionId]: info.draft! },
          );
        }
        if (info.draft_too_large) {
          setBannerError(
            'The saved composer draft exceeds the browser limit. Recover it on the host CLI.',
          );
        }
      }

      if (tl && Array.isArray(tl.turns)) {
        setTimelineTurns(tl.turns);
        setSelectedTurnIndex(Math.max(0, tl.turns.length - 1));
      }
      return info;
    },
    [nextBeforeSeq],
  );

  const loadMcpWidgets = useCallback(async () => {
    if (demoMode) return;
    try {
      const data = await getMcpApps();
      const apps = Array.isArray(data?.apps) ? data.apps : [];
      if (apps.length === 0) {
        setMountedMcpApps([]);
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
              defaultTool: desc.tools?.[0] || '',
              ...payloadBody,
            },
          };
        }),
      );
      setMountedMcpApps(hydrated);
    } catch {
      setMountedMcpApps([]);
    }
  }, [demoMode]);

  const openSession = useCallback(
    async (sessionId: string | null) => {
      setMobileDrawerOpen(false);
      setChatOptionsOpen(false);
      const switching = selectedSessionRef.current !== sessionId;
      selectedSessionRef.current = sessionId;
      setSelectedSessionId(sessionId);
      if (switching) {
        // Nothing of the chat being left may show in, or join, the next one.
        setSessionInfo(null);
        setEntries([]);
        setTimelineTurns([]);
        setSelectedTurnIndex(0);
        setNextBeforeSeq(null);
        setSelectedWorktreeId(null);
        setAgentsCcOpen(false);
        followEndRef.current = true;
        keepFromEndRef.current = null;
        setApprovalMode((current) =>
          clampApproval(
            (sessionId && savedApproval(sessionId)) ||
              clampApproval(defaultApprovalRef.current, current),
            approvalCeilingRef.current,
          ),
        );
      }
      historySyncKeyRef.current = '';
      metaSyncKeyRef.current = '';
      setInlineSuggestions([]);

      if (!sessionId) {
        if (switching) setPlanMode(false);
        await syncModels({
          sessionId: null,
          profileName: newChatProfileRef.current,
        });
        queueMicrotask(() => promptRef.current?.focus());
        return;
      }

      if (demoMode) return;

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
        setBannerError(err instanceof Error ? err.message : 'Could not open chat');
      }
    },
    [
      syncModels,
      demoMode,
      fetchHistoryAndMeta,
      loadMcpWidgets,
    ],
  );

  const openSessionRef = useRef(openSession);
  openSessionRef.current = openSession;

  // --------------------------------------------------------------------------
  // Host Status Application (SSE & Poll)
  // --------------------------------------------------------------------------
  const applyStatusSnapshot = useCallback(
    async (result: HostStatusResponse) => {
      statusAppliedRef.current += 1;
      setHostStatus(result);
      runStatesRef.current = result.states ?? [];
      void planSaver.flush();
      setWorkspacePath(result.workspace);
      const ceiling =
        result.approval_ceiling ||
        (result.approval_locked ? 'read-only' : result.approval_mode) ||
        'ask';
      setApprovalCeiling(ceiling);
      approvalCeilingRef.current = ceiling;
      setApprovalMode((prev) => clampApproval(prev, ceiling));
      setBannerError((prev) => (prev?.endsWith(OFFLINE_NOTE) ? null : prev));

      if (desktop) {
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
          void pageActivity(waiting, finished).catch(() => {});
        }
      }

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

        // Refresh worktree counts when worktree subagents are active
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
              setWorktreeCounts(map);
            })
            .catch(() => {});
        }
      }
    },
    [desktop, refreshSessionsList, fetchHistoryAndMeta],
  );

  /**
   * Ask for the status and show it, unless a newer snapshot was shown while the
   * reply was on its way: the live stream would not correct the older one.
   */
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

  // --------------------------------------------------------------------------
  // Connect / Disconnect / Gateway Lifecycle
  // --------------------------------------------------------------------------
  const openSettings = (tab: SettingsTab | null = null) => {
    setMobileDrawerOpen(false);
    setSettingsTab(tab ?? (serverDown ? 'servers' : null));
    setSettingsOpen(true);
  };
  const openSettingsRef = useRef(openSettings);
  openSettingsRef.current = openSettings;

  const connectWithToken = useCallback(
    async (tokenValue: string, remember: boolean) => {
      const epoch = setAuthToken(tokenValue);
      setConnecting(true);
      setBannerError(null);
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
        setDemoMode(false);
        setGatewayStateText(null);
        setGatewayPaused(false);
        setEditsServers(Boolean(profilesRes.edits_servers));
        setProfiles(profilesRes.profiles ?? []);
        profilesRef.current = profilesRes.profiles ?? [];
        const defProf =
          profilesRes.default_profile ||
          profilesRes.profiles?.[0]?.name ||
          'local';
        setDefaultProfile(defProf);
        setNewChatProfile(defProf);
        newChatProfileRef.current = defProf;
        setNewModel('');
        newModelRef.current = '';
        setNewOverrides({});
        setRemoteCommands(commandsRes.commands ?? []);

        const initialApproval: ApprovalMode = statusRes.approval_locked
          ? 'read-only'
          : desktop
            ? 'ask'
            : statusRes.approval_mode || 'ask';
        defaultApprovalRef.current = initialApproval;
        setApprovalMode(initialApproval);

        await applyStatusSnapshot(statusRes);
        await refreshSessionsList(false);

        setConnected(true);
        const latestSession = statusRes.states?.at(-1)?.session ?? null;
        const saved = latestSession && savedApproval(latestSession);
        if (saved) {
          setApprovalMode(clampApproval(saved, approvalCeilingRef.current));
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
        setConnected(false);
        setBannerError(msg);
      } finally {
        setConnecting(false);
      }
    },
    [desktop, applyStatusSnapshot, openSession, refreshSessionsList],
  );

  const handleDisconnect = useCallback(() => {
    setAuthToken(gatewayMode ? 'gateway' : '');
    rememberToken('');
    setConnected(false);
    setSelectedSessionId(null);
    selectedSessionRef.current = null;
    setSessionInfo(null);
    setEntries([]);
    setSessions([]);
    setDraftsByKey({});
    setQueuedByKey({});
    setPostingKeys({});
    postingRef.current.clear();
    planSaver.clear();
    mcpApprovalFramesRef.current.clear();
    runStatesRef.current = [];
    setCommentsByKey({});
    setAttachmentsByKey({});
    setImagesByKey({});
    setNewOverrides({});
    setLocalMcpApprovals([]);
    setSelectedWorktreeId(null);
    setPlanMode(false);
    workingRunsRef.current = new Set();
    toldWaitingRef.current = null;
    setInspectorOpen(false);
    setMobileDrawerOpen(false);
    setBannerError(null);
    if (gatewayMode) {
      setGatewayPaused(true);
      setGatewayStateText('Disconnected. Your computer stays paired.');
    }
  }, [gatewayMode]);

  const enterDemoStudio = useCallback(() => {
    setDemoMode(true);
    setConnected(true);
    setConnecting(false);
    setBannerError(null);
    setWorkspacePath('~/Code/builder');
    const demoProfiles: ProfileEntry[] = [
      {
        name: 'local',
        model: 'Qwen/Qwen3-32B',
        api: 'openai',
        endpoint: '127.0.0.1:8080',
      },
      {
        name: 'anthropic',
        model: 'claude-sonnet-4-20250514',
        api: 'anthropic',
        endpoint: 'api.anthropic.com',
      },
    ];
    const demoModels: ModelCatalogEntry[] = [
      { id: 'Qwen/Qwen3-32B', context_window: 131072 },
      { id: 'claude-sonnet-4-20250514', context_window: 200000 },
      { id: 'gemini-2.5-pro', context_window: 1048576 },
    ];
    setProfiles(demoProfiles);
    setDefaultProfile('local');
    setNewChatProfile('local');
    setModels(demoModels);
    setModelSource('server');
    setNewModel(demoModels[0].id);
    setApprovalCeiling('trust');
    setApprovalMode('ask');
    setInspectorOpen(true);
    setInspectorTab('changes');
    setSessions([
      {
        id: 'sess-demo-1',
        title: 'Server-first model discovery & Radix Studio UI',
        profile: 'local',
        folder: 'web',
      },
      {
        id: 'sess-demo-2',
        title: 'Tauri 2 Native Launcher & Live Port Detection',
        profile: 'anthropic',
        folder: 'desktop',
      },
    ]);
    setSelectedSessionId('sess-demo-1');
    setSessionInfo({
      id: 'sess-demo-1',
      title: 'Server-first model discovery & Radix Studio UI',
      profile: 'local',
      model: 'Qwen/Qwen3-32B',
      folder: 'web',
      tip: 2,
      overrides: [],
    });
    setEntries([
      {
        seq: 1,
        active: true,
        message: {
          role: 'user',
          content:
            'Audit our model discovery and upgrade Mission Control to use live server models with custom searchable Radix + cmdk comboboxes.',
        },
      },
      {
        seq: 2,
        active: true,
        message: {
          role: 'assistant',
          reasoning:
            'Verified GET /api/models server-first contract and wired Radix Popover + cmdk searchable comboboxes across all surfaces.',
          content:
            'I have wired Server-First Live Model Discovery across the Studio Composer, Schedule Studio, and Tabbed Settings Hub.\n\n- **Live Provenance**: Displays `Live from server` when `Endpoint::discover_models()` reports active models.\n- **Keyboard Ergonomics**: Press `⌘K` for the fuzzy Command Palette or paste screenshots directly with `⌘V`.',
        },
      },
    ]);
    setTimelineTurns([
      {
        turn_index: 1,
        user_seq: 1,
        end_seq: 2,
        label: 'Server-first model discovery',
      },
    ]);
  }, []);

  const bootstrapFnsRef = useRef({ connectWithToken, enterDemoStudio });
  bootstrapFnsRef.current = { connectWithToken, enterDemoStudio };
  const bootstrappedRef = useRef(false);

  // Bootstrap Auth on Page Load (strictly once per page mount)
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
          setGatewayMode(true);
          if (gw.connected) {
            await bootstrapFnsRef.current.connectWithToken('gateway', false);
          } else {
            const devName = gw.device?.name;
            setGatewayStateText(
              gw.paired
                ? `${devName || 'Your computer'} is offline. Start Buildog there, or generate a fresh pairing command.`
                : 'Buildog is waiting for a computer.',
            );
            setConnecting(false);
          }
          return;
        }
      } catch (err) {
        if (getConnectionEpoch() !== initialEpoch) return;
        if (
          err instanceof ApiError &&
          Boolean(err.body?.gateway)
        ) {
          setGatewayMode(true);
          setGatewayStateText('Buildog is waiting for a computer.');
          setBannerError(err.message);
          setConnecting(false);
          return;
        }
      }

      if (getConnectionEpoch() !== initialEpoch) return;
      const remembered = savedToken();
      if (remembered) {
        await bootstrapFnsRef.current.connectWithToken(remembered, true);
      } else {
        setConnecting(false);
      }
    })();
  }, []);

  // Gateway offline polling until host pairs/connects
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
          setGatewayStateText(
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

  // Live SSE `/api/events` stream + polling fallback when SSE drops or is unavailable
  useEffect(() => {
    if (!connected || demoMode) return;
    let liveFlag = false;
    const sub = connectEventStream({
      onStatus: (snap) => {
        void applyStatusSnapshot(snap);
      },
      onStreamStateChange: (isLive) => {
        liveFlag = isLive;
        setSseLive(isLive);
      },
    });

    const pollTimer = setInterval(() => {
      if (!liveFlag && !document.hidden) {
        void refreshStatus().catch((err) => {
            setBannerError(
              `${errorText(err, 'Status check failed')} · ${OFFLINE_NOTE}`,
            );
          });
      }
    }, 1200);

    return () => {
      sub.close();
      clearInterval(pollTimer);
    };
  }, [connected, demoMode, applyStatusSnapshot, refreshStatus]);

  // Reload sessions list on search or archived filter change
  useEffect(() => {
    if (!connected || demoMode) return;
    const timer = setTimeout(() => {
      void refreshSessionsList(false).catch(() => {});
    }, sessionSearch ? 180 : 0);
    return () => clearTimeout(timer);
  }, [connected, demoMode, showArchivedList, sessionSearch]);

  // Reload transcript when `Include rewound and cleared messages` checkbox toggles
  useEffect(() => {
    if (!connected || demoMode || !selectedSessionId) return;
    void fetchHistoryAndMeta(selectedSessionId, {
      includeArchived: includeArchivedMessages,
      meta: false,
      fresh: true,
    });
  }, [includeArchivedMessages]);

  // Another tab or the terminal may have renamed or changed the open chat.
  const syncOnReturnRef = useRef<() => void>(() => {});
  syncOnReturnRef.current = () => {
    if (!connected || demoMode || document.hidden) return;
    const sid = selectedSessionRef.current;
    if (sid) void fetchHistoryAndMeta(sid, { meta: true }).catch(() => {});
    void refreshSessionsList(false).catch(() => {});
  };
  useEffect(() => {
    const onVisible = () => syncOnReturnRef.current();
    document.addEventListener('visibilitychange', onVisible);
    return () => document.removeEventListener('visibilitychange', onVisible);
  }, []);

  // The servers may have been changed in the terminal meanwhile.
  useEffect(() => {
    if (settingsOpen && connected) void refreshServers().catch(() => {});
  }, [settingsOpen, connected, refreshServers]);

  // A server that did not answer is asked again until it does.
  const askServerAgainRef = useRef<() => Promise<void>>(async () => {});
  askServerAgainRef.current = () =>
    syncModels({
      pinnedModel: selectedSessionRef.current ? sessionInfo?.model : null,
    });
  useEffect(() => {
    if (!serverDown) return;
    let asking = false;
    const ask = async () => {
      if (asking || document.hidden) return;
      asking = true;
      await askServerAgainRef.current();
      asking = false;
    };
    const timer = setInterval(() => void ask(), 15_000);
    const onFocus = () => void ask();
    window.addEventListener('focus', onFocus);
    return () => {
      clearInterval(timer);
      window.removeEventListener('focus', onFocus);
    };
  }, [serverDown]);

  // --------------------------------------------------------------------------
  // Conversation Scrolling: follow the end unless the user scrolled up
  // --------------------------------------------------------------------------
  const scrollToEnd = useCallback(() => {
    const view = conversationRef.current;
    if (!view || !followEndRef.current) return;
    view.scrollTop = view.scrollHeight;
    lastScrollTopRef.current = view.scrollTop;
  }, []);

  const handleConversationScroll = () => {
    const view = conversationRef.current;
    if (!view) return;
    const left = view.scrollHeight - view.clientHeight - view.scrollTop;
    if (left <= 2) followEndRef.current = true;
    else if (view.scrollTop < lastScrollTopRef.current) {
      followEndRef.current = false;
    } else if (left < 40) followEndRef.current = true;
    lastScrollTopRef.current = view.scrollTop;
  };

  // Streamed text, loaded pictures and the approval card all change a height.
  useEffect(() => {
    const view = conversationRef.current;
    const body = conversationBodyRef.current;
    if (!connected || !view || !body || typeof ResizeObserver !== 'function') {
      return;
    }
    const observer = new ResizeObserver(() => scrollToEnd());
    observer.observe(view);
    observer.observe(body);
    return () => observer.disconnect();
  }, [connected, scrollToEnd]);

  useLayoutEffect(() => {
    const view = conversationRef.current;
    if (view && keepFromEndRef.current !== null) {
      view.scrollTop = view.scrollHeight - keepFromEndRef.current;
      keepFromEndRef.current = null;
      lastScrollTopRef.current = view.scrollTop;
      return;
    }
    scrollToEnd();
  }, [entries, scrollToEnd]);

  const loadOlderMessages = async () => {
    const view = conversationRef.current;
    if (!selectedSessionId) return;
    followEndRef.current = false;
    keepFromEndRef.current = view ? view.scrollHeight - view.scrollTop : null;
    try {
      await fetchHistoryAndMeta(selectedSessionId, { older: true, meta: false });
    } catch (err) {
      keepFromEndRef.current = null;
      setBannerError(errorText(err, 'Could not load earlier messages'));
    }
  };

  // --------------------------------------------------------------------------
  // Run Execution, Compaction Queue Auto-Dispatch & Uncertain POST Recovery
  // --------------------------------------------------------------------------
  const executeRun = useCallback(
    async (
      operation: RunOperation,
      opts?: {
        autoExecute?: boolean;
        overridePrompt?: string;
        /** Leave plan mode with this run. */
        leavePlan?: boolean;
        /** The composer's text, when the message sent was built from it. */
        composerText?: string;
      },
    ) => {
      const sid = selectedSessionRef.current;
      const key = sid || 'new';
      if (postingRef.current.has(key) || sessionInfo?.archived) return;

      const epoch = getConnectionEpoch();
      const requestId = createRequestId();
      const sendsMessage = operation.action === 'message';
      const rawSubmitted =
        sendsMessage && typeof operation.prompt === 'string'
          ? operation.prompt
          : opts?.overridePrompt ?? draftsByKey[key] ?? '';

      const comments = sendsMessage ? commentsByKey[key] ?? [] : [];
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
          setBannerError(
            `Message is ${byteLen.toLocaleString()} bytes (limit: 65,536). Shorten it before sending.`,
          );
          return;
        }
      }

      // If current chat is inside context compaction, queue the draft cleanly!
      if (isCompacting && operation.action === 'message') {
        if (!rawSubmitted.trim()) return;
        setQueuedByKey((prev) => ({ ...prev, [key]: rawSubmitted }));
        return;
      }
      if (isBusy) return;

      if (demoMode) {
        if (effectiveOperation.action === 'message') {
          const baseSeq = (entries.at(-1)?.seq ?? 0) + 1;
          setEntries((prev) => [
            ...prev,
            {
              seq: baseSeq,
              active: true,
              message: {
                role: 'user',
                content: effectiveOperation.prompt,
              },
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
          updateDraftForKey(key, '');
          setCommentsByKey((prev) => ({ ...prev, [key]: [] }));
          setImagesByKey((prev) => ({ ...prev, [key]: [] }));
          updateAttachmentsForKey(key, () => []);
        }
        return;
      }

      const wasQueuedSend =
        operation.action === 'message' &&
        queuedByKey[key]?.trim() === rawSubmitted.trim();

      postingRef.current.add(key);
      setPostingKeys((prev) => ({ ...prev, [key]: true }));
      setInlineSuggestions([]);
      setBannerError(null);

      try {
        // A change of the chat still on its way would refuse the run.
        await planSaver.flush();
        if (epoch !== getConnectionEpoch()) return;
        // A saved chat has its plan mode at the host, where another tab may
        // have changed it: a run carries only what the host does not have yet.
        // Carrying a plan out leaves plan mode, which this render still has.
        const planToSend = opts?.autoExecute || opts?.leavePlan
          ? false
          : sid
            ? planSaver.pending(sid)
            : planMode;
        if (sid) planSaver.sent(sid);
        const overrides = Object.entries(newOverrides).map(
          ([name, value]) => `${name}=${value}`,
        );
        const res = await startRun({
          request_id: requestId,
          session: sid,
          profile: sid ? null : newChatProfile,
          workspace: sid ? null : newFolder,
          approval: effectiveApprovalMode,
          operation: effectiveOperation,
          ...(!sid && newModel ? { model: newModel } : {}),
          ...(!sid && overrides.length > 0 ? { overrides } : {}),
          ...(planToSend !== undefined ? { plan_mode: planToSend } : {}),
          ...(opts?.autoExecute ? { auto_execute: true } : {}),
          ...(sendsMessage && attachments.length > 0
            ? { attachments: [...attachments] }
            : {}),
          ...(sendsMessage && inlineImages.length > 0
            ? {
                inline_images: inlineImages.map(({ name, data }) => ({
                  name,
                  data,
                })),
              }
            : {}),
        });

        // Clear draft ONLY if the user hasn't edited it to something else while saving
        if (sendsMessage) {
          setDraftsByKey((prev) => {
            // The composer sends its text trimmed.
            const sent = opts?.composerText ?? rawSubmitted;
            if ((prev[key] ?? '').trim() !== sent.trim()) return prev;
            const copy = { ...prev };
            delete copy[key];
            return copy;
          });
          setCommentsByKey((prev) => {
            const copy = { ...prev };
            delete copy[key];
            return copy;
          });
          setImagesByKey((prev) => ({ ...prev, [key]: [] }));
          updateAttachmentsForKey(key, () => []);
        }
        if (wasQueuedSend) {
          setQueuedByKey((prev) => {
            // The composer sends its text trimmed.
            if ((prev[key] ?? '').trim() !== rawSubmitted.trim()) return prev;
            const copy = { ...prev };
            delete copy[key];
            return copy;
          });
        }

        if (res.session) {
          rememberApproval(res.session, approvalMode);
          if (planToSend !== undefined) {
            planSentRef.current = {
              session: res.session,
              on: planToSend,
              at: Date.now(),
            };
          }
        }
        if (!sid) setNewOverrides({});
        followEndRef.current = true;
        if (selectedSessionRef.current === sid && res.session) {
          await openSession(res.session);
        }
        await refreshSessionsList(false);
        await refreshStatus();
      } catch (err) {
        if (epoch !== getConnectionEpoch()) return;
        if (wasQueuedSend) {
          setQueuedByKey((prev) => {
            const copy = { ...prev };
            delete copy[key];
            return copy;
          });
        }
        const message = err instanceof Error ? err.message : 'Request failed';
        // Preserve draft and warn user — NEVER auto-replay an uncertain POST!
        setBannerError(`${message} · Check this chat before sending again.`);
        try {
          const accepted = await refreshStatus((snap) =>
            Boolean(snap.states?.some((s) => s.run_id === requestId)),
          );
          if (accepted) await refreshSessionsList(false);
          else if (opts?.leavePlan) setPlanMode(true);
        } catch {
          // Keep original uncertain error banner visible
        }
      } finally {
        postingRef.current.delete(key);
        setPostingKeys((prev) => {
          const copy = { ...prev };
          delete copy[key];
          return copy;
        });
      }
    },
    [
      sessionInfo?.archived,
      draftsByKey,
      commentsByKey,
      isCompacting,
      isBusy,
      demoMode,
      entries,
      activeProfile,
      activeModel,
      updateDraftForKey,
      queuedByKey,
      newChatProfile,
      newFolder,
      effectiveApprovalMode,
      newModel,
      newOverrides,
      approvalMode,
      planMode,
      attachments,
      inlineImages,
      updateAttachmentsForKey,
      openSession,
      refreshSessionsList,
      refreshStatus,
    ],
  );

  // Auto-dispatch queued message once context compaction completes!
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
  //MCP App Sandboxed Iframe PostMessage Bridge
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
          matched.app.renderPayload,
          '*',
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
          // The host goes by the chat's saved plan mode too.
          await planSaver.flush();
          const res = await callMcpAppTool({
            server: matched.app.desc.server,
            tool,
            arguments: args,
            session,
            approval: effectiveApprovalMode,
            plan_mode: planMode,
          });
          if (res.status === 'awaiting_approval' && res.approval_id) {
            if (matched.iframe) {
              mcpApprovalFramesRef.current.set(res.approval_id, matched.iframe);
            }
            setLocalMcpApprovals((prev) => [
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
          setBannerError(errMsg);
          matched.iframe?.contentWindow?.postMessage(
            { type: 'mcp_app_result', ok: false, text: errMsg },
            '*',
          );
        }
      }
    };
    window.addEventListener('message', onMessage);
    return () => window.removeEventListener('message', onMessage);
  }, [effectiveApprovalMode, planMode]);

  // --------------------------------------------------------------------------
  // Desktop Native Bridge Events & Live Preview Port Detection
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
          setPreviewAddressInput((typed) => typed || last);
        }
        if (ready.preview) {
          setPreviewBarOpen(true);
          setPreviewUrl(ready.preview);
        }
        if (ready.update) setAvailableUpdate(ready.update);
      } catch {
        // Ignore if unavailable
      }
      try {
        const res = await pageProjects();
        setDesktopProjects(res.projects ?? []);
      } catch {
        // Ignore if unavailable
      }
    })();

    return subscribeDesktopEvents((detail) => {
      switch (detail.type) {
        case 'new-chat':
          void openSessionRef.current(null);
          break;
        case 'settings':
          openSettingsRef.current();
          break;
        case 'preview-toggle':
          void togglePreview();
          break;
        case 'preview-reload':
          void previewReload().catch((err) =>
            setBannerError(errorText(err, 'Could not reload the preview')),
          );
          break;
        case 'preview':
          setPickingElement(false);
          setPreviewUrl(detail.url);
          if (
            detail.url &&
            document.activeElement !== previewAddressRef.current
          ) {
            setPreviewAddressInput(
              detail.url.replace(/^http:\/\//, '').replace(/\/$/, ''),
            );
          }
          break;
        case 'picked': {
          setPickingElement(false);
          const key = selectedSessionRef.current || 'new';
          setCommentsByKey((prev) => {
            const existing = prev[key] ?? [];
            if (
              existing.some(
                (item) =>
                  isElementAttachment(item) &&
                  item.url === detail.url &&
                  item.element.selector === detail.element.selector,
              )
            ) {
              return prev;
            }
            return {
              ...prev,
              [key]: [
                ...existing,
                {
                  id: createRequestId(),
                  url: detail.url,
                  element: detail.element,
                },
              ],
            };
          });
          promptRef.current?.focus();
          break;
        }
        case 'pick-ended':
          setPickingElement(false);
          promptRef.current?.focus();
          break;
        case 'notice':
          pushToast({ tone: 'info', title: detail.text });
          break;
        case 'update':
          setAvailableUpdate(detail.version);
          break;
      }
    });
  }, [desktop, connected, togglePreview, pushToast]);

  useEffect(() => {
    if (!previewBarOpen || !desktop) return;
    void previewDetectPorts()
      .then((res) => setDetectedPortUrls(res.urls ?? []))
      .catch(() => setDetectedPortUrls([]));
  }, [previewBarOpen, desktop]);

  // --------------------------------------------------------------------------
  // Slash Commands & Manage Chat Dialog Actions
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
      setManageDialog({
        open: true,
        kind,
        sessionId: extra?.sessionId ?? selectedSessionId,
        title,
        description,
        confirmLabel,
        initialName: extra?.initialName ?? sessionInfo?.title ?? '',
        restoresFiles: restores,
        turns: extra?.turns ?? 1,
      });
    },
    [readOnlyHost, chatLockedReadOnly, selectedSessionId, sessionInfo?.title],
  );

  const handleConfirmManage = async (params: {
    nameValue: string;
    keepFiles: boolean;
    confirmedRestore: boolean;
  }) => {
    const targetId = manageDialog.sessionId;
    if (!targetId) return;
    const tip = sessionInfo?.tip ?? 0;

    try {
      if (manageDialog.kind === 'compact') {
        setManageDialog((prev) => ({ ...prev, open: false }));
        if (selectedSessionId === targetId) {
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

      setManageDialog((prev) => ({
        ...prev,
        open: false,
        confirmationFiles: undefined,
      }));

      if (manageDialog.kind === 'rewind') {
        const returnedDraft =
          typeof res.draft === 'string' ? res.draft : '';
        updateDraftForKey(targetId, returnedDraft);
      }

      if (selectedSessionId === targetId) {
        await openSession(targetId);
      }
      await refreshSessionsList(false);
    } catch (err) {
      if (
        err instanceof ApiError &&
        err.needsConfirmation &&
        (manageDialog.kind === 'rewind' || manageDialog.kind === 'undo')
      ) {
        setManageDialog((prev) => ({
          ...prev,
          open: true,
          confirmationFiles: err.confirmationFiles,
        }));
        return;
      }
      setManageDialog((prev) => ({ ...prev, open: false }));
      setBannerError(
        `${err instanceof Error ? err.message : 'Action failed'} · Refresh this chat before trying again.`,
      );
    }
  };

  const handleExportTranscript = useCallback(async () => {
    if (!selectedSessionId) return;
    try {
      let before: number | null = null;
      let allEntries: TranscriptEntry[] = [];
      do {
        const page = await getSessionHistory(selectedSessionId, {
          before,
          includeArchived: includeArchivedMessages,
        });
        allEntries = [...(page.entries ?? []), ...allEntries];
        before = page.next_before ?? null;
      } while (before !== null);

      const formatted = JSON.stringify(
        {
          title: sessionInfo?.title || 'Buildog chat',
          session: selectedSessionId,
          includes_rewound: includeArchivedMessages,
          entries: allEntries,
        },
        null,
        2,
      );
      setExportJsonText(formatted);
      setExportModalOpen(true);
    } catch (err) {
      setBannerError(
        err instanceof Error ? err.message : 'Could not export transcript',
      );
    }
  }, [selectedSessionId, includeArchivedMessages, sessionInfo?.title]);

  const stopRunRef = useRef<() => Promise<void>>(async () => {});
  /** Set below, once the handlers exist. */
  const chatActionsRef = useRef({
    selectModel: (_model: string) => {},
    switchProfile: (_profile: string) => {},
    plan: (_on: boolean) => {},
    executePlan: (_auto: boolean, _extra: string) => {},
  });

  const runSlashCommand = useCallback(
    (cmd: RemoteCommandSpec, args = '') => {
      const restores = !readOnlyHost && !chatLockedReadOnly;
      const act = chatActionsRef.current;
      const onlyInTerminal = (what: string) =>
        pushToast({
          tone: 'info',
          title: `${what} is only available in the terminal.`,
        });
      if (!selectedSessionId && CHAT_COMMANDS.has(cmd.name)) {
        pushToast({
          tone: 'info',
          title: 'Start a conversation first',
          description: `${cmd.name} acts on the open chat.`,
        });
        return;
      }
      switch (cmd.name) {
        case '/status':
        case '/todo':
          setInspectorOpen(true);
          setInspectorTab('activity');
          break;
        case '/model':
          if (/^[^\s-]\S*$/.test(args) && args !== 'reset' && args !== 'save') {
            act.selectModel(args);
          } else {
            openSettingsRef.current('models');
          }
          break;
        case '/profile':
          if (profiles.some((p) => p.name === args)) {
            act.switchProfile(args);
          } else {
            if (args) setBannerError(`There is no profile "${args}".`);
            openSettingsRef.current('models');
          }
          break;
        case '/routing':
          openSettingsRef.current('routing');
          break;
        case '/plan': {
          const [word = '', ...rest] = args.split(/\s+/);
          if (!args) act.plan(!planMode);
          else if (args === 'on' || args === 'off') act.plan(args === 'on');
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
            act.executePlan(rest[0] === '--auto', rest.slice(1).join(' '));
          } else onlyInTerminal(`/plan ${args}`);
          break;
        }
        case '/escalate':
          if (args) onlyInTerminal('Choosing who reviews');
          else if (selectedSessionId) {
            void manageSession(selectedSessionId, { action: 'escalate' })
              .then(() => openSession(selectedSessionId))
              .catch((e) =>
                setBannerError(e instanceof Error ? e.message : 'Failed'),
              );
          }
          break;
        case '/schedule':
        case '/schedules':
          setSchedulesOpen(true);
          break;
        case '/memory':
          setMemoriesOpen(true);
          break;
        case '/doctor':
          setDoctorOpen(true);
          break;
        case '/tasks':
          if (selectedSessionId) setTasksModalOpen(true);
          break;
        case '/attach':
          if (args) {
            updateAttachmentsForKey(selectedSessionRef.current || 'new', (prev) =>
              prev.includes(args) ? prev : [...prev, args],
            );
          } else {
            setAttachModalOpen(true);
          }
          break;
        case '/retry':
          void executeRun({ action: 'retry' });
          break;
        case '/compact':
          if (selectedSessionId) {
            openManageModal(
              'compact',
              'Compact context?',
              'Summarize older messages to free context? Full history stays saved.',
              'Compact',
            );
          }
          break;
        case '/clear':
          if (selectedSessionId) {
            openManageModal(
              'clear',
              'Clear this conversation?',
              'Archive messages and start fresh in this chat? Approvals reset; workspace files stay as-is.',
              'Clear conversation',
            );
          }
          break;
        case '/cancel':
          if (selectedSessionId) {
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
            setBannerError('Use /undo or /undo N, with N from 1 to 99.');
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
          if (selectedSessionId) {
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
      selectedSessionId,
      openSession,
      executeRun,
      openManageModal,
      pushToast,
    ],
  );

  // --------------------------------------------------------------------------
  // Inline `/` Slash & `@file` Mention Composer Suggestions
  // --------------------------------------------------------------------------
  useEffect(() => {
    if (!connected) return;
    const slashMatch = promptValue.match(/^\/([^\s]*)$/);
    if (slashMatch) {
      const matches = rankCommands(slashMatch[1], remoteCommands).map((c) => ({
        label: c.usage,
        detail: c.summary,
        pick: () => {
          updateDraftForKey(currentDraftKey, '');
          setInlineSuggestions([]);
          runSlashCommand(c);
        },
      }));
      setInlineSuggestions(matches);
      setSuggestionIndex(0);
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
          setInlineSuggestions(
            res.files.slice(0, 10).map((f) => ({
              label: `@${f.path}`,
              detail: formatBytes(f.size),
              pick: () => {
                const updated = `${promptValue.slice(0, matchStart)}@${f.path} `;
                updateDraftForKey(currentDraftKey, updated);
                updateAttachmentsForKey(currentDraftKey, (prev) =>
                  prev.includes(f.path) ? prev : [...prev, f.path],
                );
                setInlineSuggestions([]);
                promptRef.current?.focus();
              },
            })),
          );
          setSuggestionIndex(0);
        } catch {
          if (!controller.signal.aborted) setInlineSuggestions([]);
        }
      }, 100);
      return () => {
        clearTimeout(timer);
        controller.abort();
      };
    }

    setInlineSuggestions([]);
  }, [
    connected,
    promptValue,
    remoteCommands,
    demoMode,
    activeFolder,
    currentDraftKey,
    updateDraftForKey,
    updateAttachmentsForKey,
    runSlashCommand,
  ]);

  // --------------------------------------------------------------------------
  // Global Keyboard Shortcuts & Mobile Drawer Focus Trap
  // --------------------------------------------------------------------------
  useEffect(() => {
    if (!connected) return;
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      if (pickingElement && event.key === 'Escape') {
        event.preventDefault();
        setPickingElement(false);
        void previewPick(false).catch(() => {});
        return;
      }

      const mod = event.metaKey || event.ctrlKey;
      if (mod && event.key.toLowerCase() === 'k') {
        event.preventDefault();
        setPaletteView('palette');
        setPaletteOpen((v) => !v);
        return;
      }
      if (mod && event.key === '/') {
        event.preventDefault();
        setPaletteView('shortcuts');
        setPaletteOpen(true);
        return;
      }
      if (mod && event.key === ',') {
        event.preventDefault();
        openSettingsRef.current();
        return;
      }
      if (mod && event.key.toLowerCase() === 'b') {
        event.preventDefault();
        setSidebarCollapsed((v) => !v);
        return;
      }
      if (mod && event.key.toLowerCase() === 'i') {
        event.preventDefault();
        setInspectorOpen((v) => !v);
        return;
      }

      if (event.key === 'Escape') {
        if (event.defaultPrevented) return;
        if (mobileDrawerOpen) {
          event.preventDefault();
          setMobileDrawerOpen(false);
          queueMicrotask(() => menuButtonRef.current?.focus());
          return;
        }
        if (
          !paletteOpen &&
          !schedulesOpen &&
          !settingsOpen &&
          !memoriesOpen &&
          !doctorOpen &&
          !manageDialog.open &&
          // A dialog or menu that is open takes Escape for itself.
          !document.querySelector(
            '[role="dialog"][data-state="open"], [role="menu"][data-state="open"]',
          ) &&
          activeRunState?.run_id &&
          (isBusy || activeRunState.phase === 'maintaining')
        ) {
          void stopRunRef.current();
        }
        return;
      }

      // Mobile drawer Tab / Shift+Tab focus containment
      if (mobileDrawerOpen && event.key === 'Tab' && drawerRef.current) {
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
  }, [
    connected,
    pickingElement,
    mobileDrawerOpen,
    paletteOpen,
    schedulesOpen,
    settingsOpen,
    memoriesOpen,
    doctorOpen,
    manageDialog.open,
    activeRunState,
    isBusy,
  ]);

  // --------------------------------------------------------------------------
  // Multimodal Clipboard Image Paste & Drag-Drop
  // --------------------------------------------------------------------------
  const ingestImageFiles = useCallback(
    (fileList: File[]) => {
      // Reading takes a moment; the image belongs to the chat it was added in.
      const key = selectedSessionRef.current || 'new';
      const images = fileList.filter((f) => ACCEPTED_IMAGE_TYPES.has(f.type));
      if (images.length === 0) return;

      for (const file of images) {
        if (file.size > MAX_IMAGE_BYTES) {
          setBannerError(`Image "${file.name}" exceeds the 5 MiB limit.`);
          continue;
        }
        const reader = new FileReader();
        reader.onload = () => {
          const dataUrl =
            typeof reader.result === 'string' ? reader.result : '';
          if (!dataUrl) return;
          setImagesByKey((prev) => {
            const held = prev[key] ?? [];
            if (held.length >= MAX_INLINE_IMAGES) return prev;
            return {
              ...prev,
              [key]: [
                ...held,
                {
                  id: createRequestId(),
                  name: file.name || `clipboard-${Date.now()}.png`,
                  data: dataUrl,
                  sizeBytes: file.size,
                  mimeType: file.type,
                },
              ],
            };
          });
        };
        reader.readAsDataURL(file);
      }
    },
    [],
  );

  const handleComposerPaste = (event: ClipboardEvent<HTMLTextAreaElement>) => {
    const items = Array.from(event.clipboardData?.items ?? []);
    const imageFiles = items
      .filter((item) => ACCEPTED_IMAGE_TYPES.has(item.type))
      .map((item) => item.getAsFile())
      .filter((f): f is File => f !== null);
    if (imageFiles.length > 0) {
      event.preventDefault();
      ingestImageFiles(imageFiles);
    }
  };

  const handleComposerDrop = (event: DragEvent<HTMLDivElement>) => {
    event.preventDefault();
    setComposerDragOver(false);
    ingestImageFiles(Array.from(event.dataTransfer?.files ?? []));
  };

  /** Send what the composer holds; attachments alone get a line of their own. */
  const submitComposer = () => {
    const slash = parseSlash(promptValue, remoteCommands);
    if (slash.kind === 'command') {
      updateDraftForKey(currentDraftKey, '');
      setInlineSuggestions([]);
      runSlashCommand(slash.command, slash.args);
      return;
    }
    if (slash.kind === 'unknown') {
      setBannerError(
        `There is no command ${slash.name} here. Type / to see the commands.`,
      );
      return;
    }
    const prompt =
      promptValue.trim() ||
      (currentComments.some((item) => !isElementAttachment(item))
        ? 'Address the attached review comments.'
        : currentComments.length > 0
          ? 'Look at the attached page elements.'
          : inlineImages.length > 0
            ? 'Analyze the attached image.'
            : attachments.length > 0
              ? attachments.length === 1
                ? 'Look at the attached file.'
                : 'Look at the attached files.'
              : '');
    if (prompt) void executeRun({ action: 'message', prompt });
  };

  const handleComposerKeyDown = (event: ReactKeyboardEvent<HTMLTextAreaElement>) => {
    if (inlineSuggestions.length > 0) {
      if (event.key === 'ArrowDown') {
        event.preventDefault();
        setSuggestionIndex((i) => (i + 1) % inlineSuggestions.length);
        return;
      }
      if (event.key === 'ArrowUp') {
        event.preventDefault();
        setSuggestionIndex(
          (i) => (i - 1 + inlineSuggestions.length) % inlineSuggestions.length,
        );
        return;
      }
      if (event.key === 'Enter' || event.key === 'Tab') {
        event.preventDefault();
        inlineSuggestions[suggestionIndex]?.pick();
        return;
      }
      if (event.key === 'Escape') {
        event.preventDefault();
        setInlineSuggestions([]);
        return;
      }
    }

    const isTouch =
      typeof window.matchMedia === 'function' &&
      window.matchMedia('(pointer: coarse)').matches;

    if (
      event.key === 'Enter' &&
      !event.shiftKey &&
      !event.nativeEvent.isComposing &&
      (!isTouch || event.metaKey || event.ctrlKey)
    ) {
      event.preventDefault();
      if (!isCompacting && isBusy) return;
      submitComposer();
    }
  };

  // --------------------------------------------------------------------------
  // Approval Card Handler (Main Run, Subagent, or MCP App)
  // --------------------------------------------------------------------------
  const pendingSubagentApproval: SubagentApprovalView | null = useMemo(
    () =>
      (hostStatus?.subagent_approvals ?? []).find(
        (a) => a.session_id === selectedSessionId,
      ) ?? null,
    [hostStatus?.subagent_approvals, selectedSessionId],
  );

  const pendingMcpApproval: McpAppApprovalView | null = useMemo(() => {
    const merged = [
      ...(hostStatus?.mcp_app_approvals ?? []),
      ...localMcpApprovals,
    ];
    return (
      merged.find(
        (a) => !a.session_id || a.session_id === selectedSessionId,
      ) ?? null
    );
  }, [hostStatus?.mcp_app_approvals, localMcpApprovals, selectedSessionId]);

  // The host's list decides once it has shown an approval: when it drops one,
  // the approval was answered elsewhere or ran out of time.
  const listedMcpApprovalsRef = useRef<Set<string>>(new Set());
  useEffect(() => {
    const listed = new Set(
      (hostStatus?.mcp_app_approvals ?? []).map((a) => a.id),
    );
    setLocalMcpApprovals((prev) => {
      const kept = prev.filter(
        (a) => listed.has(a.id) || !listedMcpApprovalsRef.current.has(a.id),
      );
      return kept.length === prev.length ? prev : kept;
    });
    for (const id of listed) listedMcpApprovalsRef.current.add(id);
  }, [hostStatus?.mcp_app_approvals]);

  const activeApproval =
    activeRunState?.approval ?? pendingSubagentApproval ?? pendingMcpApproval;
  const isMainRunApproval = Boolean(activeRunState?.approval);

  const handleDecision = async (allow: boolean, scope?: 'once' | 'grant') => {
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
        setLocalMcpApprovals((prev) =>
          prev.filter((a) => a.id !== activeApproval.id),
        );
      }
      await refreshStatus();
    } catch (err) {
      const message = err instanceof Error ? err.message : 'Approval failed';
      setBannerError(message);
      tellApp(null, message);
      if (err instanceof ApiError && err.status === 409) {
        // Answered elsewhere or expired: nothing is left to decide here.
        mcpApprovalFramesRef.current.delete(activeApproval.id);
        setLocalMcpApprovals((prev) =>
          prev.filter((a) => a.id !== activeApproval.id),
        );
        await refreshStatus().catch(() => {});
      }
    } finally {
      setAnsweringId(null);
    }
  };

  // --------------------------------------------------------------------------
  // Profile, Model & Override Handlers
  // --------------------------------------------------------------------------
  /** The banner is behind an open dialog, so say it in front of it. */
  const reportSettingError = (err: unknown, fallback: string) => {
    const message = errorText(err, fallback);
    if (settingsOpen) {
      pushToast({ tone: 'error', title: fallback, description: message });
    } else {
      setBannerError(message);
    }
  };

  const handleSwitchProfile = async (nextProfile: string) => {
    if (!selectedSessionId || demoMode) {
      setNewChatProfile(nextProfile);
      newChatProfileRef.current = nextProfile;
      setNewModel('');
      newModelRef.current = '';
      await syncModels({ sessionId: null, profileName: nextProfile });
      return;
    }
    try {
      await manageSession(selectedSessionId, {
        action: 'switch_profile',
        profile: nextProfile,
      });
      const info = await getSessionInfo(selectedSessionId);
      setSessionInfo(info);
      await syncModels({
        sessionId: selectedSessionId,
        profileName: info.profile,
        pinnedModel: info.model,
      });
    } catch (err) {
      reportSettingError(err, 'Could not switch profile');
    }
  };

  const handleSelectModel = async (nextModel: string) => {
    if (!selectedSessionId || demoMode) {
      setNewModel(nextModel);
      return;
    }
    try {
      await manageSession(selectedSessionId, {
        action: 'set_overrides',
        model: nextModel,
      });
      const info = await getSessionInfo(selectedSessionId);
      setSessionInfo(info);
    } catch (err) {
      reportSettingError(err, 'Could not set model');
    }
  };

  const sessionOverrides = useMemo(
    () =>
      selectedSessionId && !demoMode
        ? normalizeOverridesMap(sessionInfo?.overrides)
        : newOverrides,
    [selectedSessionId, demoMode, sessionInfo?.overrides, newOverrides],
  );

  /** Whether the change was accepted. */
  const handleApplyOverride = async (
    key: string,
    value: string | null,
  ): Promise<boolean> => {
    if (!selectedSessionId || demoMode) {
      if (key === 'model') {
        setNewModel(value ?? '');
        return true;
      }
      setNewOverrides((prev) => {
        const next = { ...prev };
        // The same setting may have been given under its other name.
        delete next[key];
        delete next[key.replace(/^completion\./, '')];
        if (value !== null) next[key] = value;
        return next;
      });
      return true;
    }
    try {
      await manageSession(selectedSessionId, {
        action: 'set_overrides',
        set: value !== null ? [`${key}=${value}`] : [],
        unset: value === null ? [key] : [],
      });
      const updated = await getSessionInfo(selectedSessionId);
      setSessionInfo(updated);
      return true;
    } catch (err) {
      reportSettingError(err, 'Setting refused');
      return false;
    }
  };

  const handleResetAllOverrides = async (): Promise<boolean> => {
    if (!selectedSessionId || demoMode) {
      setNewOverrides({});
      return true;
    }
    try {
      await manageSession(selectedSessionId, {
        action: 'set_overrides',
        clear: true,
      });
      const updated = await getSessionInfo(selectedSessionId);
      setSessionInfo(updated);
      return true;
    } catch (err) {
      reportSettingError(err, 'Could not reset the settings');
      return false;
    }
  };

  const executePlan = (auto: boolean, extra: string, composerText?: string) => {
    const text = extra.trim();
    const order = 'Execute the approved plan cleanly and verify your changes.';
    const prompt = text
      ? `${order}\n\nAdditional instructions: ${text}`
      : order;
    setPlanMode(false);
    void executeRun(
      { action: 'message', prompt },
      { autoExecute: auto, leavePlan: true, composerText },
    );
  };

  chatActionsRef.current = {
    selectModel: (model) => void handleSelectModel(model),
    switchProfile: (profile) => void handleSwitchProfile(profile),
    plan: choosePlanMode,
    executePlan,
  };

  const stopRun = async () => {
    const runId = activeRunState?.run_id;
    if (!runId) return;
    try {
      await pauseRun({ run_id: runId });
      await refreshStatus();
    } catch (err) {
      setBannerError(errorText(err, 'Could not stop the run'));
    }
  };
  stopRunRef.current = stopRun;

  /** Run a desktop action and show why it failed. */
  const desktopAction = (action: Promise<unknown>, fallback: string) => {
    void action.catch((err) => setBannerError(errorText(err, fallback)));
  };

  // --------------------------------------------------------------------------
  // Derived Transcript Pairing, Phase Text & Options
  // --------------------------------------------------------------------------
  const pairedTranscript = useMemo(() => {
    const toolByCallKey = new Map<string, TranscriptEntry>();
    const activeCallIds = new Set<string>();
    const inactiveCallIds = new Set<string>();

    for (const entry of entries) {
      if (
        entry.message.role === 'assistant' &&
        entry.message.tool_calls?.length
      ) {
        const bucket = entry.active ? activeCallIds : inactiveCallIds;
        for (const c of entry.message.tool_calls) {
          if (c.id) bucket.add(c.id);
        }
      }
    }

    const pairedSeqs = new Set<number>();
    for (const entry of entries) {
      const cid =
        entry.message.role === 'tool' ? entry.message.tool_call_id : null;
      const bucket = entry.active ? activeCallIds : inactiveCallIds;
      if (cid && bucket.has(cid)) {
        toolByCallKey.set(`${Boolean(entry.active)}:${cid}`, entry);
        pairedSeqs.add(entry.seq);
      }
    }

    const activeUserSeqs = entries
      .filter(isActiveUserTurn)
      .map((e) => e.seq);

    return { toolByCallKey, pairedSeqs, activeUserSeqs };
  }, [entries]);

  const phaseText = computeEffectivePhaseText({
    archived: sessionInfo?.archived,
    queuedPrompt,
    posting: isPostingCurrent,
    phase: activeRunState?.phase,
    pending: sessionInfo?.pending,
    desktop,
  });

  const canStopRun = !isCompacting && isBusy;
  const showRetryAndCancel = Boolean(
    selectedSessionId &&
      !isBusy &&
      sessionInfo?.pending &&
      !sessionInfo?.archived,
  );
  const showPauseButton = Boolean(
    isBusy || activeRunState?.phase === 'maintaining',
  );
  const hasActiveUserTurns =
    !sessionInfo?.archived && entries.some(isActiveUserTurn);
  const restoresFilesOnUndo = !readOnlyHost && !chatLockedReadOnly;

  const profileOptions: ComboboxOption[] = useMemo(
    () =>
      profiles.map((p) => ({
        value: p.name,
        label: p.name,
        subtitle: p.endpoint || p.api || undefined,
      })),
    [profiles],
  );

  const modelOptions: ComboboxOption[] = useMemo(
    () =>
      models.map((m) => ({
        value: m.id,
        label: m.id,
        contextWindow: m.context_window,
      })),
    [models],
  );

  const projectSwitcherOptions: ComboboxOption[] = useMemo(
    () =>
      desktopProjects.map((p) => ({
        value: p.path,
        label: p.name,
        subtitle: shortenHomePath(p.path, p.short_path),
        group: p.open ? 'Open' : p.pinned ? 'Pinned' : 'Recent',
        badge: p.git_branch ?? undefined,
        badgeVariant: 'mono',
        icon: <Folder className="h-3.5 w-3.5" />,
      })),
    [desktopProjects],
  );

  const chatSubagents = useMemo(
    () =>
      (hostStatus?.subagents ?? []).filter(
        (s) => !selectedSessionId || s.parent_id === selectedSessionId,
      ),
    [hostStatus?.subagents, selectedSessionId],
  );

  const activeWorktreeSubagents = useMemo(
    () =>
      chatSubagents.filter(
        (s) => s.isolation === 'worktree' && isSubagentLive(s.status),
      ),
    [chatSubagents],
  );

  const todoItems = useMemo(
    () => extractTodos(activeRunState?.todos ?? sessionInfo?.todos),
    [activeRunState?.todos, sessionInfo?.todos],
  );

  const ceilingRank: Record<ApprovalMode, number> = {
    'read-only': 0,
    ask: 1,
    trust: 2,
  };
  const maxApprovalRank = ceilingRank[approvalCeiling] ?? 1;

  // Timeline cutoff seq when scrubbing an earlier turn
  const activeTimelineTurn = timelineTurns[selectedTurnIndex] ?? null;
  const isLookingAtPastTurn =
    timelineTurns.length > 0 && selectedTurnIndex < timelineTurns.length - 1;

  // ==========================================================================
  // RENDER: UNAUTHENTICATED LOGIN OR GATEWAY PAIRING SCREEN
  // ==========================================================================
  if (!connected && desktop && !demoMode) {
    return (
      <div className="flex min-h-screen w-full flex-col items-center justify-center gap-4 bg-bg px-6 text-center text-ink">
        <BuildogMark className="h-11 w-11 rounded-xl" />
        {connecting ? (
          <p role="status" className="m-0 text-xs text-muted">
            Opening your project…
          </p>
        ) : (
          <>
            <div className="flex max-w-md flex-col gap-1.5">
              <h1 className="m-0 text-base font-semibold">
                This project could not be opened
              </h1>
              <p
                id="error"
                role="alert"
                className="m-0 text-xs text-muted [overflow-wrap:anywhere]"
              >
                {bannerError || 'Buildog did not answer.'}
              </p>
            </div>
            <div className="flex gap-2">
              <Button
                onClick={() =>
                  void pageOpenProject(null).catch((err) =>
                    setBannerError(
                      errorText(err, 'Could not open another project'),
                    ),
                  )
                }
              >
                Open another project…
              </Button>
              <Button
                variant="primary"
                onClick={() =>
                  void connectWithToken(getDesktopToken() ?? '', false)
                }
              >
                Try again
              </Button>
            </div>
          </>
        )}
      </div>
    );
  }

  if (!connected) {
    return (
      <div className="flex min-h-screen w-full flex-col items-center justify-center bg-bg px-4 text-ink">
        <div className="w-full max-w-md rounded-2xl border border-line-strong bg-surface p-6 shadow-studio-xl">
          <div className="flex items-center justify-between">
            <div className="flex items-center gap-3">
              <BuildogMark className="h-10 w-10 rounded-xl" />
              <div>
                <div className="flex items-center gap-2">
                  <span className="text-base font-semibold tracking-[-0.02em] text-ink">
                    buildog
                  </span>
                  <Badge variant="violet" size="xs">
                    MISSION CONTROL
                  </Badge>
                </div>
                <p className="m-0 mt-0.5 text-xs text-muted">
                  {gatewayMode
                    ? 'Connect your computer'
                    : 'Connect to your workspace'}
                </p>
              </div>
            </div>

            <Button
              variant="ghost"
              size="icon-sm"
              onClick={toggleTheme}
              aria-label="Switch theme"
            >
              {theme === 'dark' ? (
                <Sun className="h-4 w-4" />
              ) : (
                <Moon className="h-4 w-4" />
              )}
            </Button>
          </div>

          {gatewayMode ? (
            <section id="gateway-setup" className="mt-5 flex flex-col gap-3">
              <p id="gateway-state" className="m-0 text-xs text-ink-soft">
                {gatewayStateText || 'Buildog is waiting for a computer.'}
              </p>
              <Button
                id="create-invitation"
                variant="primary"
                onClick={async () => {
                  setBannerError(null);
                  try {
                    const inv = await createGatewayInvitation();
                    setPairingCommand(inv.command);
                  } catch (err) {
                    setBannerError(
                      err instanceof Error
                        ? err.message
                        : 'Could not create a pairing command',
                    );
                  }
                }}
              >
                Generate connect command
              </Button>
              {gatewayPaused && (
                <Button
                  id="gateway-reconnect"
                  variant="secondary"
                  loading={connecting}
                  onClick={() => {
                    setGatewayPaused(false);
                    setGatewayStateText('Connecting…');
                  }}
                >
                  Connect again
                </Button>
              )}
              {pairingCommand && (
                <div id="invitation" className="flex flex-col gap-2">
                  <span className="text-[11px] text-muted">
                    This command expires in 10 minutes
                  </span>
                  <pre
                    id="connect-command"
                    className="m-0 overflow-x-auto rounded-xl border border-line bg-code-bg p-3 font-mono text-xs text-ink"
                  >
                    {pairingCommand}
                  </pre>
                  <Button
                    id="copy-connect"
                    variant="secondary"
                    size="xs"
                    onClick={() => void copyText(pairingCommand)}
                  >
                    Copy command
                  </Button>
                </div>
              )}
            </section>
          ) : (
            <section id="login" className="mt-5">
              <form
                id="connect"
                className="flex flex-col gap-3.5"
                onSubmit={(e: FormEvent) => {
                  e.preventDefault();
                  const trimmed = tokenInput.trim();
                  setTokenInput('');
                  if (trimmed) {
                    void connectWithToken(trimmed, rememberChecked);
                  }
                }}
              >
                <div>
                  <label
                    htmlFor="token"
                    className="mb-1.5 block text-xs font-medium text-muted"
                  >
                    Host access token
                  </label>
                  <div className="flex items-center gap-2 rounded-xl border border-line-strong bg-bg-subtle px-3 py-2 focus-within:border-accent">
                    <KeyRound className="h-4 w-4 shrink-0 text-muted" />
                    <input
                      id="token"
                      type="password"
                      required
                      autoComplete="off"
                      value={tokenInput}
                      onChange={(e) => setTokenInput(e.target.value)}
                      placeholder="Paste the token from your host"
                      className="w-full bg-transparent font-mono text-xs text-ink placeholder:text-faint focus:outline-none"
                    />
                  </div>
                </div>

                <label className="flex cursor-pointer items-center gap-2 text-xs text-muted select-none">
                  <input
                    id="remember"
                    type="checkbox"
                    checked={rememberChecked}
                    onChange={(e) => setRememberChecked(e.target.checked)}
                    className="accent-accent"
                  />
                  Remember this browser
                </label>

                <Button
                  type="submit"
                  variant="primary"
                  size="md"
                  loading={connecting}
                  className="w-full justify-center"
                >
                  Connect to workspace
                </Button>
              </form>
            </section>
          )}

          {bannerError && (
            <div
              id="error"
              role="alert"
              className="mt-3.5 flex items-start gap-2 rounded-xl border border-rose-line bg-rose-soft px-3 py-2 text-xs text-rose"
            >
              <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
              <span>{bannerError}</span>
            </div>
          )}
        </div>
      </div>
    );
  }

  // ==========================================================================
  // RENDER: CONNECTED MISSION CONTROL STUDIO WORKBENCH
  // ==========================================================================
  return (
    <TooltipProvider>
      <div
        id="app"
        data-inspector={String(inspectorOpen)}
        data-sidebar-collapsed={String(sidebarCollapsed)}
        className="shell flex h-screen w-screen max-w-full flex-col overflow-hidden bg-bg text-ink md:flex-row"
      >
        {/* ===================================================================
         * LEFT SIDEBAR & RESPONSIVE MOBILE DRAWER (`#side`, `#drawer`)
         * =================================================================== */}
        <aside
          id="side"
          data-open={String(mobileDrawerOpen)}
          className={cn(
            'flex shrink-0 flex-row items-center justify-between gap-2 border-b border-line bg-surface px-3 py-2 md:w-64 md:flex-col md:items-stretch md:justify-start md:gap-0 md:border-r md:border-b-0 md:bg-bg-subtle/85 md:p-0',
            sidebarCollapsed && 'md:hidden',
          )}
        >
          <div className="flex min-w-0 items-center gap-2 md:justify-between md:border-b md:border-line md:px-3 md:py-2.5">
            <div className="flex items-center gap-2">
              <BuildogMark className="h-6 w-6 rounded-md" />
              <span className="text-xs font-semibold tracking-tight text-ink">
                buildog
              </span>
              <Badge
                variant="violet"
                size="xs"
                className="hidden sm:inline-flex"
              >
                STUDIO
              </Badge>
            </div>
            <Button
              id="menu"
              ref={menuButtonRef}
              variant="ghost"
              size="xs"
              aria-controls="drawer"
              aria-expanded={mobileDrawerOpen}
              leftIcon={<Menu className="h-3.5 w-3.5" />}
              className="md:hidden"
              onClick={() => setMobileDrawerOpen((prev) => !prev)}
            >
              Chats
            </Button>
          </div>

          <div className="shrink-0 md:p-2.5 md:pb-1.5">
            <Button
              id="new"
              variant="primary"
              size="sm"
              leftIcon={<MessageSquarePlus className="h-3.5 w-3.5" />}
              className="md:w-full md:justify-center"
              onClick={() => void openSession(null)}
            >
              New conversation
            </Button>
          </div>

          <div
            id="drawer"
            ref={drawerRef}
            className={cn(
              mobileDrawerOpen
                ? 'fixed inset-0 z-50 flex flex-col overflow-y-auto bg-surface p-3 md:static md:inset-auto md:z-auto md:min-h-0 md:flex-1 md:overflow-visible md:bg-transparent md:p-0'
                : 'hidden md:flex md:min-h-0 md:flex-1 md:flex-col',
            )}
          >
            {mobileDrawerOpen && (
              <div className="flex items-center justify-between px-3 py-1.5 md:hidden">
                <span className="text-[10.5px] font-semibold tracking-wider text-faint uppercase">
                  Conversations
                </span>
                <Button
                  id="drawer-close"
                  variant="ghost"
                  size="xs"
                  onClick={() => {
                    setMobileDrawerOpen(false);
                    queueMicrotask(() => menuButtonRef.current?.focus());
                  }}
                >
                  Close
                </Button>
              </div>
            )}

            <div className="flex flex-col gap-2 px-2.5 py-1.5">
              <label htmlFor="search" className="sr-only">
                Search chats
              </label>
              <div className="flex items-center gap-1.5 rounded-lg border border-line bg-surface px-2.5 py-1.5 focus-within:border-accent">
                <Search className="h-3.5 w-3.5 shrink-0 text-muted" />
                <input
                  id="search"
                  ref={searchChatsRef}
                  type="search"
                  maxLength={256}
                  value={sessionSearch}
                  onChange={(e) => setSessionSearch(e.target.value)}
                  placeholder="Search conversations"
                  className="w-full bg-transparent text-xs text-ink placeholder:text-faint focus:outline-none"
                />
              </div>

              <div className="flex items-center gap-1.5">
                {/* Synchronized accessible select + visual Radix SegmentedControl */}
                <label htmlFor="chat-filter" className="sr-only">
                  Chat list
                </label>
                <select
                  id="chat-filter"
                  value={String(showArchivedList)}
                  onChange={(e) =>
                    setShowArchivedList(e.target.value === 'true')
                  }
                  className="sr-only"
                >
                  <option value="false">Active chats</option>
                  <option value="true">Archived chats</option>
                </select>

                <SegmentedControl<'false' | 'true'>
                  value={String(showArchivedList) as 'false' | 'true'}
                  onValueChange={(v) => setShowArchivedList(v === 'true')}
                  size="xs"
                  fullWidth
                  ariaLabel="Conversation filter"
                  options={[
                    { value: 'false', label: 'Active' },
                    { value: 'true', label: 'Archived' },
                  ]}
                />
              </div>
            </div>

            <nav
              id="sessions"
              aria-label="Saved conversations"
              className="min-h-0 flex-1 overflow-y-auto px-2 py-1"
            >
              {sessions.length === 0 ? (
                <p className="m-0 px-2 py-6 text-center text-xs text-muted">
                  {sessionSearch.trim()
                    ? 'No matching chats.'
                    : showArchivedList
                      ? 'No archived chats.'
                      : 'No chats yet.'}
                </p>
              ) : (
                <div className="flex flex-col gap-0.5">
                  {sessions.map((item) => {
                    const sid = item.id || item.session?.id || '';
                    const title =
                      item.title || item.session?.title || 'Untitled chat';
                    const prof =
                      item.profile || item.session?.profile || 'local';
                    const folder = item.folder ?? '';
                    const run = hostStatus?.states?.find(
                      (r) => r.session === sid,
                    );
                    const hasDraft = Boolean(draftsByKey[sid]);
                    const isSelected = sid === selectedSessionId;
                    const detail =
                      (run
                        ? formatPhaseLabel(run.phase, desktop)
                        : `${folder ? `${folder} · ` : ''}${prof}`) +
                      (hasDraft ? ' · Draft' : '');

                    return (
                      <button
                        key={sid}
                        type="button"
                        aria-current={isSelected ? 'page' : 'false'}
                        onClick={() => void openSession(sid)}
                        className={cn(
                          'session-btn flex w-full cursor-pointer flex-col gap-0.5 rounded-xl border px-2.5 py-2 text-left transition-colors',
                          isSelected
                            ? 'selected border-accent/45 bg-selected text-ink shadow-studio-sm'
                            : 'border-transparent text-ink-soft hover:bg-hover/70 hover:text-ink',
                        )}
                      >
                        <span className="chat-name truncate text-xs font-medium">
                          {title}
                        </span>
                        <small className="truncate text-[10.5px] text-faint">
                          {detail}
                        </small>
                      </button>
                    );
                  })}
                </div>
              )}

              {nextSessionsOffset !== null && (
                <Button
                  id="more-sessions"
                  variant="ghost"
                  size="xs"
                  className="mt-1 w-full justify-center"
                  onClick={() => void refreshSessionsList(true)}
                >
                  More conversations
                </Button>
              )}
            </nav>

            {/* Workspace Studio Tool Triggers */}
            <div
              className="side-tools grid grid-cols-2 gap-1 border-t border-line p-2"
              aria-label="Workspace tools"
            >
              <Button
                id="settings-open"
                variant="ghost"
                size="xs"
                leftIcon={<Sliders className="h-3 w-3" />}
                onClick={() => openSettings()}
              >
                Settings
              </Button>
              <Button
                id="memory-open"
                variant="ghost"
                size="xs"
                leftIcon={<Brain className="h-3 w-3" />}
                onClick={() => {
                  setMobileDrawerOpen(false);
                  setMemoriesOpen(true);
                }}
              >
                Memory
              </Button>
              <Button
                id="schedules-open"
                variant="ghost"
                size="xs"
                leftIcon={<CalendarClock className="h-3 w-3" />}
                onClick={() => {
                  setMobileDrawerOpen(false);
                  setSchedulesOpen(true);
                }}
              >
                Schedules
              </Button>
              <Button
                id="doctor-open"
                variant="ghost"
                size="xs"
                leftIcon={<Stethoscope className="h-3 w-3" />}
                onClick={() => {
                  setMobileDrawerOpen(false);
                  setDoctorOpen(true);
                }}
              >
                Doctor
              </Button>
            </div>

            <div className="flex items-center justify-between border-t border-line px-3 py-2 text-[11px]">
              <span className="inline-flex items-center gap-1.5 text-muted">
                <span
                  className={cn(
                    'h-1.5 w-1.5 rounded-full',
                    sseLive || demoMode ? 'bg-green' : 'bg-accent',
                  )}
                />
                {demoMode ? 'Preview' : 'Connected'}
              </span>
              {/* The app's own window has nothing else to connect to. */}
              {!desktop && (
                <Button
                  id="disconnect"
                  variant="ghost"
                  size="xs"
                  onClick={handleDisconnect}
                >
                  Disconnect
                </Button>
              )}
            </div>
          </div>
        </aside>

        {/* ===================================================================
         * MAIN WORKSPACE COLUMN (`#workspace-main`)
         * =================================================================== */}
        <main
          id="workspace-main"
          className="flex min-w-0 flex-1 flex-col overflow-hidden"
        >
          {/* TOP STUDIO HEADER BAR */}
          <header className="topbar flex min-h-12 shrink-0 flex-wrap items-center justify-between gap-2 border-b border-line bg-surface/90 px-3 py-1.5 md:h-12 md:flex-nowrap md:py-0">
            <div className="flex min-w-0 items-center gap-2">
              <Tooltip content="Toggle sidebar" kbd={shortcutB}>
                <Button
                  id="sidebar-toggle"
                  variant="ghost"
                  size="icon-sm"
                  aria-label="Toggle sidebar"
                  aria-pressed={sidebarCollapsed}
                  className="hidden md:inline-flex"
                  onClick={() => setSidebarCollapsed((v) => !v)}
                >
                  <PanelLeft className="h-4 w-4" />
                </Button>
              </Tooltip>

              <div className="min-w-0">
                <h1
                  id="title"
                  className="m-0 truncate text-sm font-semibold tracking-[-0.015em] text-ink"
                >
                  {selectedSessionId
                    ? sessionInfo?.title || 'Conversation'
                    : 'New conversation'}
                </h1>
                <div className="flex items-center gap-1.5 text-[11px] text-muted">
                  {desktop && projectSwitcherOptions.length > 0 ? (
                    <SearchableCombobox
                      size="xs"
                      value={workspacePath}
                      onOpenChange={(nextOpen) => {
                        if (nextOpen && desktop) {
                          void pageProjects()
                            .then((res) =>
                              setDesktopProjects(res.projects ?? []),
                            )
                            .catch(() => {});
                        }
                      }}
                      onValueChange={(path) =>
                        desktopAction(
                          pageOpenProject(path),
                          'Could not open the project',
                        )
                      }
                      options={projectSwitcherOptions}
                      placeholder={shortenHomePath(workspacePath)}
                      searchPlaceholder="Switch project window…"
                      popoverWidthClass="w-[21rem]"
                      footerExtra={
                        <div className="flex items-center justify-between gap-1">
                          <Button
                            variant="ghost"
                            size="xs"
                            leftIcon={<FolderPlus className="h-3 w-3" />}
                            onClick={() =>
                              desktopAction(
                                pageOpenProject(null),
                                'Could not open a folder',
                              )
                            }
                          >
                            Open Folder…
                          </Button>
                          <Button
                            variant="ghost"
                            size="xs"
                            leftIcon={<FolderOpen className="h-3 w-3" />}
                            onClick={() =>
                              desktopAction(
                                pageReveal(null),
                                'Could not show the folder',
                              )
                            }
                          >
                            {revealLabel}
                          </Button>
                        </div>
                      }
                    />
                  ) : (
                    <span
                      id="workspace"
                      className="max-w-[14rem] truncate font-mono"
                      title={workspacePath}
                    >
                      {shortenHomePath(workspacePath)}
                    </span>
                  )}

                  {selectedSessionId && sessionInfo && (
                    <span id="chat-context" className="truncate font-mono">
                      · {sessionInfo.profile} · {sessionInfo.folder || 'root'}
                    </span>
                  )}
                </div>
              </div>
            </div>

            {/* Right Studio Header Controls */}
            <div className="flex shrink-0 items-center gap-1.5">
              {chatSubagents.length > 0 && (
                <Button
                  id="mc-worktrees-badge"
                  variant="secondary"
                  size="xs"
                  aria-expanded={agentsCcOpen}
                  onClick={() => setAgentsCcOpen((v) => !v)}
                >
                  <span className="h-1.5 w-1.5 rounded-full bg-green animate-pulse" />
                  <span>
                    {chatSubagents.length}{' '}
                    {chatSubagents.length === 1 ? 'subagent' : 'subagents'}
                  </span>
                </Button>
              )}

              <Badge
                id="permission"
                variant={
                  effectiveApprovalMode === 'read-only'
                    ? 'warning'
                    : effectiveApprovalMode === 'trust'
                      ? 'live'
                      : 'neutral'
                }
                size="xs"
                className="hidden lg:inline-flex"
              >
                {
                  {
                    ask: 'Changes need approval',
                    'read-only': 'Read only',
                    trust: 'Auto · all tools approved',
                  }[effectiveApprovalMode]
                }
              </Badge>

              {/* Conversation Options Popover (`#chat-tools`) */}
              {selectedSessionId && (
                <Popover
                  open={chatOptionsOpen}
                  onOpenChange={setChatOptionsOpen}
                >
                  <PopoverTrigger asChild>
                    <Button
                      variant="secondary"
                      size="xs"
                      rightIcon={<ChevronDown className="h-3 w-3" />}
                    >
                      Conversation options
                    </Button>
                  </PopoverTrigger>
                  <PopoverContent
                    id="chat-tools"
                    align="end"
                    className="flex w-64 flex-col gap-0.5 p-1.5"
                  >
                    <button
                      id="rename"
                      type="button"
                      disabled={isPostingCurrent || isBusy || !sessionInfo}
                      onClick={() => {
                        setChatOptionsOpen(false);
                        openManageModal(
                          'rename',
                          'Name this chat',
                          'Give this chat a new name.',
                          'Save name',
                        );
                      }}
                      className="flex w-full cursor-pointer items-center rounded-lg px-2.5 py-1.5 text-left text-xs text-ink hover:bg-hover disabled:opacity-40"
                    >
                      Rename
                    </button>

                    <button
                      id="export"
                      type="button"
                      onClick={() => {
                        setChatOptionsOpen(false);
                        void handleExportTranscript();
                      }}
                      className="flex w-full cursor-pointer items-center rounded-lg px-2.5 py-1.5 text-left text-xs text-ink hover:bg-hover"
                    >
                      Export transcript
                    </button>

                    <button
                      id="archive-chat"
                      type="button"
                      disabled={isPostingCurrent || isBusy || !sessionInfo}
                      onClick={async () => {
                        setChatOptionsOpen(false);
                        if (!selectedSessionId || !sessionInfo) return;
                        try {
                          await manageSession(selectedSessionId, {
                            action: 'archive',
                            archived: !sessionInfo.archived,
                          });
                          await openSession(selectedSessionId);
                          await refreshSessionsList(false);
                        } catch (err) {
                          setBannerError(
                            err instanceof Error
                              ? err.message
                              : 'Archive failed',
                          );
                        }
                      }}
                      className="flex w-full cursor-pointer items-center rounded-lg px-2.5 py-1.5 text-left text-xs text-ink hover:bg-hover disabled:opacity-40"
                    >
                      {sessionInfo?.archived ? 'Restore chat' : 'Archive'}
                    </button>

                    <button
                      id="rewind"
                      type="button"
                      disabled={
                        isPostingCurrent ||
                        isBusy ||
                        !sessionInfo ||
                        !hasActiveUserTurns
                      }
                      onClick={() => {
                        setChatOptionsOpen(false);
                        openManageModal(
                          'rewind',
                          restoresFilesOnUndo
                            ? 'Rewind the last turn and restore files?'
                            : 'Rewind the last turn?',
                          restoresFilesOnUndo
                            ? 'Archive the last turn and put its prompt back in the composer? Files it changed will be restored.'
                            : 'Archive the last turn and put its prompt back in the composer? Read-only: files will not be restored.',
                          'Rewind turn',
                        );
                      }}
                      className="flex w-full cursor-pointer items-center rounded-lg px-2.5 py-1.5 text-left text-xs text-ink hover:bg-hover disabled:opacity-40"
                    >
                      {restoresFilesOnUndo
                        ? 'Rewind last turn and restore files'
                        : 'Rewind last turn (read-only)'}
                    </button>

                    <button
                      id="undo"
                      type="button"
                      disabled={
                        isPostingCurrent ||
                        isBusy ||
                        !sessionInfo ||
                        !hasActiveUserTurns
                      }
                      onClick={() => {
                        setChatOptionsOpen(false);
                        openManageModal(
                          'undo',
                          restoresFilesOnUndo
                            ? 'Undo the last turn and restore files?'
                            : 'Undo the last turn?',
                          restoresFilesOnUndo
                            ? 'Archive the last turn and restore the files it changed?'
                            : 'Archive the last turn? Read-only: files will not be restored.',
                          'Undo turn',
                        );
                      }}
                      className="flex w-full cursor-pointer items-center rounded-lg px-2.5 py-1.5 text-left text-xs text-ink hover:bg-hover disabled:opacity-40"
                    >
                      {restoresFilesOnUndo
                        ? 'Undo last turn and restore files'
                        : 'Undo last turn (read-only)'}
                    </button>

                    <button
                      id="clear-chat"
                      type="button"
                      disabled={
                        isPostingCurrent ||
                        isBusy ||
                        !sessionInfo ||
                        !hasActiveUserTurns
                      }
                      onClick={() => {
                        setChatOptionsOpen(false);
                        openManageModal(
                          'clear',
                          'Clear this conversation?',
                          'Archive messages and start fresh in this chat? Approvals reset; workspace files stay as-is.',
                          'Clear conversation',
                        );
                      }}
                      className="flex w-full cursor-pointer items-center rounded-lg px-2.5 py-1.5 text-left text-xs text-ink hover:bg-hover disabled:opacity-40"
                    >
                      Clear conversation
                    </button>

                    <button
                      id="compact"
                      type="button"
                      disabled={
                        isPostingCurrent ||
                        isBusy ||
                        !sessionInfo ||
                        Boolean(sessionInfo.archived) ||
                        Boolean(sessionInfo.pending)
                      }
                      onClick={() => {
                        setChatOptionsOpen(false);
                        openManageModal(
                          'compact',
                          'Compact context?',
                          'Summarize older messages to free context? Full history stays saved.',
                          'Compact',
                        );
                      }}
                      className="flex w-full cursor-pointer items-center rounded-lg px-2.5 py-1.5 text-left text-xs text-ink hover:bg-hover disabled:opacity-40"
                    >
                      Compact context
                    </button>

                    <div className="my-1 h-px bg-line" />

                    <label className="flex cursor-pointer items-center gap-2 rounded-lg px-2.5 py-1.5 text-xs text-muted select-none hover:bg-hover hover:text-ink">
                      <input
                        id="archived"
                        type="checkbox"
                        checked={includeArchivedMessages}
                        onChange={(e) =>
                          setIncludeArchivedMessages(e.target.checked)
                        }
                        className="accent-accent"
                      />
                      Include rewound and cleared messages
                    </label>
                  </PopoverContent>
                </Popover>
              )}

              {availableUpdate && (
                <Button
                  id="app-update"
                  variant="primary"
                  size="xs"
                  onClick={() =>
                    desktopAction(
                      updateInstall(),
                      'Could not install the update',
                    )
                  }
                >
                  Restart to update
                </Button>
              )}

              {desktop && (
                <Button
                  id="app-preview-toggle"
                  variant={previewBarOpen ? 'secondary' : 'ghost'}
                  size="xs"
                  aria-pressed={previewBarOpen}
                  leftIcon={<Globe className="h-3.5 w-3.5" />}
                  onClick={() => void togglePreview()}
                >
                  {!inspectorOpen && <span className="hidden sm:inline">Preview</span>}
                </Button>
              )}

              <Button
                id="palette-open"
                variant="secondary"
                size="xs"
                leftIcon={<CommandIcon className="h-3.5 w-3.5" />}
                kbd={!inspectorOpen ? shortcutK : undefined}
                onClick={() => {
                  setPaletteView('palette');
                  setPaletteOpen(true);
                }}
              >
                <span className="hidden xl:inline">Commands</span>
              </Button>

              <Button
                id="theme-toggle"
                variant="ghost"
                size="icon-sm"
                onClick={toggleTheme}
                aria-label={
                  theme === 'light'
                    ? 'Switch to dark theme'
                    : 'Switch to light theme'
                }
              >
                {theme === 'dark' ? (
                  <Sun className="h-4 w-4" />
                ) : (
                  <Moon className="h-4 w-4" />
                )}
              </Button>

              <Button
                id="inspector-toggle"
                variant={inspectorOpen ? 'secondary' : 'ghost'}
                size="xs"
                aria-label="Activity"
                aria-expanded={inspectorOpen}
                leftIcon={<Activity className="h-3.5 w-3.5" />}
                onClick={() => setInspectorOpen((v) => !v)}
              >
                {!inspectorOpen && (
                  <span className="hidden sm:inline">Activity</span>
                )}
              </Button>
            </div>
          </header>

          {/* ERROR ALERT BANNER (`#error`, `role="alert"`) */}
          {bannerError && (
            <div
              id="error"
              role="alert"
              className="mx-4 mt-2.5 flex items-start justify-between gap-3 rounded-xl border border-rose-line bg-rose-soft px-3.5 py-2 text-xs text-rose"
            >
              <div className="flex items-start gap-2">
                <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
                <span>{bannerError}</span>
              </div>
              <button
                type="button"
                onClick={() => setBannerError(null)}
                aria-label="Dismiss alert"
                className="cursor-pointer text-rose hover:opacity-80"
              >
                <X className="h-3.5 w-3.5" />
              </button>
            </div>
          )}

          {/* SUBAGENT WORKTREE SWIMLANES & ACTIVE AGENTS CONTROL CENTER */}
          {activeWorktreeSubagents.length > 0 && (
            <section
              id="worktree-swimlanes"
              aria-label="Subagent worktrees"
              className="flex gap-2 overflow-x-auto border-b border-line bg-bg-subtle/60 px-4 py-2"
            >
              {activeWorktreeSubagents.map((sa) => {
                const counts = worktreeCounts[sa.session_id];
                const selected = selectedWorktreeId === sa.session_id;
                return (
                  <button
                    key={sa.session_id}
                    type="button"
                    onClick={() => {
                      const next = selected ? null : sa.session_id;
                      setSelectedWorktreeId(next);
                      setInspectorOpen(true);
                      setInspectorTab('changes');
                    }}
                    className={cn(
                      'wt-card flex shrink-0 cursor-pointer items-center gap-2 rounded-xl border px-3 py-1.5 text-xs',
                      selected
                        ? 'selected border-accent bg-selected text-ink'
                        : 'border-line bg-surface text-ink-soft hover:border-line-strong',
                    )}
                  >
                    <span className="h-1.5 w-1.5 rounded-full bg-green animate-pulse" />
                    <span className="font-medium">{sa.description}</span>
                    {counts && counts.files > 0 && (
                      <Badge variant="mono" size="xs">
                        +{counts.added} -{counts.removed}
                      </Badge>
                    )}
                  </button>
                );
              })}
            </section>
          )}

          {agentsCcOpen && (
            <section
              id="agents-control-center"
              aria-label="Subagents of this chat"
              className="border-b border-line bg-surface px-4 py-3"
            >
              <div className="mb-2 flex items-center justify-between">
                <strong className="text-xs font-semibold text-ink">
                  Active Agents Control Center
                </strong>
                <Button
                  variant="ghost"
                  size="icon-sm"
                  onClick={() => setAgentsCcOpen(false)}
                  aria-label="Close subagents"
                >
                  <X className="h-3.5 w-3.5" />
                </Button>
              </div>
              <div className="flex flex-col gap-1.5">
                {chatSubagents.map((sa) => (
                  <div
                    key={sa.session_id}
                    className="flex items-center justify-between gap-2 rounded-lg border border-line bg-bg-subtle px-3 py-1.5 text-xs"
                  >
                    <span className="truncate font-medium text-ink">
                      {sa.description}
                    </span>
                    <div className="flex items-center gap-1.5">
                      <Button
                        variant="ghost"
                        size="xs"
                        onClick={() => setInspectedSubagent(sa)}
                      >
                        Inspect
                      </Button>
                      {isSubagentLive(sa.status) && selectedSessionId && (
                        <Button
                          variant="danger"
                          size="xs"
                          onClick={() =>
                            desktopAction(
                              stopSubagent(
                                selectedSessionId,
                                sa.call_id ?? sa.id ?? sa.session_id,
                              ),
                              'Could not stop the subagent',
                            )
                          }
                        >
                          Stop
                        </Button>
                      )}
                    </div>
                  </div>
                ))}
              </div>
            </section>
          )}

          {/* CONVERSATION TRANSCRIPT VIEWPORT */}
          <section
            ref={conversationRef}
            aria-label="Conversation messages"
            className="conversation min-h-0 flex-1 overflow-y-auto px-4 py-5 sm:px-7"
            onScroll={handleConversationScroll}
          >
            <div
              ref={conversationBodyRef}
              className="mx-auto flex max-w-3xl flex-col gap-4"
            >
              {entries.length === 0 && !isBusy && (!selectedSessionId || sessionInfo) && (
                <div
                  id="empty"
                  className="flex flex-col items-center justify-center gap-3 py-16 text-center"
                >
                  <div className="flex h-11 w-11 items-center justify-center rounded-2xl border border-line-strong bg-surface shadow-studio-md">
                    <Sparkles className="h-5 w-5 text-accent" />
                  </div>
                  <div>
                    <h2 className="m-0 text-base font-semibold tracking-[-0.02em] text-ink">
                      Start with a task.
                    </h2>
                    <p id="empty-hint" className="m-0 mt-1 text-xs text-muted">
                      {desktop
                        ? 'Describe what you’d like to do.'
                        : 'Choose a project folder, then describe what you’d like to do.'}
                    </p>
                  </div>
                </div>
              )}

              {nextBeforeSeq !== null && (
                <Button
                  id="older"
                  variant="ghost"
                  size="xs"
                  className="mx-auto"
                  onClick={() =>
                    void loadOlderMessages()
                  }
                >
                  Load earlier messages
                </Button>
              )}

              {/* TRANSCRIPT MESSAGES (`#messages`) */}
              <div id="messages" className="flex flex-col gap-3.5">
                {entries.map((entry) => {
                  if (pairedTranscript.pairedSeqs.has(entry.seq)) return null;
                  const m = entry.message;
                  const note = isRuntimeNote(entry);
                  const isFutureTurn =
                    isLookingAtPastTurn &&
                    activeTimelineTurn &&
                    entry.seq > activeTimelineTurn.end_seq;

                  const userPos = pairedTranscript.activeUserSeqs.indexOf(
                    entry.seq,
                  );
                  const rewindTurns =
                    userPos >= 0
                      ? pairedTranscript.activeUserSeqs.length - userPos
                      : 0;

                  const pairedResults =
                    m.role === 'assistant' && m.tool_calls?.length
                      ? m.tool_calls.map((c) =>
                          c.id
                            ? pairedTranscript.toolByCallKey.get(
                                `${Boolean(entry.active)}:${c.id}`,
                              ) ?? null
                            : null,
                        )
                      : [];

                  const headerLabel =
                    (m.role === 'assistant'
                      ? 'BUILDOG'
                      : note
                        ? 'NOTE'
                        : m.role.toUpperCase()) +
                    (entry.active ? '' : ' · REWOUND');

                  return (
                    <article
                      key={entry.seq}
                      data-seq={entry.seq}
                      aria-disabled={!entry.active ? 'true' : undefined}
                      className={cn(
                        'message group rounded-2xl border p-4 transition-opacity',
                        m.role === 'user' && !note
                          ? 'ml-auto w-full max-w-2xl border-accent/30 bg-selected/65'
                          : 'w-full border-line bg-surface/85 shadow-studio-sm',
                        !entry.active && 'opacity-55 border-dashed',
                        isFutureTurn && 'tt-future opacity-35',
                      )}
                    >
                      <div className="message-label mb-1.5 flex items-center justify-between gap-2">
                        <span className="text-[11px] font-semibold tracking-wider text-faint uppercase">
                          {headerLabel}
                        </span>

                        {(m.role === 'assistant' || m.role === 'user') &&
                          m.content?.trim() && (
                            <div className="flex items-center gap-1 opacity-0 transition-opacity group-hover:opacity-100">
                              <button
                                type="button"
                                onClick={() => {
                                  void copyText(m.content || '').then((ok) =>
                                    pushToast(
                                      ok
                                        ? { tone: 'success', title: 'Copied' }
                                        : {
                                            tone: 'warning',
                                            title:
                                              'This browser does not allow copying here',
                                          },
                                    ),
                                  );
                                }}
                                className="inline-flex h-6 cursor-pointer items-center gap-1 rounded-md border border-line bg-raised px-1.5 text-[11px] text-muted hover:text-ink"
                              >
                                <Copy className="h-3 w-3" />
                                Copy
                              </button>

                              {m.role === 'user' &&
                                entry.active &&
                                rewindTurns > 0 && (
                                  <>
                                    <button
                                      type="button"
                                      onClick={() => {
                                        updateDraftForKey(
                                          currentDraftKey,
                                          m.content || '',
                                        );
                                        promptRef.current?.focus();
                                      }}
                                      className="inline-flex h-6 cursor-pointer items-center gap-1 rounded-md border border-line bg-raised px-1.5 text-[11px] text-muted hover:text-ink"
                                    >
                                      <Edit3 className="h-3 w-3" />
                                      Edit
                                    </button>
                                    <button
                                      type="button"
                                      onClick={() => {
                                        const label =
                                          rewindTurns === 1
                                            ? 'the last turn'
                                            : `the last ${rewindTurns} turns`;
                                        openManageModal(
                                          'undo',
                                          `Rewind ${label}?`,
                                          restoresFilesOnUndo
                                            ? `Archive ${label} and restore the files changed?`
                                            : `Archive ${label}? Read-only: files will not be restored.`,
                                          'Rewind',
                                          { turns: rewindTurns },
                                        );
                                      }}
                                      className="inline-flex h-6 cursor-pointer items-center gap-1 rounded-md border border-line bg-raised px-1.5 text-[11px] text-muted hover:text-ink"
                                    >
                                      Rewind here
                                    </button>
                                  </>
                                )}
                            </div>
                          )}
                      </div>

                      {m.role === 'assistant' ? (
                        <div className="flex flex-col gap-2.5">
                          {m.reasoning && (
                            <details className="thinking rounded-xl border border-line bg-bg-subtle/70 px-3 py-2 text-xs text-muted">
                              <summary className="cursor-pointer font-medium select-none">
                                Thought process
                              </summary>
                              <pre className="m-0 mt-2 whitespace-pre-wrap font-mono text-[11.5px] text-muted [overflow-wrap:anywhere]">
                                {m.reasoning}
                              </pre>
                            </details>
                          )}

                          {m.content?.trim() && (
                            <MarkdownProse content={m.content} />
                          )}

                          {m.tool_calls && m.tool_calls.length > 0 && (
                            <div className="tool-steps flex flex-col gap-2">
                              {m.tool_calls.map((call, idx) => {
                                const desc = describeToolCall(call);
                                const diffInfo = diffFromToolCall(
                                  desc.name,
                                  desc.args,
                                );
                                const paired = pairedResults[idx];
                                const resultText =
                                  paired?.message.content ?? null;
                                const failed = toolFailed(paired);

                                return (
                                  <details
                                    key={call.id ?? idx}
                                    className={cn(
                                      'tool-step overflow-hidden rounded-xl border bg-bg-subtle/65',
                                      failed
                                        ? 'result-err border-rose-line'
                                        : 'border-line',
                                    )}
                                  >
                                    <summary className="flex cursor-pointer items-center justify-between gap-2 px-3 py-2 text-xs select-none">
                                      <div className="flex min-w-0 items-center gap-2">
                                        <Badge variant="mono" size="xs">
                                          {desc.verb}
                                        </Badge>
                                        {desc.target && (
                                          <span className="truncate font-mono text-ink-soft">
                                            {desc.target}
                                          </span>
                                        )}
                                      </div>
                                      <div className="flex shrink-0 items-center gap-2">
                                        {diffInfo &&
                                          (diffInfo.added > 0 ||
                                            diffInfo.removed > 0) && (
                                            <span className="font-mono text-[11px] tabular-nums">
                                              {diffInfo.added > 0 && (
                                                <span className="text-green">
                                                  +{diffInfo.added}
                                                </span>
                                              )}{' '}
                                              {diffInfo.removed > 0 && (
                                                <span className="text-rose">
                                                  -{diffInfo.removed}
                                                </span>
                                              )}
                                            </span>
                                          )}
                                        <Badge
                                          variant={
                                            resultText === null
                                              ? 'warning'
                                              : failed
                                                ? 'danger'
                                                : 'success'
                                          }
                                          size="xs"
                                        >
                                          {resultText === null
                                            ? 'pending'
                                            : failed
                                              ? 'blocked'
                                              : 'done'}
                                        </Badge>
                                      </div>
                                    </summary>

                                    <div className="border-t border-line bg-code-bg p-2.5">
                                      {diffInfo ? (
                                        <UnifiedDiffView
                                          diffText={diffInfo.diff}
                                          path={diffInfo.path}
                                        />
                                      ) : (
                                        call.function.arguments &&
                                        call.function.arguments !== '{}' && (
                                          <pre className="m-0 overflow-x-auto font-mono text-[11px] text-muted">
                                            {`${call.function.name}\n${call.function.arguments}`}
                                          </pre>
                                        )
                                      )}
                                      {resultText !== null && (
                                        <pre
                                          className={cn(
                                            'm-0 mt-2 overflow-x-auto font-mono text-[11px] whitespace-pre-wrap [overflow-wrap:anywhere]',
                                            failed
                                              ? 'text-rose'
                                              : 'text-ink-soft',
                                          )}
                                        >
                                          {resultText || '(empty output)'}
                                        </pre>
                                      )}
                                    </div>
                                  </details>
                                );
                              })}
                            </div>
                          )}
                        </div>
                      ) : note ||
                        m.role === 'tool' ||
                        m.role === 'system' ? (
                        <details className="rounded-xl border border-line bg-bg-subtle/60 px-3 py-2 text-xs">
                          <summary className="cursor-pointer font-medium text-muted select-none">
                            {note
                              ? m.content?.startsWith('[Automated workflow')
                                ? 'Workflow step'
                                : 'Background subagent report'
                              : m.role === 'system'
                                ? 'Workspace instructions'
                                : 'Tool result'}
                          </summary>
                          <pre className="m-0 mt-2 whitespace-pre-wrap font-mono text-[11.5px] text-ink-soft [overflow-wrap:anywhere]">
                            {m.content || ''}
                          </pre>
                        </details>
                      ) : (
                        <div className="flex flex-col gap-2">
                          {m.images && m.images.length > 0 && (
                            <ul className="m-0 flex flex-wrap gap-1.5 p-0 list-none">
                              {m.images.map((img, at) => (
                                <li key={at}>
                                  <Badge variant="cyan" size="xs">
                                    {entry.image_markers?.[String(at)] ??
                                      `${img.name}${img.bytes ? ` · ${formatBytes(img.bytes)}` : ''}`}
                                  </Badge>
                                </li>
                              ))}
                            </ul>
                          )}
                          {m.content && (
                            <pre className="m-0 font-sans text-[13.5px] leading-relaxed whitespace-pre-wrap text-ink [overflow-wrap:anywhere]">
                              {m.content}
                            </pre>
                          )}
                        </div>
                      )}
                    </article>
                  );
                })}
              </div>

              {/* RUN ERROR STATUS (`#chat-error`) */}
              {activeRunState?.error && (
                <p
                  id="chat-error"
                  role="status"
                  className="m-0 rounded-xl border border-rose-line bg-rose-soft px-3.5 py-2.5 text-xs text-rose"
                >
                  {editsServers
                    ? withoutTerminalAdvice(activeRunState.error)
                    : activeRunState.error}
                  {(modelProblem ||
                    SERVER_FAILURE.test(activeRunState.error)) && (
                    <button
                      type="button"
                      onClick={() => openSettings('servers')}
                      className="ml-2 cursor-pointer font-semibold underline underline-offset-2"
                    >
                      Server settings
                    </button>
                  )}
                </p>
              )}

              {/* LIVE TODO BOARD (`#todos`) */}
              {todoItems.length > 0 &&
                (isBusy ||
                  todoItems.some((t) => t.status !== 'completed')) && (
                  <section
                    id="todos"
                    className="rounded-xl border border-line bg-surface p-3.5"
                  >
                    <div className="mb-2 flex items-center justify-between text-xs font-semibold text-muted">
                      <span>TODO</span>
                      <span id="todo-progress" className="font-mono">
                        {
                          todoItems.filter((t) => t.status === 'completed')
                            .length
                        }{' '}
                        of {todoItems.length} done
                      </span>
                    </div>
                    <ol
                      id="todo-list"
                      className="m-0 flex flex-col gap-1 pl-4 text-xs text-ink-soft"
                    >
                      {todoItems.map((t, i) => (
                        <li
                          key={t.id ?? i}
                          className={cn(
                            t.status === 'completed' &&
                              'line-through text-faint',
                          )}
                        >
                          {t.content}
                        </li>
                      ))}
                    </ol>
                  </section>
                )}

              {/* LIVE STREAMING PREVIEW (`#live`) */}
              {Boolean(
                activeRunState?.preview || activeRunState?.thinking,
              ) && (
                <section
                  id="live"
                  className="rounded-2xl border border-accent/45 bg-surface p-4 shadow-studio-md"
                >
                  <div className="mb-2 flex items-center justify-between">
                    <Badge variant="live" size="xs" dot pulse>
                      LIVE PREVIEW · NOT YET SAVED
                    </Badge>
                    {activeRunState?.usage?.tok_per_sec && (
                      <span className="font-mono text-[11px] text-muted tabular-nums">
                        {activeRunState.usage.tok_per_sec.toFixed(1)} tok/s
                      </span>
                    )}
                  </div>
                  {activeRunState?.thinking && (
                    <details
                      id="thinking-live"
                      className="mb-2.5 rounded-xl border border-line bg-bg-subtle px-3 py-2 text-xs text-muted"
                    >
                      <summary className="cursor-pointer font-medium">
                        Thinking
                      </summary>
                      <pre
                        id="thinking"
                        className="m-0 mt-2 whitespace-pre-wrap font-mono text-[11.5px]"
                      >
                        {activeRunState.thinking}
                      </pre>
                    </details>
                  )}
                  <div id="preview">
                    <MarkdownProse content={activeRunState?.preview || ''} />
                  </div>
                </section>
              )}

              {/* SANDBOXED MCP APP WIDGETS (`#mcp-apps-panel`) */}
              {mountedMcpApps.length > 0 && (
                <section
                  id="mcp-apps-panel"
                  aria-label="MCP App widgets"
                  className="flex flex-col gap-3"
                >
                  {mountedMcpApps.map((appItem) => {
                    const mapKey = `${appItem.desc.server}:${appItem.desc.uri}`;
                    return (
                      <div
                        key={mapKey}
                        className="overflow-hidden rounded-xl border border-line bg-surface"
                      >
                        <div className="flex items-center justify-between border-b border-line bg-bg-subtle px-3 py-1.5 text-xs">
                          <span className="font-semibold text-ink">
                            ⚡ {appItem.desc.name}
                          </span>
                          <span className="font-mono text-[11px] text-muted">
                            {appItem.desc.uri}
                          </span>
                        </div>
                        <iframe
                          ref={(node) => {
                            if (node) {
                              mcpIframeMapRef.current.set(mapKey, {
                                iframe: node,
                                app: appItem,
                              });
                            } else {
                              mcpIframeMapRef.current.delete(mapKey);
                            }
                          }}
                          sandbox="allow-scripts"
                          src="/api/mcp/apps/frame"
                          title={appItem.desc.name}
                          className="h-48 w-full border-0 bg-code-bg"
                        />
                      </div>
                    );
                  })}
                </section>
              )}
            </div>
          </section>

          {/* CONVERSATION TIMELINE SCRUBBER (`#timeline-panel`) */}
          {timelineTurns.length > 0 && (
            <section
              id="timeline-panel"
              aria-label="Turns of this chat"
              className="mx-auto w-full max-w-3xl px-4 pb-2 sm:px-7"
            >
              <div className="flex flex-wrap items-center justify-between gap-2.5 rounded-xl border border-line bg-surface/95 px-3 py-2 text-xs">
                <div className="flex items-center gap-2">
                  <span className="font-semibold text-ink">
                    Conversation Timeline
                  </span>
                  <div className="flex items-center gap-1">
                    <button
                      id="tt-prev"
                      type="button"
                      disabled={selectedTurnIndex <= 0}
                      onClick={() =>
                        setSelectedTurnIndex((i) => Math.max(0, i - 1))
                      }
                      aria-label="Previous turn"
                      className="inline-flex h-6 w-6 cursor-pointer items-center justify-center rounded-md border border-line bg-raised text-muted hover:text-ink disabled:opacity-40"
                    >
                      <ChevronLeft className="h-3.5 w-3.5" />
                    </button>
                    <button
                      id="tt-next"
                      type="button"
                      disabled={selectedTurnIndex >= timelineTurns.length - 1}
                      onClick={() =>
                        setSelectedTurnIndex((i) =>
                          Math.min(timelineTurns.length - 1, i + 1),
                        )
                      }
                      aria-label="Next turn"
                      className="inline-flex h-6 w-6 cursor-pointer items-center justify-center rounded-md border border-line bg-raised text-muted hover:text-ink disabled:opacity-40"
                    >
                      <ChevronRight className="h-3.5 w-3.5" />
                    </button>
                  </div>
                </div>

                <input
                  id="tt-slider"
                  type="range"
                  min={1}
                  max={Math.max(1, timelineTurns.length)}
                  value={selectedTurnIndex + 1}
                  aria-label="Turn"
                  onChange={(e) =>
                    setSelectedTurnIndex(
                      Math.max(
                        0,
                        Math.min(
                          timelineTurns.length - 1,
                          Number(e.target.value) - 1,
                        ),
                      ),
                    )
                  }
                  className="h-1.5 min-w-[7rem] flex-1 cursor-pointer accent-accent"
                />

                <div className="flex items-center gap-2">
                  <span id="tt-label" className="font-mono text-muted tabular-nums">
                    {`Turn ${activeTimelineTurn?.turn_index ?? selectedTurnIndex + 1} / ${timelineTurns.length}`}
                  </span>
                  <Button
                    id="btn-tt-fork"
                    variant="secondary"
                    size="xs"
                    leftIcon={<GitFork className="h-3 w-3" />}
                    onClick={async () => {
                      if (!selectedSessionId || !activeTimelineTurn) return;
                      try {
                        const forked = await forkSession(selectedSessionId, {
                          up_to_seq: activeTimelineTurn.end_seq,
                        });
                        await refreshSessionsList(false);
                        await openSession(forked.session_id);
                      } catch (err) {
                        setBannerError(
                          err instanceof Error ? err.message : 'Fork failed',
                        );
                      }
                    }}
                  >
                    Fork from this turn
                  </Button>
                </div>
              </div>
            </section>
          )}

          {/* INTERACTIVE APPROVAL DOCK (`#approval`) */}
          {activeApproval && (
            <section
              id="approval"
              className="mx-auto mb-2 w-full max-w-3xl px-4 sm:px-7"
            >
              <div className="rounded-2xl border border-amber-line bg-surface p-4 shadow-studio-xl">
                <div className="flex items-center gap-2 text-[11px] font-semibold tracking-wider text-amber uppercase">
                  <ShieldAlert className="h-4 w-4" />
                  <span>Your approval is required</span>
                </div>
                <h2 className="m-0 mt-1 text-sm font-semibold text-ink">
                  {desktop
                    ? 'Allow this action?'
                    : 'Allow this action on your host?'}
                </h2>
                <pre
                  id="action"
                  className="m-0 mt-2 overflow-x-auto rounded-xl border border-line bg-code-bg p-3 font-mono text-xs whitespace-pre-wrap text-ink [overflow-wrap:anywhere]"
                >
                  {activeApproval.description}
                </pre>
                <div className="mt-3 flex flex-wrap items-center justify-end gap-2">
                  <Button
                    id="deny"
                    variant="danger"
                    size="sm"
                    disabled={answeringId === activeApproval.id}
                    onClick={() => void handleDecision(false)}
                  >
                    Deny
                  </Button>
                  {'grant' in activeApproval && activeApproval.grant && (
                    <Button
                      id="allow-grant"
                      variant="secondary"
                      size="sm"
                      disabled={answeringId === activeApproval.id}
                      onClick={() => void handleDecision(true, 'grant')}
                    >
                      {`Allow ${activeApproval.grant.label} for this chat`}
                    </Button>
                  )}
                  <Button
                    id="allow"
                    variant="primary"
                    size="sm"
                    disabled={answeringId === activeApproval.id}
                    leftIcon={<Check className="h-3.5 w-3.5" />}
                    onClick={() => void handleDecision(true, 'once')}
                  >
                    Allow once
                  </Button>
                </div>
              </div>
            </section>
          )}

          {/* =================================================================
           * FOOTER: STATUS LINE, PLAN BANNER, PREVIEW BAR & MULTIMODAL COMPOSER
           * ================================================================= */}
          <footer className="shrink-0 px-4 pt-1 pb-3.5 sm:px-7">
            <div className="mx-auto flex max-w-3xl flex-col gap-2">
              {serverNotice && noticeKey !== hiddenProblem && !isBusy && (
                <div
                  id="server-notice"
                  role="status"
                  className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2 rounded-xl border border-amber-line bg-amber-soft px-3.5 py-2.5 text-xs"
                >
                  <div className="min-w-0 flex-1 basis-64">
                    <strong className="font-semibold text-ink">
                      {serverNotice.title}
                    </strong>
                    <p className="m-0 mt-0.5 text-ink-soft [overflow-wrap:anywhere]">
                      {serverNotice.detail}
                    </p>
                  </div>
                  <div className="flex shrink-0 items-center gap-1.5">
                    <Button
                      size="xs"
                      onClick={() => void refreshServers().catch(() => {})}
                    >
                      Try again
                    </Button>
                    <Button
                      variant="primary"
                      size="xs"
                      onClick={() => openSettings('servers')}
                    >
                      Server settings
                    </Button>
                    <Button
                      variant="ghost"
                      size="icon-sm"
                      aria-label="Hide this notice"
                      onClick={() => setHiddenProblem(noticeKey)}
                    >
                      <X className="h-3.5 w-3.5" />
                    </Button>
                  </div>
                </div>
              )}
              {/* Status Line (`#phase`, `Pause run`, `Cancel saved turn`, `Retry saved turn`) */}
              <div className="flex flex-wrap items-center justify-between gap-2 px-1 text-xs">
                <div className="flex items-center gap-2">
                  <span
                    id="phase"
                    role="status"
                    aria-live="polite"
                    data-phase={activeRunState?.phase || 'idle'}
                    className="font-medium text-muted"
                  >
                    {phaseText}
                  </span>
                  {isBusy && activeRunState?.notices?.length ? (
                    <span id="activity" className="truncate text-faint">
                      · {activeRunState.notices.at(-1)}
                    </span>
                  ) : null}
                </div>

                <div className="flex items-center gap-1.5">
                  {showPauseButton && activeRunState?.run_id && (
                    <Button
                      id="pause"
                      variant="secondary"
                      size="xs"
                      onClick={() => void stopRun()}
                    >
                      Pause run
                    </Button>
                  )}
                  {showRetryAndCancel && (
                    <>
                      <Button
                        id="cancel-turn"
                        variant="ghost"
                        size="xs"
                        disabled={isPostingCurrent}
                        onClick={() =>
                          openManageModal(
                            'cancel',
                            'Cancel the saved turn?',
                            'Stop this unfinished turn without replaying tools? Completed changes stay.',
                            'Cancel turn',
                          )
                        }
                      >
                        Cancel saved turn
                      </Button>
                      <Button
                        id="retry"
                        variant="secondary"
                        size="xs"
                        disabled={isPostingCurrent}
                        onClick={() => void executeRun({ action: 'retry' })}
                      >
                        Retry saved turn
                      </Button>
                    </>
                  )}
                </div>
              </div>

              {/* Plan Mode Banner (`#plan-banner`) */}
              {planMode && (
                <div
                  id="plan-banner"
                  className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-cyan-line bg-cyan-soft px-3.5 py-2 text-xs text-ink"
                >
                  <span className="font-medium text-cyan">
                    Plan mode — read-only.
                  </span>
                  <div className="flex items-center gap-1.5">
                    <Button
                      id="auto-execute-plan"
                      variant="secondary"
                      size="xs"
                      disabled={isBusy || isPostingCurrent}
                      onClick={() => executePlan(true, promptValue, promptValue)}
                    >
                      Auto-execute plan
                    </Button>
                    <Button
                      id="execute-plan"
                      variant="ghost"
                      size="xs"
                      onClick={() => choosePlanMode(false)}
                    >
                      Leave plan mode
                    </Button>
                  </div>
                </div>
              )}

              {/* Desktop Live Preview Studio Toolbar (`#app-preview`) */}
              {desktop && previewBarOpen && (
                <form
                  id="app-preview"
                  aria-label="App preview"
                  className="flex flex-wrap items-center gap-1.5 rounded-xl border border-line-strong bg-bg-subtle px-3 py-2"
                  onSubmit={async (e) => {
                    e.preventDefault();
                    try {
                      const opened = await previewOpen(previewAddressInput);
                      setPreviewUrl(opened);
                      setPreviewAddressInput(
                        opened.replace(/^http:\/\//, '').replace(/\/$/, ''),
                      );
                    } catch (err) {
                      const msg =
                        err instanceof Error ? err.message : 'Preview failed';
                      setBannerError(msg);
                      pushToast({
                        tone: 'error',
                        title: 'Preview failed',
                        description: msg,
                      });
                    }
                  }}
                >
                  <Button
                    variant="ghost"
                    size="icon-sm"
                    disabled={!previewUrl}
                    onClick={() => desktopAction(previewNavigate('back'), 'Could not go back')}
                    aria-label="Preview Back"
                  >
                    <ArrowLeft className="h-3.5 w-3.5" />
                  </Button>
                  <Button
                    variant="ghost"
                    size="icon-sm"
                    disabled={!previewUrl}
                    onClick={() => desktopAction(previewNavigate('forward'), 'Could not go forward')}
                    aria-label="Preview Forward"
                  >
                    <ArrowRight className="h-3.5 w-3.5" />
                  </Button>
                  <input
                    id="app-preview-address"
                    ref={previewAddressRef}
                    type="text"
                    value={previewAddressInput}
                    onChange={(e) => setPreviewAddressInput(e.target.value)}
                    placeholder="localhost:3000"
                    aria-label="Preview"
                    className="h-7 min-w-[9rem] flex-1 rounded-lg border border-line bg-surface px-2.5 font-mono text-xs text-ink"
                  />
                  {!previewUrl ? (
                    <Button id="app-preview-open" type="submit" size="xs">
                      Open
                    </Button>
                  ) : (
                    <>
                      {previewAddressInput.trim() &&
                        previewAddressInput.trim() !==
                          previewUrl
                            .replace(/^http:\/\//, '')
                            .replace(/\/$/, '') && (
                          <Button
                            id="app-preview-go"
                            type="submit"
                            variant="secondary"
                            size="xs"
                          >
                            Go
                          </Button>
                        )}
                      <Button
                        id="app-preview-pick"
                        variant={pickingElement ? 'primary' : 'secondary'}
                        size="xs"
                        aria-pressed={pickingElement}
                        leftIcon={<MousePointerClick className="h-3 w-3" />}
                        onClick={async () => {
                          const next = !pickingElement;
                          try {
                            await previewPick(next);
                            setPickingElement(next);
                          } catch (err) {
                            setBannerError(
                              errorText(err, 'Could not pick an element'),
                            );
                          }
                        }}
                      >
                        {pickingElement ? 'Click an element…' : 'Pick element'}
                      </Button>
                      <Button
                        id="app-preview-reload"
                        variant="ghost"
                        size="xs"
                        onClick={() =>
                          desktopAction(
                            previewReload(),
                            'Could not reload the preview',
                          )
                        }
                      >
                        Reload
                      </Button>
                    </>
                  )}
                  {detectedPortUrls.map((url) => {
                    const shortLabel = url.replace(/^https?:\/\//, '');
                    return (
                      <button
                        key={url}
                        type="button"
                        onClick={async () => {
                          setPreviewAddressInput(shortLabel);
                          try {
                            setPreviewUrl(await previewOpen(url));
                          } catch (err) {
                            setBannerError(errorText(err, 'Preview failed'));
                          }
                        }}
                        className="inline-flex cursor-pointer items-center gap-1 rounded-full border border-green-line bg-green-soft px-2 py-0.5 font-mono text-[10.5px] text-green"
                      >
                        <span className="h-1.5 w-1.5 rounded-full bg-green" />
                        {shortLabel}
                      </button>
                    );
                  })}
                  <Button
                    id="app-preview-close"
                    variant="ghost"
                    size="icon-sm"
                    aria-label="Close preview"
                    onClick={() => void togglePreview()}
                  >
                    <X className="h-3.5 w-3.5" />
                  </Button>
                </form>
              )}

              {/* MULTIMODAL COMPOSER SHELL */}
              <div
                onDragOver={(e) => {
                  e.preventDefault();
                  setComposerDragOver(true);
                }}
                onDragLeave={() => setComposerDragOver(false)}
                onDrop={handleComposerDrop}
                className={cn(
                  'composer-wrap relative flex flex-col rounded-2xl border bg-surface p-3 shadow-studio-md transition-all',
                  composerDragOver
                    ? 'border-accent ring-2 ring-accent-ring'
                    : 'border-line-strong focus-within:border-accent/70 focus-within:ring-2 focus-within:ring-accent-ring',
                )}
              >
                {composerDragOver && (
                  <div className="pointer-events-none absolute inset-1 z-10 flex items-center justify-center gap-2 rounded-xl bg-surface/90 text-xs font-semibold text-accent backdrop-blur-sm">
                    <ImagePlus className="h-4 w-4" />
                    Drop image to attach inline
                  </div>
                )}

                {/* Inline `/` & `@file` Suggestion Popover (`#composer-popover`) */}
                {inlineSuggestions.length > 0 && (
                  <div
                    id="composer-popover"
                    role="listbox"
                    aria-label="Suggestions"
                    className="mb-2 flex max-h-48 flex-col overflow-y-auto rounded-xl border border-line-strong bg-bg-subtle p-1 shadow-studio-md"
                  >
                    {inlineSuggestions.map((item, idx) => (
                      <button
                        key={item.label}
                        type="button"
                        role="option"
                        aria-selected={idx === suggestionIndex}
                        onMouseDown={(e) => {
                          e.preventDefault();
                          item.pick();
                        }}
                        className={cn(
                          'flex cursor-pointer items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-left text-xs',
                          idx === suggestionIndex
                            ? 'bg-selected text-ink'
                            : 'text-ink-soft hover:bg-hover',
                        )}
                      >
                        <span className="font-mono font-medium">
                          {item.label}
                        </span>
                        <small className="truncate text-[11px] text-muted">
                          {item.detail}
                        </small>
                      </button>
                    ))}
                  </div>
                )}

                <form
                  id="composer"
                  onSubmit={(e) => {
                    e.preventDefault();
                    if (canStopRun) return;
                    submitComposer();
                  }}
                >
                  <label htmlFor="prompt" className="sr-only">
                    Message Buildog
                  </label>
                  <textarea
                    id="prompt"
                    ref={promptRef}
                    rows={2}
                    maxLength={65536}
                    disabled={Boolean(sessionInfo?.archived)}
                    value={promptValue}
                    onPaste={handleComposerPaste}
                    onChange={(e) =>
                      updateDraftForKey(currentDraftKey, e.target.value)
                    }
                    onKeyDown={handleComposerKeyDown}
                    placeholder="What would you like to build or change? Type / for commands or @ for files"
                    className="w-full resize-none bg-transparent text-[13.5px] leading-relaxed text-ink placeholder:text-faint focus:outline-none disabled:opacity-50"
                  />

                  {/* Attached Diff Comments & Picked Preview Elements (`#attached-comments`) */}
                  {currentComments.length > 0 && (
                    <div
                      id="attached-comments"
                      className="mt-2 flex flex-wrap items-center gap-1.5"
                    >
                      {currentComments.map((item) => {
                        const labelText = isElementAttachment(item)
                          ? formatPickedElementChipLabel(item)
                          : formatDiffCommentLine(item);
                        return (
                          <span
                            key={item.id}
                            title={
                              isElementAttachment(item)
                                ? formatPickedElementLine(item)
                                : undefined
                            }
                            className="inline-flex items-center gap-1.5 rounded-lg border border-violet-line bg-violet-soft px-2 py-1 text-xs text-violet"
                          >
                            <GitBranch className="h-3 w-3 shrink-0" />
                            <span className="max-w-[20rem] truncate font-mono text-[11.5px]">
                              {labelText}
                            </span>
                            <button
                              type="button"
                              onClick={() =>
                                setCommentsByKey((prev) => ({
                                  ...prev,
                                  [currentDraftKey]: (
                                    prev[currentDraftKey] ?? []
                                  ).filter((c) => c.id !== item.id),
                                }))
                              }
                              aria-label={`Remove ${labelText}`}
                              className="cursor-pointer hover:text-rose"
                            >
                              <X className="h-3 w-3" />
                            </button>
                          </span>
                        );
                      })}
                    </div>
                  )}

                  {/* Attached Workspace Files & Inline Images (`#attachments`) */}
                  {(attachments.length > 0 || inlineImages.length > 0) && (
                    <div
                      id="attachments"
                      className="mt-2 flex flex-wrap items-center gap-2"
                    >
                      {inlineImages.map((img) => (
                        <div
                          key={img.id}
                          className="flex items-center gap-2 rounded-xl border border-line-strong bg-raised p-1.5 pr-2 text-xs"
                        >
                          <img
                            src={img.data}
                            alt={img.name}
                            className="h-8 w-8 rounded-lg border border-line object-cover"
                          />
                          <div className="max-w-[9rem]">
                            <div className="truncate font-medium text-ink">
                              {img.name}
                            </div>
                            <div className="font-mono text-[10px] text-muted tabular-nums">
                              {formatBytes(img.sizeBytes)}
                            </div>
                          </div>
                          <button
                            type="button"
                            onClick={() =>
                              setImagesByKey((prev) => ({
                                ...prev,
                                [currentDraftKey]: (
                                  prev[currentDraftKey] ?? []
                                ).filter((i) => i.id !== img.id),
                              }))
                            }
                            aria-label={`Remove ${img.name}`}
                            className="cursor-pointer text-muted hover:text-rose"
                          >
                            <X className="h-3.5 w-3.5" />
                          </button>
                        </div>
                      ))}

                      {attachments.map((filePath) => (
                        <span
                          key={filePath}
                          className="chip inline-flex items-center gap-1.5 rounded-lg border border-line-strong bg-raised px-2 py-1 font-mono text-xs text-ink"
                        >
                          <Paperclip className="h-3 w-3 text-accent" />
                          <span>{filePath}</span>
                          <button
                            type="button"
                            onClick={() =>
                              updateAttachmentsForKey(currentDraftKey, (prev) =>
                                prev.filter((p) => p !== filePath),
                              )
                            }
                            aria-label={`Remove ${filePath}`}
                            className="cursor-pointer text-muted hover:text-rose"
                          >
                            <X className="h-3 w-3" />
                          </button>
                        </span>
                      ))}
                    </div>
                  )}

                  {/* Bottom Studio Controls Bar */}
                  <div className="mt-2.5 flex items-end justify-between gap-2.5 border-t border-line pt-2.5">
                    <div className="flex min-w-0 flex-1 flex-wrap items-center gap-1.5">
                      {!selectedSessionId && (
                        <span id="composer-profile-wrap">
                          <SearchableCombobox
                            size="xs"
                            value={activeProfile}
                            onValueChange={(next) =>
                              void handleSwitchProfile(next)
                            }
                            options={profileOptions}
                            searchPlaceholder="Switch profile…"
                            triggerIcon={<Layers className="h-3 w-3" />}
                            disabled={isPostingCurrent}
                            ariaLabel="Profile"
                          />
                        </span>
                      )}

                      {!selectedSessionId && (
                        <span id="composer-folder-wrap">
                          <Button
                            id="folder"
                            variant="secondary"
                            size="xs"
                            disabled={isPostingCurrent}
                            leftIcon={<Folder className="h-3 w-3 text-accent" />}
                            onClick={() => setFolderModalOpen(true)}
                          >
                            {newFolder || 'workspace root'}
                          </Button>
                        </span>
                      )}

                      <SearchableCombobox
                        size="xs"
                        value={activeModel}
                        onValueChange={(next) => void handleSelectModel(next)}
                        options={modelOptions}
                        provenance={{
                          source: modelSource,
                          count: models.length,
                        }}
                        allowCustomValue
                        placeholder="Select model…"
                        searchPlaceholder="Search live server models…"
                        triggerIcon={<Cpu className="h-3 w-3" />}
                        popoverWidthClass="w-[22rem]"
                        disabled={
                          isPostingCurrent ||
                          isBusy ||
                          Boolean(sessionInfo?.archived)
                        }
                        ariaLabel="Select model"
                        headerExtra={
                          <button
                            type="button"
                            onClick={() => void syncModels()}
                            className="inline-flex cursor-pointer items-center gap-1 text-[10.5px] text-muted hover:text-ink"
                          >
                            <RotateCcw className="h-2.5 w-2.5" />
                            Refresh
                          </button>
                        }
                      />

                      <ModelProvenanceBadge
                        source={modelSource}
                        compact
                        className="hidden sm:inline-flex"
                      />

                      {/* Synchronized accessible `<select aria-label="Permissions">` + visual Radix SegmentedControl */}
                      <label htmlFor="approval-mode" className="sr-only">
                        Permissions
                      </label>
                      <select
                        id="approval-mode"
                        aria-label="Permissions"
                        disabled={readOnlyHost || chatLockedReadOnly}
                        value={effectiveApprovalMode}
                        onChange={(e) =>
                          chooseApprovalMode(e.target.value as ApprovalMode)
                        }
                        className="sr-only"
                      >
                        <option value="ask" disabled={maxApprovalRank < 1}>
                          Ask before changes
                        </option>
                        <option value="trust" disabled={maxApprovalRank < 2}>
                          Auto-approve all tools
                        </option>
                        <option value="read-only">Read only</option>
                      </select>

                      <SegmentedControl<ApprovalMode>
                        value={effectiveApprovalMode}
                        onValueChange={chooseApprovalMode}
                        size="xs"
                        ariaLabel="Permission mode"
                        options={[
                          { value: 'read-only', label: 'Read-only' },
                          {
                            value: 'ask',
                            label: 'Ask',
                            disabled:
                              maxApprovalRank < 1 ||
                              readOnlyHost ||
                              chatLockedReadOnly,
                          },
                          {
                            value: 'trust',
                            label: 'Auto',
                            disabled:
                              maxApprovalRank < 2 ||
                              readOnlyHost ||
                              chatLockedReadOnly,
                          },
                        ]}
                      />

                      <Button
                        id="plan-toggle"
                        variant={planMode ? 'primary' : 'secondary'}
                        size="xs"
                        aria-pressed={planMode}
                        onClick={() => choosePlanMode(!planMode)}
                      >
                        Plan
                      </Button>

                      <Button
                        id="attach-open"
                        variant="secondary"
                        size="xs"
                        disabled={
                          isPostingCurrent || Boolean(sessionInfo?.archived)
                        }
                        leftIcon={<Paperclip className="h-3 w-3" />}
                        onClick={() => setAttachModalOpen(true)}
                      >
                        Attach
                      </Button>
                    </div>

                    {canStopRun ? (
                      <Button
                        id="send"
                        type="button"
                        variant="danger"
                        size="sm"
                        data-mode="stop"
                        className="ml-auto shrink-0 self-end"
                        leftIcon={<Square className="h-3.5 w-3.5" />}
                        onClick={() => void stopRun()}
                      >
                        <span id="send-label">Stop</span>
                      </Button>
                    ) : (
                      <Button
                        id="send"
                        type="submit"
                        variant="primary"
                        size="sm"
                        data-mode="send"
                        className="ml-auto shrink-0 self-end"
                        disabled={
                          isPostingCurrent ||
                          Boolean(sessionInfo?.archived) ||
                          (isBusy && !isCompacting)
                        }
                        leftIcon={<Send className="h-3.5 w-3.5" />}
                      >
                        <span id="send-label">Send</span>
                      </Button>
                    )}
                  </div>
                </form>
              </div>

              <div className="flex items-center justify-between px-1 text-[11px] text-faint">
                <span>
                  <Kbd>↵</Kbd> Send · <Kbd>⇧↵</Kbd> Newline ·{' '}
                  <Kbd>{shortcutV}</Kbd> Paste image · <Kbd>Esc</Kbd> Pause
                </span>
                <span>Runs continue safely on your host</span>
              </div>
            </div>
          </footer>
        </main>

        {/* DESKTOP SPLIT PREVIEW DIVIDER */}
        {desktop && previewUrl && (
          <div
            id="app-preview-divider"
            role="separator"
            aria-orientation="vertical"
            onPointerDown={(e) => {
              e.preventDefault();
              e.currentTarget.setPointerCapture(e.pointerId);
            }}
            onPointerMove={(e) => {
              if (!e.currentTarget.hasPointerCapture(e.pointerId)) return;
              void previewSplit(e.clientX).catch(() => {});
            }}
            className="w-1.5 shrink-0 cursor-col-resize bg-line hover:bg-accent"
          />
        )}

        {/* RIGHT 4-TAB DEVELOPER INSPECTOR DRAWER */}
        <InspectorDrawer
          open={inspectorOpen}
          activeTab={inspectorTab}
          onTabChange={setInspectorTab}
          onClose={() => setInspectorOpen(false)}
          sessionId={selectedSessionId}
          activeProfile={activeProfile}
          activeModel={activeModel}
          activeFolder={activeFolder}
          phaseText={phaseText}
          planMode={planMode}
          entries={entries}
          runState={activeRunState}
          savedContext={sessionInfo?.context}
          models={models}
          todos={sessionInfo?.todos}
          workspace={activeFolder || null}
          selectedWorktreeId={selectedWorktreeId}
          onClearWorktreeSelection={() => setSelectedWorktreeId(null)}
          readOnlyHost={readOnlyHost}
          demoMode={demoMode}
          subagents={chatSubagents}
          onInspectSubagent={(sa) => setInspectedSubagent(sa)}
          onAddDiffComment={(note) => {
            setCommentsByKey((prev) => ({
              ...prev,
              [currentDraftKey]: [
                ...(prev[currentDraftKey] ?? []),
                { ...note, id: createRequestId() },
              ],
            }));
            promptRef.current?.focus();
          }}
          onAttachFile={(filePath) => {
            updateAttachmentsForKey(currentDraftKey, (prev) =>
              prev.includes(filePath) ? prev : [...prev, filePath],
            );
            pushToast({
              tone: 'info',
              title: `Attached ${filePath}`,
            });
          }}
          onJumpToSeq={(seq) => {
            conversationRef.current
              ?.querySelector(`article[data-seq="${seq}"]`)
              ?.scrollIntoView({ behavior: 'smooth', block: 'center' });
          }}
        />

        {/* ===================================================================
         * ALL STUDIO & WORKSPACE MODALS
         * =================================================================== */}
        <ScheduleStudioModal
          open={schedulesOpen}
          onOpenChange={setSchedulesOpen}
          profiles={profiles}
          defaultProfile={defaultProfile}
          approvalCeiling={approvalCeiling}
          workspace={activeFolder || null}
          demoMode={demoMode}
          fallbackModels={models}
          onOpenSession={(sid) => void openSession(sid)}
        />

        <SettingsStudioModal
          open={settingsOpen}
          onOpenChange={setSettingsOpen}
          initialTab={settingsTab}
          defaultProfile={defaultProfile}
          editsServers={editsServers}
          onServersChanged={refreshServers}
          sessionId={selectedSessionId}
          activeProfile={activeProfile}
          activeModel={activeModel}
          profiles={profiles}
          models={models}
          modelSource={modelSource}
          sessionOverrides={sessionOverrides}
          demoMode={demoMode}
          onSwitchProfile={handleSwitchProfile}
          onSelectModel={handleSelectModel}
          onApplyOverride={handleApplyOverride}
          onResetAllOverrides={handleResetAllOverrides}
          onEscalated={async () => {
            if (selectedSessionId) {
              await openSession(selectedSessionId);
            }
          }}
        />

        <MemoryStudioModal
          open={memoriesOpen}
          onOpenChange={setMemoriesOpen}
          workspace={activeFolder || null}
          readOnlyHost={readOnlyHost}
          demoMode={demoMode}
        />

        <DoctorStudioModal
          open={doctorOpen}
          onOpenChange={setDoctorOpen}
          demoMode={demoMode}
        />

        <CommandPaletteModal
          open={paletteOpen}
          onOpenChange={setPaletteOpen}
          initialView={paletteView}
          theme={theme}
          isDesktop={desktop}
          sessions={sessions}
          remoteCommands={remoteCommands}
          onNewChat={() => void openSession(null)}
          onOpenSession={(sid) => void openSession(sid)}
          onToggleSidebar={() => setSidebarCollapsed((v) => !v)}
          onToggleInspector={() => setInspectorOpen((v) => !v)}
          onToggleTheme={toggleTheme}
          onOpenSchedules={() => setSchedulesOpen(true)}
          onOpenSettings={() => openSettings()}
          onOpenMemories={() => setMemoriesOpen(true)}
          onOpenDoctor={() => setDoctorOpen(true)}
          onRevealWorkspace={
            desktop
              ? () =>
                  desktopAction(pageReveal(null), 'Could not show the folder')
              : undefined
          }
          onRunSlashCommand={runSlashCommand}
        />

        <ManageChatModal
          state={manageDialog}
          onClose={() =>
            setManageDialog((prev) => ({
              ...prev,
              open: false,
              confirmationFiles: undefined,
            }))
          }
          onConfirm={handleConfirmManage}
        />

        <ExportTranscriptModal
          open={exportModalOpen}
          onOpenChange={setExportModalOpen}
          sessionId={selectedSessionId}
          jsonText={exportJsonText}
        />

        <FolderChooserModal
          open={folderModalOpen}
          onOpenChange={setFolderModalOpen}
          initialFolder={newFolder}
          onChooseFolder={(chosen) => {
            setNewFolder(chosen);
            promptRef.current?.focus();
          }}
        />

        <AttachFilesModal
          open={attachModalOpen}
          onOpenChange={setAttachModalOpen}
          workspace={activeFolder || null}
          attachments={attachments}
          onToggleAttachment={(filePath) =>
            updateAttachmentsForKey(currentDraftKey, (prev) =>
              prev.includes(filePath)
                ? prev.filter((p) => p !== filePath)
                : [...prev, filePath],
            )
          }
        />

        <SubagentTasksModal
          open={tasksModalOpen}
          onOpenChange={setTasksModalOpen}
          sessionId={selectedSessionId}
          onInspectSubagent={(sa) => setInspectedSubagent(sa)}
        />

        <SubagentTranscriptModal
          open={Boolean(inspectedSubagent)}
          onOpenChange={(next) => {
            if (!next) setInspectedSubagent(null);
          }}
          parentSessionId={selectedSessionId}
          subagent={
            inspectedSubagent
              ? chatSubagents.find(
                  (s) => s.session_id === inspectedSubagent.session_id,
                ) ?? inspectedSubagent
              : null
          }
        />
      </div>
    </TooltipProvider>
  );
}
