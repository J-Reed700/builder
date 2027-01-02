import type {
  ApprovalMode,
  ApprovalReplyRequest,
  ChangesResponse,
  ChatManageRequest,
  CommandsResponse,
  CreateScheduleRequest,
  DiagnosticsResponse,
  DirectoryListingResponse,
  DiscardChangeRequest,
  DiscardChangeResponse,
  FileReadResponse,
  FileSearchMatch,
  FileSearchResponse,
  FoldersListingResponse,
  ForkRequest,
  ForkResponse,
  GatewayInvitationResponse,
  GatewayStatusResponse,
  HistoryPageResponse,
  HostStatusResponse,
  ManageScheduleRequest,
  McpAppCallResponse,
  McpAppDescriptor,
  McpAppResourceResponse,
  MemoriesListResponse,
  MemoryConsolidateReport,
  MemoryItem,
  MemoryMutationRequest,
  MemoryStaleRemovalReport,
  ModelCatalogEntry,
  ModelSource,
  ModelsResponse,
  OverrideFieldSchema,
  OverrideSchemaResponse,
  PauseRequest,
  ProfilesResponse,
  RoutingViewResponse,
  RunRequest,
  RunResponse,
  ScheduleItem,
  SchedulePreviewResponse,
  SchedulesListResponse,
  SessionInfoResponse,
  SessionsResponse,
  SseDeltaEvent,
  SseNoticeEvent,
  SseRunStateEvent,
  SseSubagentsEvent,
  SseTranscriptDirtyEvent,
  SubagentSnapshot,
  TimelineResponse,
  WorktreeSummary,
} from './types';

const TOKEN_STORAGE_KEY = 'buildog-remote-token';
const REQUEST_TIMEOUT_MS = 12_000;
const SSE_SILENCE_MS = 40_000;
const SSE_RETRY_MIN_MS = 150;
const SSE_RETRY_MAX_MS = 30_000;

let activeToken = '';
let connectionEpoch = 0;

export class ApiError extends Error {
  readonly status: number;
  readonly body: Record<string, unknown>;

  constructor(
    message: string,
    status: number,
    body: Record<string, unknown> = {},
  ) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.body = body;
  }

  get needsConfirmation(): boolean {
    return Boolean(this.body?.needs_confirmation);
  }

  get confirmationFiles(): string[] {
    return Array.isArray(this.body?.files)
      ? this.body.files.filter((f): f is string => typeof f === 'string')
      : [];
  }
}

export function setAuthToken(token: string): number {
  activeToken = token;
  connectionEpoch += 1;
  return connectionEpoch;
}

export function getAuthToken(): string {
  return activeToken;
}

export function getConnectionEpoch(): number {
  return connectionEpoch;
}

export function savedToken(): string {
  try {
    return localStorage.getItem(TOKEN_STORAGE_KEY) || '';
  } catch {
    return '';
  }
}

export function rememberToken(token: string): void {
  try {
    if (token) {
      localStorage.setItem(TOKEN_STORAGE_KEY, token);
    } else {
      localStorage.removeItem(TOKEN_STORAGE_KEY);
    }
  } catch {
    // Storage unavailable
  }
}

export function createRequestId(): string {
  if (
    typeof crypto !== 'undefined' &&
    typeof crypto.randomUUID === 'function'
  ) {
    return crypto.randomUUID();
  }
  return 'xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx'.replace(/[xy]/g, (ch) => {
    const r = (Math.random() * 16) | 0;
    const v = ch === 'x' ? r : (r & 0x3) | 0x8;
    return v.toString(16);
  });
}

function buildQuery(
  params: Record<string, string | number | boolean | null | undefined>,
): string {
  const search = new URLSearchParams();
  for (const [key, val] of Object.entries(params)) {
    if (val !== undefined && val !== null && val !== '') {
      search.set(key, String(val));
    }
  }
  const str = search.toString();
  return str ? `?${str}` : '';
}

