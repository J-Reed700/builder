import type { ReactNode } from 'react';
import * as DialogPrimitive from '@radix-ui/react-dialog';
import { X } from 'lucide-react';
import { cn } from './cn';

export type ModalSize = 'sm' | 'md' | 'lg' | 'xl' | '2xl';

const MODAL_WIDTHS: Record<ModalSize, string> = {
  sm: 'max-w-md',
  md: 'max-w-lg',
  lg: 'max-w-2xl',
  xl: 'max-w-3xl',
  '2xl': 'max-w-4xl',
};

export interface ModalProps {
  id?: string;
  ariaLabel?: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title?: ReactNode;
  description?: ReactNode;
  icon?: ReactNode;
  headerRight?: ReactNode;
  footer?: ReactNode;
  size?: ModalSize;
  hideHeader?: boolean;
  bodyClassName?: string;
  contentClassName?: string;
  children: ReactNode;
}

export function Modal({
  id,
  ariaLabel,
  open,
  onOpenChange,
  title,
  description,
  icon,
  headerRight,
  footer,
  size = 'lg',
  hideHeader = false,
  bodyClassName,
  contentClassName,
  children,
}: ModalProps) {
  return (
    <DialogPrimitive.Root open={open} onOpenChange={onOpenChange}>
      <DialogPrimitive.Portal>
        <DialogPrimitive.Overlay className="studio-overlay fixed inset-0 z-50 bg-backdrop backdrop-blur-[6px]" />
        <DialogPrimitive.Content
          id={id}
          aria-label={ariaLabel}
          aria-describedby={undefined}
          className={cn(
            'studio-dialog-content fixed top-1/2 left-1/2 z-50 flex max-h-[86vh] w-[calc(100vw-2rem)] -translate-x-1/2 -translate-y-1/2 flex-col overflow-hidden rounded-2xl border border-line-strong bg-surface text-ink shadow-studio-xl focus:outline-none',
            MODAL_WIDTHS[size],
            contentClassName,
          )}
        >
          {hideHeader ? (
            <DialogPrimitive.Title className="sr-only">
              {ariaLabel ?? (typeof title === 'string' ? title : 'Studio Dialog')}
            </DialogPrimitive.Title>
          ) : (
            <div className="sticky top-0 z-10 flex shrink-0 items-start justify-between gap-4 border-b border-line bg-surface/95 px-5 py-3.5 backdrop-blur-sm">
              <div className="flex min-w-0 items-start gap-3">
                {icon && (
                  <div className="mt-0.5 flex h-8 w-8 shrink-0 items-center justify-center rounded-lg border border-line-strong bg-raised text-accent shadow-studio-sm">
                    {icon}
                  </div>
                )}
                <div className="min-w-0">
                  <DialogPrimitive.Title className="truncate text-[15px] font-semibold tracking-[-0.015em] text-ink">
                    {title}
                  </DialogPrimitive.Title>
                  {description && (
                    <DialogPrimitive.Description className="mt-0.5 text-xs text-muted">
                      {description}
                    </DialogPrimitive.Description>
                  )}
                </div>
              </div>

              <div className="flex shrink-0 items-center gap-2">
                {headerRight}
                <DialogPrimitive.Close
                  aria-label="Close"
                  className="inline-flex h-7 w-7 cursor-pointer items-center justify-center rounded-lg border border-transparent text-muted transition-colors hover:border-line hover:bg-hover hover:text-ink"
                >
                  <X className="h-4 w-4" />
                </DialogPrimitive.Close>
              </div>
            </div>
          )}

          <div
            className={cn(
              'studio-scroll-fade min-h-0 flex-1 overflow-y-auto px-5 py-4',
              bodyClassName,
            )}
          >
            {children}
          </div>

          {footer && (
            <div className="sticky bottom-0 z-10 flex shrink-0 items-center justify-between gap-3 border-t border-line bg-surface/95 px-5 py-3 backdrop-blur-sm">
              {footer}
            </div>
          )}
        </DialogPrimitive.Content>
      </DialogPrimitive.Portal>
    </DialogPrimitive.Root>
  );
}
