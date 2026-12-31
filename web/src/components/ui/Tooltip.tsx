import type { ReactNode } from 'react';
import * as TooltipPrimitive from '@radix-ui/react-tooltip';
import { Kbd } from './Button';
import { cn } from './cn';

export function TooltipProvider({
  children,
  delayDuration = 220,
}: {
  children: ReactNode;
  delayDuration?: number;
}) {
  return (
    <TooltipPrimitive.Provider delayDuration={delayDuration}>
      {children}
    </TooltipPrimitive.Provider>
  );
}

export interface TooltipProps {
  content: ReactNode;
  kbd?: string;
  side?: 'top' | 'right' | 'bottom' | 'left';
  align?: 'start' | 'center' | 'end';
  children: ReactNode;
  disabled?: boolean;
}

export function Tooltip({
  content,
  kbd,
  side = 'bottom',
  align = 'center',
  children,
  disabled = false,
}: TooltipProps) {
  if (disabled || (!content && !kbd)) {
    return <>{children}</>;
  }

  return (
    <TooltipPrimitive.Root>
      <TooltipPrimitive.Trigger asChild>{children}</TooltipPrimitive.Trigger>
      <TooltipPrimitive.Portal>
        <TooltipPrimitive.Content
          side={side}
          align={align}
          sideOffset={6}
          className={cn(
            'studio-popover-content z-50 inline-flex items-center gap-2 rounded-lg border border-line-strong bg-surface px-2.5 py-1.5 text-xs font-medium text-ink shadow-studio-md select-none',
          )}
        >
          <span>{content}</span>
          {kbd && <Kbd>{kbd}</Kbd>}
        </TooltipPrimitive.Content>
      </TooltipPrimitive.Portal>
    </TooltipPrimitive.Root>
  );
}
