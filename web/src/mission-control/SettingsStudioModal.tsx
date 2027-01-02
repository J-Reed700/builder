import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  ArrowUpCircle,
  Check,
  ChevronDown,
  Cpu,
  GitFork,
  Layers,
  RotateCcw,
  Search,
  Sliders,
  Sparkles,
} from 'lucide-react';
import {
  Badge,
  Button,
  Modal,
  ModelProvenanceBadge,
  SearchableCombobox,
  SegmentedControl,
  Slider,
  Switch,
  Tabs,
  TabsContent,
  TabsList,
  TabsTrigger,
  cn,
  formatContextWindow,
  useToast,
  type ComboboxOption,
} from '../components/ui';
import {
  DEFAULT_OVERRIDE_SCHEMA,
  getOverrideSchema,
  getSessionRouting,
  manageSession,
} from '../lib/api';
import type {
  ModelCatalogEntry,
  ModelSource,
  OverrideFieldSchema,
  ProfileEntry,
  RoutingRoleView,
  RoutingTargetProfile,
} from '../lib/types';

function contextMeterWidthClass(tokens: number | null | undefined): string {
  if (!tokens || tokens <= 0) return 'w-1/6';
  if (tokens >= 1_000_000) return 'w-full';
  if (tokens >= 256_000) return 'w-5/6';
  if (tokens >= 128_000) return 'w-2/3';
  if (tokens >= 64_000) return 'w-1/2';
  if (tokens >= 32_000) return 'w-1/3';
  return 'w-1/4';
}

/** Stands for a setting this chat leaves to its profile. */
const PROFILE_DEFAULT = 'profile-default';

const DEFAULT_ROLES: Array<{ key: string; title: string; description: string }> = [
  {
    key: 'planner',
    title: 'Planner',
    description:
      'Architectural decomposition and multi-step implementation plans.',
  },
  {
    key: 'implementer',
    title: 'Implementer',
    description: 'Code authoring, edits, and tool-driven execution.',
  },
  {
    key: 'reviewer',
    title: 'Reviewer',
    description: 'Verification, audit, and /escalate target model.',
  },
  {
    key: 'small',
    title: 'Utility / Small',
    description:
      'Fast context compaction, title generation, and memory extraction.',
  },
];

export interface SettingsStudioModalProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  sessionId: string | null;
  activeProfile: string;
  activeModel: string;
  profiles: ProfileEntry[];
  models: ModelCatalogEntry[];
  modelSource: ModelSource;
  sessionOverrides: Record<string, string>;
  demoMode?: boolean;
  onSwitchProfile: (profile: string) => Promise<void> | void;
  onSelectModel: (modelId: string) => Promise<void> | void;
  /** Resolves to whether the host accepted the change. */
  onApplyOverride: (key: string, value: string | null) => Promise<boolean>;
  onResetAllOverrides: () => Promise<void> | void;
}

/** A whole number the host accepts only within a range. */
function NumberField({
  label,
  value,
  min,
  max,
  step,
  onApply,
}: {
  label: string;
  value: string | undefined;
  min: number | null | undefined;
  max: number | null | undefined;
  step: number | null | undefined;
  onApply: (value: string | null) => Promise<boolean>;
}) {
  const [text, setText] = useState(value ?? '');
  const [problem, setProblem] = useState('');
  useEffect(() => {
    setText(value ?? '');
    setProblem('');
  }, [value]);

  const commit = async () => {
    const typed = text.trim();
    if (typed === (value ?? '')) {
      setProblem('');
      return;
    }
    if (!typed) {
      await onApply(null);
      return;
    }
    const number = Number(typed);
    if (
      !Number.isInteger(number) ||
      number < (min ?? 0) ||
      number > (max ?? Number.MAX_SAFE_INTEGER)
    ) {
      setProblem(
        `Enter a whole number from ${(min ?? 0).toLocaleString()}` +
          (max ? ` to ${max.toLocaleString()}.` : ' up.'),
      );
      return;
    }
    setProblem('');
    if (!(await onApply(String(number)))) setText(value ?? '');
  };

  return (
    <div className="flex flex-col gap-1">
      <input
        type="number"
        inputMode="numeric"
        aria-label={label}
        aria-invalid={Boolean(problem)}
        value={text}
        min={min ?? undefined}
        max={max ?? undefined}
        step={step ?? 1}
        placeholder="Profile default"
        onChange={(e) => setText(e.target.value)}
        onBlur={() => void commit()}
        onKeyDown={(e) => {
          if (e.key === 'Enter') {
            e.preventDefault();
            void commit();
          }
        }}
        className="h-8 w-40 rounded-lg border border-line-strong bg-surface px-3 font-mono text-xs text-ink placeholder:text-faint"
      />
      {problem && (
        <span role="alert" className="text-xs text-rose">
          {problem}
        </span>
      )}
    </div>
  );
}

