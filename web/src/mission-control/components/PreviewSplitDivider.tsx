import { useRef, useState } from 'react';
import { cn } from '../../components/ui';
import { pageHaptic, previewSplit } from '../../lib/desktop';
import { playStudioSound } from '../../engine/soundscape';

const SNAP_RATIOS = [0.3, 0.5, 0.7] as const;
const SNAP_THRESHOLD_PX = 14;

/**
 * Inside Tauri's dual-webview split, `page-{id}` only occupies the chat pane,
 * so `window.innerWidth` is the chat pane width rather than the full OS window.
 */
function fullWindowWidth(): number {
  return window.outerWidth > window.innerWidth
    ? window.outerWidth
    : window.innerWidth || 1200;
}

/**
 * Dual-webview split divider with:
 * - requestAnimationFrame coalescing + single-in-flight latest-wins IPC lock
 * - Monotonic seq guard matching `desktop-shell`'s atomic `CATransaction`
 * - 12px comfortable hit target (visually 1px hairline)
 * - Snap detents at 30% / 50% / 70% with macOS trackpad haptic tick
 * - Double-click instant reset to 50%
 */
export function PreviewSplitDivider() {
  const [dragging, setDragging] = useState(false);
  const [activeSnap, setActiveSnap] = useState<number | null>(null);

  const inFlightRef = useRef(false);
  const pendingXRef = useRef<number | null>(null);
  const rafRef = useRef<number | null>(null);
  const seqRef = useRef(0);
  const lastSnapRef = useRef<number | null>(null);

  const dispatchSplit = (rawX: number) => {
    const width = fullWindowWidth();
    let snappedX = rawX;
    let matchedSnap: number | null = null;
    for (const ratio of SNAP_RATIOS) {
      const target = Math.round(width * ratio);
      if (Math.abs(rawX - target) <= SNAP_THRESHOLD_PX) {
        snappedX = target;
        matchedSnap = ratio;
        break;
      }
    }
    if (matchedSnap !== lastSnapRef.current) {
      lastSnapRef.current = matchedSnap;
      setActiveSnap(matchedSnap);
      if (matchedSnap !== null) {
        void pageHaptic('selection');
        playStudioSound('tick');
      }
    }

    pendingXRef.current = snappedX;
    if (inFlightRef.current || rafRef.current !== null) return;

    const flush = () => {
      rafRef.current = null;
      if (inFlightRef.current || pendingXRef.current === null) return;
      const nextX = pendingXRef.current;
      pendingXRef.current = null;
      inFlightRef.current = true;
      const seq = ++seqRef.current;
      void previewSplit(nextX, seq)
        .catch(() => {})
        .finally(() => {
          inFlightRef.current = false;
          if (pendingXRef.current !== null) {
            rafRef.current = requestAnimationFrame(flush);
          }
        });
    };

    rafRef.current = requestAnimationFrame(flush);
  };

  return (
    <div
      id="app-preview-divider"
      role="separator"
      aria-orientation="vertical"
      aria-label="Resize live preview split (double-click to reset 50%)"
      title="Drag to resize preview · Double-click to reset 50%"
      onDoubleClick={() => {
        const half = Math.round(fullWindowWidth() * 0.5);
        void pageHaptic('impact');
        playStudioSound('tick');
        void previewSplit(half, ++seqRef.current).catch(() => {});
      }}
      onPointerDown={(e) => {
        e.preventDefault();
        e.currentTarget.setPointerCapture(e.pointerId);
        setDragging(true);
      }}
      onPointerMove={(e) => {
        if (!e.currentTarget.hasPointerCapture(e.pointerId)) return;
        dispatchSplit(e.clientX);
      }}
      onPointerUp={(e) => {
        if (e.currentTarget.hasPointerCapture(e.pointerId)) {
          e.currentTarget.releasePointerCapture(e.pointerId);
        }
        setDragging(false);
        setActiveSnap(null);
        lastSnapRef.current = null;
      }}
      onPointerCancel={() => {
        setDragging(false);
        setActiveSnap(null);
        lastSnapRef.current = null;
      }}
      className="group relative -mx-1.5 z-30 flex w-3 shrink-0 cursor-col-resize items-center justify-center select-none"
    >
      <div
        className={cn(
          'h-full w-[2px] transition-colors',
          dragging || activeSnap !== null
            ? 'bg-accent'
            : 'bg-line group-hover:bg-accent/70',
        )}
      />
      {activeSnap !== null && (
        <span className="pointer-events-none absolute top-1/2 -translate-y-1/2 rounded-md border border-accent bg-surface px-1.5 py-0.5 font-mono text-[10px] font-semibold text-accent shadow-studio-md">
          {Math.round(activeSnap * 100)}%
        </span>
      )}
    </div>
  );
}