function createTimeoutSignal(ms: number, upstream?: AbortSignal): AbortSignal | undefined {
  const hasTimeout = typeof AbortSignal !== 'undefined' && typeof AbortSignal.timeout === 'function';
  if (!hasTimeout) return upstream;
  const timeout = AbortSignal.timeout(ms);
  if (upstream && typeof AbortSignal.any === 'function') {
    return AbortSignal.any([upstream, timeout]);
  }
  return upstream ?? timeout;
}

/**
 * The body of a reply. One that is cut off, as when the page reloads or the
 * connection drops, is an error even after a 200: the caller would otherwise
 * read a reply with nothing in it as the host's answer.
 */
async function replyBody(response: Response): Promise<Record<string, unknown>> {
  try {
    return (await response.json()) as Record<string, unknown>;
  } catch {
    if (response.ok) throw new Error("The host's reply was cut off");
    return { error: `Host returned HTTP ${response.status}` };
  }
}

export async function apiRequest<T>(
  path: string,
  body?: unknown,
  options?: { timeoutMs?: number; signal?: AbortSignal },
): Promise<T> {
  const epoch = connectionEpoch;
  const signal = createTimeoutSignal(
    options?.timeoutMs ?? REQUEST_TIMEOUT_MS,
    options?.signal,
  );

  const response = await fetch(`/api/${path}`, {
    method: body !== undefined ? 'POST' : 'GET',
    headers: {
      'X-Buildog-Token': activeToken,
      ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
    },
    body: body !== undefined ? JSON.stringify(body) : undefined,
    signal,
    cache: 'no-store',
  });

  const payload = await replyBody(response);

  if (epoch !== connectionEpoch) {
    throw new ApiError('Connection changed', 499, payload);
  }
  if (!response.ok) {
    const message =
      typeof payload?.error === 'string' && payload.error
        ? payload.error
        : `Request failed (HTTP ${response.status})`;
    throw new ApiError(message, response.status, payload);
  }
  return payload as T;
}

// ----------------------------------------------------------------------------
// Gateway & Host Status
// ----------------------------------------------------------------------------

export async function getGatewayStatus(): Promise<GatewayStatusResponse | null> {
  const response = await fetch('/api/gateway/status', {
    method: 'GET',
    signal: createTimeoutSignal(REQUEST_TIMEOUT_MS),
    cache: 'no-store',
  });
  const payload = (await response.json().catch(() => null)) as
    | (GatewayStatusResponse & { error?: string })
    | null;
  if (response.status === 404) return null;
  if (!response.ok) {
    const err = new ApiError(
      payload?.error || 'Gateway is unavailable',
      response.status,
      { gateway: true },
    );
    throw err;
  }
  if (payload?.mode !== 'gateway') return null;
  return payload;
}

export async function createGatewayInvitation(): Promise<GatewayInvitationResponse> {
  const response = await fetch('/api/gateway/invitations', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: '{}',
    signal: createTimeoutSignal(REQUEST_TIMEOUT_MS),
    cache: 'no-store',
  });
  const payload = response.ok
    ? await replyBody(response)
    : ((await response.json().catch(() => ({}))) as Record<string, unknown>);
  if (!response.ok) {
    throw new ApiError(
      (typeof payload.error === 'string' && payload.error) ||
        'Could not create a pairing command',
      response.status,
      payload,
    );
  }
  return payload as unknown as GatewayInvitationResponse;
}

export function getStatus(): Promise<HostStatusResponse> {
  return apiRequest<HostStatusResponse>('status');
}

// ----------------------------------------------------------------------------
// Server-First Models, Profiles, Overrides Schema & Routing
// ----------------------------------------------------------------------------

export function getProfiles(): Promise<ProfilesResponse> {
  return apiRequest<ProfilesResponse>('profiles');
}

export function getModels(params?: {
  session?: string | null;
  profile?: string | null;
}): Promise<ModelsResponse> {
  const query = buildQuery({
    session: params?.session,
    profile: params?.profile,
  });
  return apiRequest<ModelsResponse>(`models${query}`);
}

export interface ResolvedModelCatalog {
  source: ModelSource;
  models: ModelCatalogEntry[];
  selectedModel: string;
  discoveryError?: string | null;
}

