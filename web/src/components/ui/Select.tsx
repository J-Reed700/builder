import type { ReactNode } from 'react';
import * as SelectPrimitive from '@radix-ui/react-select';
import { Check, ChevronDown } from 'lucide-react';
import { cn } from './cn';

export interface SelectOption {
  value: string;
  label: ReactNode;
  disabled?: boolean;
}

export interface StudioSelectProps {
  value: string;
  onValueChange: (value: string) => void;
  options: SelectOption[];
  placeholder?: string;
  size?: 'xs' | 'sm' | 'md';
  disabled?: boolean;
  className?: string;
  ariaLabel?: string;
}

const SELECT_SIZES = {
  xs: 'h-6.5 px-2 text-xs rounded-md gap-1.5',
  sm: 'h-7.5 px-2.5 text-xs rounded-lg gap-1.5',
  md: 'h-8.5 px-3 text-[13px] rounded-lg gap-2',
};

export function StudioSelect({
  value,
  onValueChange,
  options,
  placeholder = 'Select…',
  size = 'sm',
  disabled = false,
  className,
  ariaLabel,
}: StudioSelectProps) {
  return (
    <SelectPrimitive.Root
      value={value}
      onValueChange={onValueChange}
      disabled={disabled}
    >
      <SelectPrimitive.Trigger
        aria-label={ariaLabel}
        className={cn(
          'inline-flex cursor-pointer items-center justify-between border border-line bg-raised font-medium text-ink shadow-studio-sm transition-colors select-none hover:border-line-strong hover:bg-hover disabled:pointer-events-none disabled:opacity-45',
          SELECT_SIZES[size],
          className,
        )}
      >
        <SelectPrimitive.Value placeholder={placeholder} />
        <SelectPrimitive.Icon className="text-muted">
          <ChevronDown className="h-3.5 w-3.5" />
        </SelectPrimitive.Icon>
      </SelectPrimitive.Trigger>

      <SelectPrimitive.Portal>
        <SelectPrimitive.Content
          position="popper"
          sideOffset={6}
          className="studio-popover-content z-50 min-w-[10rem] overflow-hidden rounded-xl border border-line-strong bg-surface p-1 text-ink shadow-studio-xl"
        >
          <SelectPrimitive.Viewport className="flex flex-col gap-0.5">
            {options.map((opt) => (
              <SelectPrimitive.Item
                key={opt.value}
                value={opt.value}
                disabled={opt.disabled}
                className="relative flex cursor-pointer items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-xs text-ink-soft outline-none select-none focus:bg-selected focus:text-ink data-[disabled]:pointer-events-none data-[disabled]:opacity-40"
              >
                <SelectPrimitive.ItemText>{opt.label}</SelectPrimitive.ItemText>
                <SelectPrimitive.ItemIndicator className="text-accent">
                  <Check className="h-3.5 w-3.5" />
                </SelectPrimitive.ItemIndicator>
              </SelectPrimitive.Item>
            ))}
          </SelectPrimitive.Viewport>
        </SelectPrimitive.Content>
      </SelectPrimitive.Portal>
    </SelectPrimitive.Root>
  );
}
