import type { SVGProps } from 'react';

const DISPLAY_UTILITIES = new Set([
  'hidden',
  'flex',
  'inline-flex',
  'block',
  'inline-block',
  'grid',
  'inline-grid',
  'inline',
  'contents',
]);

export function cn(...inputs: Array<string | false | null | undefined>): string {
  const tokens: string[] = [];
  for (const input of inputs) {
    if (!input) continue;
    for (const token of input.trim().split(/\s+/)) {
      if (!token) continue;
      if (DISPLAY_UTILITIES.has(token)) {
        for (let i = tokens.length - 1; i >= 0; i -= 1) {
          if (DISPLAY_UTILITIES.has(tokens[i])) {
            tokens.splice(i, 1);
          }
        }
      }
      tokens.push(token);
    }
  }
  return tokens.join(' ');
}

export function formatContextWindow(tokens: number | null | undefined): string | null {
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
  if (bytes === null || bytes === undefined || Number.isNaN(bytes)) return '0 B';
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1).replace(/\.0$/, '')} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

export function shortenHomePath(path: string, precomputedShort?: string | null): string {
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
  if (timestamp === null || timestamp === undefined || timestamp === '') return '';
  let targetMs: number;
  if (typeof timestamp === 'number') {
    // Distinguish Unix seconds vs milliseconds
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

export function formatDateTime(timestamp: number | string | null | undefined): string {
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

export function BuildogMark({
  className = 'w-7 h-7',
  ...props
}: SVGProps<SVGSVGElement>) {
  return (
    <svg
      viewBox="0 0 96 96"
      aria-hidden="true"
      className={cn('shrink-0 select-none', className)}
      {...props}
    >
      <rect width="96" height="96" rx="22" fill="#141722" />
      <rect
        x="1.5"
        y="1.5"
        width="93"
        height="93"
        rx="20.5"
        fill="none"
        stroke="rgba(255,255,255,0.14)"
        strokeWidth="2"
      />
      <path
        d="M27 27 15 22q-3 12 5 21ZM69 27l12-5q3 12-5 21Z"
        fill="#8b7cf6"
        stroke="#8b7cf6"
        strokeWidth="4"
        strokeLinejoin="round"
      />
      <path
        d="M30 22h36q12 0 12 14v5q0 11-10 14H28Q18 52 18 41v-5q0-14 12-14Z"
        fill="#8b7cf6"
      />
      <circle cx="33" cy="41" r="4.5" fill="#11141d" />
      <circle cx="63" cy="41" r="4.5" fill="#11141d" />
      <path
        d="M48 46c-20 0-32 7-32 18 0 8 6 13 15 13h34c9 0 15-5 15-13 0-11-12-18-32-18Z"
        fill="#f4f3ff"
      />
      <path
        d="M41 50h14q3 0 1 3l-5 5q-3 2-6 0l-5-5q-2-3 1-3Z"
        fill="#11141d"
      />
      <path
        d="M48 58v6M28 69q10-5 20-5t20 5"
        fill="none"
        stroke="#11141d"
        strokeWidth="4"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <path
        d="m34 65 3.5-7 3.5 6ZM62 65l-3.5-7-3.5 6Z"
        fill="#ffffff"
        stroke="#11141d"
        strokeWidth="2"
        strokeLinejoin="round"
      />
    </svg>
  );
}
