import { useEffect, useMemo, useState, type ReactNode } from 'react';
import * as DialogPrimitive from '@radix-ui/react-dialog';
import { Command } from 'cmdk';
import {
  ArrowLeft,
  Brain,
  CalendarClock,
  FolderOpen,
  Keyboard,
  MessageSquare,
  MessageSquarePlus,
  Moon,
  PanelLeft,
  PanelRight,
  Search,
  Sliders,
  Stethoscope,
  Sun,
} from 'lucide-react';
import { Badge, Kbd } from '../components/ui';
import {
  buildHighlightSegments,
  fuzzyFilterItems,
  recordFrecency,
} from '../engine/fuzzySearch';
import { handleSpotlightPointerMove } from '../engine/spotlight';
import {
  detectClientPlatform,
  formatShortcut,
  revealWorkspaceLabel,
} from '../lib/platform';
import type { RemoteCommandSpec, SessionSummaryItem } from '../lib/types';

export interface PaletteAction {
  id: string;
  label: string;
  subtitle?: string;
  group: 'Studio' | 'Workspace';
  kbd?: string;
  icon?: ReactNode;
  keywords?: string[];
  onSelect: () => void;
}

function getKeyboardShortcuts(isDesktop: boolean): Array<{
  section: string;
  items: Array<{ label: string; keys: string }>;
}> {
  const platform = detectClientPlatform();
  const mod = (k: string) => formatShortcut(k, platform);
  return [
    {
      section: 'Global Studio',
      items: [
        { label: 'Open Command Palette', keys: mod('K') },
        { label: 'Keyboard Shortcuts Cheatsheet', keys: mod('/') },
        ...(isDesktop
          ? [{ label: 'Start New Conversation', keys: mod('N') }]
          : []),
        { label: 'Toggle Sessions Sidebar', keys: mod('B') },
        { label: 'Toggle Inspector Drawer', keys: mod('I') },
        { label: 'Open Studio Settings', keys: mod(',') },
      ],
    },
    {
      section: 'Flight-Deck Composer',
      items: [
        { label: 'Send Prompt', keys: `↵ / ${mod('↵')}` },
        { label: 'Insert Newline', keys: '⇧↵' },
        { label: 'Cycle Permission / Plan Mode', keys: '⇧Tab' },
        { label: 'Recall Previous Prompt', keys: '↑' },
        { label: 'Paste Clipboard Screenshot', keys: mod('V') },
        { label: 'Stop Active Run', keys: 'Esc' },
      ],
    },
  ];
}

function FuzzyHighlight({ text, query }: { text: string; query: string }) {
  const segs = buildHighlightSegments(text, query);
  return (
    <>
      {segs.map((s, idx) =>
        s.match ? (
          <mark key={idx} className="fuzzy-mark">
            {s.text}
          </mark>
        ) : (
          <span key={idx}>{s.text}</span>
        ),
      )}
    </>
  );
}

export interface CommandPaletteModalProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  initialView?: 'palette' | 'shortcuts';
  theme: 'dark' | 'light';
  isDesktop: boolean;
  sessions: SessionSummaryItem[];
  remoteCommands: RemoteCommandSpec[];
  onNewChat: () => void;
  onOpenSession: (sessionId: string) => void;
  onToggleSidebar: () => void;
  onToggleInspector: () => void;
  onToggleTheme: () => void;
  onOpenSchedules: () => void;
  onOpenSettings: () => void;
  onOpenMemories: () => void;
  onOpenDoctor: () => void;
  onRevealWorkspace?: () => void;
  onRunSlashCommand: (command: RemoteCommandSpec) => void;
}

