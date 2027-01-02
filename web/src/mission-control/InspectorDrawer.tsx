import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
} from 'react';
import { useVirtualizer } from '@tanstack/react-virtual';
import {
  Activity,
  AlertTriangle,
  ArrowLeft,
  ArrowUp,
  Bot,
  CheckCircle2,
  ChevronRight,
  FileCode2,
  FileDiff,
  Folder,
  FolderOpen,
  GitBranch,
  Paperclip,
  RefreshCw,
  RotateCcw,
  Search,
  ShieldCheck,
  WrapText,
  X,
} from 'lucide-react';
import {
  Badge,
  Button,
  CopyButton,
  NumberTicker,
  Tabs,
  TabsContent,
  TabsList,
  TabsTrigger,
  cn,
  formatBytes,
  useToast,
} from '../components/ui';
import {
  extractConsensusFindings,
  splitFilePath,
} from '../engine/diffEngine';
import {
  langFromPath,
  useHighlightedLines,
  type HighlightToken,
} from '../engine/shikiEngine';
import {
  discardChange,
  getChanges,
  getWorktreeDiff,
  listFiles,
  readFile,
  searchFiles,
  stopSubagent,
} from '../lib/api';
import { contextXRay } from '../lib/context';
import { isDesktopPage, pageReveal } from '../lib/desktop';
import {
  SplitDiffView,
  UnifiedDiffView,
  describeToolCall,
  type DiffClickPayload,
} from '../lib/markdown';
import { formatShortcut } from '../lib/platform';
import { isRunActive, type DiffCommentAttachment } from '../lib/recovery';
import type {
  ChangesResponse,
  ConsensusFinding,
  ContextAccounting,
  FileEntry,
  FileReadResponse,
  FileSearchMatch,
  ModelCatalogEntry,
  RunSnapshot,
  SubagentSlotSummary,
  SubagentSnapshot,
  TodoItem,
  TodoPayload,
  TranscriptEntry,
} from '../lib/types';
import { useUiStore } from '../stores/uiStore';
import { stopFailed } from './WorkspaceDialogs';
import { ContextXRayBar } from './components/ContextXRayBar';
import { SubagentDagHud } from './components/SubagentDagHud';

