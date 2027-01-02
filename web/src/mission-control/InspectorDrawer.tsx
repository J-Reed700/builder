import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Activity,
  ArrowLeft,
  ArrowUp,
  Bot,
  ChevronRight,
  Copy,
  FileCode2,
  FileDiff,
  Folder,
  FolderOpen,
  GitBranch,
  Paperclip,
  RefreshCw,
  RotateCcw,
  Search,
  Square,
  X,
} from 'lucide-react';
import {
  Badge,
  Button,
  Tabs,
  TabsContent,
  TabsList,
  TabsTrigger,
  cn,
  formatBytes,
  useToast,
} from '../components/ui';
import {
  discardChange,
  getChanges,
  getWorktreeDiff,
  listFiles,
  readFile,
  searchFiles,
  stopSubagent,
} from '../lib/api';
import {
  contextMeter,
  formatTokens,
  type ContextLevel,
} from '../lib/context';
import { isDesktopPage, pageReveal } from '../lib/desktop';
import { formatShortcut } from '../lib/platform';
import {
  SplitDiffView,
  UnifiedDiffView,
  describeToolCall,
  type DiffClickPayload,
} from '../lib/markdown';
import { copyText } from '../lib/clipboard';
import { isRunActive, type DiffCommentAttachment } from '../lib/recovery';
import type {
  ChangesResponse,
  ContextAccounting,
  FileEntry,
  FileReadResponse,
  FileSearchMatch,
  ModelCatalogEntry,
  RunSnapshot,
  SubagentSnapshot,
  TodoItem,
  TodoPayload,
  TranscriptEntry,
} from '../lib/types';
import { isSubagentLive, stopFailed } from './WorkspaceDialogs';

const DEMO_CHANGES: ChangesResponse = {
  is_git: true,
  branch: 'swarm/ui-platform',
  truncated: false,
  summary: { files: 2, added: 48, removed: 6 },
  files: [
    {
      path: 'web/src/components/ui/SearchableCombobox.tsx',
      status: 'A',
      added: 36,
      removed: 0,
      diff: [
        '@@ -0,0 +1,6 @@',
        '+export function SearchableCombobox(props: SearchableComboboxProps) {',
        '+  const [open, setOpen] = useState(false);',
        '+  const [query, setQuery] = useState("");',
        '+  // Keyboard-first cmdk + Radix Popover combobox',
        '+  return <Popover open={open} onOpenChange={setOpen} />;',
        '+}',
      ].join('\n'),
    },
    {
      path: 'src/remote/catalog/queries.rs',
      status: 'M',
      added: 12,
      removed: 6,
      diff: [
        '@@ -194,4 +194,5 @@ pub(super) async fn models(',
        '-    // Legacy static config model list',
        '+    // Server-first live discovery via Endpoint::discover_models()',
        '+    let catalog = Endpoint::new(profile)?.discover_models().await;',
        '     match catalog {',
      ].join('\n'),
    },
  ],
};

function extractTodoItems(raw?: TodoPayload | null): TodoItem[] {
  if (!raw) return [];
  if (Array.isArray(raw)) return raw;
  return raw.items ?? raw.todos ?? [];
}

const CONTEXT_BAR: Record<ContextLevel, string> = {
  ok: 'fill-accent',
  warn: 'fill-amber',
  crit: 'fill-rose',
};

export type InspectorTabName = 'activity' | 'files' | 'changes' | 'subagents';

export interface InspectorDrawerProps {
  open: boolean;
  activeTab: InspectorTabName;
  onTabChange: (tab: InspectorTabName) => void;
  onClose: () => void;
  sessionId: string | null;
  activeProfile: string;
  activeModel: string;
  activeFolder: string;
  phaseText: string;
  planMode: boolean;
  entries: TranscriptEntry[];
  runState: RunSnapshot | null;
  savedContext?: ContextAccounting | null;
  models: ModelCatalogEntry[];
  todos?: TodoPayload | null;
  workspace?: string | null;
  selectedWorktreeId?: string | null;
  onClearWorktreeSelection?: () => void;
  readOnlyHost?: boolean;
  demoMode?: boolean;
  subagents: SubagentSnapshot[];
  onInspectSubagent: (item: SubagentSnapshot) => void;
  onAddDiffComment: (comment: Omit<DiffCommentAttachment, 'id'>) => void;
  onAttachFile?: (filePath: string) => void;
  onJumpToSeq?: (seq: number) => void;
}

