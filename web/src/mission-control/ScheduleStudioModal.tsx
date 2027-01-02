import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertCircle,
  AlertTriangle,
  CalendarClock,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Clock,
  Cpu,
  Edit3,
  ExternalLink,
  Layers,
  Pause,
  Play,
  Plus,
  Shield,
  Sparkles,
  Trash2,
  Zap,
} from 'lucide-react';
import {
  Badge,
  Button,
  Modal,
  ModelProvenanceBadge,
  SearchableCombobox,
  SegmentedControl,
  cn,
  formatDateTime,
  formatRelativeTime,
  useToast,
  type ComboboxOption,
} from '../components/ui';
import {
  createRequestId,
  createSchedule,
  getModels,
  getSchedules,
  manageSchedule,
  previewScheduleCadence,
  resolveServerFirstModels,
} from '../lib/api';
import {
  QUICK_PRESETS,
  WEEKDAYS,
  buildCadenceExpression,
  cadenceToForm,
  defaultOnceDatetimeLocal,
  detectLocalTimezone,
  validateCadenceClientSide,
  type BuilderMode,
  type IntervalUnit,
} from '../lib/cadence';
import type {
  ApprovalMode,
  ModelCatalogEntry,
  ModelSource,
  ProfileEntry,
  ScheduleAccess,
  ScheduleItem,
  SchedulePreviewResponse,
} from '../lib/types';

export { validateCadenceClientSide } from '../lib/cadence';

function normalizeStateName(state: ScheduleItem['state']): string {
  if (typeof state === 'string') return state;
  if (state && typeof state === 'object' && 'state' in state) {
    return String(state.state);
  }
  return 'active';
}

export interface ScheduleStudioModalProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  profiles: ProfileEntry[];
  defaultProfile: string;
  approvalCeiling: ApprovalMode;
  workspace?: string | null;
  demoMode?: boolean;
  fallbackModels?: ModelCatalogEntry[];
  onOpenSession?: (sessionId: string) => void;
}

const EMPTY_MODELS: ModelCatalogEntry[] = [];

