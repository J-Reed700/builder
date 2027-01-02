import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  Brain,
  Edit3,
  Pin,
  Plus,
  Search,
  Sparkles,
  Trash2,
} from 'lucide-react';
import {
  Badge,
  Button,
  Modal,
  SegmentedControl,
  Switch,
  formatRelativeTime,
  useToast,
} from '../components/ui';
import { getMemories, mutateMemory } from '../lib/api';
import type {
  MemoryConsolidateReport,
  MemoryItem,
  MemoryKind,
  MemoryStaleRemovalReport,
} from '../lib/types';

type MemoryFilter = 'all' | 'finding' | 'preference' | 'pinned' | 'stale';

function pluralNotes(count: number): string {
  return `${count} ${count === 1 ? 'note' : 'notes'}`;
}

function pluralStale(count: number): string {
  return `${count} stale ${count === 1 ? 'note' : 'notes'}`;
}

function keptStaleLine(
  reasons: Array<[number | undefined, string]>,
  advice: string,
): string[] {
  const active = reasons.filter(
    (entry): entry is [number, string] =>
      typeof entry[0] === 'number' && entry[0] > 0,
  );
  if (active.length === 0) return [];
  const total = active.reduce((sum, [count]) => sum + count, 0);
  const breakdown = active
    .map(([count, reason]) => `${count} ${reason}`)
    .join(', ');
  return [`Kept ${total} stale: ${breakdown}. ${advice}`];
}

export function formatConsolidationSummary(
  report: MemoryConsolidateReport,
): string {
  if (typeof report.scanned === 'number') {
    const removed = [
      [report.merged_duplicates, 'merged into a near-duplicate'],
      [report.pruned_stale, 'expired'],
      [report.pruned_capacity, 'over the project limit'],
    ].filter(
      (entry): entry is [number, string] =>
        typeof entry[0] === 'number' && entry[0] > 0,
    );
    const totalRemoved = removed.reduce((sum, [count]) => sum + count, 0);
    const firstLine = `Checked ${pluralNotes(report.scanned)}. ${
      totalRemoved > 0
        ? `Removed ${totalRemoved}: ${removed
            .map(([count, reason]) => `${count} ${reason}`)
            .join(', ')}.`
        : 'Nothing to remove.'
    }`;
    const fileTtl = report.stale_file_ttl_days ?? 7;
    const unverifiedTtl = report.stale_ttl_days ?? 30;
    const kept = keptStaleLine(
      [
        [
          report.kept_stale_changed,
          `whose source changed less than ${fileTtl} days ago`,
        ],
        [
          report.kept_stale_unverifiable,
          `that can't be checked (removed after ${unverifiedTtl} days unconfirmed)`,
        ],
        [report.kept_stale_protected, 'pinned or protected'],
      ],
      'To remove them sooner, use Remove stale notes, or Forget for one.',
    );
    return [firstLine, ...kept].join('\n');
  }
  if (typeof report.summary === 'string' && report.summary) {
    return report.summary;
  }
  return `Consolidated notes (merged: ${report.merged ?? 0}, pruned: ${report.pruned ?? 0}).`;
}

export function formatStaleRemovalSummary(
  report: Partial<MemoryStaleRemovalReport>,
): string {
  const removedCount = report.removed ?? 0;
  const firstLine =
    removedCount > 0
      ? `Removed ${pluralStale(removedCount)}.`
      : 'Nothing to remove.';
  const kept = keptStaleLine(
    [
      [
        report.kept_unreadable,
        "whose source can't be read right now, which may be temporary",
      ],
      [report.kept_protected, 'pinned or protected'],
      [report.kept_changed, 'edited or pinned in the meantime'],
    ],
    'Use Forget to remove one anyway.',
  );
  return [firstLine, ...kept].join('\n');
}

function formatConfidence(confidence: number): {
  label: string;
  variant: 'success' | 'cyan' | 'warning';
} {
  const pct = Math.round(confidence <= 1 ? confidence * 100 : confidence);
  if (pct >= 80) {
    return { label: `High confidence (${pct}%)`, variant: 'success' };
  }
  if (pct >= 55) {
    return { label: `Medium confidence (${pct}%)`, variant: 'cyan' };
  }
  return { label: `Low confidence (${pct}%)`, variant: 'warning' };
}

