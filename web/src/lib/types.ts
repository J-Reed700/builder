// ============================================================================
// Buildog Studio — Complete Wire Contracts (Real Rust Backend & Tauri 2 Bridge)
// ============================================================================

export type ApprovalMode = 'read-only' | 'ask' | 'trust';

export type RunPhase =
  | 'idle'
  | 'running'
  | 'awaiting_approval'
  | 'maintaining'
  | 'complete'
  | 'paused'
  | 'failed';

export interface GrantOffer {
  label: string;
}

export interface ApprovalRequest {
  id: string;
  tool: string;
  description: string;
  grant?: GrantOffer | null;
}

export interface SnapshotUsage {
  prompt_tokens?: number | null;
  completion_tokens?: number | null;
  cached_tokens?: number | null;
  tok_per_sec?: number | null;
}

/** The server's count of what the next request takes, in tokens. */
export interface ContextAccounting {
  conversation: number;
  images: number;
  overhead: number;
  reserved_output: number;
  window: number;
  compact_at_percent: number;
  calibrated: boolean;
  /** False between runs when the window is only the profile's assumption. */
  window_known?: boolean;
}

export interface TodoItem {
  id?: string;
  content: string;
  status: 'pending' | 'in_progress' | 'completed' | string;
}

export type TodoPayload =
  | TodoItem[]
  | { items?: TodoItem[]; todos?: TodoItem[] };

export interface RunSnapshot {
  phase: RunPhase;
  task_outcome?: string | null;
  approval_mode?: ApprovalMode | null;
  operation?: string | null;
  compacting?: boolean;
  run_id?: string | null;
  session?: string | null;
  preview?: string;
  preview_limited?: boolean;
  thinking?: string;
  transcript_version?: number;
  notices?: string[];
  todos?: TodoPayload | null;
  approval?: ApprovalRequest | null;
  usage?: SnapshotUsage;
  context?: ContextAccounting | null;
  error?: string | null;
}

export interface SubagentSnapshot {
  id?: string;
  call_id?: string;
  session_id: string;
  parent_id?: string;
  role?: string;
  description: string;
  status: string;
  activity?: string | null;
  isolation?: string | null;
  actions?: number;
  context_used?: number;
  context_window?: number;
  total_tokens?: number;
  elapsed_ms?: number;
  wait_elapsed_ms?: number;
  queue_position?: number;
  slot_in_use?: number;
  slot_limit?: number;
  model?: string | null;
  summary?: string | null;
  error?: string | null;
}

export interface SubagentSlotSummary {
  in_use: number;
  limit: number;
  queued: number;
}

export interface SubagentApprovalView {
  id: string;
  session_id: string;
  subagent_description: string;
  tool: string;
  description: string;
  ask_reason?: string | null;
}

export interface McpAppApprovalView {
  id: string;
  session_id?: string | null;
  server: string;
  tool: string;
  description: string;
}

export interface HostStatusResponse {
  workspace: string;
  root?: string;
  approval_mode: ApprovalMode;
  approval_ceiling?: ApprovalMode;
  approval_locked?: boolean;
  state?: RunSnapshot;
  states: RunSnapshot[];
  subagents?: SubagentSnapshot[];
  subagent_version?: number;
  subagent_approvals?: SubagentApprovalView[];
  subagent_slots?: SubagentSlotSummary[];
  mcp_app_approvals?: McpAppApprovalView[];
  max_concurrent_runs?: number;
}

export interface GatewayStatusResponse {
  mode: 'gateway';
  connected: boolean;
  paired?: boolean;
  device?: { id?: string; name?: string } | null;
}

export interface GatewayInvitationResponse {
  command: string;
  expires_in_seconds?: number;
}

// ----------------------------------------------------------------------------
// Server-First Models, Profiles, Overrides & Routing
// ----------------------------------------------------------------------------

export type ModelSource = 'server' | 'config_fallback';

export interface ModelCatalogEntry {
  id: string;
  context_window: number | null;
}

export interface ModelsResponse {
  profile: string;
  source?: ModelSource;
  configured_model?: string | null;
  discovery_error?: string | null;
  models: ModelCatalogEntry[];
}

