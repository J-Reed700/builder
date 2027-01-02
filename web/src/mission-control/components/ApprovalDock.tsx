import { Check, ShieldAlert } from 'lucide-react';
import { Button } from '../../components/ui';
import { playStudioSound } from '../../engine/soundscape';
import { pageHaptic } from '../../lib/desktop';
import type {
  ApprovalRequest,
  McpAppApprovalView,
  SubagentApprovalView,
} from '../../lib/types';

export interface ApprovalDockProps {
  approval: ApprovalRequest | SubagentApprovalView | McpAppApprovalView;
  desktop: boolean;
  answering: boolean;
  onDecide: (allow: boolean, scope?: 'once' | 'grant') => void;
}

export function ApprovalDock({
  approval,
  desktop,
  answering,
  onDecide,
}: ApprovalDockProps) {
  return (
    <section
      id="approval"
      className="mx-auto mb-2 w-full max-w-3xl px-4 sm:px-7"
    >
      <div className="rounded-2xl border border-amber-line bg-surface p-4 shadow-studio-xl">
        <div className="flex items-center gap-2 text-[11px] font-semibold tracking-wider text-amber uppercase">
          <ShieldAlert className="h-4 w-4" />
          <span>Your approval is required</span>
        </div>
        <h2 className="m-0 mt-1 text-sm font-semibold text-ink">
          {desktop ? 'Allow this action?' : 'Allow this action on your host?'}
        </h2>
        <pre
          id="action"
          className="m-0 mt-2 overflow-x-auto rounded-xl border border-line bg-code-bg p-3 font-mono text-xs whitespace-pre-wrap text-ink [overflow-wrap:anywhere]"
        >
          {approval.description}
        </pre>
        <div className="mt-3 flex flex-wrap items-center justify-end gap-2">
          <Button
            id="deny"
            variant="danger"
            size="sm"
            disabled={answering}
            onClick={() => {
              void pageHaptic('selection');
              playStudioSound('error');
              onDecide(false);
            }}
          >
            Deny
          </Button>
          {'grant' in approval && approval.grant && (
            <Button
              id="allow-grant"
              variant="secondary"
              size="sm"
              shockwave
              disabled={answering}
              onClick={() => {
                void pageHaptic('impact');
                playStudioSound('confirm');
                onDecide(true, 'grant');
              }}
            >
              {`Allow ${approval.grant.label} for this chat`}
            </Button>
          )}
          <Button
            id="allow"
            variant="primary"
            size="sm"
            shockwave
            disabled={answering}
            leftIcon={<Check className="h-3.5 w-3.5" />}
            onClick={() => {
              void pageHaptic('impact');
              playStudioSound('confirm');
              onDecide(true, 'once');
            }}
          >
            Allow once
          </Button>
        </div>
      </div>
    </section>
  );
}