export function resolveServerFirstModels(options: {
  response: ModelsResponse | null;
  configuredFallback?: string | null;
  currentSelection?: string | null;
  pinnedSessionModel?: string | null;
  error?: string | null;
}): ResolvedModelCatalog {
  const {
    response,
    configuredFallback,
    currentSelection,
    pinnedSessionModel,
    error,
  } = options;

  const fallbackId = response?.configured_model || configuredFallback || '';
  const rawModels = response?.models ?? [];
  const isServerSource =
    rawModels.length > 0 && response?.source !== 'config_fallback';

  let entries: ModelCatalogEntry[];
  let source: ModelSource;

  if (isServerSource) {
    source = 'server';
    entries = [...rawModels];
  } else if (rawModels.length > 0) {
    source = 'config_fallback';
    entries = [...rawModels];
  } else {
    source = 'config_fallback';
    entries = [];
  }
  // A server may leave out a model it still accepts, such as an alias. The
  // configured one stays offered, so a new chat never switches away from it.
  if (fallbackId && !entries.some((m) => m.id === fallbackId)) {
    entries.unshift({ id: fallbackId, context_window: null });
  }
  if (
    isServerSource &&
    pinnedSessionModel &&
    !entries.some((m) => m.id === pinnedSessionModel)
  ) {
    entries.unshift({ id: pinnedSessionModel, context_window: null });
  }

  const ids = entries.map((m) => m.id);
  let selectedModel = '';
  if (pinnedSessionModel && ids.includes(pinnedSessionModel)) {
    selectedModel = pinnedSessionModel;
  } else if (currentSelection && ids.includes(currentSelection)) {
    selectedModel = currentSelection;
  } else if (fallbackId && ids.includes(fallbackId)) {
    selectedModel = fallbackId;
  } else if (ids.length > 0) {
    selectedModel = ids[0];
  }

  return {
    source,
    models: entries,
    selectedModel,
    discoveryError: response?.discovery_error ?? error ?? null,
  };
}

export const DEFAULT_OVERRIDE_SCHEMA: OverrideFieldSchema[] = [
  {
    key: 'completion.temperature',
    label: 'Temperature',
    group: 'Sampling',
    kind: 'slider',
    min: 0,
    max: 2,
    step: 0.05,
    description:
      'Controls randomness vs determinism in token sampling (0.0–2.0).',
  },
  {
    key: 'completion.top_p',
    label: 'Top P (Nucleus)',
    group: 'Sampling',
    kind: 'slider',
    min: 0,
    max: 1,
    step: 0.05,
    description: 'Cumulative probability cutoff for nucleus sampling (0.0–1.0).',
  },
  {
    key: 'reasoning_effort',
    label: 'Reasoning Effort',
    group: 'Reasoning',
    kind: 'enum',
    options: ['unset', 'low', 'medium', 'high', 'max'],
    description: 'Thinking depth requested from reasoning-capable models.',
  },
  {
    key: 'max_output_tokens',
    label: 'Max Output Tokens',
    group: 'Context & Budget',
    kind: 'number',
    min: 256,
    max: 131072,
    step: 1024,
    options: ['4096', '8192', '16384', '32768', '65536'],
    description: 'Maximum tokens reserved for each assistant reply.',
  },
  {
    key: 'context_tokens',
    label: 'Context Window Cap',
    group: 'Context & Budget',
    kind: 'number',
    min: 4096,
    max: 2097152,
    step: 4096,
    options: ['auto', '32768', '65536', '131072', '262144', '1048576'],
    description: 'Override max context window tokens, or auto for server limit.',
  },
  {
    key: 'stream',
    label: 'Stream Responses',
    group: 'Host Behavior',
    kind: 'boolean',
    description: 'Stream tokens live as the model generates them.',
  },
  {
    key: 'tools',
    label: 'Workspace Tools',
    group: 'Host Behavior',
    kind: 'boolean',
    description:
      'Allow the model to invoke workspace file, search, and shell tools.',
  },
  {
    key: 'auto_compact',
    label: 'Auto-Compact Context',
    group: 'Host Behavior',
    kind: 'boolean',
    description:
      'Automatically compact conversation history near the context limit.',
  },
  {
    key: 'compact_at_percent',
    label: 'Auto-Compact Threshold (%)',
    group: 'Host Behavior',
    kind: 'slider',
    min: 50,
    max: 90,
    step: 5,
    description:
      'Context utilization percentage that triggers automatic compaction.',
  },
];