export interface ProfileEntry {
  name: string;
  model: string;
  api?: string;
  endpoint?: string | null;
}

export interface ProfilesResponse {
  default_profile: string;
  profiles: ProfileEntry[];
}

export interface RoutingRoleView {
  role: string;
  key?: string;
  target: string | null;
  profile?: string | null;
  model?: string | null;
  refusal?: string | null;
}

export interface RoutingTargetProfile {
  profile: string;
  source?: ModelSource;
  models: Array<string | ModelCatalogEntry>;
}

export interface RoutingViewResponse {
  profile?: string;
  roles: RoutingRoleView[];
  targets: RoutingTargetProfile[];
  escalate_on_stall?: boolean;
  max_review_cycles?: number;
}

export interface OverrideFieldSchema {
  key: string;
  label: string;
  group: string;
  kind: 'slider' | 'number' | 'boolean' | 'enum' | 'string' | string;
  min?: number | null;
  max?: number | null;
  step?: number | null;
  options?: string[] | null;
  description: string;
}

export interface OverrideSchemaResponse {
  fields: OverrideFieldSchema[];
}

// ----------------------------------------------------------------------------
// Sessions, Transcript Entries, Mutations, Folders & Timeline
// ----------------------------------------------------------------------------

export interface SessionSummaryItem {
  id: string;
  title: string;
  profile: string;
  folder?: string;
  workspace?: string;
  archived?: boolean;
  updated_at?: string | number | null;
  session?: {
    id: string;
    title: string;
    profile: string;
    workspace?: string;
    updated_at?: string | number | null;
  };
}

export interface SessionsResponse {
  sessions: SessionSummaryItem[];
  next_offset: number | null;
}

export interface SessionOverrideItem {
  key: string;
  value: string;
}

export interface SessionInfoResponse {
  id: string;
  title: string;
  profile: string;
  model: string;
  overrides?: SessionOverrideItem[] | Record<string, string>;
  override_warnings?: string[];
  archived?: boolean;
  tip?: number;
  approval_locked?: boolean;
  plan_mode?: boolean;
  context?: ContextAccounting | null;
  todos?: TodoPayload | null;
  folder?: string;
  pending?: boolean;
  draft?: string | null;
  draft_too_large?: boolean;
  session?: {
    id: string;
    title: string;
    profile: string;
    workspace?: string;
    updated_at?: number | string;
  };
}

export interface WireToolCall {
  id?: string;
  type?: string;
  function: {
    name: string;
    arguments: string;
  };
}

export interface WireMessageImage {
  name: string;
  bytes?: number;
  width?: number;
  height?: number;
  media_type?: string;
}

export interface WireMessage {
  role: 'user' | 'assistant' | 'tool' | 'system' | string;
  content?: string | null;
  reasoning?: string | null;
  tool_calls?: WireToolCall[];
  tool_call_id?: string | null;
  images?: WireMessageImage[];
}

export interface TranscriptEntry {
  seq: number;
  active: boolean;
  image_markers?: Record<string, string>;
  message: WireMessage;
  /** False for a note the host wrote in the user's place. */
  is_from_user?: boolean;
  /** How a tool call ended, on its result's entry. */
  tool_outcome?: 'ok' | 'denied' | 'failed' | 'uncertain' | null;
}

export interface HistoryPageResponse {
  entries: TranscriptEntry[];
  next_before: number | null;
}

export type ChatManageRequest =
  | { action: 'rename'; title: string }
  | { action: 'archive'; archived: boolean }
  | { action: 'cancel'; expected_tip: number }
  | { action: 'clear'; expected_tip: number }
  | {
      action: 'rewind';
      expected_tip: number;
      restore_files?: boolean;
      confirm?: boolean;
    }
  | {
      action: 'undo';
      expected_tip: number;
      turns?: number;
      restore_files?: boolean;
      confirm?: boolean;
    }
  | {
      action: 'set_overrides';
      model?: string | null;
      set?: string[];
      unset?: string[];
      clear?: boolean;
    }
  | {
      action: 'switch_profile';
      profile: string;
      model?: string | null;
    }
  | { action: 'plan_mode'; on: boolean }
  | { action: 'escalate' };

