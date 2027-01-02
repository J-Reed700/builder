import {
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type MutableRefObject,
  type RefObject,
} from 'react';
import { useVirtualizer } from '@tanstack/react-virtual';
import { ArrowDown, Edit3, Sparkles } from 'lucide-react';
import {
  Badge,
  BuildogMark,
  Button,
  CopyButton,
  cn,
  formatBytes,
} from '../../components/ui';
import {
  MarkdownProse,
  UnifiedDiffView,
  describeToolCall,
  diffFromToolCall,
} from '../../lib/markdown';
import type {
  RunSnapshot,
  TimelineTurn,
  TodoItem,
  TranscriptEntry,
} from '../../lib/types';
import type { MountedMcpApp } from '../../stores/sessionStore';
import { LiveStreamingCard } from './LiveStreamingCard';

const TOOL_FAIL_RX =
  /^(DENIED:|UNCERTAIN:|NOT RUN:|Error:|Blocked|Failed|CANCELLED:|exit [1-9])/i;

function toolFailed(entry: TranscriptEntry | null | undefined): boolean {
  if (!entry) return false;
  if (entry.tool_outcome) return entry.tool_outcome !== 'ok';
  return TOOL_FAIL_RX.test((entry.message.content ?? '').trim());
}

export function isRuntimeNote(entry: TranscriptEntry): boolean {
  if (entry.message.role !== 'user') return false;
  if (typeof entry.is_from_user === 'boolean') return !entry.is_from_user;
  return /^\[(Buildog runtime|Builder runtime|Automated workflow)/.test(
    entry.message.content ?? '',
  );
}

export function isActiveUserTurn(entry: TranscriptEntry): boolean {
  return entry.active && entry.message.role === 'user' && !isRuntimeNote(entry);
}

interface TranscriptMessageCardProps {
  entry: TranscriptEntry;
  pairedResults: Array<TranscriptEntry | null>;
  isFutureTurn: boolean;
  rewindTurns: number;
  restoresFilesOnUndo: boolean;
  onEditDraft: (content: string) => void;
  onRewindHere: (turns: number) => void;
}

const TranscriptMessageCard = memo(function TranscriptMessageCard({
  entry,
  pairedResults,
  isFutureTurn,
  rewindTurns,
  restoresFilesOnUndo,
  onEditDraft,
  onRewindHere,
}: TranscriptMessageCardProps) {
  const m = entry.message;
  const note = isRuntimeNote(entry);
  const isUser = m.role === 'user' && !note;
  const isAssistant = m.role === 'assistant';
  const headerLabel =
    (isAssistant ? 'BUILDOG' : note ? 'NOTE' : m.role.toUpperCase()) +
    (entry.active ? '' : ' · REWOUND');

  return (
    <article
      data-seq={entry.seq}
      aria-disabled={!entry.active ? 'true' : undefined}
      className={cn(
        'message group transition-opacity',
        // Open-canvas editorial layout: BUILDOG replies breathe directly on the canvas;
        // User prompts sit in crisp elevated obsidian/ceramic cards.
        isUser
          ? 'ml-auto w-full max-w-2xl rounded-2xl border border-line-strong bg-raised px-4 py-3.5 shadow-studio-sm'
          : 'w-full py-1.5',
        !entry.active && 'opacity-55',
        !entry.active && isUser && 'border-dashed',
        isFutureTurn && 'tt-future opacity-30',
      )}
    >
      <div className="message-label mb-1.5 flex items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          {isAssistant && <BuildogMark className="h-4 w-4 rounded" />}
          <span className="text-[10.5px] font-semibold tracking-[0.06em] text-faint uppercase">
            {headerLabel}
          </span>
        </div>

        {(isAssistant || isUser) && m.content?.trim() && (
          <div className="flex items-center gap-1 opacity-0 transition-opacity focus-within:opacity-100 group-hover:opacity-100">
            <CopyButton
              text={m.content || ''}
              className="h-6 rounded-md border border-line bg-raised px-1.5 text-[11px]"
            />

            {isUser && entry.active && rewindTurns > 0 && (
              <>
                <button
                  type="button"
                  onClick={() => onEditDraft(m.content || '')}
                  className="inline-flex h-6 cursor-pointer items-center gap-1 rounded-md border border-line bg-raised px-1.5 text-[11px] text-muted hover:text-ink"
                >
                  <Edit3 className="h-3 w-3" />
                  Edit
                </button>
                <button
                  type="button"
                  onClick={() => onRewindHere(rewindTurns)}
                  title={
                    restoresFilesOnUndo
                      ? 'Rewind and restore files'
                      : 'Rewind turn'
                  }
                  className="inline-flex h-6 cursor-pointer items-center gap-1 rounded-md border border-line bg-raised px-1.5 text-[11px] text-muted hover:text-ink"
                >
                  Rewind here
                </button>
              </>
            )}
          </div>
        )}
      </div>

      {isAssistant ? (
        <div className="flex flex-col gap-3">
          {m.reasoning && (
            <details className="thinking border-l-2 border-line-strong bg-bg-subtle/35 py-1.5 pr-3 pl-3 text-xs text-muted">
              <summary className="cursor-pointer font-medium select-none hover:text-ink-soft">
                Thought process
              </summary>
              <pre className="m-0 mt-2 whitespace-pre-wrap font-mono text-[11.5px] leading-relaxed text-muted [overflow-wrap:anywhere]">
                {m.reasoning}
              </pre>
            </details>
          )}

          {m.content?.trim() && <MarkdownProse content={m.content} />}

          {m.tool_calls && m.tool_calls.length > 0 && (
            <div className="tool-steps flex flex-col gap-2">
              {m.tool_calls.map((call, idx) => {
                const desc = describeToolCall(call);
                const diffInfo = diffFromToolCall(desc.name, desc.args);
                const paired = pairedResults[idx];
                const resultText = paired?.message.content ?? null;
                const failed = toolFailed(paired);

                return (
                  <details
                    key={call.id ?? idx}
                    className={cn(
                      'tool-step overflow-hidden rounded-xl border bg-surface shadow-studio-sm',
                      failed ? 'result-err border-rose-line' : 'border-line',
                    )}
                  >
                    <summary className="flex cursor-pointer items-center justify-between gap-2 px-3 py-2 text-xs select-none hover:bg-hover/40">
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
                          (diffInfo.added > 0 || diffInfo.removed > 0) && (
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
                            'm-0 mt-2 max-h-72 overflow-auto font-mono text-[11px] whitespace-pre-wrap [overflow-wrap:anywhere]',
                            failed ? 'text-rose' : 'text-ink-soft',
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
      ) : note || m.role === 'tool' || m.role === 'system' ? (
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
          <pre className="m-0 mt-2 max-h-72 overflow-auto whitespace-pre-wrap font-mono text-[11.5px] text-ink-soft [overflow-wrap:anywhere]">
            {m.content || ''}
          </pre>
        </details>
      ) : (
        <div className="flex flex-col gap-2">
          {m.images && m.images.length > 0 && (
            <ul className="m-0 flex list-none flex-wrap gap-1.5 p-0">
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
});

export interface TranscriptViewportProps {
  connected: boolean;
  desktop: boolean;
  sessionId: string | null;
  hasSessionInfo: boolean;
  entries: TranscriptEntry[];
  nextBeforeSeq: number | null;
  isBusy: boolean;
  activeRunState: RunSnapshot | null;
  todoItems: TodoItem[];
  mountedMcpApps: MountedMcpApp[];
  mcpIframeHeights: Record<string, number>;
  mcpIframeMapRef: MutableRefObject<
    Map<string, { iframe: HTMLIFrameElement | null; app: MountedMcpApp }>
  >;
  conversationRef: RefObject<HTMLElement | null>;
  followEndRef: MutableRefObject<boolean>;
  keepFromEndRef: MutableRefObject<number | null>;
  isLookingAtPastTurn: boolean;
  activeTimelineTurn: TimelineTurn | null;
  restoresFilesOnUndo: boolean;
  onLoadOlder: () => void;
  onEditDraft: (content: string) => void;
  onRewindHere: (turns: number) => void;
}

export function TranscriptViewport({
  connected,
  desktop,
  sessionId,
  hasSessionInfo,
  entries,
  nextBeforeSeq,
  isBusy,
  activeRunState,
  todoItems,
  mountedMcpApps,
  mcpIframeHeights,
  mcpIframeMapRef,
  conversationRef,
  followEndRef,
  keepFromEndRef,
  isLookingAtPastTurn,
  activeTimelineTurn,
  restoresFilesOnUndo,
  onLoadOlder,
  onEditDraft,
  onRewindHere,
}: TranscriptViewportProps) {
  const conversationBodyRef = useRef<HTMLDivElement | null>(null);
  const lastScrollTopRef = useRef(0);
  const [showJumpPill, setShowJumpPill] = useState(false);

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

    const activeUserSeqs = entries.filter(isActiveUserTurn).map((e) => e.seq);
    const visibleEntries = entries.filter((e) => !pairedSeqs.has(e.seq));

    return { toolByCallKey, visibleEntries, activeUserSeqs };
  }, [entries]);

  const useVirtual = pairedTranscript.visibleEntries.length > 48;
  const virtualizer = useVirtualizer({
    count: useVirtual ? pairedTranscript.visibleEntries.length : 0,
    getScrollElement: () => conversationRef.current,
    estimateSize: () => 140,
    overscan: 8,
  });

  const scrollToEnd = useCallback(
    (force = false) => {
      const view = conversationRef.current;
      if (!view) return;
      if (!force && !followEndRef.current) return;
      view.scrollTop = view.scrollHeight;
      lastScrollTopRef.current = view.scrollTop;
      setShowJumpPill(false);
    },
    [conversationRef, followEndRef],
  );

  // Immediate stick-to-bottom yield on user wheel / touchstart
  const yieldToUserScroll = useCallback(() => {
    const view = conversationRef.current;
    if (!view) return;
    const distFromBottom = view.scrollHeight - view.clientHeight - view.scrollTop;
    if (distFromBottom > 28) {
      followEndRef.current = false;
      setShowJumpPill(true);
    }
  }, [conversationRef, followEndRef]);

  const handleScroll = () => {
    const view = conversationRef.current;
    if (!view) return;
    const left = view.scrollHeight - view.clientHeight - view.scrollTop;
    if (left <= 6) {
      followEndRef.current = true;
      setShowJumpPill(false);
    } else if (view.scrollTop < lastScrollTopRef.current) {
      followEndRef.current = false;
      setShowJumpPill(left > 60);
    } else if (left < 40) {
      followEndRef.current = true;
      setShowJumpPill(false);
    }
    lastScrollTopRef.current = view.scrollTop;
  };

  useEffect(() => {
    const view = conversationRef.current;
    const body = conversationBodyRef.current;
    if (!connected || !view || !body || typeof ResizeObserver !== 'function') {
      return;
    }
    const observer = new ResizeObserver(() => scrollToEnd(false));
    observer.observe(view);
    observer.observe(body);
    return () => observer.disconnect();
  }, [connected, conversationRef, scrollToEnd]);

  useLayoutEffect(() => {
    const view = conversationRef.current;
    if (view && keepFromEndRef.current !== null) {
      view.scrollTop = view.scrollHeight - keepFromEndRef.current;
      keepFromEndRef.current = null;
      lastScrollTopRef.current = view.scrollTop;
      return;
    }
    scrollToEnd(false);
  }, [entries, conversationRef, keepFromEndRef, scrollToEnd]);

  const renderEntry = (entry: TranscriptEntry) => {
    const m = entry.message;
    const isFutureTurn = Boolean(
      isLookingAtPastTurn &&
        activeTimelineTurn &&
        entry.seq > activeTimelineTurn.end_seq,
    );
    const userPos = pairedTranscript.activeUserSeqs.indexOf(entry.seq);
    const rewindTurns =
      userPos >= 0 ? pairedTranscript.activeUserSeqs.length - userPos : 0;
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

    return (
      <TranscriptMessageCard
        key={entry.seq}
        entry={entry}
        pairedResults={pairedResults}
        isFutureTurn={isFutureTurn}
        rewindTurns={rewindTurns}
        restoresFilesOnUndo={restoresFilesOnUndo}
        onEditDraft={onEditDraft}
        onRewindHere={onRewindHere}
      />
    );
  };

  return (
    <div className="relative flex min-h-0 flex-1 flex-col">
      <section
        ref={conversationRef}
        aria-label="Conversation messages"
        className="conversation min-h-0 flex-1 overflow-y-auto px-4 py-6 sm:px-8"
        onScroll={handleScroll}
        onWheel={yieldToUserScroll}
        onTouchStart={yieldToUserScroll}
      >
        <div
          ref={conversationBodyRef}
          className="mx-auto flex max-w-3xl flex-col gap-5"
        >
          {entries.length === 0 &&
            !isBusy &&
            (!sessionId || hasSessionInfo) && (
              <div
                id="empty"
                className="flex flex-col items-center justify-center gap-3.5 py-20 text-center"
              >
                <div className="flex h-12 w-12 items-center justify-center rounded-2xl border border-line-strong bg-raised shadow-studio-md">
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
              onClick={onLoadOlder}
            >
              Load earlier messages
            </Button>
          )}

          {/* TRANSCRIPT MESSAGES (`#messages`) */}
          {useVirtual ? (
            <div
              id="messages"
              className="relative w-full"
              style={{ height: `${virtualizer.getTotalSize()}px` }}
            >
              {virtualizer.getVirtualItems().map((vRow) => {
                const entry = pairedTranscript.visibleEntries[vRow.index];
                return (
                  <div
                    key={entry.seq}
                    data-index={vRow.index}
                    ref={virtualizer.measureElement}
                    className="absolute top-0 left-0 w-full pb-5"
                    style={{ transform: `translateY(${vRow.start}px)` }}
                  >
                    {renderEntry(entry)}
                  </div>
                );
              })}
            </div>
          ) : (
            <div id="messages" className="flex flex-col gap-5">
              {pairedTranscript.visibleEntries.map(renderEntry)}
            </div>
          )}

          {/* RUN ERROR STATUS (`#chat-error`) */}
          {activeRunState?.error && (
            <p
              id="chat-error"
              role="status"
              className="m-0 rounded-xl border border-rose-line bg-rose-soft px-3.5 py-2.5 text-xs text-rose"
            >
              {activeRunState.error}
            </p>
          )}

          {/* LIVE TODO BOARD (`#todos`) */}
          {todoItems.length > 0 &&
            (isBusy || todoItems.some((t) => t.status !== 'completed')) && (
              <section
                id="todos"
                className="rounded-xl border border-line bg-surface p-3.5 shadow-studio-sm"
              >
                <div className="mb-2 flex items-center justify-between text-xs font-semibold text-muted">
                  <span>TODO</span>
                  <span id="todo-progress" className="font-mono tabular-nums">
                    {todoItems.filter((t) => t.status === 'completed').length}{' '}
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
                        t.status === 'completed' && 'text-faint line-through',
                      )}
                    >
                      {t.content}
                    </li>
                  ))}
                </ol>
              </section>
            )}

          {/* ISOLATED 120FPS LIVE STREAMING CARD (`#live`) */}
          <LiveStreamingCard
            sessionId={sessionId}
            fallbackPreview={activeRunState?.preview}
            fallbackThinking={activeRunState?.thinking}
            fallbackTokPerSec={activeRunState?.usage?.tok_per_sec}
          />

          {/* SANDBOXED MCP APP WIDGETS (`#mcp-apps-panel`) */}
          {mountedMcpApps.length > 0 && (
            <section
              id="mcp-apps-panel"
              aria-label="MCP App widgets"
              className="flex flex-col gap-3"
            >
              {mountedMcpApps.map((appItem) => {
                const mapKey = `${appItem.desc.server}:${appItem.desc.uri}`;
                const dynamicHeight = mcpIframeHeights[mapKey] ?? 200;
                return (
                  <div
                    key={mapKey}
                    className="overflow-hidden rounded-xl border border-line bg-surface shadow-studio-sm"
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
                      style={{ height: `${Math.max(120, Math.min(640, dynamicHeight))}px` }}
                      className="w-full border-0 bg-code-bg transition-[height] duration-150"
                    />
                  </div>
                );
              })}
            </section>
          )}
        </div>
      </section>

      {/* Floating "↓ Jump to latest" pill when user scrolled up during streaming */}
      {showJumpPill && (
        <div className="pointer-events-none absolute right-0 bottom-3 left-0 z-20 flex justify-center">
          <button
            type="button"
            onClick={() => {
              followEndRef.current = true;
              scrollToEnd(true);
            }}
            className="pointer-events-auto inline-flex cursor-pointer items-center gap-1.5 rounded-full border border-line-strong bg-raised/95 px-3 py-1 text-xs font-medium text-ink shadow-studio-md backdrop-blur-md transition-transform hover:scale-105"
          >
            {isBusy && (
              <span className="h-1.5 w-1.5 rounded-full bg-cyan animate-pulse" />
            )}
            <ArrowDown className="h-3 w-3 text-accent" />
            <span>{isBusy ? 'Streaming · Jump to latest' : 'Jump to latest'}</span>
          </button>
        </div>
      )}
    </div>
  );
}
