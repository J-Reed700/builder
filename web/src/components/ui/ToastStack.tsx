import {
  createContext,
  useCallback,
  useContext,
  useMemo,
  useState,
  type ReactNode,
} from 'react';
import {
  AlertCircle,
  AlertTriangle,
  CheckCircle2,
  Info,
  X,
} from 'lucide-react';
import { cn } from './cn';

export type ToastTone = 'info' | 'success' | 'warning' | 'error';

export interface ToastItem {
  id: string;
  title: string;
  description?: string;
  tone: ToastTone;
}

interface ToastContextValue {
  toasts: ToastItem[];
  pushToast: (toast: Omit<ToastItem, 'id'> & { durationMs?: number }) => void;
  dismissToast: (id: string) => void;
}

const ToastContext = createContext<ToastContextValue | null>(null);

export function ToastProvider({ children }: { children: ReactNode }) {
  const [toasts, setToasts] = useState<ToastItem[]>([]);

  const dismissToast = useCallback((id: string) => {
    setToasts((prev) => prev.filter((item) => item.id !== id));
  }, []);

  const pushToast = useCallback(
    (input: Omit<ToastItem, 'id'> & { durationMs?: number }) => {
      const id = `${Date.now()}-${Math.random().toString(36).slice(2, 7)}`;
      const item: ToastItem = {
        id,
        title: input.title,
        description: input.description,
        tone: input.tone,
      };
      setToasts((prev) => [...prev.slice(-4), item]);
      const timeout = input.durationMs ?? (input.tone === 'error' ? 6500 : 3800);
      if (timeout > 0) {
        setTimeout(() => dismissToast(id), timeout);
      }
    },
    [dismissToast],
  );

  const value = useMemo(
    () => ({ toasts, pushToast, dismissToast }),
    [toasts, pushToast, dismissToast],
  );

  return (
    <ToastContext.Provider value={value}>
      {children}
      <ToastStack toasts={toasts} onDismiss={dismissToast} />
    </ToastContext.Provider>
  );
}

export function useToast() {
  const ctx = useContext(ToastContext);
  if (!ctx) {
    throw new Error('useToast must be used within a ToastProvider');
  }
  return ctx;
}

const TONE_ICONS: Record<ToastTone, ReactNode> = {
  info: <Info className="h-4 w-4 text-cyan shrink-0" />,
  success: <CheckCircle2 className="h-4 w-4 text-green shrink-0" />,
  warning: <AlertTriangle className="h-4 w-4 text-amber shrink-0" />,
  error: <AlertCircle className="h-4 w-4 text-rose shrink-0" />,
};

const TONE_BORDERS: Record<ToastTone, string> = {
  info: 'border-cyan-line',
  success: 'border-green-line',
  warning: 'border-amber-line',
  error: 'border-rose-line',
};

export function ToastStack({
  toasts,
  onDismiss,
}: {
  toasts: ToastItem[];
  onDismiss: (id: string) => void;
}) {
  if (toasts.length === 0) return null;

  return (
    // At the top, since the composer and its Send button are at the bottom.
    <div
      aria-live="polite"
      className="pointer-events-none fixed inset-x-4 top-14 z-[70] mx-auto flex max-w-sm flex-col gap-2"
    >
      {toasts.map((toast) => (
        <div
          key={toast.id}
          role={toast.tone === 'error' ? 'alert' : 'status'}
          className={cn(
            'studio-toast pointer-events-auto flex items-start gap-2.5 rounded-xl border bg-surface/95 px-3.5 py-2.5 text-ink shadow-studio-xl backdrop-blur-md',
            TONE_BORDERS[toast.tone],
          )}
        >
          <span className="mt-0.5">{TONE_ICONS[toast.tone]}</span>
          <div className="min-w-0 flex-1">
            <div className="text-xs font-semibold text-ink">{toast.title}</div>
            {toast.description && (
              <div className="mt-0.5 text-[11.5px] text-muted break-words">
                {toast.description}
              </div>
            )}
          </div>
          <button
            type="button"
            onClick={() => onDismiss(toast.id)}
            aria-label="Dismiss notification"
            className="inline-flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded-md text-muted transition-colors hover:bg-hover hover:text-ink"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      ))}
    </div>
  );
}
