import type { ReactNode } from 'react';
import * as SliderPrimitive from '@radix-ui/react-slider';
import { RotateCcw } from 'lucide-react';
import { Badge } from './Badge';
import { cn } from './cn';

export interface SliderProps {
  value: number;
  onValueChange: (value: number) => void;
  onValueCommit?: (value: number) => void;
  min?: number;
  max?: number;
  step?: number;
  label?: ReactNode;
  description?: ReactNode;
  formatValue?: (value: number) => string;
  showValue?: boolean;
  unset?: boolean;
  overridden?: boolean;
  onReset?: () => void;
  resetLabel?: string;
  disabled?: boolean;
  className?: string;
  ariaLabel?: string;
}

export function Slider({
  value,
  onValueChange,
  onValueCommit,
  min = 0,
  max = 1,
  step = 0.05,
  label,
  description,
  formatValue,
  showValue = true,
  unset = false,
  overridden = false,
  onReset,
  resetLabel = 'Reset',
  disabled = false,
  className,
  ariaLabel,
}: SliderProps) {
  const display = formatValue
    ? formatValue(value)
    : Number.isInteger(step)
      ? String(Math.round(value))
      : value.toFixed(2);

  return (
    <div className={cn('flex flex-col gap-2', className)}>
      {(label || overridden || showValue) && (
        <div className="flex items-center justify-between gap-2">
          <div className="flex min-w-0 items-center gap-2">
            {label && (
              <span className="truncate text-[13px] font-medium text-ink">
                {label}
              </span>
            )}
            {overridden && (
              <Badge variant="accent" size="xs">
                Overridden
              </Badge>
            )}
          </div>

          <div className="flex shrink-0 items-center gap-1.5">
            {overridden && onReset && (
              <button
                type="button"
                onClick={onReset}
                disabled={disabled}
                className="inline-flex cursor-pointer items-center gap-1 rounded-md border border-line bg-raised px-1.5 py-0.5 text-[10.5px] font-medium text-muted transition-colors hover:border-line-strong hover:bg-hover hover:text-ink"
                title="Reset session override to profile default"
              >
                <RotateCcw className="h-2.5 w-2.5" />
                {resetLabel}
              </button>
            )}
            {unset ? (
              <span className="min-w-[3.25rem] rounded-md border border-line bg-bg-subtle px-2 py-0.5 text-center font-mono text-[11px] font-medium text-muted">
                Auto
              </span>
            ) : (
              <span className="min-w-[3.25rem] rounded-md border border-accent/35 bg-accent-soft/40 px-2 py-0.5 text-right font-mono text-xs font-semibold text-ink tabular-nums">
                {display}
              </span>
            )}
          </div>
        </div>
      )}

      <SliderPrimitive.Root
        value={[value]}
        min={min}
        max={max}
        step={step}
        disabled={disabled}
        onValueChange={(vals) => {
          if (typeof vals[0] === 'number') onValueChange(vals[0]);
        }}
        onValueCommit={(vals) => {
          if (typeof vals[0] === 'number') onValueCommit?.(vals[0]);
        }}
        aria-label={
          ariaLabel ?? (typeof label === 'string' ? label : 'Value slider')
        }
        className="relative flex h-5 w-full touch-none items-center select-none data-[disabled]:opacity-40"
      >
        <SliderPrimitive.Track className="relative h-1.5 grow overflow-hidden rounded-full bg-raised border border-line">
          <SliderPrimitive.Range
            className={cn(
              'absolute h-full transition-colors',
              unset ? 'bg-muted/30' : 'bg-accent',
            )}
          />
        </SliderPrimitive.Track>
        <SliderPrimitive.Thumb
          className={cn(
            'block h-4 w-4 cursor-grab rounded-full border-2 bg-surface shadow-studio-sm transition-transform hover:scale-110 active:cursor-grabbing focus-visible:ring-2 focus-visible:ring-accent-ring',
            unset ? 'border-line-strong opacity-75 hover:opacity-100' : 'border-accent',
          )}
        />
      </SliderPrimitive.Root>

      {description && <p className="m-0 text-xs text-muted">{description}</p>}
    </div>
  );
}
