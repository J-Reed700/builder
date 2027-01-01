import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  AlertTriangle,
  CheckCircle2,
  ClipboardCopy,
  FolderOpen,
  RefreshCw,
  Stethoscope,
  XCircle,
} from 'lucide-react';
import {
  Badge,
  Button,
  Modal,
  SegmentedControl,
  useToast,
} from '../components/ui';
import { getDiagnostics } from '../lib/api';
import { isDesktopPage, pageReveal } from '../lib/desktop';
import type { DiagnosticCheck } from '../lib/types';

const DEMO_CHECKS: DiagnosticCheck[] = [
  {
    name: 'configuration',
    status: 'pass',
    detail: 'Loaded ~/.config/buildog/config.toml cleanly (3 profiles valid).',
  },
  {
    name: 'workspace',
    status: 'pass',
    detail: 'Trusted repository root with clean git index and sandbox policy.',
  },
  {
    name: 'skills',
    status: 'pass',
    detail: 'Discovered 6 active workspace & builtin skills.',
  },
];

function isPassingStatus(status: string): boolean {
  const s = status.toLowerCase();
  return s === 'pass' || s === 'ok';
}

export interface DoctorStudioModalProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  demoMode?: boolean;
}

export function DoctorStudioModal({
  open,
  onOpenChange,
  demoMode = false,
}: DoctorStudioModalProps) {
  const { pushToast } = useToast();
  const [checks, setChecks] = useState<DiagnosticCheck[]>([]);
  const [loading, setLoading] = useState(false);
  const [filter, setFilter] = useState<'all' | 'issues'>('all');

  const loadChecks = useCallback(async () => {
    if (demoMode) {
      setChecks(DEMO_CHECKS);
      return;
    }
    setLoading(true);
    try {
      const res = await getDiagnostics();
      setChecks(res.checks ?? []);
    } catch (err) {
      pushToast({
        tone: 'error',
        title: 'Diagnostics check failed',
        description: err instanceof Error ? err.message : 'Request failed',
      });
    } finally {
      setLoading(false);
    }
  }, [demoMode, pushToast]);

  useEffect(() => {
    if (open) {
      void loadChecks();
    }
  }, [open, loadChecks]);

  const issueChecks = useMemo(
    () => checks.filter((c) => !isPassingStatus(c.status)),
    [checks],
  );
  const visible = filter === 'issues' ? issueChecks : checks;

  const handleCopyReport = async () => {
    const lines = [
      '# Buildog Studio — Host Diagnostics Report',
      '',
      ...checks.map(
        (c) => `- **${c.name}** [${c.status.toUpperCase()}]: ${c.detail}`,
      ),
    ];
    try {
      await navigator.clipboard.writeText(lines.join('\n'));
      pushToast({
        tone: 'success',
        title: 'Copied diagnostics report to clipboard',
      });
    } catch {
      pushToast({
        tone: 'warning',
        title: 'Clipboard unavailable in this browser context',
      });
    }
  };

  return (
    <Modal
      id="doctor-dialog"
      ariaLabel="Host diagnostics"
      open={open}
      onOpenChange={onOpenChange}
      size="lg"
      icon={<Stethoscope className="h-4 w-4" />}
      title="Host diagnostics"
      description="Static health checks across configuration, workspace policy, skills, and MCP servers."
      headerRight={
        <div className="flex items-center gap-1.5">
          {isDesktopPage() && (
            <Button
              variant="ghost"
              size="xs"
              leftIcon={<FolderOpen className="h-3.5 w-3.5" />}
              onClick={async () => {
                try {
                  await pageReveal(null);
                } catch (err) {
                  pushToast({
                    tone: 'error',
                    title: 'Could not reveal workspace',
                    description:
                      err instanceof Error ? err.message : 'Request failed',
                  });
                }
              }}
            >
              Reveal workspace
            </Button>
          )}
          <Button
            variant="secondary"
            size="xs"
            leftIcon={<ClipboardCopy className="h-3.5 w-3.5" />}
            onClick={() => void handleCopyReport()}
          >
            Copy report
          </Button>
          <Button
            variant="ghost"
            size="xs"
            leftIcon={<RefreshCw className="h-3.5 w-3.5" />}
            onClick={() => void loadChecks()}
          >
            Refresh
          </Button>
        </div>
      }
    >
      <div className="flex flex-col gap-3.5">
        <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-line bg-bg-subtle/65 px-3.5 py-2.5">
          <div className="flex items-center gap-2 text-xs font-semibold">
            {issueChecks.length === 0 ? (
              <>
                <CheckCircle2 className="h-4 w-4 text-green" />
                <span className="text-ink">
                  All {checks.length} host checks passed
                </span>
              </>
            ) : (
              <>
                <AlertTriangle className="h-4 w-4 text-amber" />
                <span className="text-ink">
                  {issueChecks.length}{' '}
                  {issueChecks.length === 1 ? 'issue' : 'issues'} detected across{' '}
                  {checks.length} checks
                </span>
              </>
            )}
          </div>

          <SegmentedControl<'all' | 'issues'>
            value={filter}
            onValueChange={setFilter}
            size="xs"
            options={[
              { value: 'all', label: 'All', count: checks.length },
              { value: 'issues', label: 'Issues', count: issueChecks.length },
            ]}
          />
        </div>

        <div id="doctor-body" className="flex flex-col gap-2">
          {loading ? (
            <div className="py-8 text-center text-xs text-muted">
              Running diagnostics…
            </div>
          ) : visible.length === 0 ? (
            <div className="rounded-xl border border-dashed border-line py-8 text-center text-xs text-muted">
              No diagnostic issues found.
            </div>
          ) : (
            visible.map((check) => {
              const pass = isPassingStatus(check.status);
              const fail = check.status.toLowerCase() === 'fail';
              return (
                <div
                  key={check.name}
                  className="card flex items-start justify-between gap-3 rounded-xl border border-line bg-bg-subtle/45 px-3.5 py-2.5"
                >
                  <div className="flex items-start gap-2.5">
                    {pass ? (
                      <CheckCircle2 className="mt-0.5 h-4 w-4 shrink-0 text-green" />
                    ) : fail ? (
                      <XCircle className="mt-0.5 h-4 w-4 shrink-0 text-rose" />
                    ) : (
                      <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-amber" />
                    )}
                    <div>
                      <div className="font-mono text-xs font-semibold text-ink">
                        {check.name}
                      </div>
                      <div className="mt-0.5 text-xs text-muted">
                        {check.detail}
                      </div>
                    </div>
                  </div>
                  <Badge
                    variant={pass ? 'success' : fail ? 'danger' : 'warning'}
                    size="xs"
                  >
                    {check.status}
                  </Badge>
                </div>
              );
            })
          )}
        </div>
      </div>
    </Modal>
  );
}