export function ScheduleStudioModal({
  open,
  onOpenChange,
  profiles,
  defaultProfile,
  approvalCeiling,
  workspace,
  demoMode = false,
  fallbackModels = EMPTY_MODELS,
  onOpenSession,
}: ScheduleStudioModalProps) {
  const { pushToast } = useToast();
  const timezone = useMemo(detectLocalTimezone, []);

  const [editingId, setEditingId] = useState<string | null>(null);
  const [name, setName] = useState('');
  const [mode, setMode] = useState<BuilderMode>('weekly');
  const [intervalValue, setIntervalValue] = useState(15);
  const [intervalUnit, setIntervalUnit] = useState<IntervalUnit>('m');
  const [timeOfDay, setTimeOfDay] = useState('09:00');
  const [weekdays, setWeekdays] = useState<number[]>([1, 2, 3, 4, 5]);
  const [onceLocal, setOnceLocal] = useState(defaultOnceDatetimeLocal);
  const [cronText, setCronText] = useState(`cron 0 9 * * 1-5 ${timezone}`);
  const [prompt, setPrompt] = useState('');
  const [selectedProfile, setSelectedProfile] = useState('__default__');
  const [selectedModel, setSelectedModel] = useState('');
  const [access, setAccess] = useState<ScheduleAccess>('read_only');

  const [models, setModels] = useState<ModelCatalogEntry[]>(fallbackModels);
  const [modelSource, setModelSource] = useState<ModelSource>('server');

  const [schedules, setSchedules] = useState<ScheduleItem[]>([]);
  // Whether a scheduler is running to start these (the desktop app runs none).
  const [schedulerRunning, setSchedulerRunning] = useState<boolean | null>(
    null,
  );
  const [loadingSchedules, setLoadingSchedules] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);
  const [expandedRunsId, setExpandedRunsId] = useState<string | null>(null);
  const [preview, setPreview] = useState<SchedulePreviewResponse | null>(null);
  const selectedModelRef = useRef(selectedModel);
  selectedModelRef.current = selectedModel;
  const isReadOnlyHost = approvalCeiling === 'read-only';

  const effectiveProfileName =
    selectedProfile === '__default__' ? defaultProfile : selectedProfile;

  const builtCadence = useMemo(
    () =>
      buildCadenceExpression({
        mode,
        intervalValue,
        intervalUnit,
        timeOfDay,
        weekdays,
        onceLocal,
        cronText,
        timezone,
      }),
    [
      mode,
      intervalValue,
      intervalUnit,
      timeOfDay,
      weekdays,
      onceLocal,
      cronText,
      timezone,
    ],
  );

  const clientValidation = useMemo(
    () => validateCadenceClientSide(builtCadence),
    [builtCadence],
  );

  useEffect(() => {
    if (!open) return;
    if (!clientValidation.valid || demoMode) {
      setPreview(clientValidation);
      return;
    }

    const controller = new AbortController();
    const timer = setTimeout(async () => {
      try {
        const res = await previewScheduleCadence(
          builtCadence,
          controller.signal,
        );
        setPreview(res);
      } catch {
        if (!controller.signal.aborted) {
          setPreview(clientValidation);
        }
      }
    }, 160);

    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  }, [open, builtCadence, clientValidation, demoMode]);

  useEffect(() => {
    if (!open) return;
    if (demoMode) {
      if (fallbackModels.length > 0) {
        setModels(fallbackModels);
        setModelSource('server');
      }
      return;
    }
    let cancelled = false;
    const profileObj = profiles.find((p) => p.name === effectiveProfileName);

    void (async () => {
      try {
        const res = await getModels({ profile: effectiveProfileName });
        if (cancelled) return;
        const resolved = resolveServerFirstModels({
          response: res,
          configuredFallback: profileObj?.model,
          currentSelection: selectedModelRef.current || null,
        });
        setModels(resolved.models);
        setModelSource(resolved.source);
      } catch (err) {
        if (cancelled) return;
        const resolved = resolveServerFirstModels({
          response: null,
          configuredFallback: profileObj?.model,
          currentSelection: selectedModelRef.current || null,
          error: err instanceof Error ? err.message : 'Model discovery failed',
        });
        setModels(resolved.models);
        setModelSource(resolved.source);
      }
    })();

    return () => {
      cancelled = true;
    };
  }, [open, effectiveProfileName, profiles, demoMode, fallbackModels]);

  const refreshSchedules = useCallback(async () => {
    if (demoMode) {
      setSchedules((prev) =>
        prev.length > 0
          ? prev
          : [
              {
                id: 'sched-morning-audit',
                name: 'Weekday Dependency & Security Audit',
                cadence: `cron 0 9 * * 1,2,3,4,5 ${timezone}`,
                prompt:
                  'Run cargo clippy, audit Cargo.lock & package-lock.json for regressions, and summarize actionable findings.',
                profile: defaultProfile || 'local',
                model: fallbackModels[0]?.id ?? 'Qwen/Qwen3-32B',
                access: 'read_only',
                next_due: Math.floor(Date.now() / 1000) + 3600 * 5,
                state: 'active',
                last_status: 'succeeded',
                recent_runs: [
                  {
                    started_at: Math.floor(Date.now() / 1000) - 86400,
                    finished_at: Math.floor(Date.now() / 1000) - 86345,
                    status: 'succeeded',
                    session_id: 'sess-demo-1',
                  },
                ],
              },
            ],
      );
      return;
    }

    setLoadingSchedules(true);
    try {
      const res = await getSchedules(workspace);
      setSchedules(res.schedules ?? []);
      setSchedulerRunning(
        typeof res.scheduler_running === 'boolean'
          ? res.scheduler_running
          : null,
      );
    } catch (err) {
      pushToast({
        tone: 'error',
        title: 'Could not load schedules',
        description: err instanceof Error ? err.message : 'Request failed',
      });
    } finally {
      setLoadingSchedules(false);
    }
  }, [demoMode, workspace, pushToast, timezone, defaultProfile, fallbackModels]);

  const resetForm = useCallback(() => {
    setEditingId(null);
    setName('');
    setPrompt('');
    setSelectedProfile('__default__');
    setSelectedModel('');
    setAccess('read_only');
    setMode('weekly');
    setTimeOfDay('09:00');
    setWeekdays([1, 2, 3, 4, 5]);
    setOnceLocal(defaultOnceDatetimeLocal());
  }, []);

  useEffect(() => {
    if (open) {
      setOnceLocal(defaultOnceDatetimeLocal());
    } else {
      resetForm();
      setConfirmDeleteId(null);
      setExpandedRunsId(null);
    }
  }, [open, resetForm]);

  // Apart from the form: this runs again when the models or the folder change,
  // which must not undo what is being typed.
  useEffect(() => {
    if (open) void refreshSchedules();
  }, [open, refreshSchedules]);

  const populateForEdit = (item: ScheduleItem) => {
    if (isReadOnlyHost) return;
    setEditingId(item.id);
    setName(item.name ?? '');
    setPrompt(item.prompt);
    setSelectedProfile(item.profile || '__default__');
    setSelectedModel(item.model ?? '');
    setAccess(item.access);

    const form = cadenceToForm(item.cadence_text ?? item.cadence);
    setMode(form.mode);
    if (form.mode === 'interval') {
      setIntervalValue(form.intervalValue);
      setIntervalUnit(form.intervalUnit);
    } else if (form.mode === 'once') {
      setOnceLocal(form.onceLocal);
    } else {
      setCronText(form.cronText);
    }
  };

  const ceilingRank: Record<ApprovalMode, number> = {
    'read-only': 0,
    ask: 1,
    trust: 2,
  };
  const maxRank = ceilingRank[approvalCeiling] ?? 1;

  const profileOptions: ComboboxOption[] = useMemo(
    () => [
      {
        value: '__default__',
        label: `Host default (${defaultProfile || 'default'})`,
        badge: 'Default',
        badgeVariant: 'accent',
      },
      ...profiles.map((p) => ({
        value: p.name,
        label: p.name,
        subtitle: p.endpoint || p.api || undefined,
      })),
    ],
    [profiles, defaultProfile],
  );

  const modelOptions: ComboboxOption[] = useMemo(
    () => [
      {
        value: '',
        label: 'Profile default model',
        badge: 'Auto',
      },
      ...models.map((m) => ({
        value: m.id,
        label: m.id,
        contextWindow: m.context_window,
      })),
    ],
    [models],
  );

  const effectivePreview = preview ?? clientValidation;
  const canSubmit =
    !submitting &&
    approvalCeiling !== 'read-only' &&
    prompt.trim().length > 0 &&
    clientValidation.valid &&
    effectivePreview.valid;

  const handleSubmit = async () => {
    if (!canSubmit) return;
    setSubmitting(true);
    try {
      const profileParam =
        selectedProfile === '__default__' ? null : selectedProfile;
      const modelParam = selectedModel.trim() ? selectedModel.trim() : null;
      const cleanName = name.trim() || prompt.trim().slice(0, 48);

      if (demoMode) {
        const nextItem: ScheduleItem = {
          id: editingId ?? `sched-${Date.now()}`,
          name: cleanName,
          cadence: builtCadence,
          prompt: prompt.trim(),
          profile: profileParam ?? (defaultProfile || 'local'),
          model: modelParam,
          access,
          next_due: effectivePreview.valid
            ? effectivePreview.next_runs[0]
            : Math.floor(Date.now() / 1000) + 3600,
          state: 'active',
          recent_runs: [],
        };
        setSchedules((prev) =>
          editingId
            ? prev.map((s) => (s.id === editingId ? nextItem : s))
            : [nextItem, ...prev],
        );
        resetForm();
        return;
      }

      if (editingId) {
        await manageSchedule(editingId, {
          action: 'update',
          name: cleanName,
          cadence: builtCadence,
          prompt: prompt.trim(),
          profile: profileParam,
          model: modelParam,
          access,
        });
      } else {
        await createSchedule({
          request_id: createRequestId(),
          workspace,
          name: cleanName,
          cadence: builtCadence,
          prompt: prompt.trim(),
          profile: profileParam,
          model: modelParam,
          access,
        });
      }
      resetForm();
      await refreshSchedules();
    } catch (err) {
      pushToast({
        tone: 'error',
        title: editingId
          ? 'Could not update schedule'
          : 'Could not create schedule',
        description: err instanceof Error ? err.message : 'Request failed',
      });
    } finally {
      setSubmitting(false);
    }
  };

  const handleAction = async (
    item: ScheduleItem,
    action: 'pause' | 'resume' | 'delete' | 'run_now',
  ) => {
    if (isReadOnlyHost) return;
    if (demoMode) {
      if (action === 'delete') {
        setSchedules((prev) => prev.filter((s) => s.id !== item.id));
      } else if (action === 'pause' || action === 'resume') {
        setSchedules((prev) =>
          prev.map((s) =>
            s.id === item.id
              ? { ...s, state: action === 'pause' ? 'paused' : 'active' }
              : s,
          ),
        );
      }
      setConfirmDeleteId(null);
      return;
    }

    try {
      const res = await manageSchedule(item.id, { action });
      const effectiveRunning =
        typeof res?.scheduler_running === 'boolean'
          ? res.scheduler_running
          : schedulerRunning;
      if (typeof res?.scheduler_running === 'boolean') {
        setSchedulerRunning(res.scheduler_running);
      }
      if (action === 'run_now') {
        if (effectiveRunning === false) {
          pushToast({
            tone: 'warning',
            title: 'Run queued — scheduler daemon is not running',
            description:
              'Start `buildog daemon` so queued runs execute.',
          });
        } else {
          pushToast({
            tone: 'success',
            title: 'Schedule queued to run now',
            description: item.name || item.cadence,
          });
        }
      }
      setConfirmDeleteId(null);
      await refreshSchedules();
    } catch (err) {
      pushToast({
        tone: 'error',
        title: 'Schedule action failed',
        description: err instanceof Error ? err.message : 'Request failed',
      });
    }
  };

  return (
    <Modal
      id="schedules-dialog"
      ariaLabel="Schedules"
      open={open}
      onOpenChange={onOpenChange}
      size="2xl"
      icon={<CalendarClock className="h-4 w-4" />}
      title="Schedules"
      description="Visual Schedule Studio — automate recurring repository checks, test sweeps, and unattended workflows."
      headerRight={
        <Badge variant="mono" size="sm">
          {schedules.length} {schedules.length === 1 ? 'schedule' : 'schedules'}
        </Badge>
      }
    >
      <div className="flex flex-col gap-5">
        {schedulerRunning === false && (
          <div
            id="schedules-daemon-warning"
            role="status"
            className="flex items-start gap-2.5 rounded-xl border border-amber-line bg-amber-soft/75 px-3.5 py-2.5 text-xs text-amber"
          >
            <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
            <span className="leading-relaxed">
              No scheduler daemon is running — start{' '}
              <code className="font-mono font-semibold">buildog daemon</code>{' '}
              so scheduled runs execute.
            </span>
          </div>
        )}

        <section className="rounded-xl border border-line-strong bg-bg-subtle/65 p-4">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <Sparkles className="h-4 w-4 text-accent" />
              <h3 className="m-0 text-sm font-semibold text-ink">
                {editingId
                  ? 'Edit Scheduled Automation'
                  : 'New Scheduled Automation'}
              </h3>
              {editingId && (
                <Badge variant="accent" size="xs">
                  Editing
                </Badge>
              )}
            </div>

            {editingId && (
              <Button variant="ghost" size="xs" onClick={resetForm}>
                Cancel edit
              </Button>
            )}
          </div>

          {/* 1-Click Quick Preset Bar */}
          <div className="mt-3 flex flex-wrap items-center gap-1.5">
            <span className="mr-1 text-[11px] font-medium tracking-wider text-faint uppercase">
              Presets
            </span>
            {QUICK_PRESETS.map((preset) => (
              <button
                key={preset.label}
                type="button"
                onClick={() => {
                  const next = preset.apply();
                  setMode(next.mode);
                  if (next.intervalValue !== undefined)
                    setIntervalValue(next.intervalValue);
                  if (next.intervalUnit) setIntervalUnit(next.intervalUnit);
                  if (next.timeOfDay) setTimeOfDay(next.timeOfDay);
                  if (next.weekdays) setWeekdays(next.weekdays);
                }}
                className="cursor-pointer rounded-lg border border-line bg-surface px-2.5 py-1 text-xs font-medium text-ink-soft transition-colors hover:border-accent/50 hover:bg-hover hover:text-ink"
              >
                {preset.label}
              </button>
            ))}
          </div>

          {/* Mode Segmented Control */}
          <div className="mt-3.5">
            <SegmentedControl<BuilderMode>
              value={mode}
              onValueChange={(nextMode) => {
                if (nextMode === 'cron' && mode !== 'cron') {
                  setCronText(builtCadence);
                }
                if (nextMode === 'once' && mode !== 'once') {
                  setOnceLocal(defaultOnceDatetimeLocal());
                }
                setMode(nextMode);
              }}
              fullWidth
              ariaLabel="Schedule mode"
              options={[
                { value: 'interval', label: 'Interval' },
                { value: 'daily', label: 'Daily' },
                { value: 'weekly', label: 'Weekly' },
                { value: 'once', label: 'One-time' },
                { value: 'cron', label: 'Cron / Custom' },
              ]}
            />
          </div>

          <div className="mt-3.5 rounded-xl border border-line bg-surface p-3.5">
            {mode === 'interval' && (
              <div className="flex flex-wrap items-center gap-3">
                <span className="text-xs font-medium text-muted">Run every</span>
                <input
                  type="number"
                  min={1}
                  max={365}
                  value={intervalValue}
                  onChange={(e) =>
                    setIntervalValue(Math.max(1, Number(e.target.value) || 1))
                  }
                  aria-label="Interval count"
                  className="h-8 w-20 rounded-lg border border-line-strong bg-bg-subtle px-2.5 font-mono text-xs text-ink tabular-nums"
                />
                <SegmentedControl<IntervalUnit>
                  value={intervalUnit}
                  onValueChange={setIntervalUnit}
                  size="sm"
                  options={[
                    { value: 'm', label: 'Minutes' },
                    { value: 'h', label: 'Hours' },
                    { value: 'd', label: 'Days' },
                  ]}
                />
              </div>
            )}

            {mode === 'daily' && (
              <div className="flex flex-wrap items-center gap-3">
                <span className="text-xs font-medium text-muted">
                  Every day at
                </span>
                <input
                  type="time"
                  value={timeOfDay}
                  onChange={(e) => setTimeOfDay(e.target.value || '09:00')}
                  aria-label="Daily run time"
                  className="h-8 rounded-lg border border-line-strong bg-bg-subtle px-2.5 font-mono text-xs text-ink"
                />
                <Badge variant="mono" size="sm">
                  {timezone}
                </Badge>
              </div>
            )}

            {mode === 'weekly' && (
              <div className="flex flex-col gap-3">
                <div className="flex flex-wrap items-center gap-1.5">
                  {WEEKDAYS.map((day) => {
                    const active = weekdays.includes(day.cron);
                    return (
                      <button
                        key={day.label}
                        type="button"
                        aria-pressed={active}
                        onClick={() => {
                          setWeekdays((prev) => {
                            if (prev.includes(day.cron)) {
                              return prev.length > 1
                                ? prev.filter((d) => d !== day.cron)
                                : prev;
                            }
                            return [...prev, day.cron];
                          });
                        }}
                        className={cn(
                          'h-7 min-w-[2.75rem] cursor-pointer rounded-lg border px-2 text-xs font-semibold transition-all',
                          active
                            ? 'border-accent bg-accent text-accent-ink shadow-studio-sm'
                            : 'border-line bg-bg-subtle text-muted hover:border-line-strong hover:text-ink',
                        )}
                      >
                        {day.label}
                      </button>
                    );
                  })}
                </div>
                <div className="flex flex-wrap items-center gap-3">
                  <span className="text-xs font-medium text-muted">At time</span>
                  <input
                    type="time"
                    value={timeOfDay}
                    onChange={(e) => setTimeOfDay(e.target.value || '09:00')}
                    aria-label="Weekly run time"
                    className="h-8 rounded-lg border border-line-strong bg-bg-subtle px-2.5 font-mono text-xs text-ink"
                  />
                  <Badge variant="mono" size="sm">
                    {timezone}
                  </Badge>
                </div>
              </div>
            )}

            {mode === 'once' && (
              <div className="flex flex-wrap items-center gap-3">
                <span className="text-xs font-medium text-muted">
                  Run once at
                </span>
                <input
                  type="datetime-local"
                  value={onceLocal}
                  onChange={(e) => setOnceLocal(e.target.value)}
                  aria-label="One-time run timestamp"
                  className="h-8 rounded-lg border border-line-strong bg-bg-subtle px-2.5 font-mono text-xs text-ink"
                />
                <Badge variant="mono" size="sm">
                  {timezone}
                </Badge>
              </div>
            )}

            {/* Synchronized Cadence Input (always accessible by label `Cadence`) */}
            <div className={cn('flex flex-col gap-1', mode !== 'cron' && 'mt-3')}>
              <label
                htmlFor="sched-cadence"
                className="text-[11.5px] font-medium text-muted"
              >
                Cadence
              </label>
              <input
                id="sched-cadence"
                type="text"
                value={builtCadence}
                onChange={(e) => {
                  setMode('cron');
                  setCronText(e.target.value);
                }}
                placeholder="every 1h or cron 0 9 * * 1-5 UTC"
                className={cn(
                  'h-8 w-full rounded-lg border bg-bg-subtle px-3 font-mono text-xs text-ink focus:outline-none',
                  effectivePreview.valid
                    ? 'border-line-strong focus:border-accent'
                    : 'border-rose focus:border-rose',
                )}
              />
            </div>

            {/* Live Next-Runs Preview / Client-Side Validation Block */}
            <div
              className={cn(
                'mt-3 flex flex-wrap items-start justify-between gap-2 rounded-lg border px-3 py-2 text-xs',
                effectivePreview.valid
                  ? 'border-green-line/60 bg-green-soft/50 text-ink-soft'
                  : 'border-rose-line bg-rose-soft text-rose',
              )}
            >
              {effectivePreview.valid ? (
                <>
                  <div className="flex items-center gap-2">
                    <CheckCircle2 className="h-3.5 w-3.5 shrink-0 text-green" />
                    <span className="font-mono text-[11.5px] text-ink">
                      {effectivePreview.formatted}
                    </span>
                  </div>
                  <div className="flex flex-wrap items-center gap-1.5">
                    <span className="text-[11px] text-muted">Next runs:</span>
                    {effectivePreview.next_runs.slice(0, 3).map((ts) => (
                      <Badge key={ts} variant="mono" size="xs">
                        {formatDateTime(ts)}
                      </Badge>
                    ))}
                  </div>
                </>
              ) : (
                <div role="alert" className="flex items-center gap-2 font-medium">
                  <AlertCircle className="h-4 w-4 shrink-0" />
                  <span>{effectivePreview.error}</span>
                </div>
              )}
            </div>
          </div>

          {/* Name & Multiline Task Prompt */}
          <div className="mt-3.5 grid grid-cols-1 gap-3">
            <div>
              <label
                htmlFor="sched-name"
                className="mb-1 block text-xs font-medium text-muted"
              >
                Title (optional)
              </label>
              <input
                id="sched-name"
                type="text"
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder="e.g. Morning Test & Clippy Health Sweep"
                className="h-8.5 w-full rounded-lg border border-line-strong bg-surface px-3 text-xs text-ink placeholder:text-faint"
              />
            </div>

            <div>
              <label
                htmlFor="sched-prompt"
                className="mb-1 block text-xs font-medium text-muted"
              >
                Prompt
              </label>
              <textarea
                id="sched-prompt"
                rows={3}
                value={prompt}
                onChange={(e) => setPrompt(e.target.value)}
                placeholder="Describe what Buildog should inspect, verify, or report on each scheduled run…"
                className="w-full resize-y rounded-xl border border-line-strong bg-surface p-3 text-[13px] leading-relaxed text-ink placeholder:text-faint"
              />
            </div>
          </div>

          {/* Profile, Server-First Model Combobox, and Access Ceiling */}
          <div className="mt-3.5 grid grid-cols-1 gap-3 sm:grid-cols-3">
            <div className="flex flex-col gap-1">
              <span className="text-xs font-medium text-muted">Profile</span>
              <SearchableCombobox
                value={selectedProfile}
                onValueChange={(next) => {
                  setSelectedProfile(next);
                  setSelectedModel('');
                }}
                options={profileOptions}
                searchPlaceholder="Filter profiles…"
                triggerIcon={<Layers className="h-3.5 w-3.5" />}
                triggerClassName="w-full"
              />
            </div>

            <div className="flex flex-col gap-1">
              <div className="flex items-center justify-between gap-1">
                <span className="text-xs font-medium text-muted">Model</span>
                <ModelProvenanceBadge
                  source={modelSource}
                  count={models.length}
                  compact
                />
              </div>
              <SearchableCombobox
                value={selectedModel}
                onValueChange={setSelectedModel}
                options={modelOptions}
                provenance={{ source: modelSource, count: models.length }}
                allowCustomValue
                searchPlaceholder="Search live server models…"
                triggerIcon={<Cpu className="h-3.5 w-3.5" />}
                triggerClassName="w-full"
                popoverWidthClass="w-[23rem]"
              />
            </div>

            <div className="flex flex-col gap-1">
              <span className="text-xs font-medium text-muted">
                Unattended Permissions
              </span>
              <SegmentedControl<ScheduleAccess>
                value={access}
                onValueChange={setAccess}
                fullWidth
                size="sm"
                options={[
                  { value: 'read_only', label: 'Read-only' },
                  {
                    value: 'trust',
                    label: 'Trust',
                    disabled: maxRank < 2,
                    title:
                      maxRank < 2
                        ? 'Host ceiling caps unattended runs below trust'
                        : undefined,
                  },
                ]}
              />
            </div>
          </div>

          <div className="mt-4 flex items-center justify-between gap-3 border-t border-line pt-3">
            <span className="text-xs text-muted">
              {approvalCeiling === 'read-only'
                ? 'This host is locked to read-only mode; schedule mutations are disabled.'
                : 'Runs execute inside the current project workspace.'}
            </span>
            <Button
              variant="primary"
              size="md"
              disabled={!canSubmit}
              loading={submitting}
              leftIcon={
                editingId ? (
                  <CheckCircle2 className="h-4 w-4" />
                ) : (
                  <Plus className="h-4 w-4" />
                )
              }
              onClick={() => void handleSubmit()}
            >
              {editingId ? 'Save schedule' : 'Create schedule'}
            </Button>
          </div>
        </section>

        {/* Existing Schedules List */}
        <section id="schedules-list" className="flex flex-col gap-2.5">
          <div className="flex items-center justify-between">
            <h4 className="m-0 text-xs font-semibold tracking-wider text-faint uppercase">
              Configured Schedules
            </h4>
            {loadingSchedules && (
              <span className="text-xs text-muted">Refreshing…</span>
            )}
          </div>

          {schedules.length === 0 ? (
            <div className="rounded-xl border border-dashed border-line-strong bg-bg-subtle/40 px-4 py-7 text-center text-xs text-muted">
              No schedules configured for this workspace yet.
            </div>
          ) : (
            schedules.map((sched) => {
              const stateName = normalizeStateName(sched.state);
              const isPaused = stateName === 'paused';
              const isConfirmingDelete = confirmDeleteId === sched.id;
              const isRunsOpen = expandedRunsId === sched.id;
              const runs = sched.recent_runs ?? [];

              return (
                <div
                  key={sched.id}
                  className="card rounded-xl border border-line bg-bg-subtle/50 p-3.5 transition-colors hover:border-line-strong"
                >
                  <div className="flex flex-wrap items-start justify-between gap-3">
                    <div className="min-w-0 flex-1">
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="truncate text-[13.5px] font-semibold text-ink">
                          {sched.name || sched.prompt.slice(0, 56)}
                        </span>
                        <Badge
                          variant={
                            stateName === 'active'
                              ? 'live'
                              : isPaused
                                ? 'warning'
                                : 'neutral'
                          }
                          size="xs"
                          dot
                        >
                          {stateName}
                        </Badge>
                        <Badge variant="mono" size="xs">
                          <Clock className="mr-1 inline h-3 w-3" />
                          {sched.cadence}
                        </Badge>
                        <Badge variant="neutral" size="xs">
                          {sched.profile}
                          {sched.model ? ` · ${sched.model}` : ''}
                        </Badge>
                        <Badge variant="violet" size="xs">
                          <Shield className="mr-1 inline h-2.5 w-2.5" />
                          {String(sched.access).replace('_', '-')}
                        </Badge>
                      </div>

                      <p className="m-0 mt-1.5 line-clamp-2 text-xs text-muted">
                        {sched.prompt}
                      </p>

                      <div className="mt-2 flex flex-wrap items-center gap-3 text-[11.5px] text-faint">
                        {sched.next_due && (
                          <span>
                            Next run:{' '}
                            <strong className="font-medium text-ink-soft">
                              {formatRelativeTime(sched.next_due)}
                            </strong>{' '}
                            ({formatDateTime(sched.next_due)})
                          </span>
                        )}
                        {sched.last_status && (
                          <span>
                            Last status:{' '}
                            <strong className="font-mono text-ink-soft">
                              {sched.last_status}
                            </strong>
                          </span>
                        )}
                      </div>
                    </div>

                    <div className="flex shrink-0 flex-wrap items-center gap-1.5">
                      <Button
                        variant="secondary"
                        size="xs"
                        disabled={isReadOnlyHost}
                        title={
                          isReadOnlyHost
                            ? 'Host is locked to read-only mode'
                            : undefined
                        }
                        leftIcon={<Zap className="h-3 w-3 text-accent" />}
                        onClick={() => void handleAction(sched, 'run_now')}
                      >
                        Run now
                      </Button>
                      <Button
                        variant="ghost"
                        size="xs"
                        disabled={isReadOnlyHost}
                        title={
                          isReadOnlyHost
                            ? 'Host is locked to read-only mode'
                            : undefined
                        }
                        leftIcon={<Edit3 className="h-3 w-3" />}
                        onClick={() => populateForEdit(sched)}
                      >
                        Edit
                      </Button>
                      <Button
                        variant="ghost"
                        size="xs"
                        disabled={isReadOnlyHost}
                        title={
                          isReadOnlyHost
                            ? 'Host is locked to read-only mode'
                            : undefined
                        }
                        leftIcon={
                          isPaused ? (
                            <Play className="h-3 w-3" />
                          ) : (
                            <Pause className="h-3 w-3" />
                          )
                        }
                        onClick={() =>
                          void handleAction(sched, isPaused ? 'resume' : 'pause')
                        }
                      >
                        {isPaused ? 'Resume' : 'Pause'}
                      </Button>
                      {isConfirmingDelete && !isReadOnlyHost ? (
                        <div className="flex items-center gap-1">
                          <Button
                            variant="danger"
                            size="xs"
                            onClick={() => void handleAction(sched, 'delete')}
                          >
                            Confirm delete
                          </Button>
                          <Button
                            variant="ghost"
                            size="xs"
                            onClick={() => setConfirmDeleteId(null)}
                          >
                            Cancel
                          </Button>
                        </div>
                      ) : (
                        <Button
                          variant="ghost"
                          size="xs"
                          disabled={isReadOnlyHost}
                          title={
                            isReadOnlyHost
                              ? 'Host is locked to read-only mode'
                              : undefined
                          }
                          leftIcon={<Trash2 className="h-3 w-3 text-rose" />}
                          onClick={() => setConfirmDeleteId(sched.id)}
                        >
                          Delete
                        </Button>
                      )}
                    </div>
                  </div>

                  {runs.length > 0 && (
                    <div className="mt-2.5 border-t border-line pt-2">
                      <button
                        type="button"
                        onClick={() =>
                          setExpandedRunsId(isRunsOpen ? null : sched.id)
                        }
                        className="inline-flex cursor-pointer items-center gap-1 text-[11.5px] font-medium text-muted hover:text-ink"
                      >
                        {isRunsOpen ? (
                          <ChevronDown className="h-3.5 w-3.5" />
                        ) : (
                          <ChevronRight className="h-3.5 w-3.5" />
                        )}
                        Recent runs ({runs.length})
                      </button>

                      {isRunsOpen && (
                        <div className="mt-2 flex flex-col gap-1.5">
                          {runs.map((run, idx) => (
                            <div
                              key={`${run.session_id ?? idx}-${run.started_at ?? idx}`}
                              className="flex items-center justify-between gap-2 rounded-lg border border-line bg-surface px-2.5 py-1.5 text-xs"
                            >
                              <div className="flex items-center gap-2">
                                <Badge
                                  variant={
                                    run.status === 'succeeded' ||
                                    run.status === 'complete'
                                      ? 'success'
                                      : run.status === 'failed'
                                        ? 'danger'
                                        : 'neutral'
                                  }
                                  size="xs"
                                >
                                  {run.status}
                                </Badge>
                                <span className="font-mono text-[11px] text-muted tabular-nums">
                                  {formatDateTime(run.started_at)}
                                </span>
                                {run.error && (
                                  <span className="truncate text-rose">
                                    {run.error}
                                  </span>
                                )}
                              </div>
                              {run.session_id && onOpenSession && (
                                <Button
                                  variant="ghost"
                                  size="xs"
                                  rightIcon={
                                    <ExternalLink className="h-3 w-3" />
                                  }
                                  onClick={() => {
                                    onOpenSession(run.session_id!);
                                    onOpenChange(false);
                                  }}
                                >
                                  Open session
                                </Button>
                              )}
                            </div>
                          ))}
                        </div>
                      )}
                    </div>
                  )}
                </div>
              );
            })
          )}
        </section>
      </div>
    </Modal>
  );
}
