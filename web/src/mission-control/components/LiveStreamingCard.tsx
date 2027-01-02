import { memo } from 'react';
import { Badge, NumberTicker, Sparkline } from '../../components/ui';
import { MarkdownProse } from '../../lib/markdown';
import { useStreamStore } from '../../stores/streamBuffer';

export interface LiveStreamingCardProps {
  sessionId: string | null;
  fallbackPreview?: string;
  fallbackThinking?: string;
  fallbackTokPerSec?: number | null;
}

/**
 * Dedicated streaming leaf component subscribed solely to the rAF-coalesced
 * `useStreamStore`. Receiving 150 tok/s re-renders ONLY this card!
 */
export const LiveStreamingCard = memo(function LiveStreamingCard({
  sessionId,
  fallbackPreview,
  fallbackThinking,
  fallbackTokPerSec,
}: LiveStreamingCardProps) {
  const live = useStreamStore((s) =>
    sessionId ? s.bySession[sessionId] : undefined,
  );

  const preview = live?.preview || fallbackPreview || '';
  const thinking = live?.thinking || fallbackThinking || '';
  const tokPerSec = live?.tokPerSec ?? fallbackTokPerSec ?? null;
  const tokHistory = live?.tokHistory ?? [];

  if (!preview && !thinking) return null;

  return (
    <section
      id="live"
      className="border-l-2 border-accent/65 py-1 pl-4"
    >
      <div className="mb-2 flex items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <Badge variant="live" size="xs" dot pulse>
            BUILDOG · STREAMING
          </Badge>
        </div>
        {typeof tokPerSec === 'number' && tokPerSec > 0 && (
          <div className="flex items-center gap-2 font-mono text-[11px] text-muted tabular-nums">
            <Sparkline values={tokHistory} />
            <span>
              <NumberTicker
                value={tokPerSec}
                maximumFractionDigits={1}
                suffix=" tok/s"
              />
            </span>
          </div>
        )}
      </div>

      {thinking && (
        <details
          id="thinking-live"
          open={!preview}
          className="mb-3 border-l-2 border-line-strong bg-bg-subtle/40 py-1.5 pr-3 pl-3 text-xs text-muted"
        >
          <summary className="flex cursor-pointer items-center gap-1.5 font-medium select-none">
            <span className="studio-thinking-dot h-1.5 w-1.5 rounded-full bg-accent" />
            <span>Thinking</span>
          </summary>
          <pre
            id="thinking"
            className="m-0 mt-2 whitespace-pre-wrap font-mono text-[11.5px] leading-relaxed"
          >
            {thinking}
          </pre>
        </details>
      )}

      <div id="preview">
        <MarkdownProse content={preview} />
      </div>
    </section>
  );
});