export function SettingsStudioModal({
  open,
  onOpenChange,
  sessionId,
  activeProfile,
  activeModel,
  profiles,
  models,
  modelSource,
  sessionOverrides,
  demoMode = false,
  onSwitchProfile,
  onSelectModel,
  onApplyOverride,
  onResetAllOverrides,
}: SettingsStudioModalProps) {
  const { pushToast } = useToast();
  const [activeTab, setActiveTab] = useState('models');
  const [modelSearch, setModelSearch] = useState('');
  const [schemaFields, setSchemaFields] = useState<OverrideFieldSchema[]>(
    DEFAULT_OVERRIDE_SCHEMA,
  );
  const [routingRoles, setRoutingRoles] = useState<RoutingRoleView[]>([]);
  const [routingTargets, setRoutingTargets] = useState<RoutingTargetProfile[]>(
    [],
  );
  const [escalateOnStall, setEscalateOnStall] = useState(false);
  const [maxReviewCycles, setMaxReviewCycles] = useState(3);
  const [customAssignment, setCustomAssignment] = useState('');
  const [escalating, setEscalating] = useState(false);
  const [sliderDrafts, setSliderDrafts] = useState<Record<string, number>>({});
  const dropDraft = (key: string) =>
    setSliderDrafts((prev) => {
      const next = { ...prev };
      delete next[key];
      return next;
    });

  // A value dragged to in one chat says nothing about another.
  useEffect(() => setSliderDrafts({}), [open, sessionId]);

  useEffect(() => {
    if (!open) return;
    let cancelled = false;

    void (async () => {
      const schema = await getOverrideSchema();
      if (!cancelled && schema.fields.length > 0) {
        setSchemaFields(schema.fields);
      }
      if (sessionId && !demoMode) {
        try {
          const routing = await getSessionRouting(sessionId);
          if (!cancelled) {
            setRoutingRoles(routing.roles ?? []);
            setRoutingTargets(routing.targets ?? []);
            if (typeof routing.escalate_on_stall === 'boolean') {
              setEscalateOnStall(routing.escalate_on_stall);
            }
            if (typeof routing.max_review_cycles === 'number') {
              setMaxReviewCycles(routing.max_review_cycles);
            }
          }
        } catch {
          if (!cancelled) setRoutingRoles([]);
        }
      } else if (!cancelled) {
        setRoutingRoles([]);
        setEscalateOnStall(
          sessionOverrides['routing.escalate_on_stall'] === 'true',
        );
        setMaxReviewCycles(
          Number(sessionOverrides['routing.max_review_cycles']) || 3,
        );
        setRoutingTargets([
          {
            profile: activeProfile || 'local',
            source: modelSource,
            models,
          },
        ]);
      }
    })();

    return () => {
      cancelled = true;
    };
  }, [open, sessionId, demoMode, activeProfile, modelSource, models]);

  const profileOptions: ComboboxOption[] = useMemo(
    () =>
      profiles.map((p) => ({
        value: p.name,
        label: p.name,
        subtitle: p.endpoint || p.api || undefined,
        badge: p.name === activeProfile ? 'Active' : undefined,
        badgeVariant: 'accent',
      })),
    [profiles, activeProfile],
  );

  const filteredModels = useMemo(() => {
    const q = modelSearch.trim().toLowerCase();
    if (!q) return models;
    return models.filter((m) => m.id.toLowerCase().includes(q));
  }, [models, modelSearch]);

  const routingTargetOptions: ComboboxOption[] = useMemo(() => {
    const opts: ComboboxOption[] = [
      { value: '__inherit__', label: 'Inherit session model', badge: 'Default' },
      { value: 'unset', label: 'Disabled (unset)' },
    ];
    for (const target of routingTargets) {
      const groupHeading = `${target.profile} · ${target.source === 'config_fallback' ? 'Config fallback' : 'Live from server'}`;
      opts.push({
        value: `${target.profile}/`,
        label: `${target.profile} (profile default)`,
        group: groupHeading,
      });
      for (const m of target.models) {
        const entry =
          typeof m === 'string' ? { id: m, context_window: null } : m;
        opts.push({
          value: `${target.profile}/${entry.id}`,
          label: entry.id,
          subtitle: target.profile,
          contextWindow: entry.context_window,
          group: groupHeading,
        });
      }
    }
    return opts;
  }, [routingTargets]);

  const getOverrideVal = useCallback(
    (key: string): string | undefined => {
      if (key in sessionOverrides) return sessionOverrides[key];
      const short = key.replace(/^completion\./, '');
      if (short in sessionOverrides) return sessionOverrides[short];
      return undefined;
    },
    [sessionOverrides],
  );

  const handleEscalate = async () => {
    if (!sessionId && !demoMode) {
      pushToast({
        tone: 'info',
        title: 'Start a conversation first',
        description: 'Role escalation applies to an active chat session.',
      });
      return;
    }
    setEscalating(true);
    try {
      if (!demoMode && sessionId) {
        await manageSession(sessionId, { action: 'escalate' });
      }
      pushToast({
        tone: 'success',
        title: 'Escalated session to Reviewer model',
      });
    } catch (err) {
      pushToast({
        tone: 'error',
        title: 'Could not escalate session',
        description: err instanceof Error ? err.message : 'Request failed',
      });
    } finally {
      setEscalating(false);
    }
  };

  const handleCustomSubmit = async () => {
    const raw = customAssignment.trim();
    const eq = raw.indexOf('=');
    if (eq <= 0) {
      pushToast({
        tone: 'warning',
        title: 'Expected key=value syntax',
        description: 'Example: completion.top_k=40 or request_timeout_secs=180',
      });
      return;
    }
    const key = raw.slice(0, eq).trim();
    const val = raw.slice(eq + 1).trim();
    if (await onApplyOverride(key, val)) setCustomAssignment('');
  };

  const overrideCount = Object.keys(sessionOverrides).length;

  return (
    <Modal
      id="settings-dialog"
      ariaLabel="Model and session"
      open={open}
      onOpenChange={onOpenChange}
      size="xl"
      icon={<Sliders className="h-4 w-4" />}
      title="Studio Settings & Model Controls"
      description="Live server model discovery, sampling sliders, context budgets, and multi-role routing."
      headerRight={
        overrideCount > 0 ? (
          <Badge variant="accent" size="sm">
            {overrideCount} {overrideCount === 1 ? 'override' : 'overrides'}
          </Badge>
        ) : undefined
      }
    >
      <Tabs value={activeTab} onValueChange={setActiveTab}>
        <TabsList className="w-full justify-start">
          <TabsTrigger value="models" icon={<Cpu className="h-3.5 w-3.5" />}>
            Models &amp; Profile
          </TabsTrigger>
          <TabsTrigger
            value="generation"
            icon={<Sliders className="h-3.5 w-3.5" />}
            count={overrideCount > 0 ? overrideCount : undefined}
          >
            Generation Controls
          </TabsTrigger>
          <TabsTrigger value="routing" icon={<GitFork className="h-3.5 w-3.5" />}>
            Role Routing
          </TabsTrigger>
        </TabsList>

        {/* TAB 1: MODELS & PROFILE */}
        <TabsContent value="models" className="flex flex-col gap-4">
          <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-line bg-bg-subtle/65 p-3.5">
            <div className="flex min-w-0 flex-1 flex-col gap-1">
              <span className="text-xs font-medium text-muted">
                Endpoint Profile
              </span>
              <div className="flex flex-wrap items-center gap-2">
                <SearchableCombobox
                  value={activeProfile}
                  onValueChange={(next) => void onSwitchProfile(next)}
                  options={profileOptions}
                  searchPlaceholder="Filter profiles…"
                  triggerIcon={<Layers className="h-3.5 w-3.5" />}
                  triggerClassName="min-w-[13rem]"
                />
                <ModelProvenanceBadge
                  source={modelSource}
                  count={models.length}
                />
              </div>
            </div>

            <Button
              variant="secondary"
              size="sm"
              loading={escalating}
              leftIcon={<ArrowUpCircle className="h-3.5 w-3.5 text-accent" />}
              onClick={() => void handleEscalate()}
            >
              Escalate to Reviewer
            </Button>
          </div>

          <div
            id="models-meta"
            className="flex items-center justify-between text-xs text-muted"
          >
            <span>
              {models.length} {models.length === 1 ? 'model' : 'models'} · active
              model: <strong className="font-mono text-ink">{activeModel || 'default'}</strong>
            </span>
          </div>

          <div className="flex items-center gap-2 rounded-xl border border-line-strong bg-bg-subtle px-3 py-2">
            <Search className="h-3.5 w-3.5 shrink-0 text-muted" />
            <input
              type="text"
              value={modelSearch}
              onChange={(e) => setModelSearch(e.target.value)}
              placeholder="Filter server models by ID…"
              aria-label="Filter server models"
              className="w-full bg-transparent text-xs text-ink placeholder:text-faint focus:outline-none"
            />
          </div>

          <div
            id="models-list"
            className="grid max-h-[22rem] grid-cols-1 gap-2 overflow-y-auto pr-0.5 sm:grid-cols-2"
          >
            {filteredModels.map((entry) => {
              const isCurrent = entry.id === activeModel;
              const ctxLabel = formatContextWindow(entry.context_window);
              return (
                <button
                  key={entry.id}
                  type="button"
                  onClick={() => void onSelectModel(entry.id)}
                  className={cn(
                    'card flex cursor-pointer flex-col justify-between gap-2.5 rounded-xl border p-3 text-left transition-all',
                    isCurrent
                      ? 'border-accent bg-selected shadow-studio-sm'
                      : 'border-line bg-bg-subtle/45 hover:border-line-strong hover:bg-hover/60',
                  )}
                >
                  <div className="flex items-start justify-between gap-2">
                    <span className="break-all font-mono text-xs font-semibold text-ink">
                      {entry.id}
                    </span>
                    {isCurrent ? (
                      <Badge
                        variant="accent"
                        size="xs"
                        icon={<Check className="h-3 w-3" />}
                      >
                        Active
                      </Badge>
                    ) : (
                      <Badge variant="neutral" size="xs">
                        Use model
                      </Badge>
                    )}
                  </div>

                  <div className="flex items-center justify-between gap-2">
                    <div className="h-1.5 flex-1 overflow-hidden rounded-full bg-raised">
                      <div
                        className={cn(
                          'h-full rounded-full transition-all',
                          isCurrent ? 'bg-accent' : 'bg-muted/50',
                          contextMeterWidthClass(entry.context_window),
                        )}
                      />
                    </div>
                    <span className="font-mono text-[10.5px] text-muted tabular-nums">
                      {ctxLabel ?? 'Server default ctx'}
                    </span>
                  </div>
                </button>
              );
            })}

            {filteredModels.length === 0 && (
              <div className="col-span-full rounded-xl border border-dashed border-line py-8 text-center text-xs text-muted">
                No models matched &ldquo;{modelSearch}&rdquo;.
              </div>
            )}
          </div>
        </TabsContent>

        {/* TAB 2: GENERATION CONTROLS */}
        <TabsContent value="generation" className="flex flex-col gap-4">
          <div className="flex items-center justify-between gap-2">
            <span className="text-xs text-muted">
              Fine-tune sampling, reasoning effort, and host behavior for this
              session without editing <code className="font-mono">config.toml</code>.
            </span>
            {overrideCount > 0 && (
              <Button
                variant="ghost"
                size="xs"
                leftIcon={<RotateCcw className="h-3 w-3" />}
                onClick={() => {
                  setSliderDrafts({});
                  void onResetAllOverrides();
                }}
              >
                Reset all overrides
              </Button>
            )}
          </div>

          <div className="flex flex-col gap-3">
            {schemaFields.map((field) => {
              const rawOverride = getOverrideVal(field.key);
              const isOverridden = rawOverride !== undefined;

              if (field.kind === 'slider') {
                const min = field.min ?? 0;
                const max = field.max ?? 1;
                const step = field.step ?? 0.05;
                const defaultNumeric = field.key.includes('penalty')
                  ? 0.0
                  : field.key.includes('temperature')
                    ? 0.7
                    : field.key.includes('top_p')
                      ? 1.0
                      : field.key.includes('compact')
                        ? 80
                        : min <= 0 && max >= 0
                          ? 0
                          : min;
                const hasDraft = sliderDrafts[field.key] !== undefined;
                const isUnset = !isOverridden && !hasDraft;
                const currentVal =
                  sliderDrafts[field.key] ??
                  (rawOverride !== undefined &&
                  !Number.isNaN(Number(rawOverride))
                    ? Number(rawOverride)
                    : defaultNumeric);

                return (
                  <div
                    key={field.key}
                    className="rounded-xl border border-line bg-bg-subtle/50 p-3.5"
                  >
                    <Slider
                      label={field.label}
                      description={field.description}
                      value={currentVal}
                      min={min}
                      max={max}
                      step={step}
                      unset={isUnset}
                      overridden={isOverridden}
                      formatValue={(v) =>
                        field.key.includes('percent')
                          ? `${Math.round(v)}%`
                          : Number.isInteger(step)
                            ? String(Math.round(v))
                            : v.toFixed(2)
                      }
                      onValueChange={(val) =>
                        setSliderDrafts((prev) => ({
                          ...prev,
                          [field.key]: val,
                        }))
                      }
                      onValueCommit={(val) => {
                        const formatted = Number.isInteger(step)
                          ? String(Math.round(val))
                          : String(Number(val.toFixed(2)));
                        void onApplyOverride(field.key, formatted).then(() =>
                          dropDraft(field.key),
                        );
                      }}
                      onReset={() => {
                        dropDraft(field.key);
                        void onApplyOverride(field.key, null);
                      }}
                    />
                  </div>
                );
              }

              if (field.kind === 'boolean') {
                // The page does not know what the profile says, so it does not
                // show a switch in a position nobody put it in.
                return (
                  <div
                    key={field.key}
                    className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-line bg-bg-subtle/50 px-3.5 py-2.5"
                  >
                    <div className="min-w-0">
                      <span className="text-[13px] font-medium text-ink">
                        {field.label}
                      </span>
                      <p className="m-0 mt-0.5 text-xs text-muted">
                        {field.description}
                      </p>
                    </div>
                    <SegmentedControl
                      value={rawOverride ?? PROFILE_DEFAULT}
                      ariaLabel={field.label}
                      onValueChange={(next) =>
                        void onApplyOverride(
                          field.key,
                          next === PROFILE_DEFAULT ? null : next,
                        )
                      }
                      options={[
                        { value: PROFILE_DEFAULT, label: 'Profile default' },
                        { value: 'true', label: 'On' },
                        { value: 'false', label: 'Off' },
                      ]}
                    />
                  </div>
                );
              }

              if (field.kind === 'enum' && Array.isArray(field.options)) {
                return (
                  <div
                    key={field.key}
                    className="flex flex-col gap-2 rounded-xl border border-line bg-bg-subtle/50 p-3.5"
                  >
                    <div className="flex items-center justify-between gap-2">
                      <div className="flex items-center gap-2">
                        <span className="text-[13px] font-medium text-ink">
                          {field.label}
                        </span>
                        {isOverridden && (
                          <Badge variant="accent" size="xs">
                            Overridden
                          </Badge>
                        )}
                      </div>
                      {isOverridden && (
                        <button
                          type="button"
                          onClick={() => void onApplyOverride(field.key, null)}
                          className="inline-flex cursor-pointer items-center gap-1 rounded-md border border-line bg-raised px-1.5 py-0.5 text-[10.5px] font-medium text-muted hover:text-ink"
                        >
                          <RotateCcw className="h-2.5 w-2.5" />
                          Reset
                        </button>
                      )}
                    </div>
                    <SegmentedControl
                      value={rawOverride ?? PROFILE_DEFAULT}
                      ariaLabel={field.label}
                      className="flex-wrap"
                      onValueChange={(next) =>
                        void onApplyOverride(
                          field.key,
                          next === PROFILE_DEFAULT ? null : next,
                        )
                      }
                      options={[
                        { value: PROFILE_DEFAULT, label: 'Profile default' },
                        ...field.options
                          .filter((opt) => opt !== 'unset')
                          .map((opt) => ({ value: opt, label: opt })),
                      ]}
                    />
                    <p className="m-0 text-xs text-muted">{field.description}</p>
                  </div>
                );
              }

              const presets = (
                field.options ?? ['4096', '8192', '16384', '32768']
              ).filter(
                (preset) =>
                  preset === 'auto' ||
                  (Number(preset) >= (field.min ?? 0) &&
                    Number(preset) <= (field.max ?? Infinity)),
              );
              return (
                <div
                  key={field.key}
                  className="flex flex-col gap-2 rounded-xl border border-line bg-bg-subtle/50 p-3.5"
                >
                  <div className="flex items-center justify-between gap-2">
                    <div className="flex items-center gap-2">
                      <span className="text-[13px] font-medium text-ink">
                        {field.label}
                      </span>
                      {isOverridden && (
                        <Badge variant="accent" size="xs">
                          {rawOverride}
                        </Badge>
                      )}
                    </div>
                    {isOverridden && (
                      <button
                        type="button"
                        onClick={() => void onApplyOverride(field.key, null)}
                        className="inline-flex cursor-pointer items-center gap-1 rounded-md border border-line bg-raised px-1.5 py-0.5 text-[10.5px] font-medium text-muted hover:text-ink"
                      >
                        <RotateCcw className="h-2.5 w-2.5" />
                        Reset
                      </button>
                    )}
                  </div>
                  <div className="flex flex-wrap items-center gap-1.5">
                    <NumberField
                      label={field.label}
                      value={rawOverride}
                      min={field.min}
                      max={field.max}
                      step={1}
                      onApply={(next) => onApplyOverride(field.key, next)}
                    />
                    {presets.map((preset) => {
                      const selected =
                        rawOverride === preset ||
                        (!rawOverride && preset === 'auto');
                      return (
                        <button
                          key={preset}
                          type="button"
                          onClick={() =>
                            void onApplyOverride(
                              field.key,
                              preset === 'auto' ? null : preset,
                            )
                          }
                          className={cn(
                            'cursor-pointer rounded-lg border px-2.5 py-1 font-mono text-xs tabular-nums transition-colors',
                            selected
                              ? 'border-accent bg-accent-soft font-semibold text-accent'
                              : 'border-line bg-surface text-muted hover:border-line-strong hover:text-ink',
                          )}
                        >
                          {preset === 'auto'
                            ? 'Auto'
                            : Number(preset) >= 1024
                              ? `${Math.round(Number(preset) / 1024)}k`
                              : preset}
                        </button>
                      );
                    })}
                  </div>
                  <p className="m-0 text-xs text-muted">{field.description}</p>
                </div>
              );
            })}
          </div>

          <details className="group rounded-xl border border-line bg-bg-subtle/40 px-3.5 py-2.5">
            <summary className="flex cursor-pointer list-none items-center justify-between text-xs font-medium text-muted hover:text-ink">
              <span>Advanced custom key=value override</span>
              <ChevronDown className="h-3.5 w-3.5 transition-transform group-open:rotate-180" />
            </summary>
            <div className="mt-3 flex items-center gap-2">
              <input
                type="text"
                value={customAssignment}
                onChange={(e) => setCustomAssignment(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') {
                    e.preventDefault();
                    void handleCustomSubmit();
                  }
                }}
                placeholder="e.g. completion.top_k=40 or request_timeout_secs=180"
                className="h-8 flex-1 rounded-lg border border-line-strong bg-surface px-3 font-mono text-xs text-ink placeholder:text-faint"
              />
              <Button
                variant="secondary"
                size="sm"
                onClick={() => void handleCustomSubmit()}
              >
                Apply
              </Button>
            </div>
          </details>
        </TabsContent>

        {/* TAB 3: ROLE ROUTING */}
        <TabsContent value="routing" className="flex flex-col gap-3.5">
          <div className="flex items-center justify-between gap-2 rounded-xl border border-line bg-bg-subtle/50 px-3.5 py-2.5 text-xs text-muted">
            <div className="flex items-center gap-2">
              <Sparkles className="h-3.5 w-3.5 text-accent" />
              <span>
                Route planning, implementation, review, and compaction phases to
                specialized server-discovered models.
              </span>
            </div>
          </div>

          <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
            {DEFAULT_ROLES.map((roleMeta) => {
              const serverRole = routingRoles.find(
                (r) => r.role === roleMeta.key,
              );
              const overrideKey = `routing.${roleMeta.key}`;
              const currentTarget =
                sessionOverrides[overrideKey] ??
                serverRole?.target ??
                '__inherit__';

              return (
                <div
                  key={roleMeta.key}
                  className="card flex flex-col justify-between gap-2.5 rounded-xl border border-line bg-bg-subtle/50 p-3.5"
                >
                  <div>
                    <div className="flex items-center justify-between gap-2">
                      <span className="text-[13px] font-semibold text-ink">
                        {roleMeta.title}
                      </span>
                      {currentTarget !== '__inherit__' && (
                        <Badge variant="violet" size="xs">
                          Routed
                        </Badge>
                      )}
                    </div>
                    <p className="m-0 mt-0.5 text-xs text-muted">
                      {roleMeta.description}
                    </p>
                  </div>

                  <SearchableCombobox
                    value={currentTarget}
                    onValueChange={(next) =>
                      void onApplyOverride(
                        overrideKey,
                        next === '__inherit__' ? null : next,
                      )
                    }
                    options={routingTargetOptions}
                    allowCustomValue
                    searchPlaceholder="Search profile/model targets…"
                    triggerClassName="w-full"
                    popoverWidthClass="w-[22rem]"
                  />
                </div>
              );
            })}
          </div>

          <Switch
            label="Escalate to Reviewer on repeated stalls"
            description="Automatically hand off to the Reviewer role if the implementer stalls repeatedly."
            checked={escalateOnStall}
            onCheckedChange={(next) => {
              setEscalateOnStall(next);
              void onApplyOverride(
                'routing.escalate_on_stall',
                next ? 'true' : 'false',
              ).then((ok) => {
                if (!ok) setEscalateOnStall(!next);
              });
            }}
          />

          <div className="rounded-xl border border-line bg-bg-subtle/50 p-3.5">
            <Slider
              label="Max automated review cycles"
              description="Upper bound on implement/review loops during /plan execute --auto (1–10)."
              value={maxReviewCycles}
              min={1}
              max={10}
              step={1}
              onValueChange={setMaxReviewCycles}
              onValueCommit={(val) =>
                void onApplyOverride(
                  'routing.max_review_cycles',
                  String(Math.round(val)),
                )
              }
            />
          </div>
        </TabsContent>
      </Tabs>
    </Modal>
  );
}
