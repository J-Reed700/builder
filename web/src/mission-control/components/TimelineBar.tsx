import * as SliderPrimitive from '@radix-ui/react-slider';
import {
  ChevronDown,
  ChevronLeft,
  ChevronRight,
  ChevronUp,
  GitFork,
  History,
} from 'lucide-react';
import { Badge, Button, cn } from '../../components/ui';
import { formatTokens } from '../../lib/context';
import type { TimelineTurn } from '../../lib/types';
import { useUiStore } from '../../stores/uiStore';

export interface TimelineBarProps {
  turns: TimelineTurn[];
  selectedTurnIndex: number;
  onSelectTurn: (idx: number) => void;
  onFork: () => void;
}

/**
 * Hairline collapsible Radix Slider timeline scrubber with Time-Travel Rewind
 * Diff Preview (delta tokens & turns from Turn N -> HEAD) and synchronized
 * accessible `#tt-slider` range input.
 */
export function TimelineBar({
  turns,
  selectedTurnIndex,
  onSelectTurn,
  onFork,
}: TimelineBarProps) {
  const expanded = useUiStore((s) => s.timelineExpanded);
  const setExpanded = useUiStore((s) => s.setTimelineExpanded);

  if (turns.length === 0) return null;

  const activeTurn = turns[selectedTurnIndex] ?? null;
  const isPast = selectedTurnIndex < turns.length - 1;
  const droppedTurns = turns.length - 1 - selectedTurnIndex;
  const droppedTokens = turns
    .slice(selectedTurnIndex + 1)
    .reduce((sum, t) => sum + (t.tokens?.total ?? 0), 0);

  return (
    <section
      id="timeline-panel"
      aria-label="Turns of this chat"
      className="mx-auto w-full max-w-3xl px-4 pb-1.5 sm:px-7"
    >
      <div className="flex flex-col gap-1.5 rounded-xl border border-line bg-surface/92 px-3 py-1.5 text-xs shadow-studio-sm">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-1.5">
            <button
              type="button"
              onClick={() => setExpanded((v) => !v)}
              aria-expanded={expanded}
              aria-label="Toggle timeline details"
              className="inline-flex cursor-pointer items-center gap-1.5 rounded-md px-1 py-0.5 text-[11.5px] font-medium text-muted hover:bg-hover hover:text-ink"
            >
              <History className="h-3 w-3 text-accent" />
              <span>Timeline</span>
              {expanded ? (
                <ChevronDown className="h-3 w-3" />
              ) : (
                <ChevronUp className="h-3 w-3" />
              )}
            </button>

            <div className="flex items-center gap-0.5">
              <button
                id="tt-prev"
                type="button"
                disabled={selectedTurnIndex <= 0}
                onClick={() => onSelectTurn(Math.max(0, selectedTurnIndex - 1))}
                aria-label="Previous turn"
                className="inline-flex h-5.5 w-5.5 cursor-pointer items-center justify-center rounded-md border border-line bg-raised text-muted hover:text-ink disabled:opacity-40"
              >
                <ChevronLeft className="h-3 w-3" />
              </button>
              <button
                id="tt-next"
                type="button"
                disabled={selectedTurnIndex >= turns.length - 1}
                onClick={() =>
                  onSelectTurn(Math.min(turns.length - 1, selectedTurnIndex + 1))
                }
                aria-label="Next turn"
                className="inline-flex h-5.5 w-5.5 cursor-pointer items-center justify-center rounded-md border border-line bg-raised text-muted hover:text-ink disabled:opacity-40"
              >
                <ChevronRight className="h-3 w-3" />
              </button>
            </div>
          </div>

          {/* Synchronized accessible range input (`#tt-slider`) + Radix visual track */}
          <div className="relative flex min-w-[7rem] flex-1 items-center">
            <input
              id="tt-slider"
              type="range"
              min={1}
              max={Math.max(1, turns.length)}
              value={selectedTurnIndex + 1}
              aria-label="Turn"
              onChange={(e) =>
                onSelectTurn(
                  Math.max(
                    0,
                    Math.min(turns.length - 1, Number(e.target.value) - 1),
                  ),
                )
              }
              className="sr-only"
            />
            <SliderPrimitive.Root
              value={[selectedTurnIndex + 1]}
              min={1}
              max={Math.max(1, turns.length)}
              step={1}
              aria-hidden="true"
              onValueChange={(vals) => {
                if (typeof vals[0] === 'number') {
                  onSelectTurn(
                    Math.max(0, Math.min(turns.length - 1, vals[0] - 1)),
                  );
                }
              }}
              className="relative flex h-4 w-full touch-none items-center select-none"
            >
              <SliderPrimitive.Track className="relative h-1 grow overflow-hidden rounded-full bg-line-strong">
                <SliderPrimitive.Range
                  className={cn(
                    'absolute h-full',
                    isPast ? 'bg-amber' : 'bg-accent',
                  )}
                />
              </SliderPrimitive.Track>
              <SliderPrimitive.Thumb className="block h-3 w-3 cursor-grab rounded-full border-2 border-accent bg-raised shadow-studio-sm transition-transform hover:scale-125 active:cursor-grabbing" />
            </SliderPrimitive.Root>
          </div>

          <div className="flex items-center gap-2">
            <span
              id="tt-label"
              className="font-mono text-[11px] text-muted tabular-nums"
            >
              {`Turn ${activeTurn?.turn_index ?? selectedTurnIndex + 1} / ${turns.length}`}
            </span>
            <Button
              id="btn-tt-fork"
              variant="secondary"
              size="xs"
              leftIcon={<GitFork className="h-3 w-3" />}
              onClick={onFork}
            >
              Fork from this turn
            </Button>
          </div>
        </div>

        {/* Time-Travel Rewind Diff Preview when scrubbed before HEAD */}
        {expanded && isPast && activeTurn && (
          <div
            id="tt-rewind-preview"
            className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-amber-line/60 bg-amber-soft/50 px-2.5 py-1 text-[11px] text-ink-soft"
          >
            <div className="flex min-w-0 items-center gap-1.5">
              <Badge variant="warning" size="xs">
                Time-travel preview
              </Badge>
              <span className="truncate">
                Snapshot: <strong className="text-ink">{activeTurn.label}</strong>
              </span>
            </div>
            <span className="shrink-0 font-mono text-[10.5px] text-amber tabular-nums">
              {droppedTurns} later {droppedTurns === 1 ? 'turn' : 'turns'} dimmed
              {droppedTokens > 0 ? ` · -${formatTokens(droppedTokens)} tok` : ''}
            </span>
          </div>
        )}
      </div>
    </section>
  );
}