export interface FoldersListingResponse {
  path: string;
  parent: string | null;
  folders: string[];
  limited?: boolean;
}

export interface TimelineTurnTokens {
  system_tools: number;
  file_reads: number;
  reasoning: number;
  output: number;
  total: number;
}

export interface TimelineTurn {
  turn_index: number;
  user_seq: number;
  end_seq: number;
  label: string;
  snapshot_label?: string;
  tokens?: TimelineTurnTokens;
}

export interface TimelineResponse {
  session_id?: string;
  turns: TimelineTurn[];
  current_turn: number;
}

export interface ForkRequest {
  up_to_seq?: number;
  title?: string;
}

export interface ForkResponse {
  session_id: string;
  title: string;
  forked_from: string;
  up_to_seq?: number | null;
}

// ----------------------------------------------------------------------------
// Run Execution (`/api/run`, `/api/pause`, `/api/approval`)
// ----------------------------------------------------------------------------

export interface InlineImage {
  name: string;
  data: string;
}

export interface InlineImageDraft extends InlineImage {
  id: string;
  sizeBytes: number;
  mimeType: string;
  width?: number;
  height?: number;
}

export type RunOperation =
  | { action: 'message'; prompt: string }
  | { action: 'retry' }
  | { action: 'compact' };

export interface RunRequest {
  request_id: string;
  session: string | null;
  profile: string | null;
  workspace: string | null;
  approval: ApprovalMode;
  operation: RunOperation;
  model?: string;
  /** `key=value` settings saved with the chat. */
  overrides?: string[];
  plan_mode?: boolean;
  auto_execute?: boolean;
  attachments?: string[];
  inline_images?: InlineImage[];
}

export interface RunResponse {
  run_id?: string;
  session: string;
}

export interface PauseRequest {
  run_id: string;
}

export interface ApprovalReplyRequest {
  run_id: string;
  approval_id: string;
  allow: boolean;
  scope?: 'once' | 'grant';
}

// ----------------------------------------------------------------------------
// Schedules 2.0, Project Memories 2.0, Files, Changes, MCP Apps & Diagnostics
// ----------------------------------------------------------------------------

export type ScheduleAccess = 'read_only' | 'trust';

export type ScheduleState =
  | 'active'
  | 'paused'
  | 'completed'
  | 'deleted'
  | { state: string; reason?: string };

export interface ScheduleRunRecord {
  started_at?: number | string | null;
  finished_at?: number | string | null;
  status: string;
  session_id?: string | null;
  detail?: string | null;
  error?: string | null;
}

export interface ScheduleItem {
  id: string;
  name?: string | null;
  /** How the cadence reads to a person. */
  cadence: string;
  /** The cadence as create and update accept it; older hosts leave it out. */
  cadence_text?: string;
  prompt: string;
  profile: string;
  model?: string | null;
  workspace?: string | null;
  access: ScheduleAccess;
  next_due?: number | string | null;
  state: ScheduleState;
  last_status?: string | null;
  recent_runs?: ScheduleRunRecord[];
}

export interface SchedulesListResponse {
  schedules: ScheduleItem[];
  /** Whether a process that runs schedules is active on the host. */
  scheduler_running?: boolean;
}

export type SchedulePreviewResponse =
  | { valid: true; formatted: string; next_runs: number[] }
  | {
      valid: false;
      error: string;
      formatted?: undefined;
      next_runs?: undefined;
    };

export interface CreateScheduleRequest {
  request_id: string;
  workspace?: string | null;
  name?: string | null;
  cadence: string;
  prompt: string;
  profile?: string | null;
  model?: string | null;
  access?: ScheduleAccess;
}

export type ManageScheduleRequest =
  | { action: 'pause' }
  | { action: 'resume' }
  | { action: 'delete' }
  | { action: 'run_now' }
  | {
      action: 'update';
      name?: string | null;
      cadence?: string;
      prompt?: string;
      profile?: string | null;
      model?: string | null;
      access?: ScheduleAccess;
    };