const DEMO_CHANGES: ChangesResponse = {
  is_git: true,
  branch: 'feat/studio-v2',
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

function renderLineTokens(tokens: HighlightToken[] | undefined, raw: string) {
  if (!tokens) return raw;
  return tokens.map((t, idx) => (
    <span
      key={idx}
      style={
        t.color || t.italic || t.bold
          ? {
              color: t.color,
              fontStyle: t.italic ? 'italic' : undefined,
              fontWeight: t.bold ? 600 : undefined,
            }
          : undefined
      }
    >
      {t.content}
    </span>
  ));
}

function ConsensusBadge({ findings }: { findings: ConsensusFinding[] }) {
  if (findings.length === 0) return null;
  const worst =
    findings.find((f) => f.severity === 'critical') ??
    findings.find((f) => f.severity === 'warn') ??
    findings[0];
  if (worst.severity === 'critical') {
    return (
      <Badge
        variant="danger"
        size="xs"
        icon={<AlertTriangle className="h-2.5 w-2.5" />}
        title={worst.summary}
      >
        {worst.agreeCount}/{worst.totalModels} Flagged
      </Badge>
    );
  }
  if (worst.severity === 'warn') {
    return (
      <Badge
        variant="warning"
        size="xs"
        icon={<AlertTriangle className="h-2.5 w-2.5" />}
        title={worst.summary}
      >
        {worst.agreeCount}/{worst.totalModels} Review
      </Badge>
    );
  }
  return (
    <Badge
      variant="live"
      size="xs"
      icon={<ShieldCheck className="h-2.5 w-2.5" />}
      title={worst.summary}
    >
      {worst.agreeCount}/{worst.totalModels} Safe
    </Badge>
  );
}

/**
 * Virtualized Shiki-highlighted file viewer with Cmd+F find-in-file,
 * word-wrap toggle, and click / Shift+Click line-range `Attach @path:L10-L42`.
 */
function VirtualCodeFileViewer({
  file,
  content,
  loadingFull,
  onBack,
  onLoadFull,
  onAttachFile,
  onReveal,
}: {
  file: FileReadResponse;
  content: string;
  loadingFull: boolean;
  onBack: () => void;
  onLoadFull: () => void;
  onAttachFile?: (spec: string) => void;
  onReveal?: () => void;
}) {
  const lines = useMemo(() => content.split('\n'), [content]);
  const lang = langFromPath(file.path);
  const highlighted = useHighlightedLines(
    content,
    lang,
    Boolean(lang && lines.length <= 2000),
  );
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const findInputRef = useRef<HTMLInputElement | null>(null);
  const [wordWrap, setWordWrap] = useState(false);
  const [findOpen, setFindOpen] = useState(false);
  const [findQuery, setFindQuery] = useState('');
  const [activeMatchIdx, setActiveMatchIdx] = useState(0);
  const [selRange, setSelRange] = useState<[number, number] | null>(null);

  const matchLines = useMemo(() => {
    const q = findQuery.trim().toLowerCase();
    if (!q) return [];
    const hits: number[] = [];
    for (let i = 0; i < lines.length; i += 1) {
      if (lines[i].toLowerCase().includes(q)) hits.push(i);
    }
    return hits;
  }, [lines, findQuery]);

  const useVirtual = lines.length > 180;
  const virtualizer = useVirtualizer({
    count: useVirtual ? lines.length : 0,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => 20,
    overscan: 20,
  });

  useEffect(() => {
    if (matchLines.length === 0) return;
    const clamped = activeMatchIdx % matchLines.length;
    const targetLine = matchLines[clamped];
    if (useVirtual) {
      virtualizer.scrollToIndex(targetLine, { align: 'center' });
    }
  }, [activeMatchIdx, matchLines, useVirtual, virtualizer]);

  const handleLineClick = (lineNo: number, shiftKey: boolean) => {
    if (shiftKey && selRange) {
      const start = Math.min(selRange[0], lineNo);
      const end = Math.max(selRange[0], lineNo);
      setSelRange([start, end]);
    } else if (selRange && selRange[0] === lineNo && selRange[1] === lineNo) {
      setSelRange(null);
    } else {
      setSelRange([lineNo, lineNo]);
    }
  };

  const attachTarget = selRange
    ? selRange[0] === selRange[1]
      ? `${file.path}:L${selRange[0]}`
      : `${file.path}:L${selRange[0]}-L${selRange[1]}`
    : file.path;

  const { filename, dir } = splitFilePath(file.path);

  const renderLineRow = (i: number) => {
    const lineNo = i + 1;
    const isSelected = Boolean(
      selRange && lineNo >= selRange[0] && lineNo <= selRange[1],
    );
    const isMatch =
      findQuery.trim().length > 0 &&
      lines[i].toLowerCase().includes(findQuery.trim().toLowerCase());

    return (
      <div
        key={i}
        className={cn(
          'flex px-1 hover:bg-hover/40',
          isSelected && 'bg-accent-soft/75',
          isMatch && 'bg-amber-soft/60',
        )}
      >
        <button
          type="button"
          onClick={(e) => handleLineClick(lineNo, e.shiftKey)}
          title="Click or Shift+Click to select line range for @attach"
          className="w-10 shrink-0 cursor-pointer pr-3 text-right text-[10.5px] text-faint tabular-nums select-none hover:text-accent"
        >
          {lineNo}
        </button>
        <span
          className={cn(
            'text-ink-soft',
            wordWrap ? 'whitespace-pre-wrap break-all' : 'whitespace-pre',
          )}
        >
          {renderLineTokens(highlighted?.[i], lines[i])}
        </span>
      </div>
    );
  };

  return (
    <div
      id="drawer-file-viewer"
      onKeyDown={(e) => {
        if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'f') {
          e.preventDefault();
          setFindOpen(true);
          queueMicrotask(() => findInputRef.current?.focus());
        }
      }}
      className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-xl border border-line bg-code-bg"
    >
      <div className="file-viewer-head flex flex-wrap items-center justify-between gap-2 border-b border-line bg-bg-subtle/80 px-2.5 py-2 text-xs">
        <div className="flex min-w-0 items-center gap-1.5">
          <Button
            id="drawer-file-back"
            variant="ghost"
            size="xs"
            leftIcon={<ArrowLeft className="h-3 w-3" />}
            onClick={onBack}
          >
            Back
          </Button>
          <span
            id="drawer-file-name"
            title={file.path}
            className="truncate font-mono text-xs font-semibold text-ink"
          >
            {filename}
            {dir && (
              <span className="ml-1.5 font-normal text-faint">{dir}</span>
            )}
          </span>
        </div>

        <div className="flex flex-wrap items-center gap-1">
          {typeof file.size === 'number' && (
            <Badge variant="mono" size="xs">
              {formatBytes(file.size)}
            </Badge>
          )}
          <button
            type="button"
            aria-label="Find in file"
            aria-pressed={findOpen}
            title={`Find in file (${formatShortcut('F')})`}
            onClick={() => {
              setFindOpen((v) => !v);
              queueMicrotask(() => findInputRef.current?.focus());
            }}
            className={cn(
              'inline-flex h-6 w-6 cursor-pointer items-center justify-center rounded-md border border-transparent text-muted hover:bg-hover hover:text-ink',
              findOpen && 'border-line-strong bg-raised text-accent',
            )}
          >
            <Search className="h-3 w-3" />
          </button>
          <button
            type="button"
            aria-label="Toggle word wrap"
            aria-pressed={wordWrap}
            title="Toggle word wrap"
            onClick={() => setWordWrap((w) => !w)}
            className={cn(
              'inline-flex h-6 w-6 cursor-pointer items-center justify-center rounded-md border border-transparent text-muted hover:bg-hover hover:text-ink',
              wordWrap && 'border-line-strong bg-raised text-accent',
            )}
          >
            <WrapText className="h-3 w-3" />
          </button>
          {onAttachFile && (
            <Button
              id="drawer-file-attach"
              variant={selRange ? 'primary' : 'secondary'}
              size="xs"
              leftIcon={<Paperclip className="h-3 w-3" />}
              onClick={() => onAttachFile(attachTarget)}
            >
              {selRange
                ? `Attach L${selRange[0]}${selRange[1] !== selRange[0] ? `-${selRange[1]}` : ''}`
                : 'Attach'}
            </Button>
          )}
          <CopyButton
            text={content}
            className="h-6 rounded-md px-1.5"
          />
          {isDesktopPage() && onReveal && (
            <Button
              variant="ghost"
              size="xs"
              leftIcon={<FolderOpen className="h-3 w-3" />}
              onClick={onReveal}
            >
              Reveal
            </Button>
          )}
        </div>
      </div>

      {findOpen && (
        <div className="flex items-center gap-2 border-b border-line bg-surface px-2.5 py-1.5 text-xs">
          <Search className="h-3 w-3 shrink-0 text-muted" />
          <input
            ref={findInputRef}
            type="text"
            value={findQuery}
            onChange={(e) => {
              setFindQuery(e.target.value);
              setActiveMatchIdx(0);
            }}
            onKeyDown={(e) => {
              if (e.key === 'Enter' && matchLines.length > 0) {
                e.preventDefault();
                setActiveMatchIdx((idx) => (idx + 1) % matchLines.length);
              } else if (e.key === 'Escape') {
                setFindOpen(false);
                setFindQuery('');
              }
            }}
            placeholder="Find in file…"
            className="flex-1 bg-transparent font-mono text-xs text-ink placeholder:text-faint focus:outline-none"
          />
          {findQuery.trim() && (
            <span className="font-mono text-[10.5px] text-muted tabular-nums">
              {matchLines.length > 0
                ? `${(activeMatchIdx % matchLines.length) + 1}/${matchLines.length}`
                : '0 matches'}
            </span>
          )}
          <button
            type="button"
            onClick={() => {
              setFindOpen(false);
              setFindQuery('');
            }}
            className="cursor-pointer text-muted hover:text-ink"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      )}

      {file.truncated && (
        <div
          id="drawer-file-truncated"
          className="flex items-center justify-between gap-2 border-b border-amber-line bg-amber-soft px-3 py-1.5 text-xs text-amber"
        >
          <span>Showing first 64 KiB preview.</span>
          <Button
            variant="secondary"
            size="xs"
            loading={loadingFull}
            onClick={onLoadFull}
          >
            Load full file
          </Button>
        </div>
      )}

      <div
        ref={scrollRef}
        className="min-h-0 flex-1 overflow-auto p-2 font-mono text-[11.5px] leading-relaxed"
      >
        <pre id="drawer-file-code" className="m-0 font-mono text-[11.5px] leading-relaxed">
          {useVirtual ? (
            <div
              className="relative w-full"
              style={{ height: `${virtualizer.getTotalSize()}px` }}
            >
              {virtualizer.getVirtualItems().map((vRow) => (
                <div
                  key={vRow.index}
                  className="absolute top-0 left-0 w-full"
                  style={{ transform: `translateY(${vRow.start}px)` }}
                >
                  {renderLineRow(vRow.index)}
                </div>
              ))}
            </div>
          ) : (
            lines.map((_, i) => renderLineRow(i))
          )}
        </pre>
      </div>
    </div>
  );
}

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
  subagentSlots?: SubagentSlotSummary[];
  onInspectSubagent: (item: SubagentSnapshot) => void;
  onOpenMemories?: () => void;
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
  subagentSlots,
  onInspectSubagent,
  onOpenMemories,
  onAddDiffComment,
  onAttachFile,
  onJumpToSeq,
}: InspectorDrawerProps) {
  const { pushToast } = useToast();
  const inspectorWidth = useUiStore((s) => s.inspectorWidth);
  const setInspectorWidth = useUiStore((s) => s.setInspectorWidth);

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
  const [openDiffFiles, setOpenDiffFiles] = useState<Record<string, boolean>>(
    {},
  );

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
      setChanges((prev) => {
        const next = prev ?? DEMO_CHANGES;
        if (next.files[0]) {
          setOpenDiffFiles((o) =>
            Object.keys(o).length > 0 ? o : { [next.files[0].path]: true },
          );
        }
        return next;
      });
      return;
    }
    setLoadingChanges(true);
    try {
      const res = selectedWorktreeId
        ? await getWorktreeDiff(selectedWorktreeId)
        : await getChanges(workspace);
      setChanges(res);
      if (res.files[0]) {
        setOpenDiffFiles((o) =>
          Object.keys(o).length > 0 ? o : { [res.files[0].path]: true },
        );
      }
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
          content:
            '// Buildog Studio File Preview\nexport const studio = {\n  engine: "120fps-zustand-raf",\n  highlighter: "shiki-js-regex",\n};\n',
          truncated: false,
          size: 124,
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
      if (wsChanged) void loadDirectory('');
      else if (!viewedFile) void loadDirectory(currentDir);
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

  const consensusByFile = useMemo(
    () => extractConsensusFindings(entries),
    [entries],
  );

  const todoList = useMemo(
    () => extractTodoItems(runState?.todos ?? todos),
    [runState?.todos, todos],
  );

  const xray = useMemo(
    () =>
      contextXRay({
        saved: savedContext,
        run: runState,
        model: activeModel,
        models,
      }),
    [savedContext, runState, activeModel, models],
  );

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
        ? (subagents.find((s) => s.session_id === selectedWorktreeId)
            ?.description ?? null)
        : null,
    [selectedWorktreeId, subagents],
  );

  // Pointer-resizable inspector edge handle
  const handleResizeMove = (e: ReactPointerEvent<HTMLDivElement>) => {
    if (!e.currentTarget.hasPointerCapture(e.pointerId)) return;
    setInspectorWidth(window.innerWidth - e.clientX);
  };

  if (!open) return null;

  const fileContent = viewedFile?.content ?? viewedFile?.text ?? '';

  const renderInlineCommentBox = (filePath: string) => {
    if (!commentTarget || commentTarget.path !== filePath) return null;
    const submitComment = () => {
      if (!commentDraft.trim()) return;
      onAddDiffComment({
        path: filePath,
        line: commentTarget.line,
        removed: commentTarget.side === 'old',
        text: commentTarget.text,
        worktree: worktreeName,
        comment: commentDraft.trim(),
      });
      setCommentTarget(null);
      setCommentDraft('');
    };

    return (
      <div className="inline-comment-box flex flex-col gap-2 border-y border-accent/50 bg-surface px-3 py-2.5 shadow-studio-sm">
        <div className="flex items-center justify-between gap-2">
          <div className="flex items-center gap-1.5">
            <Badge variant="accent" size="xs">
              {commentTarget.side === 'old'
                ? `L${commentTarget.line} (removed)`
                : `L${commentTarget.line}`}
            </Badge>
            <span className="truncate font-mono text-[10.5px] text-muted">
              {commentTarget.text.trim().slice(0, 60)}
            </span>
          </div>
          <button
            type="button"
            onClick={() => setCommentTarget(null)}
            aria-label="Cancel inline comment"
            className="cursor-pointer text-muted hover:text-ink"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>

        <textarea
          autoFocus
          rows={2}
          value={commentDraft}
          onChange={(e) => setCommentDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter' && !e.shiftKey && commentDraft.trim()) {
              e.preventDefault();
              submitComment();
            } else if (e.key === 'Escape') {
              setCommentTarget(null);
            }
          }}
          placeholder="Leave inline review feedback for Buildog… (Enter to attach, Shift+Enter for newline)"
          className="inline-comment-input w-full resize-y rounded-lg border border-line-strong bg-bg-subtle px-2.5 py-1.5 font-sans text-xs leading-relaxed text-ink placeholder:text-faint focus:border-accent focus:outline-none"
        />

        <div className="flex items-center justify-end gap-1.5">
          <Button
            variant="ghost"
            size="xs"
            onClick={() => setCommentTarget(null)}
          >
            Cancel
          </Button>
          <Button
            variant="primary"
            size="xs"
            disabled={!commentDraft.trim()}
            className="inline-comment-attach"
            onClick={submitComment}
          >
            Attach comment
          </Button>
        </div>
      </div>
    );
  };

  return (
    <aside
      id="inspector"
      aria-label="Developer drawer"
      style={{ '--inspector-w': `${inspectorWidth}px` } as React.CSSProperties}
      className="fixed inset-0 z-40 flex h-full w-full flex-col border-l border-line bg-surface md:relative md:static md:z-auto md:w-[var(--inspector-w)] md:shrink-0 md:bg-surface/96"
    >
      {/* Pointer-Resizable Left Edge Handle (Desktop) */}
      <div
        role="separator"
        aria-orientation="vertical"
        aria-label="Resize developer inspector"
        title="Drag to resize · Double-click to reset"
        onDoubleClick={() => setInspectorWidth(440)}
        onPointerDown={(e) => {
          e.preventDefault();
          e.currentTarget.setPointerCapture(e.pointerId);
        }}
        onPointerMove={handleResizeMove}
        onPointerUp={(e) => {
          if (e.currentTarget.hasPointerCapture(e.pointerId)) {
            e.currentTarget.releasePointerCapture(e.pointerId);
          }
        }}
        className="absolute top-0 bottom-0 -left-1.5 z-20 hidden w-3 cursor-col-resize hover:bg-accent/25 md:block"
      />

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

        {/* TAB 1: ACTIVITY & CONTEXT X-RAY */}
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

          {xray && (
            <ContextXRayBar xray={xray} onOpenMemories={onOpenMemories} />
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
                <NumberTicker value={activityFeed.length} /> calls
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

        {/* TAB 2: FILES SEARCH, BREADCRUMBS & VIRTUALIZED SHIKI VIEWER */}
        <TabsContent
          id="panel-files"
          value="files"
          className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"
        >
          <div className="border-b border-line p-2.5">
            <div className="flex items-center gap-2 rounded-lg border border-line-strong bg-raised px-2.5 py-1.5 shadow-studio-sm">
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
                    if (viewedFile) setViewedFile(null);
                    else void loadDirectory(parentDir);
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

          <div className="flex min-h-0 flex-1 flex-col overflow-y-auto p-2.5">
            {fileSearchQuery.trim() ? (
              <div className="flex flex-col gap-0.5">
                {searchResults.map((match) => {
                  const { filename, dir } = splitFilePath(match.path);
                  return (
                    <button
                      key={match.path}
                      type="button"
                      onClick={() => {
                        setFileSearchQuery('');
                        void openFileViewer(match.path, false);
                      }}
                      className="flex cursor-pointer items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-left text-xs hover:bg-hover"
                    >
                      <span className="min-w-0 truncate font-mono text-ink">
                        <strong className="font-semibold">{filename}</strong>
                        {dir && (
                          <span className="ml-1.5 text-[11px] text-faint">
                            {dir}
                          </span>
                        )}
                      </span>
                      <span className="shrink-0 font-mono text-[10.5px] text-faint tabular-nums">
                        {formatBytes(match.size)}
                      </span>
                    </button>
                  );
                })}
                {searchResults.length === 0 && (
                  <div className="py-8 text-center text-xs text-muted">
                    No matching files.
                  </div>
                )}
              </div>
            ) : viewedFile ? (
              <VirtualCodeFileViewer
                file={viewedFile}
                content={fileContent}
                loadingFull={loadingFullFile}
                onBack={() => setViewedFile(null)}
                onLoadFull={() => void openFileViewer(viewedFile.path, true)}
                onAttachFile={onAttachFile}
                onReveal={() =>
                  void pageReveal(viewedFile.path).catch((err) =>
                    pushToast({
                      tone: 'error',
                      title: 'Could not show the file',
                      description:
                        err instanceof Error ? err.message : undefined,
                    }),
                  )
                }
              />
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

        {/* TAB 3: GIT CHANGES (LAZY-MOUNTED SHIKI DIFFS + INTRA-LINE + CONSENSUS HEATMAP) */}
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
                  variant="neutral"
                  size="xs"
                  icon={<GitBranch className="h-3 w-3 text-accent" />}
                >
                  {changes.branch}
                </Badge>
              )}
              <span id="changes-summary" className="truncate text-muted">
                {!changes ? (
                  'Workspace diff'
                ) : !changes.is_git ? (
                  'Not a git repository'
                ) : changes.files.length === 0 ? (
                  'Working tree clean'
                ) : (
                  <span className="inline-flex items-center gap-1 font-mono text-[11px] tabular-nums">
                    <span>
                      {changes.files.length}{' '}
                      {changes.files.length === 1 ? 'file' : 'files'} ·
                    </span>
                    <span className="text-green">
                      +<NumberTicker value={changes.summary.added} />
                    </span>
                    <span className="text-rose">
                      -<NumberTicker value={changes.summary.removed} />
                    </span>
                  </span>
                )}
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
                  const isOpen =
                    openDiffFiles[file.path] !== undefined
                      ? openDiffFiles[file.path]
                      : idx === 0;
                  const { filename, dir } = splitFilePath(file.path);
                  const findings = consensusByFile.get(file.path) ?? [];

                  return (
                    <details
                      key={file.path}
                      open={isOpen}
                      onToggle={(e) => {
                        const nextOpen = (e.currentTarget as HTMLDetailsElement)
                          .open;
                        setOpenDiffFiles((prev) =>
                          prev[file.path] === nextOpen
                            ? prev
                            : { ...prev, [file.path]: nextOpen },
                        );
                      }}
                      className="change-card overflow-hidden rounded-xl border border-line bg-bg-subtle/60 shadow-studio-sm"
                    >
                      <summary className="flex cursor-pointer list-none items-center justify-between gap-2 border-b border-line bg-raised px-3 py-2">
                        <div className="flex min-w-0 items-center gap-1.5">
                          <Badge
                            variant={
                              file.status === 'A'
                                ? 'live'
                                : file.status === 'D'
                                  ? 'danger'
                                  : 'mono'
                            }
                            size="xs"
                          >
                            {file.status}
                          </Badge>
                          <div
                            className="diff-file-path flex min-w-0 flex-col"
                            title={file.path}
                          >
                            <span className="truncate font-mono text-xs font-semibold text-ink">
                              {filename}
                            </span>
                            {dir && (
                              <span className="truncate font-mono text-[10px] text-faint">
                                {dir}
                              </span>
                            )}
                          </div>
                        </div>

                        <div
                          className="flex shrink-0 items-center gap-1.5"
                          onClick={(e) => e.stopPropagation()}
                        >
                          <ConsensusBadge findings={findings} />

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

                      {/* Consensus Finding Strip if flagged by multi-model review */}
                      {isOpen && findings.length > 0 && (
                        <div className="flex flex-col gap-1 border-b border-line bg-surface/80 px-3 py-1.5 text-[11px]">
                          {findings.map((f, fi) => (
                            <div
                              key={fi}
                              className="flex items-start gap-1.5 text-ink-soft"
                            >
                              {f.severity === 'ok' ? (
                                <CheckCircle2 className="mt-0.5 h-3 w-3 shrink-0 text-green" />
                              ) : (
                                <AlertTriangle
                                  className={cn(
                                    'mt-0.5 h-3 w-3 shrink-0',
                                    f.severity === 'critical'
                                      ? 'text-rose'
                                      : 'text-amber',
                                  )}
                                />
                              )}
                              <span>
                                {f.line ? (
                                  <strong className="mr-1 font-mono text-ink">
                                    L{f.line}
                                  </strong>
                                ) : null}
                                {f.summary}
                              </span>
                            </div>
                          ))}
                        </div>
                      )}

                      {/* Lazy-mounted diff body — ZERO DOM nodes for collapsed files */}
                      {isOpen &&
                        (diffMode === 'split' ? (
                          <SplitDiffView
                            diffText={file.diff}
                            path={file.path}
                            activeCommentTarget={commentTarget}
                            renderInlineComment={() =>
                              renderInlineCommentBox(file.path)
                            }
                            onLineClick={(payload) => {
                              setCommentTarget(payload);
                              setCommentDraft('');
                            }}
                          />
                        ) : (
                          <UnifiedDiffView
                            diffText={file.diff}
                            path={file.path}
                            activeCommentTarget={commentTarget}
                            renderInlineComment={() =>
                              renderInlineCommentBox(file.path)
                            }
                            onLineClick={(payload) => {
                              setCommentTarget(payload);
                              setCommentDraft('');
                            }}
                          />
                        ))}
                    </details>
                  );
                })}
              </div>
            )}
          </div>
        </TabsContent>

        {/* TAB 4: LIVE SUBAGENT EXECUTION DAG & SLOT TELEMETRY */}
        <TabsContent
          id="panel-subagents"
          value="subagents"
          className="mt-0 min-h-0 flex-1 overflow-y-auto p-3"
        >
          <SubagentDagHud
            subagents={subagents}
            slots={subagentSlots}
            sessionId={sessionId}
            demoMode={demoMode}
            compact
            onInspect={onInspectSubagent}
            onStop={(sa) => {
              if (!sessionId) return;
              void stopSubagent(
                sessionId,
                sa.call_id ?? sa.id ?? sa.session_id,
              ).catch((err) => pushToast(stopFailed(err)));
            }}
          />
        </TabsContent>
      </Tabs>

      <div className="flex items-center justify-between border-t border-line bg-bg-subtle/60 px-3.5 py-1.5 text-[11px] text-faint">
        <span className="inline-flex items-center gap-1">
          <Activity className="h-3 w-3 text-accent" />
          Developer Inspector
        </span>
        <span className="inline-flex items-center gap-1 font-mono">
          <FileDiff className="h-3 w-3" />
          <Bot className="h-3 w-3" />
          {formatShortcut('I')}
        </span>
      </div>
    </aside>
  );
}
