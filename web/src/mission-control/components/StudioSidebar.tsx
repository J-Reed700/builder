import { type RefObject } from 'react';
import { m } from 'motion/react';
import {
  Brain,
  CalendarClock,
  Menu,
  MessageSquarePlus,
  Search,
  Sliders,
  Stethoscope,
} from 'lucide-react';
import {
  Badge,
  BuildogMark,
  Button,
  SegmentedControl,
  cn,
} from '../../components/ui';
import { springSnappy } from '../../engine/motionPresets';
import { prefetchSession } from '../../engine/sessionCache';
import { formatPhaseLabel, isRunActive } from '../../lib/recovery';
import { useComposerStore } from '../../stores/composerStore';
import { useConnectionStore } from '../../stores/connectionStore';
import { useHostStatusStore } from '../../stores/hostStatusStore';
import { useSessionStore } from '../../stores/sessionStore';
import { useUiStore } from '../../stores/uiStore';

export interface StudioSidebarProps {
  desktop: boolean;
  isMacDesktop: boolean;
  menuButtonRef: RefObject<HTMLButtonElement | null>;
  drawerRef: RefObject<HTMLDivElement | null>;
  searchChatsRef: RefObject<HTMLInputElement | null>;
  onOpenSession: (sessionId: string | null) => void;
  onLoadMoreSessions: () => void;
  onDisconnect: () => void;
}

