import { forwardRef, type ButtonHTMLAttributes, type ReactNode } from 'react';
import { Loader2 } from 'lucide-react';
import { cn } from './cn';
import { shortcutLabel } from '../../lib/shortcut';

export type ButtonVariant = 'primary' | 'secondary' | 'ghost' | 'danger' | 'outline';
export type ButtonSize = 'xs' | 'sm' | 'md' | 'lg' | 'icon' | 'icon-sm';

export interface ButtonProps extends ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: ButtonVariant;
  size?: ButtonSize;
  loading?: boolean;
  leftIcon?: ReactNode;
  rightIcon?: ReactNode;
  kbd?: string;
}

const VARIANT_CLASSES: Record<ButtonVariant, string> = {
  primary:
    'bg-accent text-accent-ink border-accent font-semibold shadow-studio-sm hover:bg-accent-hover hover:border-accent-hover active:translate-y-[0.5px]',
  secondary:
    'bg-raised text-ink border-line shadow-studio-sm hover:bg-hover hover:border-line-strong active:translate-y-[0.5px]',
  outline:
    'bg-surface/60 text-ink-soft border-line hover:bg-hover hover:text-ink hover:border-line-strong',
  ghost:
    'bg-transparent text-muted border-transparent hover:bg-hover hover:text-ink',
  danger:
    'bg-rose-soft text-rose border-rose-line font-medium hover:bg-rose/20 hover:border-rose',
};

const SIZE_CLASSES: Record<ButtonSize, string> = {
  xs: 'h-6 px-2 text-[11.5px] rounded-md gap-1',
  sm: 'h-7 px-2.5 text-xs rounded-lg gap-1.5',
  md: 'h-8 px-3 text-[13px] rounded-lg gap-1.5',
  lg: 'h-9 px-4 text-sm rounded-xl gap-2',
  icon: 'h-8 w-8 p-0 rounded-lg justify-center',
  'icon-sm': 'h-7 w-7 p-0 rounded-md justify-center',
};

export function Kbd({
  children,
  className,
}: {
  children: ReactNode;
  className?: string;
}) {
  return (
    <kbd
      className={cn(
        'inline-flex items-center justify-center rounded border border-line-strong bg-surface/80 px-1.5 py-0.5 font-mono text-[10.5px] leading-none font-medium text-muted tabular-nums select-none',
        className,
      )}
    >
      {typeof children === 'string' ? shortcutLabel(children) : children}
    </kbd>
  );
}

export const Button = forwardRef<HTMLButtonElement, ButtonProps>(function Button(
  {
    variant = 'secondary',
    size = 'md',
    loading = false,
    leftIcon,
    rightIcon,
    kbd,
    className,
    disabled,
    type = 'button',
    children,
    ...props
  },
  ref,
) {
  return (
    <button
      ref={ref}
      type={type}
      disabled={disabled || loading}
      className={cn(
        'inline-flex items-center border transition-all duration-150 select-none cursor-pointer disabled:opacity-45 disabled:pointer-events-none',
        VARIANT_CLASSES[variant],
        SIZE_CLASSES[size],
        className,
      )}
      {...props}
    >
      {loading ? (
        <Loader2 className="w-3.5 h-3.5 animate-spin shrink-0" />
      ) : (
        leftIcon && <span className="shrink-0 inline-flex">{leftIcon}</span>
      )}
      {children !== undefined && children !== null && (
        <span className="truncate">{children}</span>
      )}
      {rightIcon && !loading && (
        <span className="shrink-0 inline-flex">{rightIcon}</span>
      )}
      {kbd && (
        <Kbd
          className={cn(
            'ml-1',
            variant === 'primary' &&
              'border-black/20 bg-black/15 text-current opacity-85',
          )}
        >
          {kbd}
        </Kbd>
      )}
    </button>
  );
});
