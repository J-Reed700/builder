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

const TOKEN_BUDGET_KEYS = new Set([
  'max_output_tokens',
  'context_tokens',
  'reasoning_budget_tokens',
]);

function getTokenPresets(field: OverrideFieldSchema): string[] {
  if (Array.isArray(field.options) && field.options.length > 0) {
    return field.options;
  }
  if (field.key === 'context_tokens') {
    return ['auto', '32768', '65536', '131072', '262144', '1048576'];
  }
  if (field.key === 'max_output_tokens') {
    return ['4096', '8192', '16384', '32768', '65536'];
  }
  return ['4096', '8192', '16384', '32768'];
}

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
  onApplyOverride: (
    key: string,
    value: string | null,
  ) => Promise<boolean | void> | boolean | void;
  onResetAllOverrides: () => Promise<boolean | void> | boolean | void;
  onEscalated?: () => Promise<void> | void;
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
  onEscalated,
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
  const [numberDrafts, setNumberDrafts] = useState<Record<string, string>>({});
  const hasSession = Boolean(sessionId) || demoMode;

  const refreshRouting = useCallback(async () => {
    if (!sessionId || demoMode) return;
    try {
      const routing = await getSessionRouting(sessionId);
      setRoutingRoles(routing.roles ?? []);
      setRoutingTargets(routing.targets ?? []);
      if (typeof routing.escalate_on_stall === 'boolean') {
        setEscalateOnStall(routing.escalate_on_stall);
      }
      if (typeof routing.max_review_cycles === 'number') {
        setMaxReviewCycles(routing.max_review_cycles);
      }
    } catch {
      // Routing unavailable without saved session
    }
  }, [sessionId, demoMode]);

  // Clear local slider and numeric input drafts on session switch or close
  useEffect(() => {
    setSliderDrafts({});
    setNumberDrafts({});
  }, [sessionId, open]);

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
          // Routing unavailable without saved session
        }
      } else if (!cancelled) {
        setRoutingRoles([]);
        setEscalateOnStall(false);
        setMaxReviewCycles(3);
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

  const applyOverrideSafe = useCallback(
    async (key: string, value: string | null): Promise<boolean> => {
      try {
        const result = await onApplyOverride(key, value);
        return result !== false;
      } catch {
        return false;
      }
    },
    [onApplyOverride],
  );

  const handleResetAll = async () => {
    setSliderDrafts({});
    setNumberDrafts({});
    await onResetAllOverrides();
  };

  const handleEscalate = async () => {
    if (!hasSession) {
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
        await onEscalated?.();
        await refreshRouting();
      } else {
        await onEscalated?.();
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
    const ok = await applyOverrideSafe(key, val);
    if (ok) {
      setCustomAssignment('');
    }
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

            <div className="flex flex-col items-end gap-1">
              <Button
                variant="secondary"
                size="sm"
                loading={escalating}
                disabled={!hasSession}
                title={
                  !hasSession
                    ? 'Start a conversation first to escalate to Reviewer'
                    : undefined
                }
                leftIcon={<ArrowUpCircle className="h-3.5 w-3.5 text-accent" />}
                onClick={() => void handleEscalate()}
              >
                Escalate to Reviewer
              </Button>
              {!hasSession && (
                <span className="text-[11px] text-faint">
                  Start a conversation first to escalate.
                </span>
              )}
            </div>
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
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="text-xs text-muted">
              {hasSession ? (
                <>
                  Fine-tune sampling, reasoning effort, and host behavior for
                  this session without editing{' '}
                  <code className="font-mono">config.toml</code>.
                </>
              ) : (
                <>
                  Configure overrides for your next conversation — they will be
                  applied automatically on your first message.
                </>
              )}
            </span>
            {overrideCount > 0 && (
              <Button
                variant="ghost"
                size="xs"
                leftIcon={<RotateCcw className="h-3 w-3" />}
                onClick={() => void handleResetAll()}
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
                        void applyOverrideSafe(field.key, formatted).then(
                          () => {
                            setSliderDrafts((prev) => {
                              const next = { ...prev };
                              delete next[field.key];
                              return next;
                            });
                          },
                        );
                      }}
                      onReset={() => {
                        setSliderDrafts((prev) => {
                          const next = { ...prev };
                          delete next[field.key];
                          return next;
                        });
                        void applyOverrideSafe(field.key, null);
                      }}
                    />
                  </div>
                );
              }

              if (field.kind === 'boolean') {
                const boolState: '__default__' | 'true' | 'false' =
                  rawOverride === 'true'
                    ? 'true'
                    : rawOverride === 'false'
                      ? 'false'
                      : '__default__';
                return (
                  <div
                    key={field.key}
                    className="flex flex-col gap-2 rounded-xl border border-line bg-bg-subtle/50 p-3.5"
                  >
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="flex items-center gap-2">
                        <span className="text-[13px] font-medium text-ink">
                          {field.label}
                        </span>
                        {isOverridden ? (
                          <Badge variant="accent" size="xs">
                            Overridden
                          </Badge>
                        ) : (
                          <Badge variant="neutral" size="xs">
                            Default
                          </Badge>
                        )}
                      </div>
                      <div className="flex items-center gap-2">
                        {isOverridden && (
                          <button
                            type="button"
                            onClick={() => void applyOverrideSafe(field.key, null)}
                            className="inline-flex cursor-pointer items-center gap-1 rounded-md border border-line bg-raised px-1.5 py-0.5 text-[10.5px] font-medium text-muted hover:text-ink"
                          >
                            <RotateCcw className="h-2.5 w-2.5" />
                            Reset
                          </button>
                        )}
                        <SegmentedControl<'__default__' | 'true' | 'false'>
                          size="xs"
                          ariaLabel={field.label}
                          value={boolState}
                          onValueChange={(next) =>
                            void applyOverrideSafe(
                              field.key,
                              next === '__default__' ? null : next,
                            )
                          }
                          options={[
                            { value: '__default__', label: 'Default' },
                            { value: 'true', label: 'On' },
                            { value: 'false', label: 'Off' },
                          ]}
                        />
                      </div>
                    </div>
                    <p className="m-0 text-xs text-muted">{field.description}</p>
                  </div>
                );
              }

              if (field.kind === 'enum' && Array.isArray(field.options)) {
                const hasExplicitUnset = field.options.includes('unset');
                const defaultToken = hasExplicitUnset ? 'unset' : '__default__';
                const currentEnum = rawOverride ?? defaultToken;
                const enumOptions = hasExplicitUnset
                  ? field.options.map((opt) => ({
                      value: opt,
                      label: opt === 'unset' ? 'Default' : opt,
                    }))
                  : [
                      { value: '__default__', label: 'Default' },
                      ...field.options.map((opt) => ({
                        value: opt,
                        label: opt,
                      })),
                    ];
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
                        {isOverridden ? (
                          <Badge variant="accent" size="xs">
                            Overridden
                          </Badge>
                        ) : (
                          <Badge variant="neutral" size="xs">
                            Default
                          </Badge>
                        )}
                      </div>
                      {isOverridden && (
                        <button
                          type="button"
                          onClick={() => void applyOverrideSafe(field.key, null)}
                          className="inline-flex cursor-pointer items-center gap-1 rounded-md border border-line bg-raised px-1.5 py-0.5 text-[10.5px] font-medium text-muted hover:text-ink"
                        >
                          <RotateCcw className="h-2.5 w-2.5" />
                          Reset
                        </button>
                      )}
                    </div>
                    <SegmentedControl
                      ariaLabel={field.label}
                      value={currentEnum}
                      onValueChange={(next) =>
                        void applyOverrideSafe(
                          field.key,
                          next === defaultToken ? null : next,
                        )
                      }
                      options={enumOptions}
                    />
                    <p className="m-0 text-xs text-muted">{field.description}</p>
                  </div>
                );
              }

              const hasExplicitOptions =
                Array.isArray(field.options) && field.options.length > 0;
              const isTokenField =
                hasExplicitOptions || TOKEN_BUDGET_KEYS.has(field.key);

              if (isTokenField) {
                const presets = getTokenPresets(field);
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
                        {isOverridden ? (
                          <Badge variant="accent" size="xs">
                            {rawOverride}
                          </Badge>
                        ) : (
                          <Badge variant="neutral" size="xs">
                            Default
                          </Badge>
                        )}
                      </div>
                      {isOverridden && (
                        <button
                          type="button"
                          onClick={() => void applyOverrideSafe(field.key, null)}
                          className="inline-flex cursor-pointer items-center gap-1 rounded-md border border-line bg-raised px-1.5 py-0.5 text-[10.5px] font-medium text-muted hover:text-ink"
                        >
                          <RotateCcw className="h-2.5 w-2.5" />
                          Reset
                        </button>
                      )}
                    </div>
                    <div className="flex flex-wrap items-center gap-1.5">
                      {presets.map((preset) => {
                        const selected =
                          rawOverride === preset ||
                          (!rawOverride && preset === 'auto');
                        return (
                          <button
                            key={preset}
                            type="button"
                            onClick={() =>
                              void applyOverrideSafe(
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
              }

              // Numeric override field without token presets: real numeric input + bounded slider for small ranges
              const min = typeof field.min === 'number' ? field.min : undefined;
              const max = typeof field.max === 'number' ? field.max : undefined;
              const step = typeof field.step === 'number' ? field.step : 1;
              const isSmallBoundedRange =
                min !== undefined && max !== undefined && max - min <= 100;
              const draftText = numberDrafts[field.key] ?? rawOverride ?? '';

              const commitNumericText = async (rawText: string) => {
                const trimmed = rawText.trim();
                if (!trimmed) {
                  setNumberDrafts((prev) => {
                    const next = { ...prev };
                    delete next[field.key];
                    return next;
                  });
                  if (isOverridden) {
                    await applyOverrideSafe(field.key, null);
                  }
                  return;
                }
                const parsed = Number(trimmed);
                if (
                  !Number.isFinite(parsed) ||
                  (min !== undefined && parsed < min) ||
                  (max !== undefined && parsed > max)
                ) {
                  const rangeHint =
                    min !== undefined && max !== undefined
                      ? `between ${min} and ${max}`
                      : 'a valid number';
                  pushToast({
                    tone: 'warning',
                    title: `Invalid ${field.label}`,
                    description: `Enter a value ${rangeHint}.`,
                  });
                  setNumberDrafts((prev) => {
                    const next = { ...prev };
                    delete next[field.key];
                    return next;
                  });
                  return;
                }
                const formatted = Number.isInteger(step)
                  ? String(Math.round(parsed))
                  : String(parsed);
                await applyOverrideSafe(field.key, formatted);
                setNumberDrafts((prev) => {
                  const next = { ...prev };
                  delete next[field.key];
                  return next;
                });
              };

              const numericSliderVal =
                sliderDrafts[field.key] ??
                (rawOverride !== undefined &&
                !Number.isNaN(Number(rawOverride))
                  ? Number(rawOverride)
                  : min ?? 0);
              const numericSliderUnset =
                !isOverridden && sliderDrafts[field.key] === undefined;

              return (
                <div
                  key={field.key}
                  className="flex flex-col gap-2 rounded-xl border border-line bg-bg-subtle/50 p-3.5"
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-2">
                      <label
                        htmlFor={`override-num-${field.key}`}
                        className="text-[13px] font-medium text-ink"
                      >
                        {field.label}
                      </label>
                      {isOverridden ? (
                        <Badge variant="accent" size="xs">
                          {field.key.includes('percent')
                            ? `${rawOverride}%`
                            : rawOverride}
                        </Badge>
                      ) : (
                        <Badge variant="neutral" size="xs">
                          Default
                        </Badge>
                      )}
                    </div>
                    <div className="flex items-center gap-1.5">
                      {isOverridden && (
                        <button
                          type="button"
                          onClick={() => {
                            setSliderDrafts((prev) => {
                              const next = { ...prev };
                              delete next[field.key];
                              return next;
                            });
                            setNumberDrafts((prev) => {
                              const next = { ...prev };
                              delete next[field.key];
                              return next;
                            });
                            void applyOverrideSafe(field.key, null);
                          }}
                          className="inline-flex cursor-pointer items-center gap-1 rounded-md border border-line bg-raised px-1.5 py-0.5 text-[10.5px] font-medium text-muted hover:text-ink"
                        >
                          <RotateCcw className="h-2.5 w-2.5" />
                          Reset
                        </button>
                      )}
                      <input
                        id={`override-num-${field.key}`}
                        type="number"
                        aria-label={field.label}
                        min={min}
                        max={max}
                        step={step}
                        value={draftText}
                        placeholder={
                          min !== undefined && max !== undefined
                            ? `${min}–${max}`
                            : 'Default'
                        }
                        onChange={(e) =>
                          setNumberDrafts((prev) => ({
                            ...prev,
                            [field.key]: e.target.value,
                          }))
                        }
                        onBlur={(e) => {
                          if (field.key in numberDrafts) {
                            void commitNumericText(e.target.value);
                          }
                        }}
                        onKeyDown={(e) => {
                          if (e.key === 'Enter') {
                            e.preventDefault();
                            void commitNumericText(e.currentTarget.value);
                          }
                        }}
                        className="h-7 w-24 rounded-lg border border-line-strong bg-surface px-2.5 font-mono text-xs text-ink tabular-nums placeholder:text-faint"
                      />
                    </div>
                  </div>
                  {isSmallBoundedRange &&
                    min !== undefined &&
                    max !== undefined && (
                      <Slider
                        ariaLabel={`${field.label} slider`}
                        value={numericSliderVal}
                        min={min}
                        max={max}
                        step={step}
                        showValue={false}
                        unset={numericSliderUnset}
                        onValueChange={(val) => {
                          setSliderDrafts((prev) => ({
                            ...prev,
                            [field.key]: val,
                          }));
                          setNumberDrafts((prev) => ({
                            ...prev,
                            [field.key]: String(Math.round(val)),
                          }));
                        }}
                        onValueCommit={(val) => {
                          const formatted = String(Math.round(val));
                          void applyOverrideSafe(field.key, formatted).then(
                            () => {
                              setSliderDrafts((prev) => {
                                const next = { ...prev };
                                delete next[field.key];
                                return next;
                              });
                              setNumberDrafts((prev) => {
                                const next = { ...prev };
                                delete next[field.key];
                                return next;
                              });
                            },
                          );
                        }}
                      />
                    )}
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
          {!hasSession && (
            <div
              id="routing-session-hint"
              className="rounded-xl border border-amber-line bg-amber-soft/60 px-3.5 py-2.5 text-xs text-amber"
            >
              Start a conversation first to configure per-session Role Routing
              and review escalation controls.
            </div>
          )}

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
                    disabled={!hasSession}
                    onValueChange={(next) => {
                      if (!hasSession) return;
                      void applyOverrideSafe(
                        overrideKey,
                        next === '__inherit__' ? null : next,
                      );
                    }}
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
            disabled={!hasSession}
            onCheckedChange={(next) => {
              if (!hasSession) return;
              void applyOverrideSafe(
                'routing.escalate_on_stall',
                next ? 'true' : 'false',
              ).then((ok) => {
                if (ok) setEscalateOnStall(next);
              });
            }}
          />

          <div className="rounded-xl border border-line bg-bg-subtle/50 p-3.5">
            <Slider
              label="Max automated review cycles"
              description="Upper bound on implement/review loops during /plan execute --auto (1–10)."
              value={sliderDrafts['routing.max_review_cycles'] ?? maxReviewCycles}
              min={1}
              max={10}
              step={1}
              disabled={!hasSession}
              onValueChange={(val) => {
                if (!hasSession) return;
                setSliderDrafts((prev) => ({
                  ...prev,
                  'routing.max_review_cycles': val,
                }));
              }}
              onValueCommit={(val) => {
                if (!hasSession) return;
                const rounded = Math.round(val);
                void applyOverrideSafe(
                  'routing.max_review_cycles',
                  String(rounded),
                ).then((ok) => {
                  if (ok) setMaxReviewCycles(rounded);
                  setSliderDrafts((prev) => {
                    const next = { ...prev };
                    delete next['routing.max_review_cycles'];
                    return next;
                  });
                });
              }}
            />
          </div>
        </TabsContent>
      </Tabs>
    </Modal>
  );
}
