// ============================================================================
// Buildog Studio — Schedule Cadence Builder & Client-Side Validator
// ============================================================================

import type { SchedulePreviewResponse } from './types';

export type BuilderMode = 'interval' | 'daily' | 'weekly' | 'once' | 'cron';
export type IntervalUnit = 'm' | 'h' | 'd';

export interface SchedulePreset {
  label: string;
  mode: BuilderMode;
  apply: () => {
    mode: BuilderMode;
    intervalValue?: number;
    intervalUnit?: IntervalUnit;
    timeOfDay?: string;
    weekdays?: number[];
  };
}

export const WEEKDAYS: Array<{ label: string; cron: number }> = [
  { label: 'Mon', cron: 1 },
  { label: 'Tue', cron: 2 },
  { label: 'Wed', cron: 3 },
  { label: 'Thu', cron: 4 },
  { label: 'Fri', cron: 5 },
  { label: 'Sat', cron: 6 },
  { label: 'Sun', cron: 0 },
];

export const QUICK_PRESETS: SchedulePreset[] = [
  {
    label: 'Every 15m',
    mode: 'interval',
    apply: () => ({ mode: 'interval', intervalValue: 15, intervalUnit: 'm' }),
  },
  {
    label: 'Hourly',
    mode: 'interval',
    apply: () => ({ mode: 'interval', intervalValue: 1, intervalUnit: 'h' }),
  },
  {
    label: 'Every 6h',
    mode: 'interval',
    apply: () => ({ mode: 'interval', intervalValue: 6, intervalUnit: 'h' }),
  },
  {
    label: 'Daily 9:00 AM',
    mode: 'daily',
    apply: () => ({ mode: 'daily', timeOfDay: '09:00' }),
  },
  {
    label: 'Weekdays 9:00 AM',
    mode: 'weekly',
    apply: () => ({
      mode: 'weekly',
      timeOfDay: '09:00',
      weekdays: [1, 2, 3, 4, 5],
    }),
  },
  {
    label: 'Weekly Mon 8:00 AM',
    mode: 'weekly',
    apply: () => ({ mode: 'weekly', timeOfDay: '08:00', weekdays: [1] }),
  },
];

export function detectLocalTimezone(): string {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC';
  } catch {
    return 'UTC';
  }
}

