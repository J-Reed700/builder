import type {
  ContextAccounting,
  ModelCatalogEntry,
  ProfileEntry,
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

export interface ContextBreakdownSegment {
  id: 'overhead' | 'conversation' | 'images' | 'reserved_output';
  label: string;
  tokens: number;
  percent: number;
}

export interface ContextXRayView extends ContextMeterView {
  compactAtPercent: number;
  calibrated: boolean;
  cachedTokens: number;
  freeTokens: number;
  segments: ContextBreakdownSegment[];
}

export interface PreFlightEstimate {
  tier: 'local' | 'hybrid' | 'cloud';
  label: string;
  costLabel: string;
  headroomTokens: number | null;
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

function resolveAccounting(input: ContextMeterInput): {
  context: ContextAccounting | null;
  listed: number;
} {
  const listed =
    input.models.find((m) => m.id === input.model)?.context_window ?? 0;
  const idle = input.saved
    ? idleContext(input.saved, listed, input.run?.context)
    : null;
  const live = Boolean(input.run && LIVE_PHASES.includes(input.run.phase));
  const context = live
    ? (input.run?.context ?? idle)
    : (idle ?? input.run?.context ?? null);
  return { context, listed };
}

/** What the context meter shows, or null when nothing is known yet. */
export function contextMeter(input: ContextMeterInput): ContextMeterView | null {
  const listed =
    input.models.find((m) => m.id === input.model)?.context_window ?? 0;
  const legacy =
    input.run && !input.run.context
      ? fromUsage(input.run.usage, listed)
      : null;
  if (legacy) return legacy;

  const { context } = resolveAccounting(input);
  if (!context || context.window <= 0) {
    return fromUsage(input.run?.usage, listed);
  }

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

/** Full stacked breakdown for the interactive Context X-Ray Bar. */
export function contextXRay(input: ContextMeterInput): ContextXRayView | null {
  const meter = contextMeter(input);
  if (!meter) return null;
  const { context } = resolveAccounting(input);
  const cachedTokens = input.run?.usage?.cached_tokens ?? 0;
  const freeTokens = Math.max(0, meter.window - meter.used);

  if (!context || context.window <= 0) {
    return {
      ...meter,
      compactAtPercent: 80,
      calibrated: false,
      cachedTokens,
      freeTokens,
      segments: [
        {
          id: 'conversation',
          label: 'Conversation',
          tokens: meter.used,
          percent: Math.min(100, (meter.used / meter.window) * 100),
        },
      ],
    };
  }

  const pct = (n: number) => Math.min(100, (n / context.window) * 100);
  const segments: ContextBreakdownSegment[] = [
    {
      id: 'overhead',
      label: 'System & tools',
      tokens: context.overhead,
      percent: pct(context.overhead),
    },
    {
      id: 'conversation',
      label: 'Conversation',
      tokens: context.conversation,
      percent: pct(context.conversation),
    },
    {
      id: 'images',
      label: 'Images',
      tokens: context.images,
      percent: pct(context.images),
    },
    {
      id: 'reserved_output',
      label: 'Output reserve',
      tokens: context.reserved_output,
      percent: pct(context.reserved_output),
    },
  ];

  return {
    ...meter,
    compactAtPercent: context.compact_at_percent,
    calibrated: context.calibrated,
    cachedTokens,
    freeTokens,
    segments,
  };
}

/** Calm pre-flight tier & headroom chip for the Flight Deck composer. */
export function estimatePreFlight(params: {
  profile: ProfileEntry | undefined;
  model: string;
  hasRoutedRoles: boolean;
  xray: ContextXRayView | null;
}): PreFlightEstimate {
  const endpoint = (params.profile?.endpoint ?? '').toLowerCase();
  const isLocal =
    !endpoint ||
    /^(https?:\/\/)?(localhost|127\.0\.0\.1|0\.0\.0\.0|\[::1\]|192\.168\.|10\.)/.test(
      endpoint,
    ) ||
    params.profile?.name === 'local';

  const tier: PreFlightEstimate['tier'] = params.hasRoutedRoles
    ? 'hybrid'
    : isLocal
      ? 'local'
      : 'cloud';

  const headroomTokens = params.xray ? params.xray.freeTokens : null;
  if (tier === 'local') {
    return { tier, label: 'Local', costLabel: '$0', headroomTokens };
  }
  if (tier === 'hybrid') {
    return { tier, label: 'Hybrid', costLabel: 'Routed', headroomTokens };
  }
  return { tier, label: 'Cloud', costLabel: 'API', headroomTokens };
}

export function formatTokens(tokens: number): string {
  return tokens >= 1000 ? `${(tokens / 1000).toFixed(1)}k` : String(tokens);
}