export async function getOverrideSchema(): Promise<OverrideSchemaResponse> {
  try {
    const res = await apiRequest<OverrideSchemaResponse>('override-schema');
    if (Array.isArray(res?.fields) && res.fields.length > 0) {
      return res;
    }
    return { fields: DEFAULT_OVERRIDE_SCHEMA };
  } catch {
    return { fields: DEFAULT_OVERRIDE_SCHEMA };
  }
}

export function getSessionRouting(
  sessionId: string,
): Promise<RoutingViewResponse> {
  return apiRequest<RoutingViewResponse>(
    `sessions/${encodeURIComponent(sessionId)}/routing`,
  );
}

// ----------------------------------------------------------------------------
// Sessions, Transcript, Run Execution, Folders & Timeline
// ----------------------------------------------------------------------------

export function getSessions(params?: {
  offset?: number;
  archived?: boolean;
  search?: string;
}): Promise<SessionsResponse> {
  const offset = params?.offset ?? 0;
  const archived = Boolean(params?.archived);
  const search = params?.search ?? '';
  return apiRequest<SessionsResponse>(
    `sessions?offset=${offset}&archived=${archived}&search=${encodeURIComponent(search)}`,
  );
}

export function getSessionInfo(
  sessionId: string,
): Promise<SessionInfoResponse> {
  return apiRequest<SessionInfoResponse>(
    `sessions/${encodeURIComponent(sessionId)}`,
  );
}

export function getSessionHistory(
  sessionId: string,
  params?: { before?: number | null; includeArchived?: boolean },
): Promise<HistoryPageResponse> {
  const include = Boolean(params?.includeArchived);
  const beforePart =
    params?.before !== undefined && params?.before !== null
      ? `&before=${params.before}`
      : '';
  return apiRequest<HistoryPageResponse>(
    `sessions/${encodeURIComponent(sessionId)}/messages?include_archived=${include}${beforePart}`,
  );
}

export function manageSession(
  sessionId: string,
  request: ChatManageRequest,
): Promise<Record<string, unknown>> {
  return apiRequest<Record<string, unknown>>(
    `sessions/${encodeURIComponent(sessionId)}`,
    request,
  );
}

export function startRun(request: RunRequest): Promise<RunResponse> {
  return apiRequest<RunResponse>('run', request, { timeoutMs: 25_000 });
}

export function pauseRun(
  request: PauseRequest,
): Promise<Record<string, unknown>> {
  return apiRequest<Record<string, unknown>>('pause', request);
}

export function answerApproval(
  request: ApprovalReplyRequest,
): Promise<Record<string, unknown>> {
  return apiRequest<Record<string, unknown>>('approval', request);
}

export function getTimeline(sessionId: string): Promise<TimelineResponse> {
  return apiRequest<TimelineResponse>(
    `sessions/${encodeURIComponent(sessionId)}/timeline`,
  );
}

export function forkSession(
  sessionId: string,
  request: ForkRequest,
): Promise<ForkResponse> {
  return apiRequest<ForkResponse>(
    `sessions/${encodeURIComponent(sessionId)}/fork`,
    request,
  );
}

export function getFolders(path = ''): Promise<FoldersListingResponse> {
  return apiRequest<FoldersListingResponse>(
    `folders?path=${encodeURIComponent(path)}`,
  );
}

// ----------------------------------------------------------------------------
// Schedules 2.0 & Project Memories 2.0
// ----------------------------------------------------------------------------

