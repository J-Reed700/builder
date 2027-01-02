// ============================================================================
// Buildog Studio — Zero-Re-Render Single-rAF Pointer Specular Spotlight
// ============================================================================

import type { PointerEvent as ReactPointerEvent } from 'react';

const pendingFrames = new WeakMap<HTMLElement, number>();

/**
 * Updates `--mx` and `--my` CSS custom properties inside a single rAF per
 * element with ZERO React state updates or re-renders.
 */
export function handleSpotlightPointerMove(
  event: ReactPointerEvent<HTMLElement>,
): void {
  const target = event.currentTarget;
  if (pendingFrames.has(target)) return;
  const clientX = event.clientX;
  const clientY = event.clientY;
  const id = requestAnimationFrame(() => {
    pendingFrames.delete(target);
    const rect = target.getBoundingClientRect();
    target.style.setProperty('--mx', `${Math.round(clientX - rect.left)}px`);
    target.style.setProperty('--my', `${Math.round(clientY - rect.top)}px`);
  });
  pendingFrames.set(target, id);
}
