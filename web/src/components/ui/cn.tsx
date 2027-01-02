import { clsx, type ClassValue } from 'clsx';
import { twMerge } from 'tailwind-merge';

export { BuildogMark } from './BuildogMark';

export function cn(...inputs: ClassValue[]): string {
  return twMerge(clsx(inputs));
}

export function formatContextWindow(
  tokens: number | null | undefined,
): string | null {
  if (!tokens || tokens <= 0) return null;
  if (tokens >= 1_000_000) {
    const millions = tokens / 1_000_000;
    return `${millions >= 10 ? Math.round(millions) : millions.toFixed(1).replace(/\.0$/, '')}M ctx`;
  }
  if (tokens >= 1_000) {
    return `${Math.round(tokens / 1024 >= 8 && tokens % 1024 === 0 ? tokens / 1024 : tokens / 1000)}k ctx`;
  }
  return `${tokens} ctx`;
}

export function formatBytes(bytes: number | null | undefined): string {
  if (bytes === null || bytes === undefined || Number.isNaN(bytes)) {
    return '0 B';
  }
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) {
    return `${(bytes / 1024).toFixed(1).replace(/\.0$/, '')} KB`;
  }
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

export function shortenHomePath(
  path: string,
  precomputedShort?: string | null,
): string {
  if (precomputedShort && precomputedShort.trim()) return precomputedShort;
  return path
    .replace(/^\/Users\/[^/]+/, '~')
    .replace(/^\/home\/[^/]+/, '~')
    .replace(/^[A-Za-z]:\\Users\\[^\\]+/, '~');
}

export function formatRelativeTime(
  timestamp: number | string | null | undefined,
  nowMs: number = Date.now(),
): string {
  if (timestamp === null || timestamp === undefined || timestamp === '') {
    return '';
  }
  let targetMs: number;
  if (typeof timestamp === 'number') {
    targetMs = timestamp < 10_000_000_000 ? timestamp * 1000 : timestamp;
  } else {
    const parsed = Date.parse(timestamp);
    if (Number.isNaN(parsed)) return String(timestamp);
    targetMs = parsed;
  }

  const diffSec = Math.round((targetMs - nowMs) / 1000);
  const absSec = Math.abs(diffSec);

  if (absSec < 45) return diffSec > 5 ? 'In moments' : 'Just now';

  if (diffSec > 0) {
    if (absSec < 3600) return `in ${Math.round(absSec / 60)}m`;
    if (absSec < 86400) return `in ${Math.round(absSec / 3600)}h`;
    return `in ${Math.round(absSec / 86400)}d`;
  }

  if (absSec < 3600) return `${Math.max(1, Math.floor(absSec / 60))}m ago`;
  if (absSec < 86400) return `${Math.floor(absSec / 3600)}h ago`;
  if (absSec < 172800) return 'Yesterday';
  if (absSec < 86400 * 14) return `${Math.floor(absSec / 86400)}d ago`;

  return new Date(targetMs).toLocaleDateString(undefined, {
    month: 'short',
    day: 'numeric',
  });
}

export function formatDateTime(
  timestamp: number | string | null | undefined,
): string {
  if (timestamp === null || timestamp === undefined) return '—';
  const ms =
    typeof timestamp === 'number'
      ? timestamp < 10_000_000_000
        ? timestamp * 1000
        : timestamp
      : Date.parse(timestamp);
  if (Number.isNaN(ms)) return String(timestamp);
  return new Date(ms).toLocaleString(undefined, {
    weekday: 'short',
    month: 'short',
    day: 'numeric',
    hour: 'numeric',
    minute: '2-digit',
  });
}

export function formatElapsedMs(ms: number | null | undefined): string {
  if (ms === null || ms === undefined || ms < 0) return '0s';
  if (ms < 1000) return `${Math.round(ms)}ms`;
  const sec = ms / 1000;
  if (sec < 60) return `${sec.toFixed(1)}s`;
  const min = Math.floor(sec / 60);
  const rem = Math.round(sec % 60);
  return `${min}m ${rem}s`;
}
