import { Bot, Clock, Cpu, GitBranch, Layers, Square } from 'lucide-react';
import {
  Badge,
  Button,
  NumberTicker,
  cn,
  formatElapsedMs,
} from '../../components/ui';
import { formatTokens } from '../../lib/context';
import type { SubagentSlotSummary, SubagentSnapshot } from '../../lib/types';
import { isSubagentLive } from '../WorkspaceDialogs';

export interface SubagentDagHudProps {
  subagents: SubagentSnapshot[];
  slots?: SubagentSlotSummary[];
  sessionId: string | null;
  demoMode?: boolean;
  onInspect: (item: SubagentSnapshot) => void;
  onStop?: (item: SubagentSnapshot) => void;
  compact?: boolean;
}

/**
 * Phase 5: Live Multi-Agent Execution DAG & Slot Telemetry HUD.
 * Uses GPU-composited `scaleX()` bars over all SubagentSnapshot fields:
 * `role`, `isolation`, `elapsed_ms`, `wait_elapsed_ms`, `queue_position`,
 * `slot_in_use`/`slot_limit`, `context_used`, `context_window`, `total_tokens`.
 */
export function SubagentDagHud({
  subagents,
  slots,
  sessionId,
  demoMode = false,
  onInspect,
  onStop,
  compact = false,
}: SubagentDagHudProps) {
  const maxElapsed = Math.max(
    1000,
    ...subagents.map((s) => (s.elapsed_ms ?? 0) + (s.wait_elapsed_ms ?? 0)),
  );

  const slotSummary = slots?.[0] ?? (() => {
    const first = subagents.find(
      (s) => typeof s.slot_limit === 'number' && s.slot_limit > 0,
    );
    if (!first) return null;
    return {
      in_use: first.slot_in_use ?? subagents.filter((s) => isSubagentLive(s.status)).length,
      limit: first.slot_limit ?? 1,
      queued: subagents.filter((s) => (s.queue_position ?? 0) > 0).length,
    };
  })();

  if (subagents.length === 0) {
    return (
      <div className="rounded-xl border border-dashed border-line py-10 text-center text-xs text-muted">
        No subagents running for this chat.
      </div>
    );
  }

  return (
    <div className="flex flex-col gap-2.5">
      {/* Slot Utilization Telemetry Strip */}
      {slotSummary && (
        <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-line bg-bg-subtle/70 px-3 py-2 text-[11px]">
          <div className="flex items-center gap-2 font-medium text-ink-soft">
            <Layers className="h-3.5 w-3.5 text-accent" />
            <span>Execution Slots</span>
            <span className="font-mono text-ink tabular-nums">
              <NumberTicker value={slotSummary.in_use} /> / {slotSummary.limit}
            </span>
          </div>
          <div className="flex items-center gap-2">
            <div className="flex items-center gap-0.5">
              {Array.from({ length: Math.min(8, Math.max(1, slotSummary.limit)) }).map(
                (_, i) => (
                  <span
                    key={i}
                    className={cn(
                      'h-2 w-3 rounded-[2px] transition-colors',
                      i < slotSummary.in_use ? 'bg-cyan' : 'bg-line-strong',
                    )}
                  />
                ),
              )}
            </div>
            {slotSummary.queued > 0 && (
              <Badge variant="warning" size="xs">
                {slotSummary.queued} queued
              </Badge>
            )}
          </div>
        </div>
      )}

      {/* Horizontal 60fps scaleX() Swimlane Gantt */}
      <div id="subagents-list" className="flex flex-col gap-2">
        {subagents.map((sa) => {
          const live = isSubagentLive(sa.status);
          const waiting = sa.status === 'waiting_for_slot';
          const failed = sa.status === 'failed' || sa.status === 'error';
          const waitMs = sa.wait_elapsed_ms ?? 0;
          const runMs = sa.elapsed_ms ?? 0;
          const waitFrac = Math.min(1, waitMs / maxElapsed);
          const runFrac = Math.min(1 - waitFrac, Math.max(0.06, runMs / maxElapsed));
          const ctxPct =
            sa.context_used && sa.context_window && sa.context_window > 0
              ? Math.min(100, Math.round((sa.context_used / sa.context_window) * 100))
              : null;

          return (
            <div
              key={sa.session_id}
              className="rounded-xl border border-line bg-bg-subtle/55 p-3 transition-colors hover:border-line-strong"
            >
              <div className="flex items-start justify-between gap-2">
                <div className="min-w-0 flex-1">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <Bot className="h-3.5 w-3.5 shrink-0 text-accent" />
                    <span className="truncate text-xs font-semibold text-ink">
                      {sa.description}
                    </span>
                    {sa.role && (
                      <Badge variant="mono" size="xs">
                        {sa.role}
                      </Badge>
                    )}
                    {sa.isolation === 'worktree' && (
                      <Badge
                        variant="violet"
                        size="xs"
                        icon={<GitBranch className="h-2.5 w-2.5" />}
                      >
                        worktree
                      </Badge>
                    )}
                    {live ? (
                      <Badge
                        variant={waiting ? 'warning' : 'live'}
                        size="xs"
                        dot
                        pulse
                      >
                        {waiting && sa.queue_position
                          ? `Queued #${sa.queue_position}`
                          : sa.status.replace(/_/g, ' ')}
                      </Badge>
                    ) : (
                      <Badge variant={failed ? 'danger' : 'neutral'} size="xs">
                        {sa.status.replace(/_/g, ' ')}
                      </Badge>
                    )}
                  </div>

                  {/* GPU-Composited Swimlane Bar (scaleX transform) */}
                  <div className="mt-2 h-1.5 w-full overflow-hidden rounded-full bg-surface">
                    <div className="relative h-full w-full">
                      {waitMs > 0 && (
                        <div
                          className="absolute inset-y-0 left-0 origin-left bg-amber/70"
                          style={{
                            width: '100%',
                            transform: `scaleX(${waitFrac.toFixed(4)})`,
                          }}
                        />
                      )}
                      <div
                        className={cn(
                          'absolute inset-y-0 left-0 origin-left rounded-full transition-transform duration-200',
                          failed
                            ? 'bg-rose'
                            : live
                              ? 'bg-cyan'
                              : 'bg-green/80',
                        )}
                        style={{
                          width: '100%',
                          transform: `translateX(${(waitFrac * 100).toFixed(2)}%) scaleX(${runFrac.toFixed(4)})`,
                        }}
                      />
                    </div>
                  </div>

                  {/* Telemetry Meta Row */}
                  <div className="mt-1.5 flex flex-wrap items-center gap-x-2.5 gap-y-1 font-mono text-[10.5px] text-muted tabular-nums">
                    {sa.model && !compact && (
                      <span className="inline-flex items-center gap-1">
                        <Cpu className="h-3 w-3 text-faint" />
                        {sa.model}
                      </span>
                    )}
                    {typeof sa.elapsed_ms === 'number' && (
                      <span className="inline-flex items-center gap-1">
                        <Clock className="h-3 w-3 text-faint" />
                        {formatElapsedMs(sa.elapsed_ms)}
                      </span>
                    )}
                    {typeof sa.actions === 'number' && (
                      <span>{sa.actions} actions</span>
                    )}
                    {typeof sa.total_tokens === 'number' && sa.total_tokens > 0 && (
                      <span>{formatTokens(sa.total_tokens)} tok</span>
                    )}
                    {ctxPct !== null && <span>{ctxPct}% ctx</span>}
                  </div>

                  {sa.activity && live && (
                    <div className="mt-1 truncate text-[11px] text-faint">
                      {sa.activity}
                    </div>
                  )}
                </div>

                <div className="flex shrink-0 items-center gap-1">
                  <Button
                    variant="secondary"
                    size="xs"
                    onClick={() => onInspect(sa)}
                  >
                    Inspect
                  </Button>
                  {live && sessionId && !demoMode && onStop && (
                    <Button
                      variant="danger"
                      size="xs"
                      leftIcon={<Square className="h-3 w-3" />}
                      onClick={() => onStop(sa)}
                    >
                      Stop
                    </Button>
                  )}
                </div>
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
}
