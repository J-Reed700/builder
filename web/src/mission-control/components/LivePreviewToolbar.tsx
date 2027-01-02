import { type RefObject } from 'react';
import {
  AlertTriangle,
  ArrowLeft,
  ArrowRight,
  Camera,
  Code2,
  Maximize2,
  Monitor,
  MousePointerClick,
  RefreshCw,
  Send,
  Smartphone,
  Tablet,
  X,
} from 'lucide-react';
import {
  Badge,
  Button,
  Popover,
  PopoverContent,
  PopoverTrigger,
  Tooltip,
  useToast,
} from '../../components/ui';
import {
  pageHaptic,
  previewNavigate,
  previewOpen,
  previewOpenDevtools,
  previewPick,
  previewReload,
  previewSetViewport,
  previewSnapshot,
} from '../../lib/desktop';
import type { PreviewViewportPreset } from '../../lib/types';
import { useUiStore } from '../../stores/uiStore';

export interface LivePreviewToolbarProps {
  previewAddressRef: RefObject<HTMLInputElement | null>;
  onTogglePreview: () => void;
  onDesktopAction: (action: Promise<unknown>, fallback: string) => void;
  onSetBannerError: (err: string | null) => void;
  onAttachSnapshotDataUrl: (dataUrl: string) => void;
  onSendErrorsToAgent: (formattedPrompt: string) => void;
}

const VIEWPORT_OPTIONS: Array<{
  preset: PreviewViewportPreset;
  label: string;
  icon: typeof Monitor;
}> = [
  { preset: 'responsive', label: 'Responsive', icon: Maximize2 },
  { preset: 'desktop', label: 'Desktop (1280×800)', icon: Monitor },
  { preset: 'tablet', label: 'Tablet (768px)', icon: Tablet },
  { preset: 'mobile', label: 'Mobile (390px)', icon: Smartphone },
];