const DEMO_MEMORIES: MemoryItem[] = [
  {
    key: 'architecture.inward-dependency-rule',
    kind: 'finding',
    text: 'crates/builder-core and crates/builder-remote-protocol have zero workspace dependencies; builder-app never depends on terminal or axum.',
    pinned: true,
    evidence: 'verified_test',
    confidence: 0.96,
    created_at: new Date(Date.now() - 86400 * 1000 * 2).toISOString(),
    stale: false,
  },
  {
    key: 'frontend.server-first-models',
    kind: 'preference',
    text: 'Always populate model comboboxes from live server /api/models discovery first; only fall back to config.toml when the server reports nothing.',
    pinned: true,
    evidence: 'user_note',
    confidence: 0.92,
    created_at: new Date(Date.now() - 3600 * 1000 * 5).toISOString(),
    stale: false,
  },
];

export interface MemoryStudioModalProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  workspace?: string | null;
  readOnlyHost?: boolean;
  demoMode?: boolean;
}

export function MemoryStudioModal({
  open,
  onOpenChange,
  workspace,
  readOnlyHost = false,
  demoMode = false,
}: MemoryStudioModalProps) {
  const { pushToast } = useToast();
  const [memories, setMemories] = useState<MemoryItem[]>([]);
  const [loading, setLoading] = useState(false);
  const [searchQuery, setSearchQuery] = useState('');
  const [filter, setFilter] = useState<MemoryFilter>('all');

  const [formOpen, setFormOpen] = useState(false);
  const [editingKey, setEditingKey] = useState<string | null>(null);
  const [keyInput, setKeyInput] = useState('');
  const [kindInput, setKindInput] = useState<MemoryKind>('preference');
  const [textInput, setTextInput] = useState('');
  const [pinnedInput, setPinnedInput] = useState(false);
  const [saving, setSaving] = useState(false);

  const [consolidating, setConsolidating] = useState(false);
  const [removingStale, setRemovingStale] = useState(false);
  const [removableStale, setRemovableStale] = useState(0);
  const [confirmRemoveStaleCount, setConfirmRemoveStaleCount] = useState<
    number | null
  >(null);
  const [statusBanner, setStatusBanner] = useState<{
    tone: 'success' | 'refused';
    text: string;
  } | null>(null);
  const [confirmForgetKey, setConfirmForgetKey] = useState<string | null>(null);
  const searchSeqRef = useRef(0);
  const activeAbortRef = useRef<AbortController | null>(null);

  const loadMemories = useCallback(
    async (queryText?: string, signal?: AbortSignal) => {
      const seq = ++searchSeqRef.current;
      if (demoMode) {
        setMemories((prev) => {
          const next = prev.length > 0 ? prev : DEMO_MEMORIES;
          const nextRemovable = next.filter((m) => m.stale && !m.pinned).length;
          setRemovableStale(nextRemovable);
          setConfirmRemoveStaleCount((asked) =>
            asked !== null && asked !== nextRemovable ? null : asked,
          );
          return next;
        });
        return;
      }
      setLoading(true);
      try {
        const res = await getMemories({
          workspace,
          query: queryText?.trim() || undefined,
          signal,
        });
        if (searchSeqRef.current !== seq || signal?.aborted) return;
        const nextMemories = res.memories ?? [];
        const nextRemovable =
          typeof res.removable_stale === 'number' ? res.removable_stale : 0;
        setMemories(nextMemories);
        setRemovableStale(nextRemovable);
        setConfirmRemoveStaleCount((asked) =>
          asked !== null && asked !== nextRemovable ? null : asked,
        );
      } catch (err) {
        if (
          searchSeqRef.current !== seq ||
          signal?.aborted ||
          (err instanceof DOMException && err.name === 'AbortError')
        ) {
          return;
        }
        setRemovableStale(0);
        setConfirmRemoveStaleCount(null);
        pushToast({
          tone: 'error',
          title: 'Could not load project memories',
          description: err instanceof Error ? err.message : 'Request failed',
        });
      } finally {
        if (searchSeqRef.current === seq) {
          setLoading(false);
        }
      }
    },
    [demoMode, workspace, pushToast],
  );

  useEffect(() => {
    if (!open) {
      activeAbortRef.current?.abort();
      activeAbortRef.current = null;
      setFormOpen(false);
      setEditingKey(null);
      setConfirmForgetKey(null);
      setConfirmRemoveStaleCount(null);
      return;
    }
    setStatusBanner(null);
    setConfirmRemoveStaleCount(null);
    setConfirmForgetKey(null);
  }, [open]);

  useEffect(() => {
    if (!open) return;
    const controller = new AbortController();
    activeAbortRef.current?.abort();
    activeAbortRef.current = controller;
    const timer = setTimeout(
      () => {
        void loadMemories(searchQuery, controller.signal);
      },
      searchQuery ? 160 : 0,
    );
    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  }, [open, searchQuery, loadMemories]);

  const counts = useMemo(
    () => ({
      all: memories.length,
      finding: memories.filter((m) => m.kind === 'finding').length,
      preference: memories.filter((m) => m.kind === 'preference').length,
      pinned: memories.filter((m) => m.pinned).length,
      stale: memories.filter((m) => m.stale).length,
    }),
    [memories],
  );

  const visibleMemories = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    return memories.filter((m) => {
      if (filter === 'finding' && m.kind !== 'finding') return false;
      if (filter === 'preference' && m.kind !== 'preference') return false;
      if (filter === 'pinned' && !m.pinned) return false;
      if (filter === 'stale' && !m.stale) return false;
      if (demoMode && q) {
        return (
          m.key.toLowerCase().includes(q) || m.text.toLowerCase().includes(q)
        );
      }
      return true;
    });
  }, [memories, filter, searchQuery, demoMode]);

  const openCreateForm = () => {
    setEditingKey(null);
    setKeyInput('');
    setKindInput('preference');
    setTextInput('');
    setPinnedInput(false);
    setFormOpen(true);
  };

  const openEditForm = (item: MemoryItem) => {
    setEditingKey(item.key);
    setKeyInput(item.key);
    setKindInput(item.kind);
    setTextInput(item.text);
    setPinnedInput(item.pinned);
    setFormOpen(true);
  };

  const handleSaveMemory = async () => {
    const cleanKey = (editingKey ?? keyInput).trim();
    const cleanText = textInput.trim();
    if (!cleanKey || !cleanText) return;

    setSaving(true);
    try {
      if (demoMode) {
        const entry: MemoryItem = {
          key: cleanKey,
          kind: kindInput,
          text: cleanText,
          pinned: pinnedInput,
          evidence: 'user_note',
          confidence: 0.95,
          created_at: new Date().toISOString(),
          stale: false,
        };
        setMemories((prev) =>
          editingKey
            ? prev.map((m) => (m.key === editingKey ? entry : m))
            : [entry, ...prev.filter((m) => m.key !== cleanKey)],
        );
      } else {
        await mutateMemory({
          action: editingKey ? 'edit' : 'remember',
          key: cleanKey,
          kind: kindInput,
          text: cleanText,
          pinned: pinnedInput,
          workspace,
        });
        await loadMemories(searchQuery);
      }
      setFormOpen(false);
      setEditingKey(null);
    } catch (err) {
      pushToast({
        tone: 'error',
        title: 'Could not save memory',
        description: err instanceof Error ? err.message : 'Request failed',
      });
    } finally {
      setSaving(false);
    }
  };

  const handleTogglePin = async (item: MemoryItem) => {
    const nextPinned = !item.pinned;
    // Optimistic UI update for instant tactile responsiveness
    setMemories((prev) =>
      prev.map((m) => (m.key === item.key ? { ...m, pinned: nextPinned } : m)),
    );
    if (demoMode) return;
    try {
      await mutateMemory({
        action: nextPinned ? 'pin' : 'unpin',
        key: item.key,
        workspace,
      });
      await loadMemories(searchQuery);
    } catch (err) {
      // Rollback on failure
      setMemories((prev) =>
        prev.map((m) => (m.key === item.key ? { ...m, pinned: item.pinned } : m)),
      );
      pushToast({
        tone: 'error',
        title: 'Could not update pin state',
        description: err instanceof Error ? err.message : 'Request failed',
      });
    }
  };

  const handleForget = async (key: string) => {
    const backup = memories;
    setMemories((prev) => prev.filter((m) => m.key !== key));
    setConfirmForgetKey(null);
    if (demoMode) return;
    try {
      await mutateMemory({ action: 'forget', key, workspace });
      await loadMemories(searchQuery);
    } catch (err) {
      setMemories(backup);
      pushToast({
        tone: 'error',
        title: 'Could not delete memory',
        description: err instanceof Error ? err.message : 'Request failed',
      });
    }
  };

  const cleanupBusy = consolidating || removingStale;

  const handleConsolidate = async () => {
    setConsolidating(true);
    setConfirmRemoveStaleCount(null);
    setStatusBanner(null);
    try {
      if (demoMode) {
        setStatusBanner({
          tone: 'success',
          text: formatConsolidationSummary({
            scanned: memories.length,
            merged_duplicates: 0,
            pruned_stale: 0,
            pruned_capacity: 0,
            kept_stale_protected: memories.filter((m) => m.stale && m.pinned)
              .length,
          }),
        });
      } else {
        const res = await mutateMemory({ action: 'consolidate', workspace });
        setStatusBanner({
          tone: 'success',
          text: formatConsolidationSummary(
            res.report ?? { summary: 'Consolidation complete.' },
          ),
        });
      }
    } catch (err) {
      const message = err instanceof Error ? err.message : 'Request failed';
      setStatusBanner({
        tone: 'refused',
        text: `Could not consolidate: ${message}`,
      });
    } finally {
      try {
        await loadMemories(searchQuery);
      } finally {
        setConsolidating(false);
      }
    }
  };

  const handlePromptRemoveStale = () => {
    if (cleanupBusy || removableStale <= 0) return;
    setStatusBanner(null);
    setConfirmRemoveStaleCount(removableStale);
  };

  const handleConfirmRemoveStale = async (confirmed: number) => {
    setRemovingStale(true);
    setConfirmRemoveStaleCount(null);
    setStatusBanner(null);
    try {
      if (demoMode) {
        let removed = 0;
        let keptProtected = 0;
        setMemories((prev) =>
          prev.filter((m) => {
            if (!m.stale) return true;
            if (m.pinned) {
              keptProtected += 1;
              return true;
            }
            removed += 1;
            return false;
          }),
        );
        setRemovableStale(0);
        setStatusBanner({
          tone: 'success',
          text: formatStaleRemovalSummary({
            removed,
            kept_protected: keptProtected,
            kept_unreadable: 0,
            kept_changed: 0,
          }),
        });
      } else {
        const res = await mutateMemory({
          action: 'remove_stale',
          confirmed,
          workspace,
        });
        setStatusBanner({
          tone: 'success',
          text: formatStaleRemovalSummary(res.report ?? { removed: 0 }),
        });
      }
    } catch (err) {
      const message = err instanceof Error ? err.message : 'Request failed';
      setStatusBanner({
        tone: 'refused',
        text: `Could not remove stale notes: ${message}`,
      });
    } finally {
      try {
        if (!demoMode) {
          await loadMemories(searchQuery);
        }
      } finally {
        setRemovingStale(false);
      }
    }
  };

  return (
    <Modal
      id="memory-dialog"
      ariaLabel="Project memory"
      open={open}
      onOpenChange={onOpenChange}
      size="xl"
      icon={<Brain className="h-4 w-4" />}
      title="Project memory"
      description={
        <span id="memory-meta">
          {memories.length}{' '}
          {memories.length === 1 ? 'project memory' : 'project memories'} ·
          durable project-scoped conventions &amp; findings
        </span>
      }
      headerRight={
        !readOnlyHost && (
          <div className="flex flex-wrap items-center gap-1.5">
            <Button
              id="memory-consolidate"
              variant="secondary"
              size="xs"
              loading={consolidating}
              disabled={cleanupBusy}
              title="Merge duplicate notes and remove expired ones"
              leftIcon={<Sparkles className="h-3 w-3 text-violet" />}
              onClick={() => void handleConsolidate()}
            >
              {consolidating ? 'Consolidating…' : 'Consolidate'}
            </Button>
            <Button
              id="memory-remove-stale"
              variant="secondary"
              size="xs"
              loading={removingStale}
              disabled={cleanupBusy || removableStale <= 0}
              title={
                removableStale > 0
                  ? 'Remove notes whose source changed or is gone, without waiting'
                  : 'No stale notes can be removed now'
              }
              leftIcon={<Trash2 className="h-3 w-3 text-rose" />}
              onClick={handlePromptRemoveStale}
            >
              {removingStale ? 'Removing…' : 'Remove stale notes'}
            </Button>
            <Button
              variant="primary"
              size="xs"
              disabled={cleanupBusy}
              leftIcon={<Plus className="h-3.5 w-3.5" />}
              onClick={openCreateForm}
            >
              Add memory
            </Button>
          </div>
        )
      }
    >
      <div className="flex flex-col gap-4">
        {confirmRemoveStaleCount !== null && !readOnlyHost && (
          <div
            id="memory-confirm"
            role="group"
            aria-labelledby="memory-confirm-text"
            className="flex flex-col gap-2.5 rounded-xl border border-rose-line bg-rose-soft px-3.5 py-3 text-xs text-ink"
          >
            <p id="memory-confirm-text" className="m-0 leading-relaxed text-ink">
              Remove {pluralStale(confirmRemoveStaleCount)} from this project?
              This can&apos;t be undone. Pinned notes and your corrections are
              kept.
            </p>
            <div className="flex items-center gap-2">
              <Button
                id="memory-confirm-remove"
                variant="danger"
                size="xs"
                onClick={() =>
                  void handleConfirmRemoveStale(confirmRemoveStaleCount)
                }
              >
                Remove {pluralNotes(confirmRemoveStaleCount)}
              </Button>
              <Button
                id="memory-confirm-cancel"
                variant="secondary"
                size="xs"
                onClick={() => setConfirmRemoveStaleCount(null)}
              >
                Cancel
              </Button>
            </div>
          </div>
        )}

        {statusBanner && (
          <div
            id="memory-status"
            role="status"
            tabIndex={-1}
            data-tone={statusBanner.tone === 'refused' ? 'refused' : undefined}
            className={`flex items-start justify-between gap-3 rounded-xl border px-3.5 py-2.5 text-xs ${
              statusBanner.tone === 'refused'
                ? 'border-rose-line bg-rose-soft text-rose'
                : 'border-emerald-500/30 bg-emerald-500/10 text-ink'
            }`}
          >
            <div className="flex items-start gap-2">
              {statusBanner.tone === 'refused' ? (
                <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-rose" />
              ) : (
                <Sparkles className="mt-0.5 h-4 w-4 shrink-0 text-emerald-400" />
              )}
              <span className="whitespace-pre-line leading-relaxed">
                {statusBanner.text}
              </span>
            </div>
            <Button
              variant="ghost"
              size="xs"
              onClick={() => setStatusBanner(null)}
            >
              Dismiss
            </Button>
          </div>
        )}

        {formOpen && !readOnlyHost && (
          <section className="rounded-xl border border-accent/50 bg-bg-subtle/75 p-4 shadow-studio-sm">
            <div className="flex items-center justify-between gap-2">
              <h3 className="m-0 text-xs font-semibold tracking-wider text-accent uppercase">
                {editingKey ? `Edit Memory · ${editingKey}` : 'New Project Memory'}
              </h3>
              <Button
                variant="ghost"
                size="xs"
                onClick={() => {
                  setFormOpen(false);
                  setEditingKey(null);
                }}
              >
                Cancel
              </Button>
            </div>

            <div className="mt-3 grid grid-cols-1 gap-3 sm:grid-cols-2">
              <div>
                <label className="mb-1 block text-xs font-medium text-muted">
                  Memory Key
                </label>
                <input
                  type="text"
                  disabled={Boolean(editingKey)}
                  value={keyInput}
                  onChange={(e) => setKeyInput(e.target.value)}
                  placeholder="e.g. testing.cargo-nextest-policy"
                  className="h-8.5 w-full rounded-lg border border-line-strong bg-surface px-3 font-mono text-xs text-ink placeholder:text-faint disabled:opacity-60"
                />
              </div>

              <div>
                <label className="mb-1 block text-xs font-medium text-muted">
                  Kind
                </label>
                <SegmentedControl<MemoryKind>
                  value={kindInput}
                  onValueChange={setKindInput}
                  fullWidth
                  options={[
                    { value: 'preference', label: 'Preference' },
                    { value: 'finding', label: 'Finding' },
                  ]}
                />
              </div>
            </div>

            <div className="mt-3">
              <label className="mb-1 block text-xs font-medium text-muted">
                Note Content
              </label>
              <textarea
                rows={3}
                value={textInput}
                onChange={(e) => setTextInput(e.target.value)}
                placeholder="Write a concise, durable convention or architectural finding…"
                className="w-full resize-y rounded-xl border border-line-strong bg-surface p-3 text-xs leading-relaxed text-ink placeholder:text-faint"
              />
            </div>

            <div className="mt-3 flex flex-wrap items-center justify-between gap-3">
              <Switch
                label="Pin to every turn"
                description="Pinned project memories are always included in context."
                checked={pinnedInput}
                onCheckedChange={setPinnedInput}
                className="flex-1 py-1.5"
              />
              <Button
                variant="primary"
                size="md"
                loading={saving}
                disabled={!keyInput.trim() || !textInput.trim()}
                onClick={() => void handleSaveMemory()}
              >
                {editingKey ? 'Save Changes' : 'Remember Note'}
              </Button>
            </div>
          </section>
        )}

        <div className="flex flex-col gap-2.5 sm:flex-row sm:items-center sm:justify-between">
          <div className="flex flex-1 items-center gap-2 rounded-xl border border-line-strong bg-bg-subtle px-3 py-2">
            <Search className="h-3.5 w-3.5 shrink-0 text-muted" />
            <input
              id="memory-search"
              type="search"
              value={searchQuery}
              onChange={(e) => setSearchQuery(e.target.value)}
              placeholder="Search memories…"
              aria-label="Search memories"
              className="w-full bg-transparent text-xs text-ink placeholder:text-faint focus:outline-none"
            />
          </div>

          <SegmentedControl<MemoryFilter>
            value={filter}
            onValueChange={setFilter}
            size="xs"
            options={[
              { value: 'all', label: 'All', count: counts.all },
              { value: 'finding', label: 'Findings', count: counts.finding },
              {
                value: 'preference',
                label: 'Preferences',
                count: counts.preference,
              },
              { value: 'pinned', label: 'Pinned', count: counts.pinned },
              { value: 'stale', label: 'Stale', count: counts.stale },
            ]}
          />
        </div>

        <div id="memory-list" className="flex flex-col gap-2.5">
          {loading ? (
            <div className="py-10 text-center text-xs text-muted">
              Searching project memories…
            </div>
          ) : visibleMemories.length === 0 ? (
            <div className="rounded-xl border border-dashed border-line-strong bg-bg-subtle/35 py-10 text-center text-xs text-muted">
              {searchQuery.trim()
                ? 'No memories match your search.'
                : 'No project memories recorded yet.'}
            </div>
          ) : (
            visibleMemories.map((item) => {
              const conf = formatConfidence(item.confidence);
              const pct = Math.round(
                item.confidence <= 1 ? item.confidence * 100 : item.confidence,
              );
              const ringCircumference = 2 * Math.PI * 7;
              const ringDash = (Math.max(5, Math.min(100, pct)) / 100) * ringCircumference;
              const confirming = confirmForgetKey === item.key;

              return (
                <div
                  key={item.key}
                  className="card rounded-xl border border-line bg-bg-subtle/50 p-3.5 transition-colors hover:border-line-strong"
                >
                  <div className="flex flex-wrap items-start justify-between gap-2">
                    {/* Max 2 focal badges + clean SVG confidence ring (decluttered from 7 boxes!) */}
                    <div className="flex min-w-0 flex-wrap items-center gap-2">
                      <span
                        title={`${conf.label}${item.evidence ? ` · ${item.evidence}` : ''}`}
                        className="inline-flex items-center gap-1.5"
                      >
                        <svg
                          width="18"
                          height="18"
                          viewBox="0 0 18 18"
                          aria-label={conf.label}
                          className="shrink-0 -rotate-90"
                        >
                          <circle
                            cx="9"
                            cy="9"
                            r="7"
                            fill="none"
                            stroke="var(--studio-line-strong)"
                            strokeWidth="2"
                          />
                          <circle
                            cx="9"
                            cy="9"
                            r="7"
                            fill="none"
                            stroke={
                              conf.variant === 'success'
                                ? 'var(--studio-green)'
                                : conf.variant === 'cyan'
                                  ? 'var(--studio-cyan)'
                                  : 'var(--studio-amber)'
                            }
                            strokeWidth="2"
                            strokeDasharray={`${ringDash.toFixed(1)} ${ringCircumference.toFixed(1)}`}
                            strokeLinecap="round"
                          />
                        </svg>
                        <span className="font-mono text-xs font-semibold text-ink">
                          {item.key}
                        </span>
                      </span>

                      <Badge
                        variant={item.kind === 'finding' ? 'cyan' : 'neutral'}
                        size="xs"
                      >
                        {item.kind}
                      </Badge>
                      {item.stale ? (
                        <Badge
                          variant="warning"
                          size="xs"
                          icon={<AlertTriangle className="h-3 w-3" />}
                        >
                          Stale
                        </Badge>
                      ) : item.pinned ? (
                        <Badge variant="accent" size="xs">
                          Pinned
                        </Badge>
                      ) : null}
                    </div>

                    {!readOnlyHost && (
                      <div className="flex items-center gap-1">
                        <Button
                          variant="ghost"
                          size="xs"
                          leftIcon={<Pin className="h-3 w-3" />}
                          onClick={() => void handleTogglePin(item)}
                        >
                          {item.pinned ? 'Unpin' : 'Pin'}
                        </Button>
                        <Button
                          variant="ghost"
                          size="xs"
                          leftIcon={<Edit3 className="h-3 w-3" />}
                          onClick={() => openEditForm(item)}
                        >
                          Edit
                        </Button>
                        {confirming ? (
                          <div className="flex items-center gap-1">
                            <Button
                              variant="danger"
                              size="xs"
                              onClick={() => void handleForget(item.key)}
                            >
                              Confirm forget
                            </Button>
                            <Button
                              variant="ghost"
                              size="xs"
                              onClick={() => setConfirmForgetKey(null)}
                            >
                              Cancel
                            </Button>
                          </div>
                        ) : (
                          <Button
                            variant="ghost"
                            size="xs"
                            leftIcon={<Trash2 className="h-3 w-3 text-rose" />}
                            onClick={() => setConfirmForgetKey(item.key)}
                          >
                            Forget
                          </Button>
                        )}
                      </div>
                    )}
                  </div>

                  <p className="m-0 mt-2 text-[13px] leading-relaxed text-ink-soft">
                    {item.text}
                  </p>

                  <div className="mt-2 flex flex-wrap items-center gap-2 text-[11px] text-faint">
                    <span>Recorded {formatRelativeTime(item.created_at)}</span>
                    <span className="font-mono tabular-nums">· {pct}% confidence</span>
                    {item.evidence && (
                      <span className="font-mono">· {item.evidence}</span>
                    )}
                  </div>
                </div>
              );
            })
          )}
        </div>
      </div>
    </Modal>
  );
}