export function getSchedules(
  workspace?: string | null,
): Promise<SchedulesListResponse> {
  const query = buildQuery({ workspace });
  return apiRequest<SchedulesListResponse>(`schedules${query}`);
}

export function previewScheduleCadence(
  cadence: string,
  signal?: AbortSignal,
): Promise<SchedulePreviewResponse> {
  const query = buildQuery({ cadence });
  return apiRequest<SchedulePreviewResponse>(
    `schedules/preview${query}`,
    undefined,
    { signal },
  );
}

export function createSchedule(
  request: CreateScheduleRequest,
): Promise<ScheduleItem & { scheduler_running?: boolean }> {
  return apiRequest<ScheduleItem & { scheduler_running?: boolean }>(
    'schedules',
    request,
  );
}

export function manageSchedule(
  id: string,
  request: ManageScheduleRequest,
): Promise<ScheduleItem & { deleted?: boolean; scheduler_running?: boolean }> {
  return apiRequest<
    ScheduleItem & { deleted?: boolean; scheduler_running?: boolean }
  >(`schedules/${encodeURIComponent(id)}`, request);
}

export function getMemories(params?: {
  workspace?: string | null;
  query?: string;
  signal?: AbortSignal;
}): Promise<MemoriesListResponse> {
  const query = buildQuery({
    workspace: params?.workspace,
    query: params?.query,
  });
  return apiRequest<MemoriesListResponse>(`memories${query}`, undefined, {
    signal: params?.signal,
  });
}

export function mutateMemory(request: MemoryMutationRequest): Promise<{
  memory?: MemoryItem;
  key?: string;
  done?: boolean;
  report?: MemoryConsolidateReport & Partial<MemoryStaleRemovalReport>;
}> {
  return apiRequest('memories', request);
}

// ----------------------------------------------------------------------------
// Files, Search, Full File Read, Git Changes, Discard & Worktrees
// ----------------------------------------------------------------------------

export function listFiles(params?: {
  path?: string;
  workspace?: string | null;
}): Promise<DirectoryListingResponse> {
  const p = encodeURIComponent(params?.path ?? '');
  const ws = params?.workspace
    ? `&workspace=${encodeURIComponent(params.workspace)}`
    : '';
  return apiRequest<DirectoryListingResponse>(`files?path=${p}${ws}`);
}

export async function searchFiles(params: {
  q: string;
  limit?: number;
  workspace?: string | null;
  signal?: AbortSignal;
}): Promise<{ files: FileSearchMatch[]; truncated: boolean }> {
  const query = buildQuery({
    q: params.q,
    limit: params.limit,
    workspace: params.workspace,
  });
  const res = await apiRequest<FileSearchResponse>(
    `files/search${query}`,
    undefined,
    { signal: params.signal },
  );
  const normalized: FileSearchMatch[] = (res.files ?? []).map((entry) =>
    typeof entry === 'string' ? { path: entry, size: 0 } : entry,
  );
  return { files: normalized, truncated: Boolean(res.truncated) };
}

export function readFile(params: {
  path: string;
  full?: boolean;
  workspace?: string | null;
}): Promise<FileReadResponse> {
  const query = buildQuery({
    path: params.path,
    full: params.full ? true : undefined,
    workspace: params.workspace,
  });
  return apiRequest<FileReadResponse>(`file${query}`);
}

export function getChanges(
  workspace?: string | null,
): Promise<ChangesResponse> {
  const query = buildQuery({ workspace });
  return apiRequest<ChangesResponse>(`changes${query}`);
}

export function discardChange(
  request: DiscardChangeRequest,
): Promise<DiscardChangeResponse> {
  return apiRequest<DiscardChangeResponse>('changes/discard', request);
}

export function getWorktrees(
  sessionId: string,
): Promise<{ worktrees: WorktreeSummary[] }> {
  const query = buildQuery({ session: sessionId });
  return apiRequest<{ worktrees: WorktreeSummary[] }>(`worktrees${query}`);
}

export function getWorktreeDiff(
  subagentSessionId: string,
): Promise<ChangesResponse> {
  return apiRequest<ChangesResponse>(
    `worktrees/${encodeURIComponent(subagentSessionId)}/diff`,
  );
}

