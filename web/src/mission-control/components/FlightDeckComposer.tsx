import {
  useEffect,
  useRef,
  useState,
  type ClipboardEvent,
  type DragEvent,
  type KeyboardEvent as ReactKeyboardEvent,
  type RefObject,
} from 'react';
import {
  Clock,
  Cpu,
  Folder,
  GitBranch,
  ImagePlus,
  Layers,
  Paperclip,
  RotateCcw,
  Send,
  Square,
  X,
} from 'lucide-react';
import {
  Badge,
  Button,
  Kbd,
  SearchableCombobox,
  SegmentedControl,
  cn,
  formatBytes,
  type ComboboxOption,
} from '../../components/ui';
import { playStudioSound } from '../../engine/soundscape';
import { formatTokens, type PreFlightEstimate } from '../../lib/context';
import { pageHaptic } from '../../lib/desktop';
import {
  formatDiffCommentLine,
  formatPickedElementChipLabel,
  formatPickedElementLine,
  isElementAttachment,
  type ComposerCommentItem,
} from '../../lib/recovery';
import type {
  ApprovalMode,
  InlineImageDraft,
  ModelSource,
  RunSnapshot,
} from '../../lib/types';
import {
  useComposerStore,
  type InlineSuggestionItem,
} from '../../stores/composerStore';

export interface FlightDeckComposerProps {
  promptRef: RefObject<HTMLTextAreaElement | null>;
  currentDraftKey: string;
  selectedSessionId: string | null;
  archived: boolean;
  phaseText: string;
  activeRunState: RunSnapshot | null;
  isBusy: boolean;
  isCompacting: boolean;
  canStopRun: boolean;
  isPostingCurrent: boolean;
  showPauseButton: boolean;
  showRetryAndCancel: boolean;
  planMode: boolean;
  activeProfile: string;
  activeModel: string;
  newFolder: string;
  modelSource: ModelSource;
  modelCount: number;
  profileOptions: ComboboxOption[];
  modelOptions: ComboboxOption[];
  effectiveApprovalMode: ApprovalMode;
  readOnlyHost: boolean;
  chatLockedReadOnly: boolean;
  maxApprovalRank: number;
  shortcutV: string;
  preFlight: PreFlightEstimate;
  promptValue: string;
  queuedPrompt?: string;
  currentComments: ComposerCommentItem[];
  inlineImages: InlineImageDraft[];
  attachments: string[];
  inlineSuggestions: InlineSuggestionItem[];
  suggestionIndex: number;
  onUpdateDraft: (val: string) => void;
  onClearQueued: () => void;
  onSubmitComposer: () => void;
  onStopRun: () => void;
  onCancelSavedTurn: () => void;
  onRetrySavedTurn: () => void;
  onChoosePlanMode: (on: boolean) => void;
  onAutoExecutePlan: () => void;
  onSwitchProfile: (profile: string) => void;
  onSelectModel: (model: string) => void;
  onSyncModels: () => void;
  onChooseApprovalMode: (mode: ApprovalMode) => void;
  onOpenFolderModal: () => void;
  onOpenAttachModal: () => void;
  onRemoveComment: (id: string) => void;
  onRemoveImage: (id: string) => void;
  onRemoveAttachment: (path: string) => void;
  onIngestImageFiles: (files: File[]) => void;
  onSuggestionIndexChange: (updater: (prev: number) => number) => void;
  onClearSuggestions: () => void;
}

