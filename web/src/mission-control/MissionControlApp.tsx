import { useEffect, useMemo } from 'react';
import { AlertCircle, X } from 'lucide-react';
import {
  Badge,
  Button,
  TooltipProvider,
  cn,
  useToast,
  type ComboboxOption,
} from '../components/ui';
import { createRequestId, stopSubagent } from '../lib/api';
import { contextXRay, estimatePreFlight } from '../lib/context';
import {
  detectClientPlatform,
  formatShortcut,
  revealInFileManagerLabel,
} from '../lib/platform';
import { computeEffectivePhaseText } from '../lib/recovery';
import { useStudioTheme } from '../lib/theme';
import type { ApprovalMode, TodoItem, TodoPayload } from '../lib/types';
import { useComposerStore } from '../stores/composerStore';
import { useConnectionStore } from '../stores/connectionStore';
import { useHostStatusStore } from '../stores/hostStatusStore';
import { useSessionStore } from '../stores/sessionStore';
import { useUiStore } from '../stores/uiStore';
import { CommandPaletteModal } from './CommandPaletteModal';
import { DoctorStudioModal } from './DoctorStudioModal';
import { InspectorDrawer } from './InspectorDrawer';
import { MemoryStudioModal } from './MemoryStudioModal';
import { ScheduleStudioModal } from './ScheduleStudioModal';
import { SettingsStudioModal } from './SettingsStudioModal';
import {
  AttachFilesModal,
  ExportTranscriptModal,
  FolderChooserModal,
  ManageChatModal,
  SubagentTasksModal,
  SubagentTranscriptModal,
  isSubagentLive,
} from './WorkspaceDialogs';
import { ApprovalDock } from './components/ApprovalDock';
import { AuthScreen } from './components/AuthScreen';
import { FlightDeckComposer } from './components/FlightDeckComposer';
import { LivePreviewToolbar } from './components/LivePreviewToolbar';
import { PreviewSplitDivider } from './components/PreviewSplitDivider';
import { StudioSidebar } from './components/StudioSidebar';
import { StudioTopbar } from './components/StudioTopbar';
import { SubagentDagHud } from './components/SubagentDagHud';
import { TimelineBar } from './components/TimelineBar';
import {
  TranscriptViewport,
  isActiveUserTurn,
} from './components/TranscriptViewport';
import { useStudioController } from './hooks/useStudioController';

function extractTodos(raw?: TodoPayload | null): TodoItem[] {
  if (!raw) return [];
  if (Array.isArray(raw)) return raw;
  return raw.items ?? raw.todos ?? [];
}

const NO_IMAGES: never[] = [];
const NO_ATTACHMENTS: string[] = [];
const NO_COMMENTS: never[] = [];

