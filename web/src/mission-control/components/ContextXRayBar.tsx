import { Brain, Layers } from 'lucide-react';
import { Badge, NumberTicker, cn } from '../../components/ui';
import {
  formatTokens,
  type ContextBreakdownSegment,
  type ContextLevel,
  type ContextXRayView,
} from '../../lib/context';

const CONTEXT_BAR: Record<ContextLevel, string> = {
  ok: 'fill-accent',
  warn: 'fill-amber',
  crit: 'fill-rose',
};

const SEGMENT_COLORS: Record<ContextBreakdownSegment['id'], string> = {
  overhead: 'bg-violet/80',
  conversation: 'bg-accent',
  images: 'bg-cyan',
  reserved_output: 'bg-amber/75',
};

export interface ContextXRayBarProps {
  xray: ContextXRayView;
  onOpenMemories?: () => void;
}

/**
 * Phase 5: Interactive Token-Budget / Compaction X-Ray Bar.
 * Shows stacked `ContextAccounting` composition segments, compaction threshold
 * marker, prompt-cache hit readout, and a direct Pinned Invariants link.
 */
export function ContextXRayBar({ xray, onOpenMemories }: ContextXRayBarProps) {
  return (
    <div
      id="context-meter"
      className="mt-3 rounded-xl border border-line bg-bg-subtle/60 p-3"
    >
      <div className="mb-1.5 flex items-center justify-between gap-2 text-[11px]">
        <div className="flex items-center gap-1.5">
          <Layers className="h-3 w-3 text-accent" />
          <span className="font-semibold tracking-wider text-faint uppercase">
            Context X-Ray
          </span>
          {xray.calibrated && (
            <Badge variant="live" size="xs">
              Calibrated
            </Badge>
          )}
        </div>
        <span
          id="context-label"
          className="font-mono text-ink-soft tabular-nums"
        >
          {formatTokens(xray.used)} / {formatTokens(xray.window)} (
          <NumberTicker value={xray.percent} suffix="%" />)
        </span>
      </div>

      {/* Stacked Segment Bar + Compaction Threshold Marker */}
      <div className="relative h-2 w-full overflow-hidden rounded-full bg-surface">
        <div className="flex h-full w-full">
          {xray.segments
            .filter((s) => s.tokens > 0)
            .map((seg) => (
              <div
                key={seg.id}
                title={`${seg.label}: ${formatTokens(seg.tokens)} tokens (${seg.percent.toFixed(1)}%)`}
                className={cn(
                  'h-full transition-[width] duration-200',
                  SEGMENT_COLORS[seg.id],
                )}
                style={{ width: `${Math.min(100, seg.percent)}%` }}
              />
            ))}
        </div>
        {xray.compactAtPercent > 0 && xray.compactAtPercent < 100 && (
          <div
            title={`Auto-compact threshold (${xray.compactAtPercent}%)`}
            aria-hidden="true"
            className="pointer-events-none absolute top-0 bottom-0 w-[1.5px] bg-amber"
            style={{ left: `${xray.compactAtPercent}%` }}
          />
        )}
      </div>

      {/* Accessible SVG contract preserved (`#context-fill`, `data-level`) */}
      <svg
        role="img"
        aria-label={`Context ${xray.percent}% full`}
        viewBox="0 0 100 4"
        preserveAspectRatio="none"
        className="sr-only"
      >
        <rect width="100" height="4" className="fill-line" />
        <rect
          id="context-fill"
          data-level={xray.level}
          width={Math.min(100, xray.percent)}
          height="4"
          className={CONTEXT_BAR[xray.level]}
        />
      </svg>

      {/* Breakdown Legend */}
      <div className="mt-2 flex flex-wrap items-center gap-x-3 gap-y-1 text-[10.5px] text-muted">
        {xray.segments
          .filter((s) => s.tokens > 0)
          .map((seg) => (
            <span
              key={seg.id}
              className="inline-flex items-center gap-1 font-mono tabular-nums"
            >
              <span
                className={cn(
                  'h-1.5 w-1.5 rounded-full',
                  SEGMENT_COLORS[seg.id],
                )}
              />
              <span>{seg.label}</span>
              <span className="text-ink-soft">{formatTokens(seg.tokens)}</span>
            </span>
          ))}
        {xray.cachedTokens > 0 && (
          <span className="inline-flex items-center gap-1 font-mono text-green tabular-nums">
            <span className="h-1.5 w-1.5 rounded-full bg-green" />
            Cached {formatTokens(xray.cachedTokens)}
          </span>
        )}
      </div>

      <div className="mt-2 flex items-center justify-between border-t border-line/70 pt-1.5 text-[10.5px] text-faint">
        <span className="font-mono tabular-nums">
          {formatTokens(xray.freeTokens)} headroom · compacts at{' '}
          {xray.compactAtPercent}%
        </span>
        {onOpenMemories && (
          <button
            type="button"
            onClick={onOpenMemories}
            className="inline-flex cursor-pointer items-center gap-1 font-medium text-accent hover:underline"
          >
            <Brain className="h-3 w-3" />
            Pinned Invariants
          </button>
        )}
      </div>
    </div>
  );
}
