// ============================================================================
// Buildog Studio — Calibrated Spring Physics & Motion Presets (`motion/react`)
// ============================================================================

import type { Transition } from 'motion/react';

/** Crisp hardware detent for pills, segmented controls, and tabs */
export const springSnappy: Transition = {
  type: 'spring',
  stiffness: 520,
  damping: 36,
  mass: 0.7,
};

/** Fluid spatial transition for drawers, cards, and popovers */
export const springFluid: Transition = {
  type: 'spring',
  stiffness: 380,
  damping: 32,
  mass: 0.85,
};

/** Smooth telemetry progression for DAG bars & meters */
export const springTelemetry: Transition = {
  type: 'spring',
  stiffness: 260,
  damping: 28,
  mass: 0.9,
};
