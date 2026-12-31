import type {
  ContextAccounting,
  ModelCatalogEntry,
  RunSnapshot,
  SnapshotUsage,
} from './types';

export type ContextLevel = 'ok' | 'warn' | 'crit';

export interface ContextMeterView {
  used: number;
  window: number;
  /** Not capped: a chat can hold more than a smaller model's window. */
  percent: number;
  level: ContextLevel;
}

export interface ContextMeterInput {
  /** What the server counted for the chat's next request. */
  saved?: ContextAccounting | null;
  /** The chat's latest run, going on or over. */
  run?: Pick<RunSnapshot, 'phase' | 'context' | 'usage'> | null;
  model: string;
  models: ModelCatalogEntry[];
}

const LIVE_PHASES = ['running', 'awaiting_approval', 'maintaining'];

/**
 * Between runs the server counts against the window the profile sets, without
 * asking the model's server. The model list has what that server reports, and
 * the last run what it used. A smaller window set in the profile still holds.
 */
function idleContext(
  saved: ContextAccounting,
  listed: number,
  lastRun: ContextAccounting | null | undefined,
): ContextAccounting {
  const window =
    saved.window_known === false
      ? listed || (lastRun?.window ?? 0)
      : listed > 0 && saved.window > 0
        ? Math.min(saved.window, listed)
        : saved.window || listed;
  return {
    ...saved,
    window,
    reserved_output: Math.min(saved.reserved_output, Math.floor(window / 4)),
  };
}

function fromUsage(
  usage: SnapshotUsage | undefined,
  window: number,
): ContextMeterView | null {
  const used = usage?.prompt_tokens;
  if (used == null || window <= 0) return null;
  const percent = Math.round((used / window) * 100);
  return {
    used,
    window,
    percent,
    level: percent >= 90 ? 'crit' : percent >= 70 ? 'warn' : 'ok',
  };
}

/** What the context meter shows, or null when nothing is known yet. */
export function contextMeter({
  saved,
  run,
  model,
  models,
}: ContextMeterInput): ContextMeterView | null {
  const listed = models.find((m) => m.id === model)?.context_window ?? 0;
  // A run from a host that does not count the context still says what it sent.
  const legacy = run && !run.context ? fromUsage(run.usage, listed) : null;
  if (legacy) return legacy;

  const idle = saved ? idleContext(saved, listed, run?.context) : null;
  const live = Boolean(run && LIVE_PHASES.includes(run.phase));
  const context = live ? (run?.context ?? idle) : (idle ?? run?.context);
  if (!context || context.window <= 0) return fromUsage(run?.usage, listed);

  const { window, compact_at_percent: compactAt } = context;
  const used =
    context.conversation +
    context.images +
    context.overhead +
    context.reserved_output;
  const percent = Math.floor((used * 100) / window);
  const threshold = Math.floor((window * compactAt) / 100);
  return {
    used,
    window,
    percent,
    level:
      threshold > 0 && used >= threshold
        ? 'crit'
        : percent >= Math.max(0, compactAt - 15)
          ? 'warn'
          : 'ok',
  };
}

export function formatTokens(tokens: number): string {
  return tokens >= 1000 ? `${(tokens / 1000).toFixed(1)}k` : String(tokens);
}