export function FlightDeckComposer({
  promptRef,
  selectedSessionId,
  archived,
  phaseText,
  activeRunState,
  isBusy,
  isCompacting,
  canStopRun,
  isPostingCurrent,
  showPauseButton,
  showRetryAndCancel,
  planMode,
  activeProfile,
  activeModel,
  newFolder,
  modelSource,
  modelCount,
  profileOptions,
  modelOptions,
  effectiveApprovalMode,
  readOnlyHost,
  chatLockedReadOnly,
  maxApprovalRank,
  shortcutV,
  preFlight,
  promptValue,
  queuedPrompt,
  currentComments,
  inlineImages,
  attachments,
  inlineSuggestions,
  suggestionIndex,
  onUpdateDraft,
  onClearQueued,
  onSubmitComposer,
  onStopRun,
  onCancelSavedTurn,
  onRetrySavedTurn,
  onChoosePlanMode,
  onAutoExecutePlan,
  onSwitchProfile,
  onSelectModel,
  onSyncModels,
  onChooseApprovalMode,
  onOpenFolderModal,
  onOpenAttachModal,
  onRemoveComment,
  onRemoveImage,
  onRemoveAttachment,
  onIngestImageFiles,
  onSuggestionIndexChange,
  onClearSuggestions,
}: FlightDeckComposerProps) {
  const [composerDragOver, setComposerDragOver] = useState(false);
  const promptHistory = useComposerStore((s) => s.promptHistory);
  const historyIdxRef = useRef(-1);

  // Auto-grow textarea cleanly up to 210px
  useEffect(() => {
    const el = promptRef.current;
    if (!el) return;
    el.style.height = 'auto';
    el.style.height = `${Math.min(210, Math.max(44, el.scrollHeight))}px`;
  }, [promptValue, promptRef]);

  // Agent-state Ambient Composer Aura (strictly idle = 0% GPU!)
  const auraState: 'idle' | 'thinking' | 'running' | 'approval' =
    activeRunState?.phase === 'awaiting_approval'
      ? 'approval'
      : isBusy
        ? activeRunState?.thinking && !activeRunState?.preview
          ? 'thinking'
          : 'running'
        : 'idle';

  const handlePaste = (event: ClipboardEvent<HTMLTextAreaElement>) => {
    const items = Array.from(event.clipboardData?.items ?? []);
    const imageFiles = items
      .filter((item) => item.type.startsWith('image/'))
      .map((item) => item.getAsFile())
      .filter((f): f is File => f !== null);
    if (imageFiles.length > 0) {
      event.preventDefault();
      onIngestImageFiles(imageFiles);
    }
  };

  const handleDrop = (event: DragEvent<HTMLDivElement>) => {
    event.preventDefault();
    setComposerDragOver(false);
    onIngestImageFiles(Array.from(event.dataTransfer?.files ?? []));
  };

  const cycleModeRing = () => {
    if (readOnlyHost || chatLockedReadOnly) {
      onChoosePlanMode(!planMode);
      return;
    }
    const ring: Array<{ mode: ApprovalMode; plan: boolean }> = [
      { mode: 'read-only', plan: false },
      ...(maxApprovalRank >= 1 ? [{ mode: 'ask' as ApprovalMode, plan: false }] : []),
      ...(maxApprovalRank >= 2 ? [{ mode: 'trust' as ApprovalMode, plan: false }] : []),
      { mode: effectiveApprovalMode, plan: true },
    ];
    const currentIdx = planMode
      ? ring.length - 1
      : ring.findIndex((r) => !r.plan && r.mode === effectiveApprovalMode);
    const next = ring[(currentIdx + 1) % ring.length];
    onChoosePlanMode(next.plan);
    if (!next.plan) onChooseApprovalMode(next.mode);
    void pageHaptic('selection');
    playStudioSound('tick');
  };

  const handleKeyDown = (event: ReactKeyboardEvent<HTMLTextAreaElement>) => {
    if (inlineSuggestions.length > 0) {
      if (event.key === 'ArrowDown') {
        event.preventDefault();
        onSuggestionIndexChange((i) => (i + 1) % inlineSuggestions.length);
        return;
      }
      if (event.key === 'ArrowUp') {
        event.preventDefault();
        onSuggestionIndexChange(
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
        onClearSuggestions();
        return;
      }
    }

    // Shift+Tab cycles Flight Deck permission/plan mode ring
    if (event.key === 'Tab' && event.shiftKey) {
      event.preventDefault();
      cycleModeRing();
      return;
    }

    // ArrowUp history recall when at position 0 of empty/single-line composer
    if (
      event.key === 'ArrowUp' &&
      !event.shiftKey &&
      promptHistory.length > 0 &&
      event.currentTarget.selectionStart === 0 &&
      event.currentTarget.selectionEnd === 0 &&
      !promptValue.includes('\n')
    ) {
      const nextIdx =
        historyIdxRef.current < 0
          ? promptHistory.length - 1
          : Math.max(0, historyIdxRef.current - 1);
      historyIdxRef.current = nextIdx;
      onUpdateDraft(promptHistory[nextIdx]);
      event.preventDefault();
      return;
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
      historyIdxRef.current = -1;
      onSubmitComposer();
    }
  };

  return (
    <div className="mx-auto flex w-full max-w-3xl flex-col gap-2">
      {/* Status Line (`#phase`, Pause, Cancel, Retry) */}
      <div className="flex flex-wrap items-center justify-between gap-2 px-1 text-xs">
        <div className="flex min-w-0 items-center gap-2">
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
              onClick={onStopRun}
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
                onClick={onCancelSavedTurn}
              >
                Cancel saved turn
              </Button>
              <Button
                id="retry"
                variant="secondary"
                size="xs"
                disabled={isPostingCurrent}
                onClick={onRetrySavedTurn}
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
          <span className="font-medium text-cyan">Plan mode — read-only.</span>
          <div className="flex items-center gap-1.5">
            <Button
              id="auto-execute-plan"
              variant="secondary"
              size="xs"
              disabled={isBusy || isPostingCurrent}
              onClick={onAutoExecutePlan}
            >
              Auto-execute plan
            </Button>
            <Button
              id="execute-plan"
              variant="ghost"
              size="xs"
              onClick={() => onChoosePlanMode(false)}
            >
              Leave plan mode
            </Button>
          </div>
        </div>
      )}

      {/* Editable Prompt Queue Tray when queued behind compaction */}
      {queuedPrompt && (
        <div
          id="prompt-queue-tray"
          className="flex items-center justify-between gap-2 rounded-xl border border-accent-ring bg-accent-soft/60 px-3 py-1.5 text-xs text-ink"
        >
          <div className="flex min-w-0 items-center gap-2">
            <Clock className="h-3.5 w-3.5 shrink-0 text-accent" />
            <span className="truncate">
              <strong className="font-semibold">Queued next:</strong>{' '}
              {queuedPrompt}
            </span>
          </div>
          <button
            type="button"
            onClick={onClearQueued}
            aria-label="Remove queued prompt"
            className="inline-flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded-md text-muted hover:bg-hover hover:text-ink"
          >
            <X className="h-3 w-3" />
          </button>
        </div>
      )}

      {/* FLIGHT-DECK COMPOSER SHELL WITH ZERO-IDLE-GPU AGENT-STATE AURA */}
      <div
        data-aura={auraState}
        className="composer-aura-shell flight-deck-container rounded-2xl"
      >
        <div aria-hidden="true" className="composer-aura-ring" />

        <div
          onDragOver={(e) => {
            e.preventDefault();
            setComposerDragOver(true);
          }}
          onDragLeave={() => setComposerDragOver(false)}
          onDrop={handleDrop}
          className={cn(
            'composer-wrap relative flex flex-col rounded-2xl border bg-surface p-3 shadow-studio-md transition-[border-color,box-shadow]',
            composerDragOver
              ? 'border-accent ring-2 ring-accent-ring'
              : 'border-line-strong focus-within:border-accent/70 focus-within:ring-2 focus-within:ring-accent-ring',
          )}
        >
          {composerDragOver && (
            <div className="pointer-events-none absolute inset-1 z-10 flex items-center justify-center gap-2 rounded-xl bg-surface/92 text-xs font-semibold text-accent backdrop-blur-sm">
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
                  <span className="font-mono font-medium">{item.label}</span>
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
              historyIdxRef.current = -1;
              onSubmitComposer();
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
              disabled={archived}
              value={promptValue}
              onPaste={handlePaste}
              onChange={(e) => onUpdateDraft(e.target.value)}
              onKeyDown={handleKeyDown}
              placeholder="What would you like to build or change? Type / for commands or @ for files"
              className="w-full resize-none bg-transparent text-[13.5px] leading-relaxed text-ink placeholder:text-faint focus:outline-none disabled:opacity-50"
            />

            {/* Attached Diff Comments & Picked Elements (`#attached-comments`) */}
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
                        onClick={() => onRemoveComment(item.id)}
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
                    className="flex items-center gap-2 rounded-xl border border-line-strong bg-raised p-1.5 pr-2 text-xs shadow-studio-sm"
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
                      onClick={() => onRemoveImage(img.id)}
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
                    className="chip inline-flex items-center gap-1.5 rounded-lg border border-line-strong bg-raised px-2 py-1 font-mono text-xs text-ink shadow-studio-sm"
                  >
                    <Paperclip className="h-3 w-3 text-accent" />
                    <span>{filePath}</span>
                    <button
                      type="button"
                      onClick={() => onRemoveAttachment(filePath)}
                      aria-label={`Remove ${filePath}`}
                      className="cursor-pointer text-muted hover:text-rose"
                    >
                      <X className="h-3 w-3" />
                    </button>
                  </span>
                ))}
              </div>
            )}

            {/* SINGLE-ROW @CONTAINER FLIGHT-DECK TOOLBAR (Zero awkward Attach wrap!) */}
            <div className="mt-2.5 flex items-center justify-between gap-2 border-t border-line pt-2.5">
              <div className="flex min-w-0 flex-1 items-center gap-1.5 overflow-x-auto py-0.5">
                {!selectedSessionId && (
                  <span id="composer-profile-wrap" className="shrink-0">
                    <SearchableCombobox
                      size="xs"
                      value={activeProfile}
                      onValueChange={onSwitchProfile}
                      options={profileOptions}
                      searchPlaceholder="Switch profile…"
                      triggerIcon={<Layers className="h-3 w-3" />}
                      disabled={isPostingCurrent}
                      ariaLabel="Profile"
                    />
                  </span>
                )}

                {!selectedSessionId && (
                  <span id="composer-folder-wrap" className="shrink-0">
                    <Button
                      id="folder"
                      variant="secondary"
                      size="xs"
                      disabled={isPostingCurrent}
                      leftIcon={<Folder className="h-3 w-3 text-accent" />}
                      onClick={onOpenFolderModal}
                    >
                      {newFolder || 'workspace root'}
                    </Button>
                  </span>
                )}

                <div className="min-w-0 max-w-[14rem] shrink">
                  <SearchableCombobox
                    size="xs"
                    value={activeModel}
                    onValueChange={onSelectModel}
                    options={modelOptions}
                    provenance={{ source: modelSource, count: modelCount }}
                    allowCustomValue
                    placeholder="Select model…"
                    searchPlaceholder="Search live server models…"
                    triggerIcon={<Cpu className="h-3 w-3" />}
                    popoverWidthClass="w-[22rem]"
                    disabled={isPostingCurrent || isBusy || archived}
                    ariaLabel="Select model"
                    headerExtra={
                      <button
                        type="button"
                        onClick={onSyncModels}
                        className="inline-flex cursor-pointer items-center gap-1 text-[10.5px] text-muted hover:text-ink"
                      >
                        <RotateCcw className="h-2.5 w-2.5" />
                        Refresh
                      </button>
                    }
                  />
                </div>

                {/* Accessible select + visual Radix SegmentedControl */}
                <label htmlFor="approval-mode" className="sr-only">
                  Permissions
                </label>
                <select
                  id="approval-mode"
                  aria-label="Permissions"
                  disabled={readOnlyHost || chatLockedReadOnly}
                  value={effectiveApprovalMode}
                  onChange={(e) =>
                    onChooseApprovalMode(e.target.value as ApprovalMode)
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

                <div className="shrink-0">
                  <SegmentedControl<ApprovalMode>
                    value={effectiveApprovalMode}
                    onValueChange={onChooseApprovalMode}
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
                </div>

                <Button
                  id="plan-toggle"
                  variant={planMode ? 'primary' : 'secondary'}
                  size="xs"
                  aria-pressed={planMode}
                  className="shrink-0"
                  onClick={() => onChoosePlanMode(!planMode)}
                >
                  Plan
                </Button>

                <Button
                  id="attach-open"
                  variant="secondary"
                  size="xs"
                  disabled={isPostingCurrent || archived}
                  className="shrink-0"
                  leftIcon={<Paperclip className="h-3 w-3" />}
                  onClick={onOpenAttachModal}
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
                  className="shrink-0"
                  leftIcon={<Square className="h-3.5 w-3.5" />}
                  onClick={onStopRun}
                >
                  <span id="send-label">Stop</span>
                </Button>
              ) : (
                <Button
                  id="send"
                  type="submit"
                  variant="primary"
                  size="sm"
                  shockwave
                  data-mode="send"
                  className="shrink-0"
                  disabled={
                    isPostingCurrent || archived || (isBusy && !isCompacting)
                  }
                  leftIcon={<Send className="h-3.5 w-3.5" />}
                >
                  <span id="send-label">Send</span>
                </Button>
              )}
            </div>
          </form>
        </div>
      </div>

      {/* Calm Pre-Flight & Keyboard Hint Strip */}
      <div className="flex flex-wrap items-center justify-between gap-2 px-1 text-[11px] text-faint">
        <span>
          <Kbd>↵</Kbd> Send · <Kbd>⇧Tab</Kbd> Mode · <Kbd>{shortcutV}</Kbd>{' '}
          Image · <Kbd>Esc</Kbd> Pause
        </span>
        <div className="flex items-center gap-2">
          <Badge
            variant={
              preFlight.tier === 'local'
                ? 'live'
                : preFlight.tier === 'hybrid'
                  ? 'violet'
                  : 'neutral'
            }
            size="xs"
            dot={preFlight.tier === 'local'}
          >
            {preFlight.label} · {preFlight.costLabel}
            {preFlight.headroomTokens !== null
              ? ` · ${formatTokens(preFlight.headroomTokens)} free`
              : ''}
          </Badge>
        </div>
      </div>
    </div>
  );
}