// ----------------------------------------------------------------------------
// Subagents, MCP Apps, Diagnostics & Slash Commands
// ----------------------------------------------------------------------------

export function getSubagents(
  sessionId: string,
): Promise<{ subagents: SubagentSnapshot[] }> {
  return apiRequest<{ subagents: SubagentSnapshot[] }>(
    `sessions/${encodeURIComponent(sessionId)}/subagents`,
  );
}

export function recoverSubagents(
  sessionId: string,
): Promise<Record<string, unknown>> {
  return apiRequest<Record<string, unknown>>(
    `sessions/${encodeURIComponent(sessionId)}/subagents/recover`,
    {},
  );
}

export function stopSubagent(
  sessionId: string,
  subagentCallId: string,
): Promise<{ stopped?: boolean }> {
  return apiRequest<{ stopped?: boolean }>(
    `sessions/${encodeURIComponent(sessionId)}/subagents/${encodeURIComponent(subagentCallId)}/stop`,
    {},
  );
}

export function messageSubagent(
  sessionId: string,
  childSessionId: string,
  message: string,
): Promise<Record<string, unknown>> {
  return apiRequest<Record<string, unknown>>(
    `sessions/${encodeURIComponent(sessionId)}/subagents/${encodeURIComponent(childSessionId)}/message`,
    { message },
  );
}

export function getMcpApps(): Promise<{ apps: McpAppDescriptor[] }> {
  return apiRequest<{ apps: McpAppDescriptor[] }>('mcp/apps');
}

export function getMcpAppResource(
  server: string,
  uri: string,
): Promise<McpAppResourceResponse> {
  return apiRequest<McpAppResourceResponse>(
    `mcp/apps/resource?server=${encodeURIComponent(server)}&uri=${encodeURIComponent(uri)}`,
  );
}

export function callMcpAppTool(params: {
  server: string;
  tool: string;
  arguments: Record<string, unknown>;
  session: string | null;
  approval: ApprovalMode;
  plan_mode: boolean;
}): Promise<McpAppCallResponse> {
  return apiRequest<McpAppCallResponse>('mcp/apps/call', params);
}

export function getDiagnostics(): Promise<DiagnosticsResponse> {
  return apiRequest<DiagnosticsResponse>('diagnostics');
}

export function getCommands(): Promise<CommandsResponse> {
  return apiRequest<CommandsResponse>('commands');
}

// ----------------------------------------------------------------------------
// Live Typed Delta SSE Stream (`/api/events`) with Last-Event-ID & Backoff
// ----------------------------------------------------------------------------

export interface EventStreamSubscription {
  close: () => void;
}

export interface EventStreamHandlers {
  onStatus: (status: HostStatusResponse) => void;
  onDelta?: (delta: SseDeltaEvent) => void;
  onRunState?: (update: SseRunStateEvent) => void;
  onTranscriptDirty?: (dirty: SseTranscriptDirtyEvent) => void;
  onNotice?: (notice: SseNoticeEvent) => void;
  onSubagents?: (subagents: SseSubagentsEvent) => void;
  onStreamStateChange?: (live: boolean) => void;
}