export function CommandPaletteModal({
  open,
  onOpenChange,
  initialView = 'palette',
  theme,
  isDesktop,
  sessions,
  remoteCommands,
  onNewChat,
  onOpenSession,
  onToggleSidebar,
  onToggleInspector,
  onToggleTheme,
  onOpenSchedules,
  onOpenSettings,
  onOpenMemories,
  onOpenDoctor,
  onRevealWorkspace,
  onRunSlashCommand,
}: CommandPaletteModalProps) {
  const [view, setView] = useState<'palette' | 'shortcuts'>(initialView);
  const [search, setSearch] = useState('');
  const platform = useMemo(() => detectClientPlatform(), []);
  const keyboardShortcuts = useMemo(
    () => getKeyboardShortcuts(isDesktop),
    [isDesktop],
  );

  useEffect(() => {
    if (open) setView(initialView);
  }, [open, initialView]);

  const closeAndRun = (frecencyId: string, fn: () => void) => {
    recordFrecency(frecencyId);
    onOpenChange(false);
    setSearch('');
    setView('palette');
    fn();
  };

  const studioActions: PaletteAction[] = useMemo(() => {
    const items: PaletteAction[] = [
      {
        id: 'new-chat',
        label: 'New Conversation',
        subtitle: 'Start a fresh chat in the current workspace',
        group: 'Studio',
        kbd: isDesktop ? formatShortcut('N', platform) : undefined,
        icon: <MessageSquarePlus className="h-4 w-4 text-accent" />,
        keywords: ['create', 'start'],
        onSelect: () => closeAndRun('act:new-chat', onNewChat),
      },
      {
        id: 'open-settings',
        label: 'Studio Settings & Models',
        subtitle: 'Server-first models, sampling sliders, role routing & feel',
        group: 'Studio',
        kbd: formatShortcut(',', platform),
        icon: <Sliders className="h-4 w-4 text-cyan" />,
        keywords: ['temperature', 'model', 'profile', 'routing', 'overrides', 'accent', 'sound'],
        onSelect: () => closeAndRun('act:settings', onOpenSettings),
      },
      {
        id: 'open-schedules',
        label: 'Schedule Studio',
        subtitle: 'Create or manage recurring cron & interval runs',
        group: 'Studio',
        icon: <CalendarClock className="h-4 w-4 text-violet" />,
        keywords: ['cron', 'automation', 'timer', 'interval'],
        onSelect: () => closeAndRun('act:schedules', onOpenSchedules),
      },
      {
        id: 'open-memories',
        label: 'Project Memory Studio',
        subtitle: 'View, add, pin, and consolidate project memories',
        group: 'Studio',
        icon: <Brain className="h-4 w-4 text-green" />,
        keywords: ['notes', 'findings', 'preferences', 'remember'],
        onSelect: () => closeAndRun('act:memories', onOpenMemories),
      },
      {
        id: 'open-doctor',
        label: 'Host Diagnostics (Doctor)',
        subtitle: 'Inspect configuration, workspace trust, and MCP health',
        group: 'Studio',
        icon: <Stethoscope className="h-4 w-4 text-amber" />,
        keywords: ['health', 'checks', 'mcp', 'status'],
        onSelect: () => closeAndRun('act:doctor', onOpenDoctor),
      },
      {
        id: 'toggle-sidebar',
        label: 'Toggle Conversations Sidebar',
        group: 'Workspace',
        kbd: formatShortcut('B', platform),
        icon: <PanelLeft className="h-4 w-4 text-muted" />,
        onSelect: () => closeAndRun('act:sidebar', onToggleSidebar),
      },
      {
        id: 'toggle-inspector',
        label: 'Toggle Developer Inspector Drawer',
        subtitle: 'Activity, workspace file viewer, git changes, and subagents',
        group: 'Workspace',
        kbd: formatShortcut('I', platform),
        icon: <PanelRight className="h-4 w-4 text-muted" />,
        keywords: ['files', 'diff', 'git', 'changes', 'subagents'],
        onSelect: () => closeAndRun('act:inspector', onToggleInspector),
      },
      {
        id: 'toggle-theme',
        label:
          theme === 'dark'
            ? 'Switch to Daylight Light Theme'
            : 'Switch to Obsidian Dark Theme',
        group: 'Workspace',
        icon:
          theme === 'dark' ? (
            <Sun className="h-4 w-4 text-amber" />
          ) : (
            <Moon className="h-4 w-4 text-accent" />
          ),
        keywords: ['dark', 'light', 'appearance', 'mode'],
        onSelect: () => closeAndRun('act:theme', onToggleTheme),
      },
      {
        id: 'keyboard-shortcuts',
        label: 'Keyboard Shortcuts',
        subtitle: 'View all Studio keyboard shortcuts',
        group: 'Workspace',
        kbd: formatShortcut('/', platform),
        icon: <Keyboard className="h-4 w-4 text-muted" />,
        onSelect: () => setView('shortcuts'),
      },
    ];

    if (isDesktop && onRevealWorkspace) {
      items.push({
        id: 'reveal-workspace',
        label: revealWorkspaceLabel(platform),
        group: 'Workspace',
        icon: <FolderOpen className="h-4 w-4 text-muted" />,
        onSelect: () => closeAndRun('act:reveal', onRevealWorkspace),
      });
    }

    return items;
  }, [
    platform,
    theme,
    isDesktop,
    onNewChat,
    onOpenSettings,
    onOpenSchedules,
    onOpenMemories,
    onOpenDoctor,
    onToggleSidebar,
    onToggleInspector,
    onToggleTheme,
    onRevealWorkspace,
  ]);

  // uFuzzy + frecency ranking across ALL actions, slash commands, and ALL sessions (zero 10-cap, zero `/` bug!)
  const filteredStudio = useMemo(
    () =>
      fuzzyFilterItems(
        studioActions.filter((a) => a.group === 'Studio'),
        search,
        (a) => [a.label, a.subtitle ?? '', ...(a.keywords ?? [])].join(' '),
        (a) => `act:${a.id}`,
      ).map((r) => r.item),
    [studioActions, search],
  );

  const filteredCommands = useMemo(
    () =>
      fuzzyFilterItems(
        remoteCommands,
        search,
        (c) => `${c.usage} ${c.name} ${c.summary}`,
        (c) => `cmd:${c.name}`,
      ).map((r) => r.item),
    [remoteCommands, search],
  );

  const filteredWorkspace = useMemo(
    () =>
      fuzzyFilterItems(
        studioActions.filter((a) => a.group === 'Workspace'),
        search,
        (a) => [a.label, a.subtitle ?? '', ...(a.keywords ?? [])].join(' '),
        (a) => `act:${a.id}`,
      ).map((r) => r.item),
    [studioActions, search],
  );

  const filteredSessions = useMemo(
    () =>
      fuzzyFilterItems(
        sessions,
        search,
        (entry) =>
          [
            entry.title || entry.session?.title || 'Untitled conversation',
            entry.folder ?? '',
            entry.profile || entry.session?.profile || 'local',
          ].join(' '),
        (entry) => `sess:${entry.id || entry.session?.id || ''}`,
      ).map((r) => r.item),
    [sessions, search],
  );

  const hasAnyMatches =
    filteredStudio.length +
      filteredCommands.length +
      filteredWorkspace.length +
      filteredSessions.length >
    0;

  return (
    <DialogPrimitive.Root
      open={open}
      onOpenChange={(next) => {
        onOpenChange(next);
        if (!next) {
          setSearch('');
          setView('palette');
        }
      }}
    >
      <DialogPrimitive.Portal>
        <DialogPrimitive.Overlay className="studio-overlay fixed inset-0 z-50 bg-backdrop backdrop-blur-[6px]" />
        <DialogPrimitive.Content
          id="palette-dialog"
          aria-label="Commands and chats"
          aria-describedby={undefined}
          className="studio-dialog-content fixed top-[42%] left-1/2 z-50 flex max-h-[76vh] w-[calc(100vw-2rem)] max-w-xl -translate-x-1/2 -translate-y-1/2 flex-col overflow-hidden rounded-2xl border border-line-strong bg-surface text-ink shadow-studio-xl focus:outline-none"
        >
          <DialogPrimitive.Title className="sr-only">
            Commands and chats
          </DialogPrimitive.Title>

          {view === 'shortcuts' ? (
            <div className="flex flex-col">
              <div className="flex items-center justify-between border-b border-line bg-bg-subtle/70 px-4 py-3">
                <div className="flex items-center gap-2">
                  <button
                    type="button"
                    onClick={() => setView('palette')}
                    className="inline-flex h-7 w-7 cursor-pointer items-center justify-center rounded-lg border border-line bg-raised text-muted hover:text-ink"
                    aria-label="Back to Command Palette"
                  >
                    <ArrowLeft className="h-3.5 w-3.5" />
                  </button>
                  <span className="text-sm font-semibold text-ink">
                    Keyboard Shortcuts
                  </span>
                </div>
                <Kbd>Esc</Kbd>
              </div>

              <div className="grid max-h-[60vh] grid-cols-1 gap-4 overflow-y-auto p-4 sm:grid-cols-2">
                {keyboardShortcuts.map((group) => (
                  <div
                    key={group.section}
                    className="rounded-xl border border-line bg-bg-subtle/50 p-3.5"
                  >
                    <div className="mb-2.5 text-[11px] font-semibold tracking-wider text-faint uppercase">
                      {group.section}
                    </div>
                    <div className="flex flex-col gap-2">
                      {group.items.map((item) => (
                        <div
                          key={item.label}
                          className="flex items-center justify-between gap-2 text-xs"
                        >
                          <span className="text-ink-soft">{item.label}</span>
                          <Kbd>{item.keys}</Kbd>
                        </div>
                      ))}
                    </div>
                  </div>
                ))}
              </div>
            </div>
          ) : (
            <Command
              label="Filter commands and chats"
              loop
              shouldFilter={false}
              className="flex flex-col"
            >
              <div className="flex items-center gap-2.5 border-b border-line px-4 py-3">
                <Search className="h-4 w-4 shrink-0 text-accent" />
                <Command.Input
                  autoFocus
                  aria-label="Filter commands and chats"
                  value={search}
                  onValueChange={setSearch}
                  placeholder="Type a /command, jump to any chat, or search tools…"
                  className="w-full bg-transparent text-[13.5px] text-ink placeholder:text-faint focus:outline-none"
                />
                <Kbd>Esc</Kbd>
              </div>

              <Command.List className="studio-scroll-fade max-h-[55vh] overflow-y-auto p-1.5">
                {!hasAnyMatches && (
                  <div className="py-10 text-center text-xs text-muted">
                    No matching commands or chats.
                  </div>
                )}

                {filteredCommands.length > 0 && (
                  <Command.Group heading="Slash Commands">
                    {filteredCommands.map((cmd) => (
                      <Command.Item
                        key={cmd.name}
                        value={cmd.usage}
                        onPointerMove={handleSpotlightPointerMove}
                        onSelect={() =>
                          closeAndRun(`cmd:${cmd.name}`, () =>
                            onRunSlashCommand(cmd),
                          )
                        }
                        className="studio-spotlight flex flex-col items-start gap-0.5 rounded-xl px-3 py-2 text-xs"
                      >
                        <span className="w-full break-words font-mono text-[12px] font-semibold text-ink">
                          <FuzzyHighlight text={cmd.usage} query={search} />
                        </span>
                        <span className="w-full truncate text-[11.5px] text-muted">
                          <FuzzyHighlight text={cmd.summary} query={search} />
                        </span>
                      </Command.Item>
                    ))}
                  </Command.Group>
                )}

                {filteredStudio.length > 0 && (
                  <Command.Group heading="Studio Commands">
                    {filteredStudio.map((action) => (
                      <Command.Item
                        key={action.id}
                        value={action.label}
                        onPointerMove={handleSpotlightPointerMove}
                        onSelect={action.onSelect}
                        className="studio-spotlight flex items-center justify-between gap-3 rounded-xl px-3 py-2 text-xs"
                      >
                        <div className="flex min-w-0 items-center gap-2.5">
                          {action.icon}
                          <div className="min-w-0">
                            <div className="truncate font-medium text-ink">
                              <FuzzyHighlight
                                text={action.label}
                                query={search}
                              />
                            </div>
                            {action.subtitle && (
                              <div className="truncate text-[11px] text-muted">
                                {action.subtitle}
                              </div>
                            )}
                          </div>
                        </div>
                        {action.kbd && <Kbd>{action.kbd}</Kbd>}
                      </Command.Item>
                    ))}
                  </Command.Group>
                )}

                {filteredWorkspace.length > 0 && (
                  <Command.Group heading="Workspace">
                    {filteredWorkspace.map((action) => (
                      <Command.Item
                        key={action.id}
                        value={action.label}
                        onPointerMove={handleSpotlightPointerMove}
                        onSelect={action.onSelect}
                        className="studio-spotlight flex items-center justify-between gap-3 rounded-xl px-3 py-2 text-xs"
                      >
                        <div className="flex min-w-0 items-center gap-2.5">
                          {action.icon}
                          <div className="min-w-0">
                            <div className="truncate font-medium text-ink">
                              <FuzzyHighlight
                                text={action.label}
                                query={search}
                              />
                            </div>
                            {action.subtitle && (
                              <div className="truncate text-[11px] text-muted">
                                {action.subtitle}
                              </div>
                            )}
                          </div>
                        </div>
                        {action.kbd && <Kbd>{action.kbd}</Kbd>}
                      </Command.Item>
                    ))}
                  </Command.Group>
                )}

                {filteredSessions.length > 0 && (
                  <Command.Group
                    heading={`Conversations (${filteredSessions.length})`}
                  >
                    {filteredSessions.map((entry) => {
                      const sid = entry.id || entry.session?.id || '';
                      const title =
                        entry.title ||
                        entry.session?.title ||
                        'Untitled conversation';
                      const prof =
                        entry.profile || entry.session?.profile || 'local';
                      return (
                        <Command.Item
                          key={sid}
                          value={`chat:${sid}:${title}`}
                          onPointerMove={handleSpotlightPointerMove}
                          onSelect={() =>
                            closeAndRun(`sess:${sid}`, () => onOpenSession(sid))
                          }
                          className="studio-spotlight flex items-center justify-between gap-3 rounded-xl px-3 py-2 text-xs"
                        >
                          <div className="flex min-w-0 items-center gap-2.5">
                            <MessageSquare className="h-3.5 w-3.5 shrink-0 text-muted" />
                            <span className="truncate font-medium text-ink">
                              <FuzzyHighlight text={title} query={search} />
                            </span>
                          </div>
                          <Badge variant="mono" size="xs">
                            {prof}
                          </Badge>
                        </Command.Item>
                      );
                    })}
                  </Command.Group>
                )}
              </Command.List>

              <div className="flex items-center justify-between border-t border-line bg-bg-subtle/70 px-4 py-2 text-[11px] text-muted">
                <div className="flex items-center gap-3">
                  <span className="inline-flex items-center gap-1">
                    <Kbd>↑</Kbd>
                    <Kbd>↓</Kbd>
                    Select
                  </span>
                  <span className="inline-flex items-center gap-1">
                    <Kbd>↵</Kbd>
                    Run
                  </span>
                </div>
                <button
                  type="button"
                  onClick={() => setView('shortcuts')}
                  className="cursor-pointer text-xs font-medium text-accent hover:underline"
                >
                  Shortcuts ({formatShortcut('/', platform)})
                </button>
              </div>
            </Command>
          )}
        </DialogPrimitive.Content>
      </DialogPrimitive.Portal>
    </DialogPrimitive.Root>
  );
}