/** A date as a `datetime-local` input holds it, in the local time zone. */
function toDatetimeLocal(date: Date): string {
  const pad = (n: number) => String(n).padStart(2, '0');
  const seconds = date.getSeconds();
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}${seconds ? `:${pad(seconds)}` : ''}`;
}

export function defaultOnceDatetimeLocal(nowMs: number = Date.now()): string {
  const nextHour = new Date(nowMs + 3600 * 1000);
  nextHour.setMinutes(0, 0, 0);
  return toDatetimeLocal(nextHour);
}

export type CadenceForm =
  | { mode: 'interval'; intervalValue: number; intervalUnit: IntervalUnit }
  | { mode: 'once'; onceLocal: string }
  | { mode: 'cron'; cronText: string };

/**
 * The builder fields that show a saved cadence and build the same one again.
 * Reads the text the API accepts, and the text an older host shows a person:
 * `Every 15m`, `Once · 2027-01-15 09:00:00 UTC`, `0 9 * * 1-5 · UTC`.
 */
export function cadenceToForm(cadence: string): CadenceForm {
  const text = cadence.trim();
  const every = text.match(/^every\s+(\d+)(m|h|d)$/i);
  if (every) {
    return {
      mode: 'interval',
      intervalValue: Number(every[1]),
      intervalUnit: every[2].toLowerCase() as IntervalUnit,
    };
  }
  const once = text.match(
    /^(?:at|once ·)\s+(\d{4}-\d{2}-\d{2})[T ](\d{2}:\d{2}:\d{2})(?:Z| UTC)$/i,
  );
  if (once) {
    return {
      mode: 'once',
      onceLocal: toDatetimeLocal(new Date(`${once[1]}T${once[2]}Z`)),
    };
  }
  const shown = text.match(/^(\S+(?:\s+\S+){4}) · (\S+)$/);
  return {
    mode: 'cron',
    cronText: shown ? `cron ${shown[1]} ${shown[2]}` : text.replace(/^Every /, 'every '),
  };
}

// One cron field: `*`, numbers, month and weekday names, ranges, lists, steps.
const CRON_VALUE =
  '(?:\\d+|jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec|sun|mon|tue|wed|thu|fri|sat)';
const CRON_ITEM = `(?:\\*|${CRON_VALUE}(?:-${CRON_VALUE})?)(?:/\\d+)?`;
const CRON_FIELD = new RegExp(`^${CRON_ITEM}(?:,${CRON_ITEM})*$`, 'i');

export function buildCadenceExpression(params: {
  mode: BuilderMode;
  intervalValue: number;
  intervalUnit: IntervalUnit;
  timeOfDay: string;
  weekdays: number[];
  onceLocal: string;
  cronText: string;
  timezone: string;
}): string {
  const {
    mode,
    intervalValue,
    intervalUnit,
    timeOfDay,
    weekdays,
    onceLocal,
    cronText,
    timezone,
  } = params;

  switch (mode) {
    case 'interval':
      return `every ${Math.max(1, Math.round(intervalValue || 1))}${intervalUnit}`;
    case 'daily': {
      const [hh = '09', mm = '00'] = timeOfDay.split(':');
      return `cron ${Number(mm)} ${Number(hh)} * * * ${timezone}`;
    }
    case 'weekly': {
      const [hh = '09', mm = '00'] = timeOfDay.split(':');
      const days = (weekdays.length > 0 ? [...weekdays] : [1]).sort(
        (a, b) => a - b,
      );
      return `cron ${Number(mm)} ${Number(hh)} * * ${days.join(',')} ${timezone}`;
    }
    case 'once': {
      const parsed = Date.parse(onceLocal);
      if (Number.isNaN(parsed)) return `at ${onceLocal}`;
      return `at ${new Date(parsed).toISOString()}`;
    }
    case 'cron':
      return cronText;
  }
}

export function validateCadenceClientSide(
  cadence: string,
  nowMs: number = Date.now(),
): SchedulePreviewResponse {
  const text = cadence.trim();
  if (!text) {
    return { valid: false, error: 'Enter a schedule cadence.' };
  }

  const everyMatch = text.match(
    /^every\s+(\d+)\s*(s|sec|secs|seconds?|m|min|mins|minutes?|h|hr|hrs|hours?|d|days?|w|weeks?)$/i,
  );
  if (everyMatch) {
    const count = Number(everyMatch[1]);
    const unitRaw = everyMatch[2].toLowerCase();
    if (!Number.isFinite(count) || count <= 0) {
      return { valid: false, error: 'Interval must be at least 1.' };
    }
    const unitSec = unitRaw.startsWith('s')
      ? 1
      : unitRaw.startsWith('m')
        ? 60
        : unitRaw.startsWith('h')
          ? 3600
          : unitRaw.startsWith('d')
            ? 86400
            : 86400 * 7;
    const stepSec = count * unitSec;
    if (stepSec < 60) {
      return {
        valid: false,
        error: 'Minimum schedule interval is 1 minute (every 1m).',
      };
    }
    const nowSec = Math.floor(nowMs / 1000);
    return {
      valid: true,
      formatted: text,
      next_runs: [nowSec + stepSec, nowSec + stepSec * 2, nowSec + stepSec * 3],
    };
  }

  const inMatch = text.match(/^in\s+(\d+)(s|m|h|d)$/);
  if (inMatch) {
    const count = Number(inMatch[1]);
    const unit = inMatch[2];
    if (!Number.isFinite(count) || count <= 0) {
      return { valid: false, error: 'Delay must be positive (e.g. in 20m).' };
    }
    const factor =
      unit === 's' ? 1 : unit === 'm' ? 60 : unit === 'h' ? 3600 : 86400;
    const delaySec = count * factor;
    const targetSec = Math.floor(nowMs / 1000) + delaySec;
    return {
      valid: true,
      formatted: text,
      next_runs: [targetSec],
    };
  }

  if (/^at\s+/i.test(text)) {
    const rawTs = text.replace(/^at\s+/i, '').trim();
    const parsedMs = Date.parse(rawTs);
    if (Number.isNaN(parsedMs)) {
      return {
        valid: false,
        error: `Invalid timestamp "${rawTs}". Use ISO-8601 format (e.g. at 2027-01-15T09:00:00Z).`,
      };
    }
    if (parsedMs <= nowMs) {
      return {
        valid: false,
        error: 'One-time run timestamp must be in the future.',
      };
    }
    return {
      valid: true,
      formatted: `at ${new Date(parsedMs).toISOString()}`,
      next_runs: [Math.floor(parsedMs / 1000)],
    };
  }

  const strippedCron = text.replace(/^cron\s+/i, '').trim();
  const parts = strippedCron.split(/\s+/);
  if (parts.length === 5 || parts.length === 6) {
    const [minField, hourField] = parts;
    if (parts.slice(0, 5).every((field) => CRON_FIELD.test(field))) {
      const parsedHour = /^\d+$/.test(hourField) ? Number(hourField) : null;
      const parsedMin = /^\d+$/.test(minField) ? Number(minField) : 0;
      if (
        (parsedHour !== null && parsedHour > 23) ||
        (/^\d+$/.test(minField) && parsedMin > 59)
      ) {
        return {
          valid: false,
          error: 'Cron hour must be 0–23 and minute must be 0–59.',
        };
      }
      const nextRuns: number[] = [];
      const cursor = new Date(nowMs + 60_000);
      cursor.setSeconds(0, 0);
      if (parsedHour !== null) {
        cursor.setHours(parsedHour, parsedMin, 0, 0);
        if (cursor.getTime() <= nowMs) {
          cursor.setDate(cursor.getDate() + 1);
        }
        for (let i = 0; i < 3; i += 1) {
          nextRuns.push(Math.floor((cursor.getTime() + i * 86_400_000) / 1000));
        }
      } else {
        const startSec = Math.floor(nowMs / 1000) + 3600;
        nextRuns.push(startSec, startSec + 3600, startSec + 7200);
      }
      return {
        valid: true,
        formatted: text.toLowerCase().startsWith('cron ')
          ? text
          : `cron ${strippedCron}`,
        next_runs: nextRuns,
      };
    }
  }

  return {
    valid: false,
    error: `Invalid cadence "${text}". Use "every 15m", "in 20m", "cron 0 9 * * * UTC", or "at <ISO-8601>".`,
  };
}
