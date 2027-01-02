import { useMemo } from 'react';
import {
  Activity,
  ChevronDown,
  Command as CommandIcon,
  Download,
  Folder,
  FolderOpen,
  FolderPlus,
  Globe,
  Moon,
  PanelLeft,
  Sun,
  X,
} from 'lucide-react';
import {
  Badge,
  Button,
  Popover,
  PopoverContent,
  PopoverTrigger,
  SearchableCombobox,
  Tooltip,
  cn,
  shortenHomePath,
  type ComboboxOption,
} from '../../components/ui';
import {
  pageOpenProject,
  pageProjects,
  pageReveal,
  updateInstall,
  updateSkip,
} from '../../lib/desktop';
import type { StudioTheme } from '../../lib/theme';
import type { ApprovalMode, SubagentSnapshot } from '../../lib/types';
import { useHostStatusStore } from '../../stores/hostStatusStore';
import { useSessionStore } from '../../stores/sessionStore';
import { useUiStore } from '../../stores/uiStore';
import type { ManageDialogKind } from '../WorkspaceDialogs';

export interface StudioTopbarProps {
  desktop: boolean;
  isMacDesktop: boolean;
  theme: StudioTheme;
  onToggleTheme: (origin?: { x: number; y: number }) => void;
  shortcutB: string;
  shortcutK: string;
  revealLabel: string;
  effectiveApprovalMode: ApprovalMode;
  chatSubagents: SubagentSnapshot[];
  isBusy: boolean;
  isPostingCurrent: boolean;
  hasActiveUserTurns: boolean;
  restoresFilesOnUndo: boolean;
  onTogglePreview: () => void;
  onDesktopAction: (action: Promise<unknown>, fallback: string) => void;
  onOpenManageModal: (
    kind: ManageDialogKind,
    title: string,
    description: string,
    confirmLabel: string,
  ) => void;
  onExportTranscript: () => void;
  onToggleArchiveChat: () => void;
}

