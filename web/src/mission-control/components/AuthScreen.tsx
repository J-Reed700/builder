import { useState, type FormEvent } from 'react';
import { AlertCircle, KeyRound, Moon, Sun } from 'lucide-react';
import { Badge, BuildogMark, Button, CopyButton } from '../../components/ui';
import { createGatewayInvitation } from '../../lib/api';
import type { StudioTheme } from '../../lib/theme';

export interface AuthScreenProps {
  theme: StudioTheme;
  onToggleTheme: (origin?: { x: number; y: number }) => void;
  gatewayMode: boolean;
  gatewayStateText: string | null;
  gatewayPaused: boolean;
  pairingCommand: string | null;
  connecting: boolean;
  bannerError: string | null;
  onSetBannerError: (err: string | null) => void;
  onSetPairingCommand: (cmd: string | null) => void;
  onResumeGateway: () => void;
  onConnectWithToken: (token: string, remember: boolean) => Promise<void>;
}

export function AuthScreen({
  theme,
  onToggleTheme,
  gatewayMode,
  gatewayStateText,
  gatewayPaused,
  pairingCommand,
  connecting,
  bannerError,
  onSetBannerError,
  onSetPairingCommand,
  onResumeGateway,
  onConnectWithToken,
}: AuthScreenProps) {
  const [tokenInput, setTokenInput] = useState('');
  const [rememberChecked, setRememberChecked] = useState(true);

  return (
    <div className="launcher-stage-bg flex min-h-screen w-full flex-col items-center justify-center px-4 text-ink">
      <div className="w-full max-w-md rounded-2xl border border-line-strong bg-surface/95 p-6 shadow-studio-xl backdrop-blur-md">
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-3">
            <BuildogMark className="h-10 w-10 rounded-xl shadow-studio-sm" />
            <div>
              <div className="flex items-center gap-2">
                <span className="text-base font-semibold tracking-[-0.02em] text-ink">
                  buildog
                </span>
                <Badge variant="neutral" size="xs">
                  MISSION CONTROL
                </Badge>
              </div>
              <p className="m-0 mt-0.5 text-xs text-muted">
                {gatewayMode
                  ? 'Connect your computer'
                  : 'Connect to your workspace'}
              </p>
            </div>
          </div>

          <Button
            variant="ghost"
            size="icon-sm"
            onClick={(e) => onToggleTheme({ x: e.clientX, y: e.clientY })}
            aria-label="Switch theme"
          >
            {theme === 'dark' ? (
              <Sun className="h-4 w-4" />
            ) : (
              <Moon className="h-4 w-4" />
            )}
          </Button>
        </div>

        {gatewayMode ? (
          <section id="gateway-setup" className="mt-5 flex flex-col gap-3">
            <p id="gateway-state" className="m-0 text-xs text-ink-soft">
              {gatewayStateText || 'Buildog is waiting for a computer.'}
            </p>
            <Button
              id="create-invitation"
              variant="primary"
              shockwave
              onClick={async () => {
                onSetBannerError(null);
                try {
                  const inv = await createGatewayInvitation();
                  onSetPairingCommand(inv.command);
                } catch (err) {
                  onSetBannerError(
                    err instanceof Error
                      ? err.message
                      : 'Could not create a pairing command',
                  );
                }
              }}
            >
              Generate connect command
            </Button>
            {gatewayPaused && (
              <Button
                id="gateway-reconnect"
                variant="secondary"
                loading={connecting}
                onClick={onResumeGateway}
              >
                Connect again
              </Button>
            )}
            {pairingCommand && (
              <div id="invitation" className="flex flex-col gap-2">
                <span className="text-[11px] text-muted">
                  This command expires in 10 minutes
                </span>
                <pre
                  id="connect-command"
                  className="m-0 overflow-x-auto rounded-xl border border-line bg-code-bg p-3 font-mono text-xs text-ink"
                >
                  {pairingCommand}
                </pre>
                <CopyButton
                  text={pairingCommand}
                  label="Copy command"
                  className="self-start rounded-lg border border-line bg-raised px-2.5 py-1 text-xs"
                />
              </div>
            )}
          </section>
        ) : (
          <section id="login" className="mt-5">
            <form
              id="connect"
              className="flex flex-col gap-3.5"
              onSubmit={(e: FormEvent) => {
                e.preventDefault();
                const trimmed = tokenInput.trim();
                setTokenInput('');
                if (trimmed) {
                  void onConnectWithToken(trimmed, rememberChecked);
                }
              }}
            >
              <div>
                <label
                  htmlFor="token"
                  className="mb-1.5 block text-xs font-medium text-muted"
                >
                  Host access token
                </label>
                <div className="flex items-center gap-2 rounded-xl border border-line-strong bg-raised px-3 py-2 shadow-studio-sm focus-within:border-accent focus-within:ring-2 focus-within:ring-accent-ring">
                  <KeyRound className="h-4 w-4 shrink-0 text-muted" />
                  <input
                    id="token"
                    type="password"
                    required
                    autoComplete="off"
                    value={tokenInput}
                    onChange={(e) => setTokenInput(e.target.value)}
                    placeholder="Paste the token from your host"
                    className="w-full bg-transparent font-mono text-xs text-ink placeholder:text-faint focus:outline-none"
                  />
                </div>
              </div>

              <label className="flex cursor-pointer items-center gap-2 text-xs text-muted select-none">
                <input
                  id="remember"
                  type="checkbox"
                  checked={rememberChecked}
                  onChange={(e) => setRememberChecked(e.target.checked)}
                  className="accent-accent"
                />
                Remember this browser
              </label>

              <Button
                type="submit"
                variant="primary"
                size="md"
                shockwave
                loading={connecting}
                className="w-full justify-center"
              >
                Connect to workspace
              </Button>
            </form>
          </section>
        )}

        {bannerError && (
          <div
            id="error"
            role="alert"
            className="mt-3.5 flex items-start gap-2 rounded-xl border border-rose-line bg-rose-soft px-3 py-2 text-xs text-rose"
          >
            <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
            <span>{bannerError}</span>
          </div>
        )}
      </div>
    </div>
  );
}