export function InspectorDrawer({
  open,
  activeTab,
  onTabChange,
  onClose,
  sessionId,
  activeProfile,
  activeModel,
  activeFolder,
  phaseText,
  planMode,
  entries,
  runState,
  savedContext,
  models,
  todos,
  workspace,
  selectedWorktreeId,
  onClearWorktreeSelection,
  readOnlyHost = false,
  demoMode = false,
  subagents,
  onInspectSubagent,
  onAddDiffComment,
  onAttachFile,
  onJumpToSeq,
}: InspectorDrawerProps) {
  const { pushToast } = useToast();

  // Changes state (defaults to 'split' so Split diff commenting works immediately)
  const [diffMode, setDiffMode] = useState<'split' | 'unified'>('split');
  const [changes, setChanges] = useState<ChangesResponse | null>(null);
  const [loadingChanges, setLoadingChanges] = useState(false);
  const [confirmDiscardPath, setConfirmDiscardPath] = useState<string | null>(
    null,
  );
  const [commentTarget, setCommentTarget] = useState<DiffClickPayload | null>(
    null,
  );
  const [commentDraft, setCommentDraft] = useState('');

  // Files state
  const [currentDir, setCurrentDir] = useState('');
  const [dirEntries, setDirEntries] = useState<FileEntry[]>([]);
  const [fileSearchQuery, setFileSearchQuery] = useState('');
  const [searchResults, setSearchResults] = useState<FileSearchMatch[]>([]);
  const [viewedFile, setViewedFile] = useState<FileReadResponse | null>(null);
  const [viewedFileFull, setViewedFileFull] = useState(false);
  const [loadingFullFile, setLoadingFullFile] = useState(false);
  const fileReqSeqRef = useRef(0);
  const prevWorkspaceKeyRef = useRef<string>(
    `${sessionId ?? ''}\0${workspace ?? ''}`,
  );

  const loadChanges = useCallback(async () => {
    if (demoMode) {
      setChanges((prev) => prev ?? DEMO_CHANGES);
      return;
    }
    setLoadingChanges(true);
    try {
      const res = selectedWorktreeId
        ? await getWorktreeDiff(selectedWorktreeId)
        : await getChanges(workspace);
      setChanges(res);
    } catch (err) {
      pushToast({
        tone: 'error',
        title: 'Could not load git changes',
        description: err instanceof Error ? err.message : 'Request failed',
      });
    } finally {
      setLoadingChanges(false);
    }
  }, [demoMode, selectedWorktreeId, workspace, pushToast]);

  const loadDirectory = useCallback(
    async (dirPath: string) => {
      const reqId = ++fileReqSeqRef.current;
      if (demoMode) {
        setCurrentDir(dirPath);
        setDirEntries([
          { name: 'crates', kind: 'dir' },
          { name: 'src', kind: 'dir' },
          { name: 'web', kind: 'dir' },
          { name: 'Cargo.toml', kind: 'file', size: 3840 },
        ]);
        return;
      }
      try {
        const res = await listFiles({ path: dirPath, workspace });
        if (fileReqSeqRef.current !== reqId) return;
        setCurrentDir(res.path || '');
        setDirEntries(res.entries ?? []);
      } catch (err) {
        if (fileReqSeqRef.current !== reqId) return;
        pushToast({
          tone: 'error',
          title: 'Could not list folder',
          description: err instanceof Error ? err.message : 'Request failed',
        });
      }
    },
    [demoMode, workspace, pushToast],
  );

  const openFileViewer = useCallback(
    async (filePath: string, full = false) => {
      const reqId = ++fileReqSeqRef.current;
      if (demoMode) {
        setViewedFile({
          path: filePath,
          content: '// Buildog Studio File Preview\nexport const studio = true;\n',
          truncated: false,
          size: 62,
        });
        setViewedFileFull(full);
        return;
      }
      if (full) setLoadingFullFile(true);
      try {
        const res = await readFile({ path: filePath, full, workspace });
        if (fileReqSeqRef.current !== reqId) return;
        setViewedFile(res);
        setViewedFileFull(full);
      } catch (err) {
        if (fileReqSeqRef.current !== reqId) return;
        pushToast({
          tone: 'error',
          title: 'Could not read file',
          description: err instanceof Error ? err.message : 'Request failed',
        });
      } finally {
        if (fileReqSeqRef.current === reqId) {
          setLoadingFullFile(false);
        }
      }
    },
    [demoMode, workspace, pushToast],
  );

  useEffect(() => {
    const wsKey = `${sessionId ?? ''}\0${workspace ?? ''}`;
    const wsChanged = prevWorkspaceKeyRef.current !== wsKey;
    if (wsChanged) {
      prevWorkspaceKeyRef.current = wsKey;
      fileReqSeqRef.current += 1;
      setViewedFile(null);
      setViewedFileFull(false);
      setCurrentDir('');
      setDirEntries([]);
      setFileSearchQuery('');
      setSearchResults([]);
    }
    if (!open) return;
    if (activeTab === 'changes') {
      void loadChanges();
    } else if (activeTab === 'files') {
      if (wsChanged) {
        void loadDirectory('');
      } else if (!viewedFile) {
        void loadDirectory(currentDir);
      }
    }
  }, [
    open,
    activeTab,
    sessionId,
    workspace,
    selectedWorktreeId,
    loadChanges,
    loadDirectory,
  ]);

  // A run that ended may have changed files.
  const working = isRunActive(runState);
  const wasWorkingRef = useRef(working);
  useEffect(() => {
    const ended = wasWorkingRef.current && !working;
    wasWorkingRef.current = working;
    if (!ended || !open) return;
    if (activeTab === 'changes') void loadChanges();
    if (activeTab === 'files' && !viewedFile) void loadDirectory(currentDir);
  }, [working, open, activeTab, loadChanges]);

  useEffect(() => {
    if (!open || activeTab !== 'files') return;
    const q = fileSearchQuery.trim();
    if (!q) {
      setSearchResults([]);
      return;
    }
    const controller = new AbortController();
    const timer = setTimeout(async () => {
      try {
        const res = await searchFiles({
          q,
          workspace,
          signal: controller.signal,
        });
        setSearchResults(res.files);
      } catch {
        // Ignore aborted search
      }
    }, 140);
    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  }, [open, activeTab, fileSearchQuery, workspace]);

  const handleDiscardFile = async (filePath: string) => {
    if (demoMode) {
      setChanges((prev) =>
        prev
          ? { ...prev, files: prev.files.filter((f) => f.path !== filePath) }
          : prev,
      );
      setConfirmDiscardPath(null);
      return;
    }
    try {
      await discardChange({ path: filePath, workspace });
      setConfirmDiscardPath(null);
      await loadChanges();
    } catch (err) {
      pushToast({
        tone: 'error',
        title: 'Could not discard changes',
        description: err instanceof Error ? err.message : 'Request failed',
      });
    }
  };

  const activityFeed = useMemo(() => {
    const out: Array<{
      seq: number;
      name: string;
      verb: string;
      target: string;
    }> = [];
    for (const entry of entries) {
      if (entry.message.role === 'assistant' && entry.message.tool_calls) {
        for (const call of entry.message.tool_calls) {
          const desc = describeToolCall(call);
          out.push({
            seq: entry.seq,
            name: desc.name,
            verb: desc.verb,
            target: desc.target || desc.name,
          });
        }
      }
    }
    return out;
  }, [entries]);

  const todoList = useMemo(
    () => extractTodoItems(runState?.todos ?? todos),
    [runState?.todos, todos],
  );

  const meter = contextMeter({
    saved: savedContext,
    run: runState,
    model: activeModel,
    models,
  });

  const breadcrumbs = useMemo(() => {
    const target = viewedFile?.path ?? currentDir;
    if (!target) return [];
    return target.split('/').filter(Boolean);
  }, [viewedFile?.path, currentDir]);

  const parentDir = currentDir.includes('/')
    ? currentDir.slice(0, currentDir.lastIndexOf('/'))
    : '';

  const worktreeName = useMemo(
    () =>
      selectedWorktreeId
        ? subagents.find((s) => s.session_id === selectedWorktreeId)
            ?.description ?? null
        : null,
    [selectedWorktreeId, subagents],
  );

  if (!open) return null;

  const fileContent = viewedFile?.content ?? viewedFile?.text ?? '';

  return (
    <aside
      id="inspector"
      aria-label="Developer drawer"
      className="fixed inset-0 z-40 flex h-full w-full flex-col border-l border-line bg-surface md:static md:z-auto md:w-[25rem] md:shrink-0 md:bg-surface/95 xl:w-[28rem]"
    >
      <Tabs
        value={activeTab}
        onValueChange={(v) => onTabChange(v as InspectorTabName)}
        className="flex min-h-0 flex-1 flex-col"
      >
        <div className="flex items-center justify-between gap-2 border-b border-line bg-bg-subtle/60 px-3 py-2">
          <TabsList className="flex-1 overflow-x-auto">
            <TabsTrigger id="tab-activity" value="activity" className="px-2.5">
              Activity
            </TabsTrigger>
            <TabsTrigger id="tab-files" value="files" className="px-2.5">
              Files
            </TabsTrigger>
            <TabsTrigger
              id="tab-changes"
              value="changes"
              count={changes?.files.length || undefined}
              className="px-2.5"
            >
              Changes
            </TabsTrigger>
            <TabsTrigger
              id="tab-subagents"
              value="subagents"
              count={subagents.length || undefined}
              className="px-2.5"
            >
              Subagents
            </TabsTrigger>
          </TabsList>

          <Button
            id="inspector-close"
            variant="ghost"
            size="icon-sm"
            onClick={onClose}
            aria-label="Close activity panel"
          >
            <X className="h-4 w-4" />
          </Button>
        </div>

        {/* TAB 1: ACTIVITY & TELEMETRY */}
        <TabsContent
          id="panel-activity"
          value="activity"
          className="mt-0 min-h-0 flex-1 overflow-y-auto p-3.5"
        >
          <dl className="m-0 grid grid-cols-2 gap-2 rounded-xl border border-line bg-bg-subtle/60 p-3 text-xs">
            <div>
              <dt className="text-[10.5px] font-semibold tracking-wider text-faint uppercase">
                Folder
              </dt>
              <dd className="m-0 mt-0.5 truncate font-mono text-ink">
                {activeFolder || 'workspace root'}
              </dd>
            </div>
            <div>
              <dt className="text-[10.5px] font-semibold tracking-wider text-faint uppercase">
                Profile
              </dt>
              <dd className="m-0 mt-0.5 truncate font-mono text-ink">
                {activeProfile || '—'}
              </dd>
            </div>
            <div>
              <dt className="text-[10.5px] font-semibold tracking-wider text-faint uppercase">
                Model
              </dt>
              <dd className="m-0 mt-0.5 truncate font-mono text-ink">
                {activeModel || 'default'}
              </dd>
            </div>
            <div>
              <dt className="text-[10.5px] font-semibold tracking-wider text-faint uppercase">
                Status
              </dt>
              <dd className="m-0 mt-0.5 truncate text-ink">
                {planMode ? 'Plan (read-only)' : phaseText}
              </dd>
            </div>
          </dl>

          {meter && (
            <div
              id="context-meter"
              className="mt-3 rounded-xl border border-line bg-bg-subtle/50 p-3"
            >
              <div className="mb-1.5 flex items-center justify-between text-[11px]">
                <span className="font-semibold tracking-wider text-faint uppercase">
                  Context
                </span>
                <span
                  id="context-label"
                  className="font-mono text-ink-soft tabular-nums"
                >
                  {formatTokens(meter.used)} / {formatTokens(meter.window)} (
                  {meter.percent}%)
                </span>
              </div>
              <svg
                role="img"
                aria-label={`Context ${meter.percent}% full`}
                viewBox="0 0 100 4"
                preserveAspectRatio="none"
                className="block h-1.5 w-full overflow-hidden rounded-full"
              >
                <rect width="100" height="4" className="fill-line" />
                <rect
                  id="context-fill"
                  data-level={meter.level}
                  width={Math.min(100, meter.percent)}
                  height="4"
                  className={CONTEXT_BAR[meter.level]}
                />
              </svg>
            </div>
          )}

          {todoList.length > 0 && (
            <div className="mt-3 rounded-xl border border-line bg-bg-subtle/50 p-3">
              <div className="mb-1.5 text-[11px] font-semibold tracking-wider text-faint uppercase">
                Steps (
                {todoList.filter((t) => t.status === 'completed').length}/
                {todoList.length})
              </div>
              <ol className="m-0 flex flex-col gap-1 pl-4 text-xs text-ink-soft">
                {todoList.map((t, i) => (
                  <li key={t.id ?? i}>{t.content}</li>
                ))}
              </ol>
            </div>
          )}

          <div className="mt-3.5">
            <div className="mb-2 flex items-center justify-between text-[11px] font-semibold tracking-wider text-faint uppercase">
              <span>Tool Calls</span>
              <span className="font-mono tabular-nums">
                {activityFeed.length} calls
              </span>
            </div>
            <div id="inspector-activity" className="flex flex-col gap-1">
              {activityFeed.length === 0 ? (
                <div className="rounded-xl border border-dashed border-line py-8 text-center text-xs text-muted">
                  No tool activity in this conversation yet.
                </div>
              ) : (
                activityFeed
                  .slice(-40)
                  .reverse()
                  .map((item, idx) => (
                    <button
                      key={`${item.seq}-${idx}`}
                      type="button"
                      onClick={() => onJumpToSeq?.(item.seq)}
                      className="flex cursor-pointer items-center gap-2 rounded-lg border border-line bg-bg-subtle/45 px-2.5 py-1.5 text-left text-xs hover:border-line-strong hover:bg-hover"
                    >
                      <Badge variant="mono" size="xs">
                        {item.verb}
                      </Badge>
                      <span className="truncate font-mono text-ink">
                        {item.target}
                      </span>
                    </button>
                  ))
              )}
            </div>
          </div>
        </TabsContent>

        {/* TAB 2: FILES SEARCH, BREADCRUMBS, LINE NUMBERS & FULL FILE VIEWER */}
        <TabsContent
          id="panel-files"
          value="files"
          className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"
        >
          <div className="border-b border-line p-2.5">
            <div className="flex items-center gap-2 rounded-lg border border-line-strong bg-bg-subtle px-2.5 py-1.5">
              <Search className="h-3.5 w-3.5 shrink-0 text-muted" />
              <input
                id="drawer-file-search"
                type="search"
                value={fileSearchQuery}
                onChange={(e) => setFileSearchQuery(e.target.value)}
                placeholder="Jump to any file in repository…"
                aria-label="Search workspace files"
                className="w-full bg-transparent text-xs text-ink placeholder:text-faint focus:outline-none"
              />
              {fileSearchQuery && (
                <button
                  type="button"
                  onClick={() => setFileSearchQuery('')}
                  className="cursor-pointer text-muted hover:text-ink"
                >
                  <X className="h-3.5 w-3.5" />
                </button>
              )}
            </div>

            <div className="mt-2 flex flex-wrap items-center justify-between gap-1 text-[11.5px] text-muted">
              <div className="flex flex-wrap items-center gap-1">
                <button
                  id="drawer-file-up"
                  type="button"
                  disabled={!currentDir && !viewedFile}
                  onClick={() => {
                    if (viewedFile) {
                      setViewedFile(null);
                    } else {
                      void loadDirectory(parentDir);
                    }
                  }}
                  className="inline-flex cursor-pointer items-center gap-0.5 rounded px-1 py-0.5 hover:bg-hover hover:text-ink disabled:opacity-40"
                >
                  <ArrowUp className="h-3 w-3" />
                  Up
                </button>
                <button
                  type="button"
                  onClick={() => {
                    setViewedFile(null);
                    setFileSearchQuery('');
                    void loadDirectory('');
                  }}
                  className="cursor-pointer rounded px-1 py-0.5 font-medium hover:bg-hover hover:text-ink"
                >
                  root
                </button>
                {breadcrumbs.map((segment, idx) => {
                  const subPath = breadcrumbs.slice(0, idx + 1).join('/');
                  const isLast = idx === breadcrumbs.length - 1;
                  return (
                    <span
                      key={subPath}
                      className="inline-flex items-center gap-1"
                    >
                      <ChevronRight className="h-3 w-3 text-faint" />
                      <button
                        type="button"
                        disabled={isLast && Boolean(viewedFile)}
                        onClick={() => {
                          setViewedFile(null);
                          void loadDirectory(subPath);
                        }}
                        className={cn(
                          'rounded px-1 py-0.5 font-mono text-[11px]',
                          isLast
                            ? 'font-semibold text-ink'
                            : 'cursor-pointer hover:bg-hover hover:text-ink',
                        )}
                      >
                        {segment}
                      </button>
                    </span>
                  );
                })}
              </div>

              <button
                id="drawer-file-refresh"
                type="button"
                onClick={() => {
                  if (viewedFile) {
                    void openFileViewer(viewedFile.path, viewedFileFull);
                  } else {
                    void loadDirectory(currentDir);
                  }
                }}
                className="cursor-pointer rounded p-1 text-muted hover:bg-hover hover:text-ink"
                title={viewedFile ? 'Refresh file' : 'Refresh files'}
              >
                <RefreshCw className="h-3 w-3" />
              </button>
            </div>
          </div>

          <div className="min-h-0 flex-1 overflow-y-auto p-2.5">
            {fileSearchQuery.trim() ? (
              <div className="flex flex-col gap-0.5">
                {searchResults.map((match) => (
                  <button
                    key={match.path}
                    type="button"
                    onClick={() => {
                      setFileSearchQuery('');
                      void openFileViewer(match.path, false);
                    }}
                    className="flex cursor-pointer items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-left text-xs hover:bg-hover"
                  >
                    <span className="truncate font-mono text-ink">
                      {match.path}
                    </span>
                    <span className="shrink-0 font-mono text-[10.5px] text-faint tabular-nums">
                      {formatBytes(match.size)}
                    </span>
                  </button>
                ))}
                {searchResults.length === 0 && (
                  <div className="py-8 text-center text-xs text-muted">
                    No matching files.
                  </div>
                )}
              </div>
            ) : viewedFile ? (
              <div
                id="drawer-file-viewer"
                className="overflow-hidden rounded-xl border border-line bg-code-bg"
              >
                <div className="file-viewer-head flex flex-wrap items-center justify-between gap-2 border-b border-line bg-raised/70 px-3 py-2 text-xs">
                  <div className="flex min-w-0 items-center gap-1.5">
                    <Button
                      id="drawer-file-back"
                      variant="ghost"
                      size="xs"
                      leftIcon={<ArrowLeft className="h-3 w-3" />}
                      onClick={() => setViewedFile(null)}
                    >
                      Back
                    </Button>
                    <span
                      id="drawer-file-name"
                      className="truncate font-mono font-medium text-ink"
                    >
                      {viewedFile.path}
                    </span>
                  </div>
                  <div className="flex items-center gap-1">
                    {typeof viewedFile.size === 'number' && (
                      <Badge variant="mono" size="xs">
                        {formatBytes(viewedFile.size)}
                      </Badge>
                    )}
                    {onAttachFile && (
                      <Button
                        id="drawer-file-attach"
                        variant="secondary"
                        size="xs"
                        leftIcon={<Paperclip className="h-3 w-3" />}
                        onClick={() => onAttachFile(viewedFile.path)}
                      >
                        Attach
                      </Button>
                    )}
                    <Button
                      id="drawer-file-copy"
                      variant="ghost"
                      size="xs"
                      leftIcon={<Copy className="h-3 w-3" />}
                      onClick={() => {
                        void copyText(fileContent).then((ok) =>
                          pushToast(
                            ok
                              ? {
                                  tone: 'success',
                                  title: 'Copied file contents',
                                }
                              : {
                                  tone: 'warning',
                                  title:
                                    'This browser does not allow copying here',
                                },
                          ),
                        );
                      }}
                    >
                      Copy
                    </Button>
                    {isDesktopPage() && (
                      <Button
                        variant="ghost"
                        size="xs"
                        leftIcon={<FolderOpen className="h-3 w-3" />}
                        onClick={() =>
                          void pageReveal(viewedFile.path).catch((err) =>
                            pushToast({
                              tone: 'error',
                              title: 'Could not show the file',
                              description:
                                err instanceof Error ? err.message : undefined,
                            }),
                          )
                        }
                      >
                        Reveal
                      </Button>
                    )}
                  </div>
                </div>

                {viewedFile.truncated && (
                  <div
                    id="drawer-file-truncated"
                    className="flex items-center justify-between gap-2 border-b border-amber-line bg-amber-soft px-3 py-1.5 text-xs text-amber"
                  >
                    <span>Showing first 64 KiB preview.</span>
                    <Button
                      variant="secondary"
                      size="xs"
                      loading={loadingFullFile}
                      onClick={() => void openFileViewer(viewedFile.path, true)}
                    >
                      Load full file
                    </Button>
                  </div>
                )}

                <pre
                  id="drawer-file-code"
                  className="m-0 overflow-x-auto p-2 font-mono text-[11.5px] leading-relaxed"
                >
                  {fileContent.split('\n').map((line, i) => (
                    <div key={i} className="flex">
                      <span className="w-9 shrink-0 pr-3 text-right text-[10.5px] text-faint tabular-nums select-none">
                        {i + 1}
                      </span>
                      <span className="whitespace-pre text-ink-soft">
                        {line}
                      </span>
                    </div>
                  ))}
                </pre>
              </div>
            ) : (
              <nav
                id="drawer-file-list"
                aria-label="Workspace files"
                className="flex flex-col gap-0.5"
              >
                {dirEntries.map((entry) => {
                  const fullPath = currentDir
                    ? `${currentDir}/${entry.name}`
                    : entry.name;
                  return (
                    <button
                      key={fullPath}
                      type="button"
                      onClick={() => {
                        if (entry.kind === 'dir') void loadDirectory(fullPath);
                        else void openFileViewer(fullPath, false);
                      }}
                      className="flex cursor-pointer items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-left text-xs hover:bg-hover"
                    >
                      <span className="flex min-w-0 items-center gap-2">
                        {entry.kind === 'dir' ? (
                          <Folder className="h-3.5 w-3.5 shrink-0 text-accent" />
                        ) : (
                          <FileCode2 className="h-3.5 w-3.5 shrink-0 text-muted" />
                        )}
                        <span className="truncate font-mono text-ink">
                          {entry.kind === 'dir' ? `${entry.name}/` : entry.name}
                        </span>
                      </span>
                      {entry.kind === 'file' &&
                        typeof entry.size === 'number' && (
                          <span className="font-mono text-[10.5px] text-faint tabular-nums">
                            {formatBytes(entry.size)}
                          </span>
                        )}
                    </button>
                  );
                })}
                {dirEntries.length === 0 && (
                  <p className="m-0 py-8 text-center text-xs text-muted">
                    No files or subfolders here.
                  </p>
                )}
              </nav>
            )}
          </div>
        </TabsContent>

        {/* TAB 3: GIT CHANGES (SPLIT & UNIFIED INLINE COMMENTS, BRANCH & DISCARD) */}
        <TabsContent
          id="panel-changes"
          value="changes"
          className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"
        >
          <div className="flex flex-wrap items-center justify-between gap-2 border-b border-line px-3 py-2 text-xs">
            <div className="flex min-w-0 items-center gap-1.5">
              {selectedWorktreeId && onClearWorktreeSelection && (
                <Button
                  id="changes-worktree-back"
                  variant="secondary"
                  size="xs"
                  onClick={onClearWorktreeSelection}
                >
                  Workspace
                </Button>
              )}
              {changes?.branch && (
                <Badge
                  id="changes-branch"
                  variant="violet"
                  size="xs"
                  icon={<GitBranch className="h-3 w-3" />}
                >
                  {changes.branch}
                </Badge>
              )}
              <span id="changes-summary" className="truncate text-muted">
                {!changes
                  ? 'Workspace diff'
                  : !changes.is_git
                    ? 'Not a git repository'
                    : changes.files.length === 0
                      ? 'Working tree clean'
                      : `${changes.files.length} ${changes.files.length === 1 ? 'file' : 'files'} · +${changes.summary.added} -${changes.summary.removed}`}
              </span>
            </div>

            <div className="flex items-center gap-1">
              <Button
                id="changes-diff-mode"
                variant="ghost"
                size="xs"
                aria-pressed={diffMode === 'split'}
                onClick={() =>
                  setDiffMode((m) => (m === 'split' ? 'unified' : 'split'))
                }
              >
                {diffMode === 'split' ? 'Split' : 'Unified'}
              </Button>
              <Button
                id="changes-refresh"
                variant="ghost"
                size="icon-sm"
                onClick={() => void loadChanges()}
                aria-label="Refresh git changes"
              >
                <RefreshCw
                  className={cn(
                    'h-3.5 w-3.5',
                    loadingChanges && 'animate-spin',
                  )}
                />
              </Button>
            </div>
          </div>

          <div
            id="changes-list"
            className="min-h-0 flex-1 overflow-y-auto p-2.5"
          >
            {!changes ? (
              <div className="py-10 text-center text-xs text-muted">
                Loading changes…
              </div>
            ) : !changes.is_git ? (
              <div className="rounded-xl border border-dashed border-line py-10 text-center text-xs text-muted">
                This workspace is not a git repository.
              </div>
            ) : changes.files.length === 0 ? (
              <div className="rounded-xl border border-dashed border-line py-10 text-center text-xs text-muted">
                No uncommitted changes in this workspace.
              </div>
            ) : (
              <div className="flex flex-col gap-3">
                {changes.files.map((file, idx) => {
                  const confirming = confirmDiscardPath === file.path;
                  const isCommentingFile = commentTarget?.path === file.path;

                  return (
                    <details
                      key={file.path}
                      open={idx === 0}
                      className="change-card overflow-hidden rounded-xl border border-line bg-bg-subtle/60"
                    >
                      <summary className="flex cursor-pointer list-none items-center justify-between gap-2 border-b border-line bg-raised/70 px-3 py-2">
                        <div className="flex min-w-0 items-center gap-1.5">
                          <Badge variant="mono" size="xs">
                            {file.status}
                          </Badge>
                          <span
                            className="diff-file-path truncate font-mono text-xs font-medium text-ink"
                            title={file.path}
                          >
                            {file.path}
                          </span>
                        </div>

                        <div
                          className="flex shrink-0 items-center gap-1.5"
                          onClick={(e) => e.stopPropagation()}
                        >
                          <span className="font-mono text-[10.5px] tabular-nums">
                            <span className="text-green">+{file.added}</span>{' '}
                            <span className="text-rose">-{file.removed}</span>
                          </span>

                          {!readOnlyHost &&
                            !selectedWorktreeId &&
                            (confirming ? (
                              <div className="flex items-center gap-1">
                                <Button
                                  variant="danger"
                                  size="xs"
                                  onClick={() =>
                                    void handleDiscardFile(file.path)
                                  }
                                >
                                  Confirm discard
                                </Button>
                                <Button
                                  variant="ghost"
                                  size="xs"
                                  onClick={() => setConfirmDiscardPath(null)}
                                >
                                  Cancel
                                </Button>
                              </div>
                            ) : (
                              <Button
                                variant="ghost"
                                size="xs"
                                leftIcon={<RotateCcw className="h-3 w-3" />}
                                onClick={() =>
                                  setConfirmDiscardPath(file.path)
                                }
                              >
                                Discard
                              </Button>
                            ))}
                        </div>
                      </summary>

                      {diffMode === 'split' ? (
                        <SplitDiffView
                          diffText={file.diff}
                          path={file.path}
                          onLineClick={(payload) => {
                            setCommentTarget(payload);
                            setCommentDraft('');
                          }}
                        />
                      ) : (
                        <UnifiedDiffView
                          diffText={file.diff}
                          path={file.path}
                          onLineClick={(payload) => {
                            setCommentTarget(payload);
                            setCommentDraft('');
                          }}
                        />
                      )}

                      {isCommentingFile && commentTarget && (
                        <div className="inline-comment-box flex flex-wrap items-center gap-1.5 border-t border-accent/40 bg-surface p-2.5">
                          <Badge variant="accent" size="xs">
                            {commentTarget.side === 'old'
                              ? `L${commentTarget.line} (removed)`
                              : `L${commentTarget.line}`}
                          </Badge>
                          <input
                            autoFocus
                            type="text"
                            value={commentDraft}
                            onChange={(e) => setCommentDraft(e.target.value)}
                            onKeyDown={(e) => {
                              if (e.key === 'Enter' && commentDraft.trim()) {
                                e.preventDefault();
                                onAddDiffComment({
                                  path: file.path,
                                  line: commentTarget.line,
                                  removed: commentTarget.side === 'old',
                                  text: commentTarget.text,
                                  worktree: worktreeName,
                                  comment: commentDraft.trim(),
                                });
                                setCommentTarget(null);
                                setCommentDraft('');
                              }
                            }}
                            placeholder="Leave inline feedback for agent…"
                            className="inline-comment-input h-7.5 min-w-[10rem] flex-1 rounded-lg border border-line-strong bg-bg-subtle px-2.5 text-xs text-ink"
                          />
                          <Button
                            variant="primary"
                            size="xs"
                            disabled={!commentDraft.trim()}
                            className="inline-comment-attach"
                            onClick={() => {
                              if (!commentDraft.trim()) return;
                              onAddDiffComment({
                                path: file.path,
                                line: commentTarget.line,
                                removed: commentTarget.side === 'old',
                                text: commentTarget.text,
                                worktree: worktreeName,
                                comment: commentDraft.trim(),
                              });
                              setCommentTarget(null);
                              setCommentDraft('');
                            }}
                          >
                            Attach
                          </Button>
                          <Button
                            variant="ghost"
                            size="xs"
                            onClick={() => setCommentTarget(null)}
                          >
                            Cancel
                          </Button>
                        </div>
                      )}
                    </details>
                  );
                })}
              </div>
            )}
          </div>
        </TabsContent>

        {/* TAB 4: LIVE SUBAGENTS */}
        <TabsContent
          id="panel-subagents"
          value="subagents"
          className="mt-0 min-h-0 flex-1 overflow-y-auto p-3"
        >
          <div id="subagents-list" className="flex flex-col gap-2">
            {subagents.length === 0 ? (
              <div className="rounded-xl border border-dashed border-line py-12 text-center text-xs text-muted">
                No subagents running for this chat.
              </div>
            ) : (
              subagents.map((sa) => {
                const live = isSubagentLive(sa.status);
                return (
                  <div
                    key={sa.session_id}
                    className="rounded-xl border border-line bg-bg-subtle/55 p-3"
                  >
                    <div className="flex items-start justify-between gap-2">
                      <div className="min-w-0">
                        <div className="flex items-center gap-1.5">
                          <span className="truncate text-xs font-semibold text-ink">
                            {sa.description}
                          </span>
                          {live ? (
                            <Badge variant="live" size="xs" dot pulse>
                              Live
                            </Badge>
                          ) : (
                            <Badge variant="neutral" size="xs">
                              {sa.status}
                            </Badge>
                          )}
                        </div>
                        <div className="mt-1 flex flex-wrap items-center gap-2 font-mono text-[10.5px] text-muted tabular-nums">
                          {typeof sa.actions === 'number' && (
                            <span>{sa.actions} actions</span>
                          )}
                          {typeof sa.total_tokens === 'number' &&
                            sa.total_tokens > 0 && (
                              <span>
                                {Math.round(sa.total_tokens / 1000)}k tok
                              </span>
                            )}
                        </div>
                      </div>

                      <div className="flex shrink-0 items-center gap-1">
                        <Button
                          variant="secondary"
                          size="xs"
                          onClick={() => onInspectSubagent(sa)}
                        >
                          Inspect
                        </Button>
                        {live && sessionId && !demoMode && (
                          <Button
                            variant="danger"
                            size="xs"
                            leftIcon={<Square className="h-3 w-3" />}
                            onClick={() =>
                              void stopSubagent(
                                sessionId,
                                sa.call_id ?? sa.id ?? sa.session_id,
                              ).catch((err) => pushToast(stopFailed(err)))
                            }
                          >
                            Stop
                          </Button>
                        )}
                      </div>
                    </div>
                  </div>
                );
              })
            )}
          </div>
        </TabsContent>
      </Tabs>

      <div className="flex items-center justify-between border-t border-line bg-bg-subtle/60 px-3.5 py-1.5 text-[11px] text-faint">
        <span className="inline-flex items-center gap-1">
          <Activity className="h-3 w-3 text-accent" />
          Developer Inspector
        </span>
        <span className="inline-flex items-center gap-1">
          <FileDiff className="h-3 w-3" />
          <Bot className="h-3 w-3" />
          {formatShortcut('I')}
        </span>
      </div>
    </aside>
  );
}
