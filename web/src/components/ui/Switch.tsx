import { useId, type ReactNode } from 'react';
import * as SwitchPrimitive from '@radix-ui/react-switch';
import { RotateCcw } from 'lucide-react';
import { Badge } from './Badge';
import { cn } from './cn';

export interface SwitchProps {
  checked: boolean;
  onCheckedChange: (checked: boolean) => void;
  label?: ReactNode;
  description?: ReactNode;
  overridden?: boolean;
  onReset?: () => void;
  disabled?: boolean;
  className?: string;
}

export function Switch({
  checked,
  onCheckedChange,
  label,
  description,
  overridden = false,
  onReset,
  disabled = false,
  className,
}: SwitchProps) {
  const id = useId();

  return (
    <div
      className={cn(
        'flex items-center justify-between gap-3 rounded-xl border border-line bg-bg-subtle/50 px-3.5 py-2.5',
        className,
      )}
    >
      <div className="min-w-0">
        {label && (
          <div className="flex items-center gap-2">
            <label
              htmlFor={id}
              className="cursor-pointer text-[13px] font-medium text-ink select-none"
            >
              {label}
            </label>
            {overridden && (
              <Badge variant="accent" size="xs">
                Overridden
              </Badge>
            )}
          </div>
        )}
        {description && (
          <p className="m-0 mt-0.5 text-xs text-muted">{description}</p>
        )}
      </div>

      <div className="flex shrink-0 items-center gap-2">
        {overridden && onReset && (
          <button
            type="button"
            onClick={onReset}
            disabled={disabled}
            className="inline-flex cursor-pointer items-center gap-1 rounded-md border border-line bg-raised px-1.5 py-0.5 text-[10.5px] font-medium text-muted transition-colors hover:border-line-strong hover:bg-hover hover:text-ink"
            title="Reset session override"
          >
            <RotateCcw className="h-2.5 w-2.5" />
            Reset
          </button>
        )}

        <SwitchPrimitive.Root
          id={id}
          checked={checked}
          onCheckedChange={onCheckedChange}
          disabled={disabled}
          className="peer inline-flex h-5 w-9 shrink-0 cursor-pointer items-center rounded-full border border-line-strong bg-raised p-0.5 transition-colors data-[state=checked]:border-accent data-[state=checked]:bg-accent disabled:cursor-not-allowed disabled:opacity-45"
        >
          <SwitchPrimitive.Thumb className="pointer-events-none block h-3.5 w-3.5 rounded-full bg-ink shadow-sm transition-transform duration-150 data-[state=checked]:translate-x-4 data-[state=checked]:bg-accent-ink data-[state=unchecked]:translate-x-0" />
        </SwitchPrimitive.Root>
      </div>
    </div>
  );
}