export type MemoryKind = 'finding' | 'preference';

export interface MemoryItem {
  key: string;
  kind: MemoryKind;
  text: string;
  pinned: boolean;
  evidence?: string | null;
  confidence: number;
  created_at: string;
  stale: boolean;
}

export interface MemoriesListResponse {
  memories: MemoryItem[];
  removable_stale?: number;
}

export type MemoryMutationRequest =
  | {
      action: 'remember';
      key: string;
      kind?: MemoryKind;
      text: string;
      pinned?: boolean;
      workspace?: string | null;
    }
  | {
      action: 'edit';
      key: string;
      text: string;
      kind?: MemoryKind;
      pinned?: boolean;
      workspace?: string | null;
    }
  | { action: 'pin'; key: string; workspace?: string | null }
  | { action: 'unpin'; key: string; workspace?: string | null }
  | { action: 'forget'; key: string; workspace?: string | null }
  | { action: 'consolidate'; workspace?: string | null }
  | { action: 'remove_stale'; confirmed: number; workspace?: string | null };

export interface MemoryConsolidateReport {
  scanned?: number;
  merged_duplicates?: number;
  pruned_stale?: number;
  pruned_capacity?: number;
  preserved_pins?: number;
  kept_stale_changed?: number;
  kept_stale_unverifiable?: number;
  kept_stale_protected?: number;
  stale_file_ttl_days?: number;
  stale_ttl_days?: number;
  merged?: number;
  pruned?: number;
  kept?: number;
  summary?: string;
  [key: string]: unknown;
}

export interface MemoryStaleRemovalReport {
  removed: number;
  kept_protected: number;
  kept_unreadable: number;
  kept_changed: number;
}

export interface FileEntry {
  name: string;
  path?: string;
  kind: 'dir' | 'file';
  size?: number | null;
}

export interface DirectoryListingResponse {
  path: string;
  entries: FileEntry[];
  truncated?: boolean;
}

export interface FileSearchMatch {
  path: string;
  size: number;
}

export interface FileSearchResponse {
  files: Array<FileSearchMatch | string>;
  truncated: boolean;
}

export interface FileReadResponse {
  path: string;
  content?: string;
  text?: string;
  truncated: boolean;
  size?: number;
}

export interface ChangedFile {
  path: string;
  status: 'M' | 'A' | 'D' | 'R' | '?' | string;
  added: number;
  removed: number;
  diff: string;
}

export interface ChangesSummary {
  files: number;
  added: number;
  removed: number;
}

export interface ChangesResponse {
  is_git: boolean;
  branch?: string | null;
  files: ChangedFile[];
  summary: ChangesSummary;
  truncated: boolean;
}

export interface DiscardChangeRequest {
  path: string;
  workspace?: string | null;
}

export interface DiscardChangeResponse {
  discarded: boolean;
  path: string;
}

export interface WorktreeSummary {
  session_id: string;
  changes: ChangesSummary;
}

export interface McpAppDescriptor {
  server: string;
  name: string;
  uri: string;
  kind?: 'html' | 'json' | string;
  tools?: string[];
}

export interface McpAppResourceResponse {
  contents?: Array<{ uri?: string; mime_type?: string; text?: string }>;
}

export interface McpAppCallResponse {
  status?: 'awaiting_approval' | 'denied' | string;
  approval_id?: string;
  server?: string;
  tool?: string;
  description?: string;
  is_error?: boolean;
  text?: string;
  result?: { is_error?: boolean; text?: string };
}

export interface DiagnosticCheck {
  name: string;
  status: 'pass' | 'ok' | 'warn' | 'fail' | string;
  detail: string;
}

export interface DiagnosticsResponse {
  checks: DiagnosticCheck[];
}

export interface RemoteCommandOption {
  term: string;
  description: string;
}

export interface RemoteCommandSpec {
  name: string;
  summary: string;
  usage: string;
  options: RemoteCommandOption[];
}

