import {
  forwardRef,
  useState,
  type ButtonHTMLAttributes,
  type MouseEvent,
  type ReactNode,
} from 'react';
import { Loader2 } from 'lucide-react';
import { cn } from './cn';

export type ButtonVariant =
  | 'primary'
  | 'secondary'
  | 'ghost'
  | 'danger'
  | 'outline';
export type ButtonSize = 'xs' | 'sm' | 'md' | 'lg' | 'icon' | 'icon-sm';

export interface ButtonProps extends ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: ButtonVariant;
  size?: ButtonSize;
  loading?: boolean;
  leftIcon?: ReactNode;
  rightIcon?: ReactNode;
  kbd?: string;
  /** Emits a crisp 220ms radial shockwave confirm ring on click. */
  shockwave?: boolean;
}

const VARIANT_CLASSES: Record<ButtonVariant, string> = {
  primary:
    'bg-accent text-accent-ink border-accent font-semibold shadow-studio-sm hover:bg-accent-hover hover:border-accent-hover active:scale-[0.97]',
  secondary:
    'bg-raised text-ink border-line shadow-studio-sm hover:bg-hover hover:border-line-strong active:scale-[0.97]',
  outline:
    'bg-surface/70 text-ink-soft border-line hover:bg-hover hover:text-ink hover:border-line-strong active:scale-[0.97]',
  ghost:
    'bg-transparent text-muted border-transparent hover:bg-hover hover:text-ink active:scale-[0.97]',
  danger:
    'bg-rose-soft text-rose border-rose-line font-medium hover:bg-rose/20 hover:border-rose active:scale-[0.97]',
};

const SIZE_CLASSES: Record<ButtonSize, string> = {
  xs: 'h-6.5 px-2 text-[11.5px] rounded-md gap-1',
  sm: 'h-7.5 px-2.5 text-xs rounded-lg gap-1.5',
  md: 'h-8.5 px-3 text-[13px] rounded-lg gap-1.5',
  lg: 'h-9.5 px-4 text-sm rounded-xl gap-2',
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
        'inline-flex items-center justify-center rounded border border-line-strong bg-raised/90 px-1.5 py-0.5 font-mono text-[10.5px] leading-none font-medium text-muted tabular-nums select-none',
        className,
      )}
    >
      {children}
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
    shockwave = false,
    className,
    disabled,
    type = 'button',
    onClick,
    children,
    ...props
  },
  ref,
) {
  const [pulseKey, setPulseKey] = useState(0);

  const handleClick = (e: MouseEvent<HTMLButtonElement>) => {
    if (shockwave) {
      setPulseKey((k) => k + 1);
    }
    onClick?.(e);
  };

  return (
    <button
      ref={ref}
      type={type}
      disabled={disabled || loading}
      onClick={handleClick}
      className={cn(
        'relative inline-flex items-center border transition-[background-color,border-color,color,transform,box-shadow] duration-140 select-none cursor-pointer disabled:opacity-45 disabled:pointer-events-none',
        VARIANT_CLASSES[variant],
        SIZE_CLASSES[size],
        className,
      )}
      {...props}
    >
      {shockwave && pulseKey > 0 && (
        <span key={pulseKey} aria-hidden="true" className="studio-shockwave-ring" />
      )}
      {loading ? (
        <Loader2 className="h-3.5 w-3.5 shrink-0 animate-spin" />
      ) : (
        leftIcon && <span className="inline-flex shrink-0">{leftIcon}</span>
      )}
      {children !== undefined && children !== null && (
        <span className="truncate">{children}</span>
      )}
      {rightIcon && !loading && (
        <span className="inline-flex shrink-0">{rightIcon}</span>
      )}
      {kbd && (
        <Kbd
          className={cn(
            'ml-1',
            variant === 'primary' && 'studio-primary-kbd',
          )}
        >
          {kbd}
        </Kbd>
      )}
    </button>
  );
});
