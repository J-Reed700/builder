import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type DragEvent,
} from 'react';
import {
  AlertCircle,
  ArrowUpRight,
  Folder,
  FolderOpen,
  FolderPlus,
  GitBranch,
  Moon,
  Pin,
  Search,
  Sparkles,
  Sun,
  X,
} from 'lucide-react';
import { Badge } from '../components/ui/Badge';
import { BuildogMark } from '../components/ui/BuildogMark';
import { Button, Kbd } from '../components/ui/Button';
import {
  cn,
  formatRelativeTime,
  shortenHomePath,
} from '../components/ui/cn';
import {
  buildHighlightSegments,
  fuzzyFilterItems,
  recordFrecency,
} from '../engine/fuzzySearch';
import { handleSpotlightPointerMove } from '../engine/spotlight';
import {
  isTauriWindow,
  startOpen,
  startPinProject,
  startProjects,
  startRemoveProject,
  startReveal,
} from '../lib/desktop';
import {
  detectClientPlatform,
  formatShortcut,
  revealInFileManagerLabel,
} from '../lib/platform';
import { useStudioTheme } from '../lib/theme';
import type { LauncherProject } from '../lib/types';

interface StartDragDetail {
  type?: 'enter' | 'over' | 'leave' | 'drop' | string;
  paths?: string[];
  path?: string;
}

const IS_DEV =
  typeof import.meta.env !== 'undefined' && Boolean(import.meta.env.DEV);

const DEMO_PROJECTS: LauncherProject[] = [
  {
    name: 'buildog',
    path: '/workspace/buildog',
    short_path: '~/workspace/buildog',
    pinned: true,
    last_opened: Math.floor(Date.now() / 1000) - 90,
    git_branch: 'main',
    git_dirty: true,
    open: true,
  },
  {
    name: 'design-tokens',
    path: '/workspace/design-tokens',
    short_path: '~/workspace/design-tokens',
    pinned: true,
    last_opened: Math.floor(Date.now() / 1000) - 5400,
    git_branch: 'feat/oklch-p3',
    git_dirty: false,
    open: false,
  },
  {
    name: 'rust-extensions',
    path: '/workspace/rust-extensions',
    short_path: '~/workspace/rust-extensions',
    pinned: false,
    last_opened: Math.floor(Date.now() / 1000) - 86400,
    git_branch: 'perf/wal-pool',
    git_dirty: true,
    open: false,
  },
  {
    name: 'telemetry-gateway',
    path: '/workspace/telemetry-gateway',
    short_path: '~/workspace/telemetry-gateway',
    pinned: false,
    last_opened: Math.floor(Date.now() / 1000) - 172800,
    git_branch: 'main',
    git_dirty: false,
    open: false,
  },
];

function HighlightText({ text, query }: { text: string; query: string }) {
  const segments = buildHighlightSegments(text, query);
  return (
    <>
      {segments.map((seg, i) =>
        seg.match ? (
          <mark key={i} className="fuzzy-mark">
            {seg.text}
          </mark>
        ) : (
          <span key={i}>{seg.text}</span>
        ),
      )}
    </>
  );
}