export interface CommandsResponse {
  commands: RemoteCommandSpec[];
}

// ----------------------------------------------------------------------------
// Tauri 2 Native Desktop Bridge Types
// ----------------------------------------------------------------------------

export interface LauncherProject {
  name: string;
  path: string;
  short_path?: string;
  pinned?: boolean;
  last_opened?: number | null;
  git_branch?: string | null;
  git_dirty?: boolean;
  open?: boolean;
}

export interface PageProjectsResponse {
  current: string;
  projects: LauncherProject[];
}

export interface PageReadyResponse {
  preview?: string | null;
  last_preview?: string | null;
  update?: string | null;
  update_body?: string | null;
  theme?: 'system' | 'dark' | 'light' | null;
}

export interface PreviewServiceInfo {
  url: string;
  port: number;
  title: string | null;
}

export interface PreviewDetectPortsResponse {
  urls: string[];
  services?: PreviewServiceInfo[];
}

export type PreviewViewportPreset = 'responsive' | 'desktop' | 'tablet' | 'mobile';

export interface PreviewViewportResponse {
  preset: PreviewViewportPreset;
  width: number | null;
  height: number | null;
}

export type HapticKind = 'selection' | 'impact' | 'success';

export interface PickedElementBoxModel {
  margin?: [number, number, number, number] | number[] | string;
  border?: [number, number, number, number] | number[] | string;
  padding?: [number, number, number, number] | number[] | string;
  content?: [number, number] | number[] | string;
}

export interface PickedElement {
  selector: string;
  tag?: string;
  text?: string;
  component?: string;
  component_chain?: string[];
  box_model?: PickedElementBoxModel;
  source?: string;
  size?: string;
  file?: string | null;
}

export interface PreviewConsoleEvent {
  type: 'preview-console';
  kind?: 'preview-console';
  level: 'error' | 'warn';
  message: string;
  stack?: string | null;
  url: string;
  timestamp: number;
}

export interface PreviewNetworkErrorEvent {
  type: 'preview-network-error';
  kind?: 'preview-network-error';
  url: string;
  status: number;
  method: string;
  message?: string | null;
  timestamp: number;
}

export interface UpdateProgressEvent {
  type: 'update-progress';
  version: string;
  body?: string | null;
  downloaded: number;
  total: number | null;
  phase: 'downloading' | 'ready' | 'error';
  error?: string | null;
}

export type DesktopEventDetail =
  | { type: 'new-chat' }
  | { type: 'preview-toggle' }
  | { type: 'preview-reload' }
  | { type: 'preview'; url: string | null }
  | {
      type: 'picked';
      url: string;
      element: PickedElement;
      elements?: PickedElement[];
    }
  | { type: 'pick-ended' }
  | { type: 'notice'; text: string }
  | { type: 'update'; version: string | null; body?: string | null }
  | PreviewConsoleEvent
  | PreviewNetworkErrorEvent
  | UpdateProgressEvent;

// ----------------------------------------------------------------------------
// Typed Delta SSE Frames (`/api/events`)
// ----------------------------------------------------------------------------

export interface SseDeltaEvent {
  seq: number;
  session: string;
  run_id: string;
  field: 'preview' | 'thinking';
  append?: string;
  reset?: boolean;
  limited?: boolean;
}

export interface SseRunStateEvent {
  seq: number;
  session: string;
  run_id: string;
  state: Partial<RunSnapshot>;
}

export interface SseTranscriptDirtyEvent {
  seq: number;
  session: string;
  transcript_version: number;
}

export interface SseNoticeEvent {
  seq: number;
  session: string;
  notices: string[];
}

export interface SseSubagentsEvent {
  seq: number;
  subagents: SubagentSnapshot[];
  subagent_version?: number;
  subagent_approvals?: SubagentApprovalView[];
  subagent_slots?: SubagentSlotSummary[];
  mcp_app_approvals?: McpAppApprovalView[];
}

export interface ConsensusFinding {
  path: string;
  line?: number;
  severity: 'ok' | 'warn' | 'critical';
  agreeCount: number;
  totalModels: number;
  summary: string;
}