export function StudioTopbar({
  desktop,
  isMacDesktop,
  theme,
  onToggleTheme,
  shortcutB,
  shortcutK,
  revealLabel,
  effectiveApprovalMode,
  chatSubagents,
  isBusy,
  isPostingCurrent,
  hasActiveUserTurns,
  restoresFilesOnUndo,
  onTogglePreview,
  onDesktopAction,
  onOpenManageModal,
  onExportTranscript,
  onToggleArchiveChat,
}: StudioTopbarProps) {
  const workspacePath = useHostStatusStore((s) => s.workspacePath);

  const selectedSessionId = useSessionStore((s) => s.selectedSessionId);
  const sessionInfo = useSessionStore((s) => s.sessionInfo);
  const includeArchivedMessages = useSessionStore(
    (s) => s.includeArchivedMessages,
  );
  const setIncludeArchivedMessages = useSessionStore(
    (s) => s.setIncludeArchivedMessages,
  );

  const sidebarCollapsed = useUiStore((s) => s.sidebarCollapsed);
  const setSidebarCollapsed = useUiStore((s) => s.setSidebarCollapsed);
  const chatOptionsOpen = useUiStore((s) => s.chatOptionsOpen);
  const setChatOptionsOpen = useUiStore((s) => s.setChatOptionsOpen);
  const inspectorOpen = useUiStore((s) => s.inspectorOpen);
  const setInspectorOpen = useUiStore((s) => s.setInspectorOpen);
  const agentsCcOpen = useUiStore((s) => s.agentsCcOpen);
  const setAgentsCcOpen = useUiStore((s) => s.setAgentsCcOpen);
  const setPaletteOpen = useUiStore((s) => s.setPaletteOpen);
  const setPaletteView = useUiStore((s) => s.setPaletteView);
  const previewBarOpen = useUiStore((s) => s.previewBarOpen);
  const desktopProjects = useUiStore((s) => s.desktopProjects);
  const setDesktopProjects = useUiStore((s) => s.setDesktopProjects);
  const availableUpdate = useUiStore((s) => s.availableUpdate);
  const updateBody = useUiStore((s) => s.updateBody);
  const updateProgress = useUiStore((s) => s.updateProgress);
  const setAvailableUpdate = useUiStore((s) => s.setAvailableUpdate);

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

  const downloadPct =
    updateProgress &&
    updateProgress.total &&
    updateProgress.total > 0
      ? Math.min(
          100,
          Math.round((updateProgress.downloaded / updateProgress.total) * 100),
        )
      : null;

  return (
    <>
      <header
        data-tauri-drag-region={isMacDesktop ? 'deep' : undefined}
        className={cn(
          'topbar flex min-h-12 shrink-0 flex-wrap items-center justify-between gap-2 border-b border-line bg-surface/92 px-3 py-1.5 backdrop-blur-sm md:h-12 md:flex-nowrap md:py-0',
          isMacDesktop && sidebarCollapsed && 'mac-titlebar-inset',
        )}
      >
        {/* Group 1: Navigation & Conversation Identity */}
        <div className="flex min-w-0 flex-1 items-center gap-2">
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

          <div className="min-w-0 flex-1">
            <div className="flex min-w-0 items-center gap-2">
              <h1
                id="title"
                className="m-0 truncate text-[13.5px] font-semibold tracking-[-0.015em] text-ink"
              >
                {selectedSessionId
                  ? sessionInfo?.title || 'Conversation'
                  : 'New conversation'}
              </h1>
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
                className="hidden xl:inline-flex"
              >
                {
                  {
                    ask: 'Ask',
                    'read-only': 'Read only',
                    trust: 'Auto',
                  }[effectiveApprovalMode]
                }
              </Badge>
            </div>
            <div className="flex items-center gap-1.5 text-[11px] text-muted">
              {desktop && projectSwitcherOptions.length > 0 ? (
                <SearchableCombobox
                  size="xs"
                  value={workspacePath}
                  onOpenChange={(nextOpen) => {
                    if (nextOpen && desktop) {
                      void pageProjects()
                        .then((res) => setDesktopProjects(res.projects ?? []))
                        .catch(() => {});
                    }
                  }}
                  onValueChange={(path) =>
                    onDesktopAction(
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
                          onDesktopAction(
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
                          onDesktopAction(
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

        {/* Group 2: Session Actions & Telemetry Pills */}
        <div className="flex shrink-0 items-center gap-1.5">
          {chatSubagents.length > 0 && (
            <Button
              id="mc-worktrees-badge"
              variant={agentsCcOpen ? 'primary' : 'secondary'}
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

          {selectedSessionId && (
            <Popover open={chatOptionsOpen} onOpenChange={setChatOptionsOpen}>
              <PopoverTrigger asChild>
                <Button
                  variant="ghost"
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
                    onOpenManageModal(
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
                    onExportTranscript();
                  }}
                  className="flex w-full cursor-pointer items-center rounded-lg px-2.5 py-1.5 text-left text-xs text-ink hover:bg-hover"
                >
                  Export transcript
                </button>

                <button
                  id="archive-chat"
                  type="button"
                  disabled={isPostingCurrent || isBusy || !sessionInfo}
                  onClick={() => {
                    setChatOptionsOpen(false);
                    onToggleArchiveChat();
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
                    onOpenManageModal(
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
                    onOpenManageModal(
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
                    onOpenManageModal(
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
                    onOpenManageModal(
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
        </div>

        {/* Group 3: Workbench Controls */}
        <div className="flex shrink-0 items-center gap-1 border-l border-line pl-1.5">
          {desktop && (
            <Button
              id="app-preview-toggle"
              variant={previewBarOpen ? 'secondary' : 'ghost'}
              size="xs"
              aria-pressed={previewBarOpen}
              leftIcon={<Globe className="h-3.5 w-3.5" />}
              onClick={onTogglePreview}
            >
              {!inspectorOpen && (
                <span className="hidden sm:inline">Preview</span>
              )}
            </Button>
          )}

          <Button
            id="palette-open"
            variant="ghost"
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
            onClick={(e) => onToggleTheme({ x: e.clientX, y: e.clientY })}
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

      {/* Sleek Auto-Update / Download Progress & Changelog Banner */}
      {(availableUpdate || updateProgress) && (
        <div
          id="app-update-banner"
          className="flex flex-wrap items-center justify-between gap-2 border-b border-accent-ring bg-accent-soft/75 px-4 py-1.5 text-xs text-ink"
        >
          <div className="flex min-w-0 items-center gap-2">
            <Download className="h-3.5 w-3.5 shrink-0 text-accent" />
            <span className="font-medium">
              {updateProgress?.phase === 'downloading'
                ? `Downloading Buildog ${updateProgress.version}${downloadPct !== null ? ` (${downloadPct}%)` : '…'}`
                : updateProgress?.phase === 'error'
                  ? `Update failed: ${updateProgress.error || 'retry later'}`
                  : `Buildog ${availableUpdate || updateProgress?.version} is ready`}
            </span>
            {(updateBody || updateProgress?.body) && (
              <span className="hidden truncate text-muted md:inline">
                · {updateBody || updateProgress?.body}
              </span>
            )}
          </div>

          <div className="flex shrink-0 items-center gap-1.5">
            {downloadPct !== null && updateProgress?.phase === 'downloading' && (
              <div className="h-1.5 w-24 overflow-hidden rounded-full bg-surface">
                <div
                  className="h-full bg-accent transition-[width] duration-200"
                  style={{ width: `${downloadPct}%` }}
                />
              </div>
            )}
            {availableUpdate && (
              <>
                <Button
                  id="app-update"
                  variant="primary"
                  size="xs"
                  onClick={() =>
                    onDesktopAction(
                      updateInstall(),
                      'Could not install the update',
                    )
                  }
                >
                  Restart to update
                </Button>
                <button
                  type="button"
                  aria-label="Skip this update"
                  title="Skip version"
                  onClick={() => {
                    const ver = availableUpdate;
                    setAvailableUpdate(null);
                    if (ver) void updateSkip(ver);
                  }}
                  className="inline-flex h-6 w-6 cursor-pointer items-center justify-center rounded-md text-muted hover:bg-hover hover:text-ink"
                >
                  <X className="h-3.5 w-3.5" />
                </button>
              </>
            )}
          </div>
        </div>
      )}
    </>
  );
}