export function connectEventStream(
  handlers: EventStreamHandlers,
): EventStreamSubscription {
  let disposed = false;
  let controller: AbortController | null = null;
  let watchdogTimer: ReturnType<typeof setTimeout> | null = null;
  let retryTimer: ReturnType<typeof setTimeout> | null = null;
  let retryDelay = SSE_RETRY_MIN_MS;
  let everConnected = false;
  let lastEventId = '';

  const clearTimers = () => {
    if (watchdogTimer) {
      clearTimeout(watchdogTimer);
      watchdogTimer = null;
    }
    if (retryTimer) {
      clearTimeout(retryTimer);
      retryTimer = null;
    }
  };

  const dispatchFrame = (eventName: string, payload: unknown) => {
    switch (eventName) {
      case 'delta':
        handlers.onDelta?.(payload as SseDeltaEvent);
        return;
      case 'run_state':
        handlers.onRunState?.(payload as SseRunStateEvent);
        return;
      case 'transcript_dirty':
        handlers.onTranscriptDirty?.(payload as SseTranscriptDirtyEvent);
        return;
      case 'notice':
        handlers.onNotice?.(payload as SseNoticeEvent);
        return;
      case 'subagents':
        handlers.onSubagents?.(payload as SseSubagentsEvent);
        return;
      default:
        handlers.onStatus(payload as HostStatusResponse);
    }
  };

  const openStream = async () => {
    if (
      disposed ||
      !activeToken ||
      typeof AbortController !== 'function'
    ) {
      return;
    }
    const epoch = connectionEpoch;
    const currentController = new AbortController();
    controller = currentController;

    const bumpWatchdog = () => {
      if (watchdogTimer) clearTimeout(watchdogTimer);
      watchdogTimer = setTimeout(
        () => currentController.abort(),
        SSE_SILENCE_MS,
      );
    };

    let answered = false;
    try {
      const headers: Record<string, string> = {
        'X-Buildog-Token': activeToken,
        Accept: 'text/event-stream',
      };
      if (lastEventId) {
        headers['Last-Event-ID'] = lastEventId;
      }

      const response = await fetch('/api/events', {
        method: 'GET',
        headers,
        signal: currentController.signal,
        cache: 'no-store',
      });
      answered = true;
      if (disposed || epoch !== connectionEpoch) return;

      const contentType = response.headers?.get?.('content-type') || '';
      if (
        !response.ok ||
        !contentType.includes('text/event-stream') ||
        !response.body?.getReader
      ) {
        throw new Error('SSE unavailable');
      }

      everConnected = true;
      retryDelay = SSE_RETRY_MIN_MS;
      handlers.onStreamStateChange?.(true);
      bumpWatchdog();

      const reader = response.body.getReader();
      const decoder = new TextDecoder();
      let buffer = '';

      while (!disposed && epoch === connectionEpoch) {
        const { value, done } = await reader.read();
        if (done) break;
        bumpWatchdog();
        buffer += decoder.decode(value, { stream: true }).replace(/\r\n/g, '\n');

        let boundary = buffer.indexOf('\n\n');
        while (boundary !== -1) {
          const frame = buffer.slice(0, boundary);
          buffer = buffer.slice(boundary + 2);
          let eventName = 'status';
          const dataLines: string[] = [];

          for (const line of frame.split('\n')) {
            if (line.startsWith('event:')) {
              eventName = line.slice(6).trim();
            } else if (line.startsWith('id:')) {
              const idVal = line.slice(3).trim();
              if (idVal) lastEventId = idVal;
            } else if (line.startsWith('data:')) {
              dataLines.push(line.slice(5).trimStart());
            }
          }

          if (dataLines.length > 0) {
            try {
              const parsed = JSON.parse(dataLines.join('\n')) as unknown;
              dispatchFrame(eventName, parsed);
            } catch {
              // Ignore malformed SSE frame
            }
          }
          boundary = buffer.indexOf('\n\n');
        }
      }
    } catch {
      // Closed or aborted; reconnect below if appropriate
    }

    if (disposed || epoch !== connectionEpoch || controller !== currentController) {
      return;
    }
    if (watchdogTimer) {
      clearTimeout(watchdogTimer);
      watchdogTimer = null;
    }
    handlers.onStreamStateChange?.(false);
    if (answered && !everConnected) return;

    // Jittered exponential backoff starting at 150ms
    const jitter = Math.round(retryDelay * (0.85 + Math.random() * 0.3));
    retryTimer = setTimeout(() => {
      void openStream();
    }, jitter);
    retryDelay = Math.min(SSE_RETRY_MAX_MS, retryDelay * 2);
  };

  void openStream();

  return {
    close: () => {
      disposed = true;
      clearTimers();
      handlers.onStreamStateChange?.(false);
      if (controller) {
        controller.abort();
        controller = null;
      }
    },
  };
}