export function StudioSidebar({
  desktop,
  isMacDesktop,
  menuButtonRef,
  drawerRef,
  searchChatsRef,
  onOpenSession,
  onLoadMoreSessions,
  onDisconnect,
}: StudioSidebarProps) {
  const demoMode = useConnectionStore((s) => s.demoMode);
  const sseLive = useConnectionStore((s) => s.sseLive);

  const states = useHostStatusStore((s) => s.hostStatus?.states);

  const sessions = useSessionStore((s) => s.sessions);
  const nextSessionsOffset = useSessionStore((s) => s.nextSessionsOffset);
  const sessionSearch = useSessionStore((s) => s.sessionSearch);
  const setSessionSearch = useSessionStore((s) => s.setSessionSearch);
  const showArchivedList = useSessionStore((s) => s.showArchivedList);
  const setShowArchivedList = useSessionStore((s) => s.setShowArchivedList);
  const selectedSessionId = useSessionStore((s) => s.selectedSessionId);

  const draftsByKey = useComposerStore((s) => s.draftsByKey);

  const sidebarCollapsed = useUiStore((s) => s.sidebarCollapsed);
  const mobileDrawerOpen = useUiStore((s) => s.mobileDrawerOpen);
  const setMobileDrawerOpen = useUiStore((s) => s.setMobileDrawerOpen);
  const setSettingsOpen = useUiStore((s) => s.setSettingsOpen);
  const setMemoriesOpen = useUiStore((s) => s.setMemoriesOpen);
  const setSchedulesOpen = useUiStore((s) => s.setSchedulesOpen);
  const setDoctorOpen = useUiStore((s) => s.setDoctorOpen);

  return (
    <aside
      id="side"
      data-open={String(mobileDrawerOpen)}
      className={cn(
        'flex shrink-0 flex-row items-center justify-between gap-2 border-b border-line bg-bg-subtle px-3 py-2 md:w-64 md:flex-col md:items-stretch md:justify-start md:gap-0 md:border-r md:border-b-0 md:p-0',
        sidebarCollapsed && 'md:hidden',
      )}
    >
      {/* Brand header + macOS safe traffic-light top inset */}
      <div
        data-tauri-drag-region={isMacDesktop ? 'deep' : undefined}
        className={cn(
          'flex min-w-0 items-center gap-2 md:justify-between md:border-b md:border-line md:px-3 md:py-2.5',
          isMacDesktop && 'md:pt-9',
        )}
      >
        <div className="flex items-center gap-2">
          <BuildogMark className="h-6 w-6 rounded-md shadow-studio-sm" />
          <span className="text-[13px] font-semibold tracking-[-0.02em] text-ink">
            buildog
          </span>
          <Badge variant="neutral" size="xs" className="hidden sm:inline-flex">
            STUDIO
          </Badge>
        </div>
        <Button
          id="menu"
          ref={menuButtonRef}
          variant="ghost"
          size="xs"
          aria-controls="drawer"
          aria-expanded={mobileDrawerOpen}
          leftIcon={<Menu className="h-3.5 w-3.5" />}
          className="md:hidden"
          onClick={() => setMobileDrawerOpen((prev) => !prev)}
        >
          Chats
        </Button>
      </div>

      {/* Machined monochrome primary action (so semantic status LEDs pop) */}
      <div className="shrink-0 md:p-2.5 md:pb-1.5">
        <Button
          id="new"
          variant="secondary"
          size="sm"
          leftIcon={<MessageSquarePlus className="h-3.5 w-3.5 text-accent" />}
          className="md:w-full md:justify-center"
          onClick={() => onOpenSession(null)}
        >
          New conversation
        </Button>
      </div>

      <div
        id="drawer"
        ref={drawerRef}
        className={cn(
          mobileDrawerOpen
            ? 'fixed inset-0 z-50 flex flex-col overflow-y-auto bg-surface p-3 md:static md:inset-auto md:z-auto md:min-h-0 md:flex-1 md:overflow-visible md:bg-transparent md:p-0'
            : 'hidden md:flex md:min-h-0 md:flex-1 md:flex-col',
        )}
      >
        {mobileDrawerOpen && (
          <div className="flex items-center justify-between px-3 py-1.5 md:hidden">
            <span className="text-[10.5px] font-semibold tracking-wider text-faint uppercase">
              Conversations
            </span>
            <Button
              id="drawer-close"
              variant="ghost"
              size="xs"
              onClick={() => {
                setMobileDrawerOpen(false);
                queueMicrotask(() => menuButtonRef.current?.focus());
              }}
            >
              Close
            </Button>
          </div>
        )}

        <div className="flex flex-col gap-2 px-2.5 py-1.5">
          <label htmlFor="search" className="sr-only">
            Search chats
          </label>
          <div className="flex items-center gap-1.5 rounded-lg border border-line bg-raised px-2.5 py-1.5 shadow-studio-sm focus-within:border-accent">
            <Search className="h-3.5 w-3.5 shrink-0 text-muted" />
            <input
              id="search"
              ref={searchChatsRef}
              type="search"
              maxLength={256}
              value={sessionSearch}
              onChange={(e) => setSessionSearch(e.target.value)}
              placeholder="Search conversations"
              className="w-full bg-transparent text-xs text-ink placeholder:text-faint focus:outline-none"
            />
          </div>

          <div className="flex items-center gap-1.5">
            <label htmlFor="chat-filter" className="sr-only">
              Chat list
            </label>
            <select
              id="chat-filter"
              value={String(showArchivedList)}
              onChange={(e) => setShowArchivedList(e.target.value === 'true')}
              className="sr-only"
            >
              <option value="false">Active chats</option>
              <option value="true">Archived chats</option>
            </select>

            <SegmentedControl<'false' | 'true'>
              value={String(showArchivedList) as 'false' | 'true'}
              onValueChange={(v) => setShowArchivedList(v === 'true')}
              size="xs"
              fullWidth
              ariaLabel="Conversation filter"
              options={[
                { value: 'false', label: 'Active' },
                { value: 'true', label: 'Archived' },
              ]}
            />
          </div>
        </div>

        <nav
          id="sessions"
          aria-label="Saved conversations"
          className="min-h-0 flex-1 overflow-y-auto px-2 py-1"
        >
          {sessions.length === 0 ? (
            <p className="m-0 px-2 py-6 text-center text-xs text-muted">
              No matching chats.
            </p>
          ) : (
            <div className="flex flex-col gap-0.5">
              {sessions.map((item) => {
                const sid = item.id || item.session?.id || '';
                const title =
                  item.title || item.session?.title || 'Untitled chat';
                const prof = item.profile || item.session?.profile || 'local';
                const folder = item.folder ?? '';
                const run = states?.find((r) => r.session === sid);
                const runLive = isRunActive(run);
                const runWaiting = run?.phase === 'awaiting_approval';
                const hasDraft = Boolean(draftsByKey[sid]);
                const isSelected = sid === selectedSessionId;
                const detail =
                  (run
                    ? formatPhaseLabel(run.phase, desktop)
                    : `${folder ? `${folder} · ` : ''}${prof}`) +
                  (hasDraft ? ' · Draft' : '');

                return (
                  <button
                    key={sid}
                    type="button"
                    aria-current={isSelected ? 'page' : 'false'}
                    onMouseEnter={() => {
                      if (!demoMode && !isSelected) prefetchSession(sid);
                    }}
                    onFocus={() => {
                      if (!demoMode && !isSelected) prefetchSession(sid);
                    }}
                    onClick={() => onOpenSession(sid)}
                    className={cn(
                      'session-btn relative flex w-full cursor-pointer flex-col gap-0.5 rounded-xl border px-2.5 py-2 text-left transition-colors',
                      isSelected
                        ? 'selected border-line-strong bg-raised text-ink shadow-studio-sm'
                        : 'border-transparent text-ink-soft hover:bg-hover/70 hover:text-ink',
                    )}
                  >
                    {isSelected && (
                      <m.span
                        layoutId="sidebar-active-rail"
                        transition={springSnappy}
                        aria-hidden="true"
                        className="absolute top-2 bottom-2 left-0 w-[3px] rounded-r-full bg-accent"
                      />
                    )}
                    <div className="flex min-w-0 items-center gap-1.5">
                      {(runLive || runWaiting) && (
                        <span
                          aria-hidden="true"
                          className={cn(
                            'h-1.5 w-1.5 shrink-0 rounded-full animate-pulse',
                            runWaiting ? 'bg-amber' : 'bg-cyan',
                          )}
                        />
                      )}
                      <span className="chat-name truncate text-xs font-medium">
                        {title}
                      </span>
                    </div>
                    <small className="truncate text-[10.5px] text-faint">
                      {detail}
                    </small>
                  </button>
                );
              })}
            </div>
          )}

          {nextSessionsOffset !== null && (
            <Button
              id="more-sessions"
              variant="ghost"
              size="xs"
              className="mt-1 w-full justify-center"
              onClick={onLoadMoreSessions}
            >
              More conversations
            </Button>
          )}
        </nav>

        {/* Workspace Studio Tool Triggers */}
        <div
          className="side-tools grid grid-cols-2 gap-1 border-t border-line p-2"
          aria-label="Workspace tools"
        >
          <Button
            id="settings-open"
            variant="ghost"
            size="xs"
            leftIcon={<Sliders className="h-3 w-3" />}
            onClick={() => {
              setMobileDrawerOpen(false);
              setSettingsOpen(true);
            }}
          >
            Model
          </Button>
          <Button
            id="memory-open"
            variant="ghost"
            size="xs"
            leftIcon={<Brain className="h-3 w-3" />}
            onClick={() => {
              setMobileDrawerOpen(false);
              setMemoriesOpen(true);
            }}
          >
            Memory
          </Button>
          <Button
            id="schedules-open"
            variant="ghost"
            size="xs"
            leftIcon={<CalendarClock className="h-3 w-3" />}
            onClick={() => {
              setMobileDrawerOpen(false);
              setSchedulesOpen(true);
            }}
          >
            Schedules
          </Button>
          <Button
            id="doctor-open"
            variant="ghost"
            size="xs"
            leftIcon={<Stethoscope className="h-3 w-3" />}
            onClick={() => {
              setMobileDrawerOpen(false);
              setDoctorOpen(true);
            }}
          >
            Doctor
          </Button>
        </div>

        <div className="flex items-center justify-between border-t border-line px-3 py-2 text-[11px]">
          <span className="inline-flex items-center gap-1.5 text-muted">
            <span
              className={cn(
                'h-1.5 w-1.5 rounded-full',
                sseLive || demoMode ? 'bg-green' : 'bg-accent',
              )}
            />
            {demoMode ? 'Preview' : sseLive ? 'Live SSE' : 'Connected'}
          </span>
          <Button
            id="disconnect"
            variant="ghost"
            size="xs"
            onClick={onDisconnect}
          >
            Disconnect
          </Button>
        </div>
      </div>
    </aside>
  );
}