export function MissionControlApp() {
  const {
    theme,
    preference: themePreference,
    accent,
    setThemePreference,
    toggleTheme,
    setAccent,
  } = useStudioTheme();
  const { pushToast } = useToast();

  const platform = useMemo(() => detectClientPlatform(), []);
  const revealLabel = useMemo(() => revealInFileManagerLabel(platform), [platform]);
  const shortcutB = useMemo(() => formatShortcut('B', platform), [platform]);
  const shortcutK = useMemo(() => formatShortcut('K', platform), [platform]);
  const shortcutV = useMemo(() => formatShortcut('V', platform), [platform]);

  const ctrl = useStudioController(theme);
  const isMacDesktop = ctrl.desktop && platform === 'mac';

  // Atomic Zustand subscriptions
  const connected = useConnectionStore((s) => s.connected);
  const connecting = useConnectionStore((s) => s.connecting);
  const demoMode = useConnectionStore((s) => s.demoMode);
  const gatewayMode = useConnectionStore((s) => s.gatewayMode);
  const gatewayStateText = useConnectionStore((s) => s.gatewayStateText);
  const gatewayPaused = useConnectionStore((s) => s.gatewayPaused);
  const pairingCommand = useConnectionStore((s) => s.pairingCommand);
  const bannerError = useConnectionStore((s) => s.bannerError);
  const setBannerError = useConnectionStore((s) => s.setBannerError);
  const setPairingCommand = useConnectionStore((s) => s.setPairingCommand);
  const setGatewayPaused = useConnectionStore((s) => s.setGatewayPaused);
  const setGatewayStateText = useConnectionStore((s) => s.setGatewayStateText);

  const hostStatus = useHostStatusStore((s) => s.hostStatus);
  const approvalCeiling = useHostStatusStore((s) => s.approvalCeiling);
  const profiles = useHostStatusStore((s) => s.profiles);
  const defaultProfile = useHostStatusStore((s) => s.defaultProfile);
  const newFolder = useHostStatusStore((s) => s.newFolder);
  const setNewFolder = useHostStatusStore((s) => s.setNewFolder);
  const models = useHostStatusStore((s) => s.models);
  const modelSource = useHostStatusStore((s) => s.modelSource);
  const remoteCommands = useHostStatusStore((s) => s.remoteCommands);

  const sessions = useSessionStore((s) => s.sessions);
  const selectedSessionId = useSessionStore((s) => s.selectedSessionId);
  const sessionInfo = useSessionStore((s) => s.sessionInfo);
  const entries = useSessionStore((s) => s.entries);
  const nextBeforeSeq = useSessionStore((s) => s.nextBeforeSeq);
  const planMode = useSessionStore((s) => s.planMode);
  const timelineTurns = useSessionStore((s) => s.timelineTurns);
  const selectedTurnIndex = useSessionStore((s) => s.selectedTurnIndex);
  const setSelectedTurnIndex = useSessionStore((s) => s.setSelectedTurnIndex);
  const mountedMcpApps = useSessionStore((s) => s.mountedMcpApps);
  const selectedWorktreeId = useSessionStore((s) => s.selectedWorktreeId);
  const setSelectedWorktreeId = useSessionStore((s) => s.setSelectedWorktreeId);
  const worktreeCounts = useSessionStore((s) => s.worktreeCounts);

  const currentDraftKey = selectedSessionId || 'new';
  const promptValue = useComposerStore((s) => s.draftsByKey[currentDraftKey] ?? '');
  const queuedPrompt = useComposerStore((s) => s.queuedByKey[currentDraftKey]);
  const isPostingCurrent = useComposerStore((s) =>
    Boolean(s.postingKeys[currentDraftKey]),
  );
  const currentComments = useComposerStore(
    (s) => s.commentsByKey[currentDraftKey] ?? NO_COMMENTS,
  );
  const inlineImages = useComposerStore(
    (s) => s.imagesByKey[currentDraftKey] ?? NO_IMAGES,
  );
  const attachments = useComposerStore(
    (s) => s.attachmentsByKey[currentDraftKey] ?? NO_ATTACHMENTS,
  );
  const inlineSuggestions = useComposerStore((s) => s.inlineSuggestions);
  const suggestionIndex = useComposerStore((s) => s.suggestionIndex);
  const updateDraft = useComposerStore((s) => s.updateDraft);
  const setQueuedByKey = useComposerStore((s) => s.setQueuedByKey);
  const setCommentsByKey = useComposerStore((s) => s.setCommentsByKey);
  const setImagesByKey = useComposerStore((s) => s.setImagesByKey);
  const updateAttachments = useComposerStore((s) => s.updateAttachments);
  const setSuggestionIndex = useComposerStore((s) => s.setSuggestionIndex);
  const setInlineSuggestions = useComposerStore((s) => s.setInlineSuggestions);

  const sidebarCollapsed = useUiStore((s) => s.sidebarCollapsed);
  const setSidebarCollapsed = useUiStore((s) => s.setSidebarCollapsed);
  const inspectorOpen = useUiStore((s) => s.inspectorOpen);
  const setInspectorOpen = useUiStore((s) => s.setInspectorOpen);
  const inspectorTab = useUiStore((s) => s.inspectorTab);
  const setInspectorTab = useUiStore((s) => s.setInspectorTab);
  const agentsCcOpen = useUiStore((s) => s.agentsCcOpen);
  const setAgentsCcOpen = useUiStore((s) => s.setAgentsCcOpen);
  const previewBarOpen = useUiStore((s) => s.previewBarOpen);
  const previewUrl = useUiStore((s) => s.previewUrl);

  const schedulesOpen = useUiStore((s) => s.schedulesOpen);
  const setSchedulesOpen = useUiStore((s) => s.setSchedulesOpen);
  const settingsOpen = useUiStore((s) => s.settingsOpen);
  const setSettingsOpen = useUiStore((s) => s.setSettingsOpen);
  const memoriesOpen = useUiStore((s) => s.memoriesOpen);
  const setMemoriesOpen = useUiStore((s) => s.setMemoriesOpen);
  const doctorOpen = useUiStore((s) => s.doctorOpen);
  const setDoctorOpen = useUiStore((s) => s.setDoctorOpen);
  const paletteOpen = useUiStore((s) => s.paletteOpen);
  const setPaletteOpen = useUiStore((s) => s.setPaletteOpen);
  const paletteView = useUiStore((s) => s.paletteView);
  const folderModalOpen = useUiStore((s) => s.folderModalOpen);
  const setFolderModalOpen = useUiStore((s) => s.setFolderModalOpen);
  const attachModalOpen = useUiStore((s) => s.attachModalOpen);
  const setAttachModalOpen = useUiStore((s) => s.setAttachModalOpen);
  const exportModalOpen = useUiStore((s) => s.exportModalOpen);
  const setExportModalOpen = useUiStore((s) => s.setExportModalOpen);
  const exportJsonText = useUiStore((s) => s.exportJsonText);
  const tasksModalOpen = useUiStore((s) => s.tasksModalOpen);
  const setTasksModalOpen = useUiStore((s) => s.setTasksModalOpen);
  const inspectedSubagent = useUiStore((s) => s.inspectedSubagent);
  const setInspectedSubagent = useUiStore((s) => s.setInspectedSubagent);
  const manageDialog = useUiStore((s) => s.manageDialog);
  const setManageDialog = useUiStore((s) => s.setManageDialog);

  // Sync macOS transparent titlebar attributes for safe traffic-light clearance
  useEffect(() => {
    if (isMacDesktop) {
      document.documentElement.dataset.desktopMac = 'true';
      document.documentElement.dataset.sidebarOpen = String(!sidebarCollapsed);
    }
  }, [isMacDesktop, sidebarCollapsed]);

  const phaseText = computeEffectivePhaseText({
    archived: sessionInfo?.archived,
    queuedPrompt,
    posting: isPostingCurrent,
    phase: ctrl.activeRunState?.phase,
    pending: sessionInfo?.pending,
    desktop: ctrl.desktop,
  });

  const canStopRun = !ctrl.isCompacting && ctrl.isBusy;
  const showRetryAndCancel = Boolean(
    selectedSessionId &&
      !ctrl.isBusy &&
      sessionInfo?.pending &&
      !sessionInfo?.archived,
  );
  const showPauseButton = Boolean(
    ctrl.isBusy || ctrl.activeRunState?.phase === 'maintaining',
  );
  const hasActiveUserTurns =
    !sessionInfo?.archived && entries.some(isActiveUserTurn);
  const restoresFilesOnUndo = !ctrl.readOnlyHost && !ctrl.chatLockedReadOnly;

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
    () => extractTodos(ctrl.activeRunState?.todos ?? sessionInfo?.todos),
    [ctrl.activeRunState?.todos, sessionInfo?.todos],
  );

  const ceilingRank: Record<ApprovalMode, number> = {
    'read-only': 0,
    ask: 1,
    trust: 2,
  };
  const maxApprovalRank = ceilingRank[approvalCeiling] ?? 1;

  const activeTimelineTurn = timelineTurns[selectedTurnIndex] ?? null;
  const isLookingAtPastTurn =
    timelineTurns.length > 0 && selectedTurnIndex < timelineTurns.length - 1;

  const xray = useMemo(
    () =>
      contextXRay({
        saved: sessionInfo?.context,
        run: ctrl.activeRunState,
        model: ctrl.activeModel,
        models,
      }),
    [sessionInfo?.context, ctrl.activeRunState, ctrl.activeModel, models],
  );

  const preFlight = useMemo(
    () =>
      estimatePreFlight({
        profile: profiles.find((p) => p.name === ctrl.activeProfile),
        model: ctrl.activeModel,
        hasRoutedRoles: Object.keys(ctrl.sessionOverrides).some((k) =>
          k.startsWith('routing.'),
        ),
        xray,
      }),
    [profiles, ctrl.activeProfile, ctrl.activeModel, ctrl.sessionOverrides, xray],
  );

  if (!connected) {
    return (
      <AuthScreen
        theme={theme}
        onToggleTheme={toggleTheme}
        gatewayMode={gatewayMode}
        gatewayStateText={gatewayStateText}
        gatewayPaused={gatewayPaused}
        pairingCommand={pairingCommand}
        connecting={connecting}
        bannerError={bannerError}
        onSetBannerError={setBannerError}
        onSetPairingCommand={setPairingCommand}
        onResumeGateway={() => {
          setGatewayPaused(false);
          setGatewayStateText('Connecting…');
        }}
        onConnectWithToken={ctrl.connectWithToken}
      />
    );
  }

  return (
    <TooltipProvider>
      <div
        id="app"
        data-inspector={String(inspectorOpen)}
        data-sidebar-collapsed={String(sidebarCollapsed)}
        className="shell flex h-screen w-screen max-w-full flex-col overflow-hidden bg-bg text-ink md:flex-row"
      >
        {/* LEFT SIDEBAR & RESPONSIVE MOBILE DRAWER */}
        <StudioSidebar
          desktop={ctrl.desktop}
          isMacDesktop={isMacDesktop}
          menuButtonRef={ctrl.menuButtonRef}
          drawerRef={ctrl.drawerRef}
          searchChatsRef={ctrl.searchChatsRef}
          onOpenSession={(sid) => void ctrl.openSession(sid)}
          onLoadMoreSessions={() => void ctrl.refreshSessionsList(true)}
          onDisconnect={ctrl.handleDisconnect}
        />

        {/* MAIN WORKSPACE COLUMN */}
        <main
          id="workspace-main"
          className="flex min-w-0 flex-1 flex-col overflow-hidden"
        >
          <StudioTopbar
            desktop={ctrl.desktop}
            isMacDesktop={isMacDesktop}
            theme={theme}
            onToggleTheme={toggleTheme}
            shortcutB={shortcutB}
            shortcutK={shortcutK}
            revealLabel={revealLabel}
            effectiveApprovalMode={ctrl.effectiveApprovalMode}
            chatSubagents={chatSubagents}
            isBusy={ctrl.isBusy}
            isPostingCurrent={isPostingCurrent}
            hasActiveUserTurns={hasActiveUserTurns}
            restoresFilesOnUndo={restoresFilesOnUndo}
            onTogglePreview={() => void ctrl.togglePreview()}
            onDesktopAction={ctrl.desktopAction}
            onOpenManageModal={ctrl.openManageModal}
            onExportTranscript={() => void ctrl.handleExportTranscript()}
            onToggleArchiveChat={() => void ctrl.handleToggleArchiveChat()}
          />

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

          {/* WORKTREE SWIMLANES */}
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

          {/* MULTI-AGENT EXECUTION DAG & SLOT HUD DRAWER */}
          {agentsCcOpen && (
            <section
              id="agents-control-center"
              aria-label="Subagents of this chat"
              className="border-b border-line bg-surface px-4 py-3"
            >
              <div className="mb-2 flex items-center justify-between">
                <strong className="text-xs font-semibold text-ink">
                  Active Agents Execution DAG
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
              <SubagentDagHud
                subagents={chatSubagents}
                slots={hostStatus?.subagent_slots}
                sessionId={selectedSessionId}
                demoMode={demoMode}
                onInspect={(sa) => setInspectedSubagent(sa)}
                onStop={(sa) => {
                  if (!selectedSessionId) return;
                  ctrl.desktopAction(
                    stopSubagent(
                      selectedSessionId,
                      sa.call_id ?? sa.id ?? sa.session_id,
                    ),
                    'Could not stop the subagent',
                  );
                }}
              />
            </section>
          )}

          {/* OPEN-CANVAS VIRTUALIZED TRANSCRIPT VIEWPORT */}
          <TranscriptViewport
            connected={connected}
            desktop={ctrl.desktop}
            sessionId={selectedSessionId}
            hasSessionInfo={Boolean(sessionInfo)}
            entries={entries}
            nextBeforeSeq={nextBeforeSeq}
            isBusy={ctrl.isBusy}
            activeRunState={ctrl.activeRunState}
            todoItems={todoItems}
            mountedMcpApps={mountedMcpApps}
            mcpIframeHeights={ctrl.mcpIframeHeights}
            mcpIframeMapRef={ctrl.mcpIframeMapRef}
            conversationRef={ctrl.conversationRef}
            followEndRef={ctrl.followEndRef}
            keepFromEndRef={ctrl.keepFromEndRef}
            isLookingAtPastTurn={isLookingAtPastTurn}
            activeTimelineTurn={activeTimelineTurn}
            restoresFilesOnUndo={restoresFilesOnUndo}
            onLoadOlder={() => void ctrl.loadOlderMessages()}
            onEditDraft={(content) => {
              updateDraft(currentDraftKey, content);
              ctrl.promptRef.current?.focus();
            }}
            onRewindHere={(turns) => {
              const label =
                turns === 1 ? 'the last turn' : `the last ${turns} turns`;
              ctrl.openManageModal(
                'undo',
                `Rewind ${label}?`,
                restoresFilesOnUndo
                  ? `Archive ${label} and restore the files changed?`
                  : `Archive ${label}? Read-only: files will not be restored.`,
                'Rewind',
                { turns },
              );
            }}
          />

          {/* TIMELINE SCRUBBER WITH REWIND PREVIEW */}
          <TimelineBar
            turns={timelineTurns}
            selectedTurnIndex={selectedTurnIndex}
            onSelectTurn={setSelectedTurnIndex}
            onFork={() => void ctrl.handleForkTurn()}
          />

          {/* TACTILE APPROVAL DOCK */}
          {ctrl.activeApproval && (
            <ApprovalDock
              approval={ctrl.activeApproval}
              desktop={ctrl.desktop}
              answering={ctrl.answeringId === ctrl.activeApproval.id}
              onDecide={(allow, scope) => void ctrl.handleDecision(allow, scope)}
            />
          )}

          {/* FOOTER: LIVE PREVIEW 2.0 TOOLBAR + FLIGHT-DECK COMPOSER */}
          <footer className="shrink-0 px-4 pt-1 pb-3.5 sm:px-7">
            <div className="mx-auto flex max-w-3xl flex-col gap-2">
              {ctrl.desktop && previewBarOpen && (
                <LivePreviewToolbar
                  previewAddressRef={ctrl.previewAddressRef}
                  onTogglePreview={() => void ctrl.togglePreview()}
                  onDesktopAction={ctrl.desktopAction}
                  onSetBannerError={setBannerError}
                  onAttachSnapshotDataUrl={ctrl.attachSnapshotDataUrl}
                  onSendErrorsToAgent={(prompt) => {
                    updateDraft(currentDraftKey, prompt);
                    ctrl.promptRef.current?.focus();
                  }}
                />
              )}

              <FlightDeckComposer
                promptRef={ctrl.promptRef}
                currentDraftKey={currentDraftKey}
                selectedSessionId={selectedSessionId}
                archived={Boolean(sessionInfo?.archived)}
                phaseText={phaseText}
                activeRunState={ctrl.activeRunState}
                isBusy={ctrl.isBusy}
                isCompacting={ctrl.isCompacting}
                canStopRun={canStopRun}
                isPostingCurrent={isPostingCurrent}
                showPauseButton={showPauseButton}
                showRetryAndCancel={showRetryAndCancel}
                planMode={planMode}
                activeProfile={ctrl.activeProfile}
                activeModel={ctrl.activeModel}
                newFolder={newFolder}
                modelSource={modelSource}
                modelCount={models.length}
                profileOptions={profileOptions}
                modelOptions={modelOptions}
                effectiveApprovalMode={ctrl.effectiveApprovalMode}
                readOnlyHost={ctrl.readOnlyHost}
                chatLockedReadOnly={ctrl.chatLockedReadOnly}
                maxApprovalRank={maxApprovalRank}
                shortcutV={shortcutV}
                preFlight={preFlight}
                promptValue={promptValue}
                queuedPrompt={queuedPrompt}
                currentComments={currentComments}
                inlineImages={inlineImages}
                attachments={attachments}
                inlineSuggestions={inlineSuggestions}
                suggestionIndex={suggestionIndex}
                onUpdateDraft={(val) => updateDraft(currentDraftKey, val)}
                onClearQueued={() =>
                  setQueuedByKey((prev) => {
                    const copy = { ...prev };
                    delete copy[currentDraftKey];
                    return copy;
                  })
                }
                onSubmitComposer={ctrl.submitComposer}
                onStopRun={() => void ctrl.stopRun()}
                onCancelSavedTurn={() =>
                  ctrl.openManageModal(
                    'cancel',
                    'Cancel the saved turn?',
                    'Stop this unfinished turn without replaying tools? Completed changes stay.',
                    'Cancel turn',
                  )
                }
                onRetrySavedTurn={() => void ctrl.executeRun({ action: 'retry' })}
                onChoosePlanMode={ctrl.choosePlanMode}
                onAutoExecutePlan={() =>
                  ctrl.executePlan(true, promptValue, promptValue)
                }
                onSwitchProfile={(p) => void ctrl.handleSwitchProfile(p)}
                onSelectModel={(m) => void ctrl.handleSelectModel(m)}
                onSyncModels={() => void ctrl.syncModels()}
                onChooseApprovalMode={ctrl.chooseApprovalMode}
                onOpenFolderModal={() => setFolderModalOpen(true)}
                onOpenAttachModal={() => setAttachModalOpen(true)}
                onRemoveComment={(id) =>
                  setCommentsByKey((prev) => ({
                    ...prev,
                    [currentDraftKey]: (prev[currentDraftKey] ?? []).filter(
                      (c) => c.id !== id,
                    ),
                  }))
                }
                onRemoveImage={(id) =>
                  setImagesByKey((prev) => ({
                    ...prev,
                    [currentDraftKey]: (prev[currentDraftKey] ?? []).filter(
                      (i) => i.id !== id,
                    ),
                  }))
                }
                onRemoveAttachment={(path) =>
                  updateAttachments(currentDraftKey, (prev) =>
                    prev.filter((p) => p !== path),
                  )
                }
                onIngestImageFiles={ctrl.ingestImageFiles}
                onSuggestionIndexChange={setSuggestionIndex}
                onClearSuggestions={() => setInlineSuggestions([])}
              />
            </div>
          </footer>
        </main>

        {/* ZERO-STORM rAF + DETENT PREVIEW SPLIT DIVIDER */}
        {ctrl.desktop && previewUrl && <PreviewSplitDivider />}

        {/* RESIZABLE 4-TAB DEVELOPER INSPECTOR DRAWER */}
        <InspectorDrawer
          open={inspectorOpen}
          activeTab={inspectorTab}
          onTabChange={setInspectorTab}
          onClose={() => setInspectorOpen(false)}
          sessionId={selectedSessionId}
          activeProfile={ctrl.activeProfile}
          activeModel={ctrl.activeModel}
          activeFolder={ctrl.activeFolder}
          phaseText={phaseText}
          planMode={planMode}
          entries={entries}
          runState={ctrl.activeRunState}
          savedContext={sessionInfo?.context}
          models={models}
          todos={sessionInfo?.todos}
          workspace={ctrl.activeFolder || null}
          selectedWorktreeId={selectedWorktreeId}
          onClearWorktreeSelection={() => setSelectedWorktreeId(null)}
          readOnlyHost={ctrl.readOnlyHost}
          demoMode={demoMode}
          subagents={chatSubagents}
          subagentSlots={hostStatus?.subagent_slots}
          onInspectSubagent={(sa) => setInspectedSubagent(sa)}
          onOpenMemories={() => setMemoriesOpen(true)}
          onAddDiffComment={(note) => {
            setCommentsByKey((prev) => ({
              ...prev,
              [currentDraftKey]: [
                ...(prev[currentDraftKey] ?? []),
                { ...note, id: createRequestId() },
              ],
            }));
            ctrl.promptRef.current?.focus();
          }}
          onAttachFile={(filePath) => {
            updateAttachments(currentDraftKey, (prev) =>
              prev.includes(filePath) ? prev : [...prev, filePath],
            );
            pushToast({ tone: 'info', title: `Attached ${filePath}` });
          }}
          onJumpToSeq={(seq) => {
            ctrl.conversationRef.current
              ?.querySelector(`article[data-seq="${seq}"]`)
              ?.scrollIntoView({ behavior: 'smooth', block: 'center' });
          }}
        />

        {/* STUDIO & WORKSPACE MODALS */}
        <ScheduleStudioModal
          open={schedulesOpen}
          onOpenChange={setSchedulesOpen}
          profiles={profiles}
          defaultProfile={defaultProfile}
          approvalCeiling={approvalCeiling}
          workspace={ctrl.activeFolder || null}
          demoMode={demoMode}
          fallbackModels={models}
          onOpenSession={(sid) => void ctrl.openSession(sid)}
        />

        <SettingsStudioModal
          open={settingsOpen}
          onOpenChange={setSettingsOpen}
          sessionId={selectedSessionId}
          activeProfile={ctrl.activeProfile}
          activeModel={ctrl.activeModel}
          profiles={profiles}
          models={models}
          modelSource={modelSource}
          sessionOverrides={ctrl.sessionOverrides}
          demoMode={demoMode}
          themePreference={themePreference}
          accent={accent}
          onChangeThemePreference={setThemePreference}
          onChangeAccent={setAccent}
          onSwitchProfile={ctrl.handleSwitchProfile}
          onSelectModel={ctrl.handleSelectModel}
          onApplyOverride={ctrl.handleApplyOverride}
          onResetAllOverrides={ctrl.handleResetAllOverrides}
          onEscalated={async () => {
            if (selectedSessionId) await ctrl.openSession(selectedSessionId);
          }}
        />

        <MemoryStudioModal
          open={memoriesOpen}
          onOpenChange={setMemoriesOpen}
          workspace={ctrl.activeFolder || null}
          readOnlyHost={ctrl.readOnlyHost}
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
          isDesktop={ctrl.desktop}
          sessions={sessions}
          remoteCommands={remoteCommands}
          onNewChat={() => void ctrl.openSession(null)}
          onOpenSession={(sid) => void ctrl.openSession(sid)}
          onToggleSidebar={() => setSidebarCollapsed((v) => !v)}
          onToggleInspector={() => setInspectorOpen((v) => !v)}
          onToggleTheme={() => toggleTheme()}
          onOpenSchedules={() => setSchedulesOpen(true)}
          onOpenSettings={() => setSettingsOpen(true)}
          onOpenMemories={() => setMemoriesOpen(true)}
          onOpenDoctor={() => setDoctorOpen(true)}
          onRevealWorkspace={ctrl.desktop ? ctrl.revealWorkspace : undefined}
          onRunSlashCommand={ctrl.runSlashCommand}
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
          onConfirm={ctrl.handleConfirmManage}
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
            ctrl.promptRef.current?.focus();
          }}
        />

        <AttachFilesModal
          open={attachModalOpen}
          onOpenChange={setAttachModalOpen}
          workspace={ctrl.activeFolder || null}
          attachments={attachments}
          onToggleAttachment={(filePath) =>
            updateAttachments(currentDraftKey, (prev) =>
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
              ? (chatSubagents.find(
                  (s) => s.session_id === inspectedSubagent.session_id,
                ) ?? inspectedSubagent)
              : null
          }
        />
      </div>
    </TooltipProvider>
  );
}
