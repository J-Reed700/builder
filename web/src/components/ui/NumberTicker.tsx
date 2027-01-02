import NumberFlow from '@number-flow/react';
import { cn } from './cn';

const SUPPORTS_NUMBER_FLOW =
  typeof window !== 'undefined' &&
  typeof customElements !== 'undefined' &&
  !(typeof navigator !== 'undefined' && /jsdom/i.test(navigator.userAgent || ''));

export function NumberTicker({
  value,
  suffix,
  prefix,
  maximumFractionDigits = 0,
  className,
}: {
  value: number;
  suffix?: string;
  prefix?: string;
  maximumFractionDigits?: number;
  className?: string;
}) {
  if (!SUPPORTS_NUMBER_FLOW) {
    const formatted =
      maximumFractionDigits > 0
        ? value.toFixed(maximumFractionDigits)
        : String(Math.round(value));
    return (
      <span className={cn('tabular-nums', className)}>
        {prefix}
        {formatted}
        {suffix}
      </span>
    );
  }
  return (
    <NumberFlow
      value={value}
      prefix={prefix}
      suffix={suffix}
      format={{ maximumFractionDigits }}
      className={cn('tabular-nums', className)}
    />
  );
}

/**
 * Minimal 28×12px live `tok/s` sparkline SVG (zero chart library bloat).
 */
export function Sparkline({
  values,
  width = 28,
  height = 12,
  className,
}: {
  values: number[];
  width?: number;
  height?: number;
  className?: string;
}) {
  if (values.length < 2) return null;
  const max = Math.max(...values, 1);
  const min = Math.min(...values, 0);
  const span = Math.max(max - min, 1);
  const stepX = width / (values.length - 1);
  const points = values
    .map((v, i) => {
      const x = (i * stepX).toFixed(1);
      const y = (height - 1.5 - ((v - min) / span) * (height - 3)).toFixed(1);
      return `${x},${y}`;
    })
    .join(' ');

  return (
    <svg
      width={width}
      height={height}
      viewBox={`0 0 ${width} ${height}`}
      aria-hidden="true"
      className={cn('shrink-0 overflow-visible text-cyan', className)}
    >
      <polyline
        fill="none"
        stroke="currentColor"
        strokeWidth="1.4"
        strokeLinecap="round"
        strokeLinejoin="round"
        points={points}
      />
    </svg>
  );
}