export function LivePreviewToolbar({
  previewAddressRef,
  onTogglePreview,
  onDesktopAction,
  onSetBannerError,
  onAttachSnapshotDataUrl,
  onSendErrorsToAgent,
}: LivePreviewToolbarProps) {
  const { pushToast } = useToast();
  const previewUrl = useUiStore((s) => s.previewUrl);
  const setPreviewUrl = useUiStore((s) => s.setPreviewUrl);
  const previewAddressInput = useUiStore((s) => s.previewAddressInput);
  const setPreviewAddressInput = useUiStore((s) => s.setPreviewAddressInput);
  const detectedPortUrls = useUiStore((s) => s.detectedPortUrls);
  const detectedServices = useUiStore((s) => s.detectedServices);
  const pickingElement = useUiStore((s) => s.pickingElement);
  const setPickingElement = useUiStore((s) => s.setPickingElement);
  const previewViewport = useUiStore((s) => s.previewViewport);
  const setPreviewViewport = useUiStore((s) => s.setPreviewViewport);
  const previewErrors = useUiStore((s) => s.previewErrors);
  const clearPreviewErrors = useUiStore((s) => s.clearPreviewErrors);

  const handleViewport = async (preset: PreviewViewportPreset) => {
    setPreviewViewport(preset);
    void pageHaptic('selection');
    await previewSetViewport(preset);
  };

  const handleSnapshot = async () => {
    const dataUrl = await previewSnapshot();
    if (!dataUrl) {
      pushToast({
        tone: 'warning',
        title: 'Screenshot unavailable',
        description: 'Open a live preview page to capture a snapshot.',
      });
      return;
    }
    onAttachSnapshotDataUrl(dataUrl);
    void pageHaptic('success');
    pushToast({
      tone: 'success',
      title: 'Attached preview screenshot to composer',
    });
  };

  const handleDispatchErrors = () => {
    if (previewErrors.length === 0) return;
    const lines = previewErrors.map((err) =>
      err.kind === 'console'
        ? `- [console.${err.level}] ${err.message}${err.stack ? ` (${err.stack.split('\n')[0]})` : ''} @ ${err.url}`
        : `- [HTTP ${err.status}] ${err.method} ${err.url}${err.message ? ` — ${err.message}` : ''}`,
    );
    const prompt = `Fix these runtime errors captured in Live Preview (${previewUrl || 'app'}):\n\n${lines.join('\n')}`;
    onSendErrorsToAgent(prompt);
    clearPreviewErrors();
  };

  return (
    <form
      id="app-preview"
      aria-label="App preview"
      className="flex flex-wrap items-center gap-1.5 rounded-xl border border-line-strong bg-bg-subtle px-2.5 py-2 shadow-studio-sm"
      onSubmit={async (e) => {
        e.preventDefault();
        try {
          const opened = await previewOpen(previewAddressInput);
          setPreviewUrl(opened);
          setPreviewAddressInput(
            opened.replace(/^http:\/\//, '').replace(/\/$/, ''),
          );
        } catch (err) {
          const msg = err instanceof Error ? err.message : 'Preview failed';
          onSetBannerError(msg);
          pushToast({
            tone: 'error',
            title: 'Preview failed',
            description: msg,
          });
        }
      }}
    >
      <Button
        variant="ghost"
        size="icon-sm"
        disabled={!previewUrl}
        onClick={() =>
          onDesktopAction(previewNavigate('back'), 'Could not go back')
        }
        aria-label="Preview Back"
      >
        <ArrowLeft className="h-3.5 w-3.5" />
      </Button>
      <Button
        variant="ghost"
        size="icon-sm"
        disabled={!previewUrl}
        onClick={() =>
          onDesktopAction(previewNavigate('forward'), 'Could not go forward')
        }
        aria-label="Preview Forward"
      >
        <ArrowRight className="h-3.5 w-3.5" />
      </Button>

      <input
        id="app-preview-address"
        ref={previewAddressRef}
        type="text"
        value={previewAddressInput}
        onChange={(e) => setPreviewAddressInput(e.target.value)}
        placeholder="localhost:3000"
        aria-label="Preview"
        className="h-7 min-w-[9rem] flex-1 rounded-lg border border-line bg-raised px-2.5 font-mono text-xs text-ink"
      />

      {!previewUrl ? (
        <Button id="app-preview-open" type="submit" size="xs">
          Open
        </Button>
      ) : (
        <>
          {previewAddressInput.trim() &&
            previewAddressInput.trim() !==
              previewUrl.replace(/^http:\/\//, '').replace(/\/$/, '') && (
              <Button
                id="app-preview-go"
                type="submit"
                variant="secondary"
                size="xs"
              >
                Go
              </Button>
            )}

          <Button
            id="app-preview-pick"
            variant={pickingElement ? 'primary' : 'secondary'}
            size="xs"
            aria-pressed={pickingElement}
            leftIcon={<MousePointerClick className="h-3 w-3" />}
            onClick={async () => {
              const next = !pickingElement;
              try {
                await previewPick(next);
                setPickingElement(next);
              } catch (err) {
                onSetBannerError(
                  err instanceof Error
                    ? err.message
                    : 'Could not pick an element',
                );
              }
            }}
          >
            {pickingElement ? 'Click element…' : 'Pick'}
          </Button>

          {/* Device Viewport Presets */}
          <div className="flex items-center rounded-lg border border-line bg-surface p-0.5">
            {VIEWPORT_OPTIONS.map(({ preset, label, icon: Icon }) => (
              <Tooltip key={preset} content={label}>
                <button
                  type="button"
                  aria-label={label}
                  aria-pressed={previewViewport === preset}
                  onClick={() => void handleViewport(preset)}
                  className={
                    previewViewport === preset
                      ? 'inline-flex h-5.5 w-6 cursor-pointer items-center justify-center rounded-md bg-raised text-accent shadow-studio-sm'
                      : 'inline-flex h-5.5 w-6 cursor-pointer items-center justify-center rounded-md text-muted hover:text-ink'
                  }
                >
                  <Icon className="h-3 w-3" />
                </button>
              </Tooltip>
            ))}
          </div>

          <Tooltip content="Attach screenshot to composer">
            <Button
              id="app-preview-snapshot"
              variant="ghost"
              size="icon-sm"
              aria-label="Screenshot preview"
              onClick={() => void handleSnapshot()}
            >
              <Camera className="h-3.5 w-3.5" />
            </Button>
          </Tooltip>

          <Tooltip content="Open DevTools">
            <Button
              id="app-preview-devtools"
              variant="ghost"
              size="icon-sm"
              aria-label="Open preview DevTools"
              onClick={() => void previewOpenDevtools()}
            >
              <Code2 className="h-3.5 w-3.5" />
            </Button>
          </Tooltip>

          <Tooltip content="Reload preview">
            <Button
              id="app-preview-reload"
              variant="ghost"
              size="icon-sm"
              aria-label="Reload"
              onClick={() =>
                onDesktopAction(previewReload(), 'Could not reload the preview')
              }
            >
              <RefreshCw className="h-3.5 w-3.5" />
            </Button>
          </Tooltip>

          {/* Live Console & Network Errors Pill */}
          {previewErrors.length > 0 && (
            <Popover>
              <PopoverTrigger asChild>
                <button
                  id="app-preview-errors"
                  type="button"
                  className="inline-flex h-6.5 cursor-pointer items-center gap-1 rounded-lg border border-rose-line bg-rose-soft px-2 text-[11px] font-semibold text-rose"
                >
                  <AlertTriangle className="h-3 w-3" />
                  <span className="tabular-nums">{previewErrors.length}</span>
                </button>
              </PopoverTrigger>
              <PopoverContent
                align="end"
                className="flex w-80 flex-col gap-2 p-2.5"
              >
                <div className="flex items-center justify-between text-xs font-semibold text-ink">
                  <span>Captured Preview Errors ({previewErrors.length})</span>
                  <button
                    type="button"
                    onClick={clearPreviewErrors}
                    className="cursor-pointer text-[11px] font-normal text-muted hover:text-ink"
                  >
                    Clear
                  </button>
                </div>
                <div className="flex max-h-48 flex-col gap-1 overflow-y-auto">
                  {previewErrors.slice(-10).map((err) => (
                    <div
                      key={err.id}
                      className="rounded-lg border border-line bg-bg-subtle px-2 py-1.5 font-mono text-[11px] text-rose"
                    >
                      {err.kind === 'console'
                        ? `[${err.level}] ${err.message}`
                        : `[${err.status}] ${err.method} ${err.url}`}
                    </div>
                  ))}
                </div>
                <Button
                  variant="primary"
                  size="xs"
                  leftIcon={<Send className="h-3 w-3" />}
                  className="w-full justify-center"
                  onClick={handleDispatchErrors}
                >
                  Send errors to agent
                </Button>
              </PopoverContent>
            </Popover>
          )}
        </>
      )}

      {detectedPortUrls.map((url) => {
        const svc = detectedServices.find((s) => s.url === url);
        const shortLabel = svc?.title
          ? `${svc.title} (:${svc.port})`
          : url.replace(/^https?:\/\//, '');
        return (
          <button
            key={url}
            type="button"
            onClick={async () => {
              setPreviewAddressInput(url.replace(/^https?:\/\//, ''));
              try {
                setPreviewUrl(await previewOpen(url));
              } catch (err) {
                onSetBannerError(
                  err instanceof Error ? err.message : 'Preview failed',
                );
              }
            }}
            className="inline-flex cursor-pointer items-center gap-1 rounded-full border border-green-line bg-green-soft px-2 py-0.5 font-mono text-[10.5px] text-green"
          >
            <span className="h-1.5 w-1.5 rounded-full bg-green" />
            {shortLabel}
          </button>
        );
      })}

      <Badge variant="neutral" size="xs" className="hidden" />

      <Button
        id="app-preview-close"
        variant="ghost"
        size="icon-sm"
        aria-label="Close preview"
        onClick={onTogglePreview}
      >
        <X className="h-3.5 w-3.5" />
      </Button>
    </form>
  );
}
