import {
  forwardRef,
  useId,
  type ComponentPropsWithoutRef,
  type ElementRef,
  type ReactNode,
} from 'react';
import * as TabsPrimitive from '@radix-ui/react-tabs';
import { m } from 'motion/react';
import { springSnappy } from '../../engine/motionPresets';
import { cn } from './cn';

export const Tabs = TabsPrimitive.Root;

export const TabsList = forwardRef<
  ElementRef<typeof TabsPrimitive.List>,
  ComponentPropsWithoutRef<typeof TabsPrimitive.List>
>(function TabsList({ className, ...props }, ref) {
  return (
    <TabsPrimitive.List
      ref={ref}
      className={cn(
        'inline-flex items-center gap-1 rounded-xl border border-line bg-bg-subtle p-1 text-muted',
        className,
      )}
      {...props}
    />
  );
});

export const TabsTrigger = forwardRef<
  ElementRef<typeof TabsPrimitive.Trigger>,
  ComponentPropsWithoutRef<typeof TabsPrimitive.Trigger> & {
    icon?: ReactNode;
    count?: number;
  }
>(function TabsTrigger({ className, icon, count, children, ...props }, ref) {
  return (
    <TabsPrimitive.Trigger
      ref={ref}
      className={cn(
        'relative inline-flex cursor-pointer items-center justify-center gap-1.5 rounded-lg border border-transparent px-3 py-1.5 text-xs font-medium whitespace-nowrap text-muted transition-[color,background-color,border-color,box-shadow] duration-150 select-none hover:text-ink data-[state=active]:border-line-strong data-[state=active]:bg-raised data-[state=active]:text-ink data-[state=active]:shadow-studio-sm disabled:pointer-events-none disabled:opacity-40',
        className,
      )}
      {...props}
    >
      {icon && <span className="shrink-0">{icon}</span>}
      <span>{children}</span>
      {typeof count === 'number' && (
        <span className="ml-0.5 rounded-full bg-surface px-1.5 py-0.2 font-mono text-[10px] text-muted tabular-nums">
          {count}
        </span>
      )}
    </TabsPrimitive.Trigger>
  );
});

export const TabsContent = forwardRef<
  ElementRef<typeof TabsPrimitive.Content>,
  ComponentPropsWithoutRef<typeof TabsPrimitive.Content>
>(function TabsContent({ className, ...props }, ref) {
  return (
    <TabsPrimitive.Content
      ref={ref}
      className={cn('mt-3 focus:outline-none', className)}
      {...props}
    />
  );
});

export interface SegmentedOption<T extends string> {
  value: T;
  label: ReactNode;
  icon?: ReactNode;
  count?: number;
  disabled?: boolean;
  title?: string;
}

export interface SegmentedControlProps<T extends string> {
  value: T;
  onValueChange: (value: T) => void;
  options: Array<SegmentedOption<T>>;
  size?: 'xs' | 'sm' | 'md';
  fullWidth?: boolean;
  className?: string;
  ariaLabel?: string;
}

const SEGMENT_TRIGGER_SIZES = {
  xs: 'h-6 px-2 text-[11px] rounded-md gap-1',
  sm: 'h-7 px-2.5 text-xs rounded-lg gap-1.5',
  md: 'h-8 px-3 text-[12.5px] rounded-lg gap-1.5',
};

export function SegmentedControl<T extends string>({
  value,
  onValueChange,
  options,
  size = 'sm',
  fullWidth = false,
  className,
  ariaLabel,
}: SegmentedControlProps<T>) {
  const pillId = useId();

  return (
    <TabsPrimitive.Root
      value={value}
      onValueChange={(v) => onValueChange(v as T)}
      className={cn(fullWidth ? 'w-full' : 'inline-flex')}
    >
      <TabsPrimitive.List
        aria-label={ariaLabel}
        className={cn(
          'relative inline-flex items-center gap-0.5 rounded-xl border border-line bg-bg-subtle p-0.5',
          fullWidth && 'w-full',
          className,
        )}
      >
        {options.map((opt) => {
          const active = opt.value === value;
          return (
            <TabsPrimitive.Trigger
              key={opt.value}
              value={opt.value}
              disabled={opt.disabled}
              title={opt.title}
              className={cn(
                'relative z-10 inline-flex cursor-pointer items-center justify-center border border-transparent font-medium whitespace-nowrap text-muted transition-colors duration-140 select-none hover:text-ink data-[state=active]:text-ink disabled:pointer-events-none disabled:opacity-40',
                SEGMENT_TRIGGER_SIZES[size],
                fullWidth && 'flex-1',
              )}
            >
              {active && (
                <m.span
                  layoutId={`seg-pill-${pillId}`}
                  transition={springSnappy}
                  aria-hidden="true"
                  className="pointer-events-none absolute inset-0 -z-10 rounded-[inherit] border border-line-strong bg-raised shadow-studio-sm"
                />
              )}
              {opt.icon && <span className="shrink-0">{opt.icon}</span>}
              <span>{opt.label}</span>
              {typeof opt.count === 'number' && (
                <span className="rounded bg-surface/90 px-1 font-mono text-[10px] text-muted tabular-nums">
                  {opt.count}
                </span>
              )}
            </TabsPrimitive.Trigger>
          );
        })}
      </TabsPrimitive.List>
    </TabsPrimitive.Root>
  );
}
