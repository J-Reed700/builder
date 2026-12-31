import type { HTMLAttributes, ReactNode } from 'react';
import type { ModelSource } from '../../lib/types';
import { cn } from './cn';

export type BadgeVariant =
  | 'neutral'
  | 'accent'
  | 'live'
  | 'fallback'
  | 'success'
  | 'warning'
  | 'danger'
  | 'violet'
  | 'cyan'
  | 'mono';

export interface BadgeProps extends HTMLAttributes<HTMLSpanElement> {
  variant?: BadgeVariant;
  size?: 'xs' | 'sm' | 'md';
  dot?: boolean;
  pulse?: boolean;
  icon?: ReactNode;
}

const BADGE_VARIANTS: Record<BadgeVariant, string> = {
  neutral: 'bg-raised text-ink-soft border-line',
  accent: 'bg-accent-soft text-accent border-accent-ring',
  live: 'bg-green-soft text-green border-green-line',
  fallback: 'bg-amber-soft text-amber border-amber-line',
  success: 'bg-green-soft text-green border-green-line',
  warning: 'bg-amber-soft text-amber border-amber-line',
  danger: 'bg-rose-soft text-rose border-rose-line',
  violet: 'bg-violet-soft text-violet border-violet-line',
  cyan: 'bg-cyan-soft text-cyan border-cyan-line',
  mono: 'bg-surface text-muted border-line font-mono tabular-nums',
};

const BADGE_SIZES = {
  xs: 'px-1.5 py-0.5 text-[10.5px] leading-tight gap-1 rounded',
  sm: 'px-2 py-0.5 text-[11px] leading-tight gap-1.5 rounded-md',
  md: 'px-2.5 py-1 text-xs leading-tight gap-1.5 rounded-md',
};

export function Badge({
  variant = 'neutral',
  size = 'sm',
  dot = false,
  pulse = false,
  icon,
  className,
  children,
  ...props
}: BadgeProps) {
  return (
    <span
      className={cn(
        'inline-flex items-center border font-medium whitespace-nowrap select-none',
        BADGE_VARIANTS[variant],
        BADGE_SIZES[size],
        className,
      )}
      {...props}
    >
      {dot && (
        <span
          className={cn(
            'w-1.5 h-1.5 rounded-full bg-current shrink-0',
            pulse && 'animate-pulse',
          )}
        />
      )}
      {icon && <span className="shrink-0 inline-flex">{icon}</span>}
      {children}
    </span>
  );
}

export function ModelProvenanceBadge({
  source,
  count,
  compact = false,
  className,
}: {
  source: ModelSource;
  count?: number;
  compact?: boolean;
  className?: string;
}) {
  const isLive = source === 'server';
  const countSuffix =
    typeof count === 'number' && !compact
      ? ` (${count} ${count === 1 ? 'model' : 'models'})`
      : '';

  return (
    <Badge
      variant={isLive ? 'live' : 'fallback'}
      size="xs"
      dot
      pulse={isLive}
      className={cn('tabular-nums', className)}
      title={
        isLive
          ? 'Models discovered live from the active model server endpoint'
          : 'Server reported no models or is offline; showing config.toml fallback'
      }
    >
      {isLive
        ? compact
          ? 'Live from server'
          : `Live from server${countSuffix}`
        : compact
          ? 'Config fallback'
          : 'Config fallback (server reported no models)'}
    </Badge>
  );
}