export function LauncherApp() {
  const { theme, toggleTheme } = useStudioTheme();
  const platform = useMemo(() => detectClientPlatform(), []);
  const isMacDesktop = isTauriWindow() && platform === 'mac';
  const revealLabel = useMemo(
    () => revealInFileManagerLabel(platform),
    [platform],
  );
  const openShortcut = useMemo(() => formatShortcut('O', platform), [platform]);
  const [projects, setProjects] = useState<LauncherProject[]>([]);
  const [loading, setLoading] = useState(true);
  const [openingPath, setOpeningPath] = useState<string | null>(null);
  const [query, setQuery] = useState('');
  const [selectedIndex, setSelectedIndex] = useState(0);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [isDragOver, setIsDragOver] = useState(false);
  const [demoMode, setDemoMode] = useState(false);

  const searchInputRef = useRef<HTMLInputElement | null>(null);
  const rowRefs = useRef<Map<string, HTMLLIElement>>(new Map());
  const dragDepthRef = useRef(0);

  const loadProjects = useCallback(async (focusSearch = false) => {
    setLoading(true);
    try {
      const wantsDemo =
        typeof window !== 'undefined' &&
        new URLSearchParams(window.location.search).get('demo') === '1';
      if (isTauriWindow()) {
        const list = await startProjects();
        const normalized = Array.isArray(list) ? list : [];
        setProjects(normalized);
        setDemoMode(false);
        if (focusSearch && normalized.length > 0) {
          queueMicrotask(() => searchInputRef.current?.focus());
        }
      } else if (IS_DEV || wantsDemo) {
        setProjects(DEMO_PROJECTS);
        setDemoMode(true);
        if (focusSearch) {
          queueMicrotask(() => searchInputRef.current?.focus());
        }
      } else {
        setProjects([]);
        setDemoMode(false);
      }
    } catch (err) {
      setErrorMessage(
        err instanceof Error ? err.message : 'Could not load recent projects.',
      );
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void loadProjects(true);
    const onProjectsUpdated = (event: Event) => {
      const detail = (event as CustomEvent<LauncherProject[]>).detail;
      if (Array.isArray(detail)) {
        setProjects(detail);
      } else if (isTauriWindow()) {
        void startProjects()
          .then((list) => {
            if (Array.isArray(list)) setProjects(list);
          })
          .catch(() => {});
      }
    };
    window.addEventListener('start-projects-updated', onProjectsUpdated);
    return () =>
      window.removeEventListener('start-projects-updated', onProjectsUpdated);
  }, [loadProjects]);

  const filteredProjects = useMemo(() => {
    const needle = query.trim();
    const matching = !needle
      ? projects
      : fuzzyFilterItems(
          projects,
          needle,
          (p) => [p.name, p.short_path ?? '', p.path, p.git_branch ?? ''].join(' '),
          (p) => `proj:${p.path}`,
        ).map((s) => s.item);

    const pinned = matching.filter((p) => Boolean(p.pinned));
    const recent = matching.filter((p) => !p.pinned);
    return {
      pinned,
      recent,
      flat: [...pinned, ...recent],
    };
  }, [projects, query]);

  useEffect(() => {
    setSelectedIndex((prev) => {
      if (filteredProjects.flat.length === 0) return 0;
      return Math.min(prev, filteredProjects.flat.length - 1);
    });
  }, [filteredProjects.flat.length]);

  useEffect(() => {
    const active = filteredProjects.flat[selectedIndex];
    if (!active) return;
    const node = rowRefs.current.get(active.path);
    node?.scrollIntoView?.({ block: 'nearest' });
  }, [filteredProjects.flat, selectedIndex]);

  const handleOpenProject = useCallback(async (path: string | null) => {
    setErrorMessage(null);
    setOpeningPath(path ?? '__choose__');
    if (path) recordFrecency(`proj:${path}`);
    try {
      if (isTauriWindow()) {
        await startOpen(path);
      } else if (path) {
        setProjects((prev) =>
          prev.map((item) =>
            item.path === path
              ? {
                  ...item,
                  open: true,
                  last_opened: Math.floor(Date.now() / 1000),
                }
              : item,
          ),
        );
      }
    } catch (err) {
      setErrorMessage(
        err instanceof Error
          ? err.message
          : 'Unable to open folder. Verify it still exists and is readable.',
      );
    } finally {
      setOpeningPath(null);
    }
  }, []);

  const handleTogglePin = useCallback(
    async (project: LauncherProject) => {
      setErrorMessage(null);
      const nextPinned = !project.pinned;
      setProjects((prev) =>
        prev.map((item) =>
          item.path === project.path ? { ...item, pinned: nextPinned } : item,
        ),
      );
      if (!isTauriWindow()) return;
      try {
        await startPinProject(project.path, nextPinned);
        await loadProjects(false);
      } catch (err) {
        setErrorMessage(
          err instanceof Error ? err.message : 'Could not update pinned state.',
        );
        await loadProjects(false);
      }
    },
    [loadProjects],
  );

  const handleReveal = useCallback(async (project: LauncherProject) => {
    setErrorMessage(null);
    if (!isTauriWindow()) return;
    try {
      await startReveal(project.path);
    } catch (err) {
      setErrorMessage(
        err instanceof Error ? err.message : 'Could not reveal folder.',
      );
    }
  }, []);

  const handleRemove = useCallback(
    async (project: LauncherProject) => {
      setErrorMessage(null);
      setProjects((prev) => prev.filter((item) => item.path !== project.path));
      if (!isTauriWindow()) return;
      try {
        await startRemoveProject(project.path);
        await loadProjects(false);
      } catch (err) {
        setErrorMessage(
          err instanceof Error
            ? err.message
            : 'Could not remove project from recent list.',
        );
        await loadProjects(false);
      }
    },
    [loadProjects],
  );

  useEffect(() => {
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      const mod = event.metaKey || event.ctrlKey;
      if (mod && event.key.toLowerCase() === 'o') {
        event.preventDefault();
        void handleOpenProject(null);
        return;
      }
      if (mod && event.key.toLowerCase() === 'f') {
        event.preventDefault();
        searchInputRef.current?.focus();
        searchInputRef.current?.select();
        return;
      }
      if (event.key === 'ArrowDown') {
        const count = filteredProjects.flat.length;
        if (count > 0) {
          event.preventDefault();
          setSelectedIndex((i) => (i + 1) % count);
        }
        return;
      }
      if (event.key === 'ArrowUp') {
        const count = filteredProjects.flat.length;
        if (count > 0) {
          event.preventDefault();
          setSelectedIndex((i) => (i - 1 + count) % count);
        }
        return;
      }
      if (event.key === 'Enter') {
        const target = event.target as HTMLElement | null;
        if (
          target &&
          target !== searchInputRef.current &&
          target.tagName === 'BUTTON'
        ) {
          return;
        }
        const selected = filteredProjects.flat[selectedIndex];
        if (selected) {
          event.preventDefault();
          void handleOpenProject(selected.path);
        }
        return;
      }
      if (event.key === 'Escape' && query) {
        event.preventDefault();
        setQuery('');
      }
    };
    document.addEventListener('keydown', onKeyDown);
    return () => document.removeEventListener('keydown', onKeyDown);
  }, [handleOpenProject, filteredProjects.flat, selectedIndex, query]);

  useEffect(() => {
    const onStartDrag = (event: Event) => {
      const detail = (event as CustomEvent<StartDragDetail>).detail;
      if (!detail) return;
      if (detail.type === 'enter' || detail.type === 'over') {
        setIsDragOver(true);
        return;
      }
      if (detail.type === 'leave') {
        setIsDragOver(false);
        dragDepthRef.current = 0;
        return;
      }
      const droppedPath = detail.path ?? detail.paths?.[0];
      setIsDragOver(false);
      dragDepthRef.current = 0;
      if (droppedPath) {
        void handleOpenProject(droppedPath);
      }
    };
    window.addEventListener('start-drag', onStartDrag);
    window.addEventListener('tauri://drag-drop', onStartDrag);
    window.addEventListener('desktop-drop', onStartDrag);
    return () => {
      window.removeEventListener('start-drag', onStartDrag);
      window.removeEventListener('tauri://drag-drop', onStartDrag);
      window.removeEventListener('desktop-drop', onStartDrag);
    };
  }, [handleOpenProject]);

  const handleDragEnter = (event: DragEvent<HTMLDivElement>) => {
    event.preventDefault();
    dragDepthRef.current += 1;
    setIsDragOver(true);
  };

  const handleDragLeave = (event: DragEvent<HTMLDivElement>) => {
    event.preventDefault();
    dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
    if (dragDepthRef.current === 0) {
      setIsDragOver(false);
    }
  };

  const handleDrop = (event: DragEvent<HTMLDivElement>) => {
    event.preventDefault();
    dragDepthRef.current = 0;
    setIsDragOver(false);

    const file = event.dataTransfer?.files?.[0] as
      | (File & { path?: string })
      | undefined;
    const uriText = event.dataTransfer?.getData('text/uri-list') || '';
    const plainText = event.dataTransfer?.getData('text/plain') || '';
    const candidate =
      file?.path ||
      (uriText.startsWith('file://')
        ? decodeURIComponent(
            uriText.replace(/^file:\/\//, '').split('\n')[0].trim(),
          )
        : '') ||
      (plainText.startsWith('/') || /^[A-Za-z]:\\/.test(plainText)
        ? plainText.trim()
        : '');

    if (candidate) {
      void handleOpenProject(candidate);
    } else {
      void handleOpenProject(null);
    }
  };

  const renderProjectRow = (project: LauncherProject, flatIdx: number) => {
    const isSelected = flatIdx === selectedIndex;
    const isOpening = openingPath === project.path;
    const displayPath = shortenHomePath(project.path, project.short_path);
    const relativeOpened = formatRelativeTime(project.last_opened);

    return (
      <li
        key={project.path}
        ref={(node) => {
          if (node) rowRefs.current.set(project.path, node);
          else rowRefs.current.delete(project.path);
        }}
        data-path={project.path}
        role="option"
        aria-selected={isSelected}
        onMouseEnter={() => setSelectedIndex(flatIdx)}
        onPointerMove={handleSpotlightPointerMove}
        className={cn(
          'project-row studio-spotlight group relative flex list-none items-center justify-between gap-3 rounded-xl border px-3 py-2.5 transition-[background-color,border-color,box-shadow] duration-150 select-none',
          isSelected
            ? 'is-selected border-accent/45 bg-selected text-ink shadow-studio-sm'
            : 'border-transparent bg-transparent hover:border-line hover:bg-raised/65',
        )}
      >

        <button
          type="button"
          onClick={() => void handleOpenProject(project.path)}
          className="project-main flex min-w-0 flex-1 cursor-pointer items-center gap-3 border-none bg-transparent p-0 text-left text-inherit"
        >
          <div
            className={cn(
              'flex h-8.5 w-8.5 shrink-0 items-center justify-center rounded-lg border transition-colors',
              isSelected || project.pinned
                ? 'border-accent-ring bg-accent-soft text-accent'
                : 'border-line bg-raised text-muted group-hover:text-ink',
            )}
          >
            <Folder className="h-4 w-4" />
          </div>

          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-2">
              <span className="project-name truncate text-[13.5px] font-semibold tracking-[-0.015em] text-ink">
                <HighlightText text={project.name} query={query} />
              </span>

              {project.open && (
                <Badge
                  variant="live"
                  size="xs"
                  dot
                  pulse
                  className="badge-open"
                >
                  open
                </Badge>
              )}

              {project.git_branch && (
                <span
                  className="inline-flex max-w-[13rem] items-center gap-1.5 rounded-md border border-line bg-raised/90 px-1.5 py-0.5 font-mono text-[11px] text-ink-soft"
                  title={
                    project.git_dirty
                      ? `Branch ${project.git_branch} has uncommitted changes`
                      : `Branch ${project.git_branch}`
                  }
                >
                  <GitBranch className="h-3 w-3 shrink-0 text-muted" />
                  <span className="branch-name truncate">
                    <HighlightText text={project.git_branch} query={query} />
                  </span>
                  {project.git_dirty && (
                    <span
                      aria-label="Uncommitted changes"
                      className="git-dirty-dot h-1.5 w-1.5 shrink-0 rounded-full bg-amber"
                    />
                  )}
                </span>
              )}
            </div>

            <div className="mt-0.5 flex items-center gap-2 text-xs text-muted">
              <span
                className="project-path truncate font-mono text-[11.5px]"
                title={project.path}
              >
                <HighlightText text={displayPath} query={query} />
              </span>
            </div>
          </div>
        </button>

        <div className="flex shrink-0 items-center gap-1.5">
          {relativeOpened && (
            <span className="project-time mr-1 font-mono text-[11px] text-faint tabular-nums">
              {isOpening ? 'Opening…' : relativeOpened}
            </span>
          )}

          <div
            className={cn(
              'items-center gap-1',
              isSelected
                ? 'flex'
                : 'hidden group-focus-within:flex group-hover:flex',
            )}
          >
            <button
              type="button"
              onClick={() => void handleTogglePin(project)}
              title={project.pinned ? 'Unpin project' : 'Pin project'}
              aria-label={project.pinned ? 'Unpin project' : 'Pin project'}
              className={cn(
                'action-pin inline-flex h-7 w-7 cursor-pointer items-center justify-center rounded-lg border transition-colors',
                project.pinned
                  ? 'border-accent-ring bg-accent-soft text-accent hover:bg-accent/25'
                  : 'border-line bg-raised text-muted hover:border-line-strong hover:bg-hover hover:text-ink',
              )}
            >
              <Pin className="h-3.5 w-3.5" />
            </button>

            <button
              type="button"
              onClick={() => void handleReveal(project)}
              title={revealLabel}
              aria-label={revealLabel}
              className="action-reveal inline-flex h-7 w-7 cursor-pointer items-center justify-center rounded-lg border border-line bg-raised text-muted transition-colors hover:border-line-strong hover:bg-hover hover:text-ink"
            >
              <FolderOpen className="h-3.5 w-3.5" />
            </button>

            <button
              type="button"
              onClick={() => void handleRemove(project)}
              title="Remove from Recent"
              aria-label="Remove from Recent"
              className="action-remove inline-flex h-7 w-7 cursor-pointer items-center justify-center rounded-lg border border-line bg-raised text-muted transition-colors hover:border-rose-line hover:bg-rose-soft hover:text-rose"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>

          <ArrowUpRight
            className={cn(
              'ml-0.5 h-3.5 w-3.5 shrink-0 text-accent transition-opacity',
              isSelected ? 'opacity-100' : 'opacity-0',
            )}
          />
        </div>
      </li>
    );
  };

  return (
      <div
        onDragEnter={handleDragEnter}
        onDragOver={(e) => e.preventDefault()}
        onDragLeave={handleDragLeave}
        onDrop={handleDrop}
        className="launcher-stage-bg relative flex min-h-screen w-full flex-col items-center justify-center overflow-hidden px-5 py-8 text-ink"
      >
        {/* Transparent macOS Titlebar Drag Strip */}
        {isMacDesktop && (
          <div
            data-tauri-drag-region="deep"
            className="fixed top-0 right-0 left-0 z-20 h-9"
          />
        )}

        {/* Drag-and-Drop Overlay */}
        <div
          id="drop-overlay"
          hidden={!isDragOver}
          className={cn(
            'pointer-events-none fixed inset-3 z-50 flex-col items-center justify-center gap-3 rounded-2xl border-2 border-dashed border-accent bg-bg/92 backdrop-blur-md',
            isDragOver ? 'flex' : 'hidden',
          )}
        >
          <div className="flex h-12 w-12 items-center justify-center rounded-2xl border border-accent-ring bg-accent-soft text-accent">
            <FolderPlus className="h-6 w-6" />
          </div>
          <div className="text-sm font-semibold text-ink">
            Drop project folder to open in Buildog Studio
          </div>
          <div className="text-xs text-muted">
            Opens a dedicated workspace host window immediately
          </div>
        </div>

        {/* Compact Raycast-style Centered Stage Card (content-height, zero dead void) */}
        <div className="flex w-full max-w-[38rem] flex-col overflow-hidden rounded-2xl border border-line-strong bg-surface/95 shadow-studio-xl backdrop-blur-md">
          {/* Machined Header */}
          <header
            data-tauri-drag-region="deep"
            className={cn(
              'flex items-center justify-between gap-4 border-b border-line bg-bg-subtle/50 px-5 py-4',
              isMacDesktop && 'pt-5',
            )}
          >
            <div className="flex items-center gap-3">
              <BuildogMark className="h-10 w-10 rounded-xl shadow-studio-sm" />
              <div>
                <div className="flex items-center gap-2">
                  <h1 className="m-0 text-[16px] font-semibold tracking-[-0.025em] text-ink">
                    Buildog
                  </h1>
                  <Badge variant="neutral" size="xs">
                    Studio
                  </Badge>
                  {demoMode && (
                    <Badge variant="cyan" size="xs">
                      Preview
                    </Badge>
                  )}
                </div>
                <p className="m-0 mt-0.5 text-xs text-muted">
                  Open a repository to launch your workspace host.
                </p>
              </div>
            </div>

            <div className="flex items-center gap-1.5">
              <Button
                variant="ghost"
                size="icon"
                onClick={(e) => toggleTheme({ x: e.clientX, y: e.clientY })}
                aria-label={
                  theme === 'dark'
                    ? 'Switch to Daylight Light theme'
                    : 'Switch to Obsidian Dark theme'
                }
              >
                {theme === 'dark' ? (
                  <Sun className="h-4 w-4" />
                ) : (
                  <Moon className="h-4 w-4" />
                )}
              </Button>

              <Button
                id="open"
                variant="primary"
                size="sm"
                shockwave
                loading={openingPath === '__choose__'}
                leftIcon={<FolderPlus className="h-3.5 w-3.5" />}
                kbd={openShortcut}
                onClick={() => void handleOpenProject(null)}
              >
                Open Folder…
              </Button>
            </div>
          </header>

          {/* Inline Error Banner */}
          <div
            id="error-banner"
            role="alert"
            hidden={!errorMessage}
            className={cn(
              'mx-4 mt-3 items-start justify-between gap-3 rounded-xl border border-rose-line bg-rose-soft px-3.5 py-2.5 text-xs text-rose',
              errorMessage ? 'flex' : 'hidden',
            )}
          >
            <div className="flex items-start gap-2">
              <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
              <span id="error-text" className="leading-relaxed font-medium">
                {errorMessage}
              </span>
            </div>
            <button
              id="error-dismiss"
              type="button"
              onClick={() => setErrorMessage(null)}
              aria-label="Dismiss error"
              className="inline-flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded-md text-rose hover:bg-rose/15"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>

          {/* Search Input Strip */}
          <div className="border-b border-line px-4 py-3">
            <div className="flex items-center gap-2.5 rounded-xl border border-line-strong bg-raised px-3 py-2 shadow-studio-sm transition-colors focus-within:border-accent focus-within:ring-2 focus-within:ring-accent-ring">
              <Search className="h-4 w-4 shrink-0 text-muted" />
              <input
                id="search"
                ref={searchInputRef}
                type="text"
                value={query}
                onChange={(e) => {
                  setQuery(e.target.value);
                  setSelectedIndex(0);
                }}
                placeholder="Filter projects by name, path, or branch…"
                aria-label="Filter projects by name, path, or branch"
                className="w-full bg-transparent text-[13.5px] text-ink placeholder:text-faint focus:outline-none"
              />
              {query ? (
                <button
                  type="button"
                  onClick={() => {
                    setQuery('');
                    searchInputRef.current?.focus();
                  }}
                  aria-label="Clear filter"
                  className="inline-flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded-md text-muted hover:bg-hover hover:text-ink"
                >
                  <X className="h-3.5 w-3.5" />
                </button>
              ) : (
                <Badge variant="mono" size="xs">
                  {projects.length}
                </Badge>
              )}
            </div>
          </div>

          {/* Compact Content-Height Project List */}
          <main
            role="listbox"
            aria-label="Projects"
            className="max-h-[26rem] overflow-y-auto p-2"
          >
            <div
              id="empty-state"
              hidden={loading || projects.length > 0}
              className={cn(
                'flex-col items-center justify-center gap-3 px-6 py-12 text-center',
                !loading && projects.length === 0 ? 'flex' : 'hidden',
              )}
            >
              <div className="flex h-11 w-11 items-center justify-center rounded-2xl border border-line-strong bg-raised text-accent shadow-studio-sm">
                <Sparkles className="h-5 w-5" />
              </div>
              <div>
                <div className="text-sm font-semibold text-ink">
                  No recent projects yet
                </div>
                <p className="m-0 mt-1 max-w-sm text-xs text-muted">
                  Open any folder or drag and drop a repository onto this window
                  to start coding with Buildog.
                </p>
              </div>
              <Button
                variant="primary"
                size="md"
                leftIcon={<FolderPlus className="h-4 w-4" />}
                onClick={() => void handleOpenProject(null)}
              >
                Choose a Folder…
              </Button>
            </div>

            {projects.length > 0 && filteredProjects.flat.length === 0 && (
              <div className="flex flex-col items-center justify-center gap-2 px-4 py-12 text-center">
                <div className="text-[13px] font-medium text-ink">
                  No projects match &ldquo;{query}&rdquo;
                </div>
                <div className="text-xs text-muted">
                  Press <Kbd>Esc</Kbd> to clear filter or{' '}
                  <Kbd>{openShortcut}</Kbd> to browse for another folder.
                </div>
              </div>
            )}

            <div className="flex flex-col gap-2.5">
              <section
                id="pinned"
                aria-label="Pinned projects"
                hidden={filteredProjects.pinned.length === 0}
                className={filteredProjects.pinned.length === 0 ? 'hidden' : ''}
              >
                <div className="flex items-center justify-between px-2.5 py-1">
                  <span className="text-[10.5px] font-semibold tracking-wider text-faint uppercase">
                    Pinned
                  </span>
                  <span className="font-mono text-[10.5px] text-faint tabular-nums">
                    {filteredProjects.pinned.length}
                  </span>
                </div>
                <ul
                  id="pinned-projects"
                  className="m-0 flex flex-col gap-0.5 p-0"
                >
                  {filteredProjects.pinned.map((project, idx) =>
                    renderProjectRow(project, idx),
                  )}
                </ul>
              </section>

              <section
                id="recent"
                aria-label="Recent projects"
                hidden={filteredProjects.recent.length === 0}
                className={filteredProjects.recent.length === 0 ? 'hidden' : ''}
              >
                <div className="flex items-center justify-between px-2.5 py-1">
                  <span className="text-[10.5px] font-semibold tracking-wider text-faint uppercase">
                    Recent
                  </span>
                  <span className="font-mono text-[10.5px] text-faint tabular-nums">
                    {filteredProjects.recent.length}
                  </span>
                </div>
                <ul id="projects" className="m-0 flex flex-col gap-0.5 p-0">
                  {filteredProjects.recent.map((project, idx) =>
                    renderProjectRow(
                      project,
                      filteredProjects.pinned.length + idx,
                    ),
                  )}
                </ul>
              </section>
            </div>
          </main>

          {/* Compact Keyboard Footer */}
          <footer className="flex items-center justify-between border-t border-line bg-bg-subtle/60 px-4 py-2 text-[11px] text-faint">
            <div className="flex items-center gap-3">
              <span className="inline-flex items-center gap-1">
                <Kbd>↑</Kbd>
                <Kbd>↓</Kbd>
                Navigate
              </span>
              <span className="inline-flex items-center gap-1">
                <Kbd>↵</Kbd>
                Open
              </span>
            </div>
            <span>Drop any folder to launch</span>
          </footer>
        </div>
      </div>
  );
}
