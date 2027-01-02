import { useCallback, useEffect, useState, type FormEvent } from 'react';
import {
  ArrowUp,
  Bot,
  Download,
  FileCode2,
  Folder,
  Paperclip,
  RefreshCw,
  Search,
  Send,
  Square,
} from 'lucide-react';
import {
  Badge,
  Button,
  Modal,
  cn,
  formatBytes,
  useToast,
} from '../components/ui';
import {
  getFolders,
  getSessionHistory,
  getSubagents,
  listFiles,
  messageSubagent,
  recoverSubagents,
  searchFiles,
  stopSubagent,
} from '../lib/api';
import { copyText } from '../lib/clipboard';
import {
  MarkdownProse,
  UnifiedDiffView,
  describeToolCall,
  diffFromToolCall,
} from '../lib/markdown';
import type {
  FileEntry,
  FileSearchMatch,
  SubagentSnapshot,
  TranscriptEntry,
} from '../lib/types';

// ----------------------------------------------------------------------------
// 1. Manage Chat Confirmation Modal (`#manage-dialog`)
// ----------------------------------------------------------------------------

export type ManageDialogKind =
  | 'rename'
  | 'rewind'
  | 'undo'
  | 'clear'
  | 'cancel'
  | 'compact';

export interface ManageDialogState {
  open: boolean;
  kind: ManageDialogKind;
  sessionId: string | null;
  title: string;
  description: string;
  confirmLabel: string;
  initialName?: string;
  restoresFiles?: boolean;
  turns?: number;
  confirmationFiles?: string[];
}

export function ManageChatModal({
  state,
  onClose,
  onConfirm,
}: {
  state: ManageDialogState;
  onClose: () => void;
  onConfirm: (params: {
    nameValue: string;
    keepFiles: boolean;
    confirmedRestore: boolean;
  }) => Promise<void> | void;
}) {
  const [nameValue, setNameValue] = useState(state.initialName ?? '');
  const [keepFiles, setKeepFiles] = useState(false);
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    if (state.open) {
      setNameValue(state.initialName ?? '');
      setKeepFiles(false);
    }
  }, [state.open, state.initialName]);

  const isRestoreConfirm = Boolean(
    state.confirmationFiles && state.confirmationFiles.length > 0,
  );

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    setSubmitting(true);
    try {
      await onConfirm({
        nameValue,
        keepFiles,
        confirmedRestore: isRestoreConfirm,
      });
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Modal
      id="manage-dialog"
      open={state.open}
      onOpenChange={(next) => {
        if (!next) onClose();
      }}
      size="md"
      title={isRestoreConfirm ? 'Confirm file restore' : state.title}
      description={
        isRestoreConfirm
          ? `${state.kind === 'rewind' ? 'Rewinding' : 'Undoing'} this turn will restore or delete ${state.confirmationFiles!.length} file(s) in the workspace:`
          : state.description
      }
    >
      <form id="manage-form" onSubmit={(e) => void handleSubmit(e)}>
        {state.kind === 'rename' && !isRestoreConfirm && (
          <div className="mb-4">
            <label
              id="rename-label"
              htmlFor="chat-name"
              className="mb-1.5 block text-xs font-medium text-muted"
            >
              Chat name
            </label>
            <input
              id="chat-name"
              autoFocus
              required
              maxLength={80}
              value={nameValue}
              onChange={(e) => setNameValue(e.target.value)}
              className="h-9 w-full rounded-xl border border-line-strong bg-bg-subtle px-3 text-sm text-ink"
            />
          </div>
        )}

        {isRestoreConfirm && state.confirmationFiles && (
          <ul
            id="dialog-files"
            className="mb-4 max-h-48 list-disc overflow-y-auto rounded-xl border border-line bg-bg-subtle py-2 pr-3 pl-7 font-mono text-xs text-ink-soft"
          >
            {state.confirmationFiles.slice(0, 50).map((f) => (
              <li key={f}>{f}</li>
            ))}
          </ul>
        )}

        {state.kind === 'rewind' &&
          state.restoresFiles &&
          !isRestoreConfirm && (
            <label
              id="keep-files-option"
              className="mb-4 flex cursor-pointer items-center gap-2 text-xs text-muted select-none"
            >
              <input
                id="keep-files"
                type="checkbox"
                checked={keepFiles}
                onChange={(e) => setKeepFiles(e.target.checked)}
                className="accent-accent"
              />
              Keep the files it changed
            </label>
          )}

        <div className="flex items-center justify-end gap-2">
          <Button
            id="dialog-cancel"
            variant="ghost"
            size="sm"
            onClick={onClose}
          >
            Keep chat
          </Button>
          <Button
            id="dialog-confirm"
            type="submit"
            variant="primary"
            size="sm"
            loading={submitting}
          >
            {isRestoreConfirm ? 'Restore these files' : state.confirmLabel}
          </Button>
        </div>
      </form>
    </Modal>
  );
}

// ----------------------------------------------------------------------------
// 2. Export Transcript Modal (`#export-dialog`)
// ----------------------------------------------------------------------------

export function ExportTranscriptModal({
  open,
  onOpenChange,
  sessionId,
  jsonText,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  sessionId: string | null;
  jsonText: string;
}) {
  const { pushToast } = useToast();
  const [downloadUrl, setDownloadUrl] = useState<string>('');

  useEffect(() => {
    if (!open || !jsonText) {
      setDownloadUrl('');
      return;
    }
    const url = URL.createObjectURL(
      new Blob([jsonText], { type: 'application/json' }),
    );
    setDownloadUrl(url);
    return () => {
      URL.revokeObjectURL(url);
    };
  }, [open, jsonText]);

  return (
    <Modal
      id="export-dialog"
      open={open}
      onOpenChange={onOpenChange}
      size="lg"
      title="Transcript ready"
      description="Download as JSON or inspect and copy the full saved transcript below."
    >
      <div className="flex flex-col gap-3.5">
        <div>
          <a
            id="download-transcript"
            href={downloadUrl || undefined}
            download={`buildog-${sessionId ?? 'chat'}.json`}
            className="inline-flex h-8.5 items-center gap-2 rounded-xl border border-accent bg-accent px-3.5 text-xs font-semibold text-accent-ink no-underline shadow-studio-sm hover:bg-accent-hover"
          >
            <Download className="h-3.5 w-3.5" />
            Download JSON
          </a>
        </div>

        <details className="rounded-xl border border-line bg-bg-subtle/60 p-3">
          <summary className="cursor-pointer text-xs font-medium text-ink select-none">
            Text version
          </summary>
          <div className="mt-2.5 flex flex-col gap-2">
            <label htmlFor="export-text" className="sr-only">
              Exported transcript JSON
            </label>
            <textarea
              id="export-text"
              readOnly
              rows={8}
              value={jsonText}
              className="w-full rounded-lg border border-line bg-code-bg p-2.5 font-mono text-[11.5px] text-ink-soft"
            />
            <div className="flex justify-end">
              <Button
                id="copy-transcript"
                variant="secondary"
                size="xs"
                onClick={() => {
                  void copyText(jsonText).then((ok) =>
                    pushToast(
                      ok
                        ? { tone: 'success', title: 'Copied transcript JSON' }
                        : {
                            tone: 'warning',
                            title: 'This browser does not allow copying here',
                          },
                    ),
                  );
                }}
              >
                Copy transcript
              </Button>
            </div>
          </div>
        </details>

        <div className="flex justify-end">
          <Button
            id="close-export"
            variant="primary"
            size="sm"
            onClick={() => onOpenChange(false)}
          >
            Done
          </Button>
        </div>
      </div>
    </Modal>
  );
}

// ----------------------------------------------------------------------------
// 3. Subfolder Chooser Modal (`#folder-dialog`)
// ----------------------------------------------------------------------------

export function FolderChooserModal({
  open,
  onOpenChange,
  initialFolder,
  onChooseFolder,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  initialFolder: string;
  onChooseFolder: (folder: string) => void;
}) {
  const { pushToast } = useToast();
  const [currentPath, setCurrentPath] = useState(initialFolder);
  const [parentPath, setParentPath] = useState<string | null>(null);
  const [folders, setFolders] = useState<string[]>([]);
  const [loading, setLoading] = useState(false);

  const browseTo = useCallback(
    async (target: string) => {
      setLoading(true);
      try {
        const res = await getFolders(target);
        setCurrentPath(res.path);
        setParentPath(res.parent);
        setFolders(res.folders ?? []);
      } catch (err) {
        pushToast({
          tone: 'error',
          title: 'Could not browse folder',
          description: err instanceof Error ? err.message : 'Request failed',
        });
      } finally {
        setLoading(false);
      }
    },
    [pushToast],
  );

  useEffect(() => {
    if (open) {
      void browseTo(initialFolder);
    }
  }, [open, initialFolder, browseTo]);

  return (
    <Modal
      id="folder-dialog"
      open={open}
      onOpenChange={onOpenChange}
      size="md"
      title="Choose a folder"
      description="New chats run inside this workspace folder."
    >
      <div className="flex flex-col gap-3">
        <div className="flex items-center gap-2 rounded-xl border border-line bg-bg-subtle px-3 py-2">
          <Button
            id="folder-up"
            variant="ghost"
            size="xs"
            disabled={parentPath === null || loading}
            leftIcon={<ArrowUp className="h-3.5 w-3.5" />}
            onClick={() => void browseTo(parentPath ?? '')}
          >
            Up
          </Button>
          <span
            id="folder-path"
            className="truncate font-mono text-xs text-ink"
          >
            {currentPath || 'workspace root'}
          </span>
        </div>

        <nav
          id="folder-list"
          aria-label="Subfolders"
          className="flex max-h-60 flex-col gap-1 overflow-y-auto rounded-xl border border-line bg-bg-subtle/40 p-2"
        >
          {folders.length === 0 ? (
            <p className="m-0 py-6 text-center text-xs text-muted">
              No subfolders here.
            </p>
          ) : (
            folders.map((name) => {
              const joined = currentPath ? `${currentPath}/${name}` : name;
              return (
                <button
                  key={name}
                  type="button"
                  onClick={() => void browseTo(joined)}
                  className="flex cursor-pointer items-center gap-2 rounded-lg px-2.5 py-1.5 text-left font-mono text-xs text-ink hover:bg-hover"
                >
                  <Folder className="h-3.5 w-3.5 shrink-0 text-accent" />
                  <span>{`${name}/`}</span>
                </button>
              );
            })
          )}
        </nav>

        <div className="flex items-center justify-end gap-2">
          <Button
            id="folder-cancel"
            variant="ghost"
            size="sm"
            onClick={() => onOpenChange(false)}
          >
            Cancel
          </Button>
          <Button
            id="folder-use"
            variant="primary"
            size="sm"
            disabled={loading}
            onClick={() => {
              onChooseFolder(currentPath);
              onOpenChange(false);
            }}
          >
            Use this folder
          </Button>
        </div>
      </div>
    </Modal>
  );
}

// ----------------------------------------------------------------------------
// 4. Searchable Attach Workspace Files Modal (`#file-dialog`)
// ----------------------------------------------------------------------------

export function AttachFilesModal({
  open,
  onOpenChange,
  workspace,
  attachments,
  onToggleAttachment,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  workspace?: string | null;
  attachments: string[];
  onToggleAttachment: (path: string) => void;
}) {
  const { pushToast } = useToast();
  const [dirPath, setDirPath] = useState('');
  const [entries, setEntries] = useState<FileEntry[]>([]);
  const [searchQuery, setSearchQuery] = useState('');
  const [searchMatches, setSearchMatches] = useState<FileSearchMatch[]>([]);

  const loadDir = useCallback(
    async (target: string) => {
      try {
        const res = await listFiles({ path: target, workspace });
        setDirPath(res.path);
        setEntries(res.entries ?? []);
      } catch (err) {
        pushToast({
          tone: 'error',
          title: 'Could not list files',
          description: err instanceof Error ? err.message : 'Request failed',
        });
      }
    },
    [workspace, pushToast],
  );

  useEffect(() => {
    if (open) {
      setSearchQuery('');
      void loadDir('');
    }
  }, [open, loadDir]);

  useEffect(() => {
    if (!open) return;
    const q = searchQuery.trim();
    if (!q) {
      setSearchMatches([]);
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
        setSearchMatches(res.files);
      } catch {
        // Ignore aborted search
      }
    }, 120);
    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  }, [open, searchQuery, workspace]);

  const parentDir = dirPath.includes('/')
    ? dirPath.slice(0, dirPath.lastIndexOf('/'))
    : '';

  return (
    <Modal
      id="file-dialog"
      open={open}
      onOpenChange={onOpenChange}
      size="lg"
      icon={<Paperclip className="h-4 w-4" />}
      title="Attach workspace files"
      description="Selected files are sent as context with your next message."
    >
      <div className="flex flex-col gap-3">
        <div className="flex items-center gap-2 rounded-xl border border-line-strong bg-bg-subtle px-3 py-2">
          <Search className="h-3.5 w-3.5 shrink-0 text-muted" />
          <input
            id="file-search"
            type="search"
            value={searchQuery}
            onChange={(e) => setSearchQuery(e.target.value)}
            placeholder="Fuzzy search files across repository…"
            aria-label="Search files to attach"
            className="w-full bg-transparent text-xs text-ink placeholder:text-faint focus:outline-none"
          />
        </div>

        {!searchQuery.trim() && (
          <div className="flex items-center gap-2 rounded-xl border border-line bg-bg-subtle/60 px-3 py-1.5">
            <Button
              id="file-up"
              variant="ghost"
              size="xs"
              disabled={!dirPath}
              leftIcon={<ArrowUp className="h-3.5 w-3.5" />}
              onClick={() => void loadDir(parentDir)}
            >
              Up
            </Button>
            <span id="file-path" className="font-mono text-xs text-muted">
              {dirPath || 'workspace root'}
            </span>
          </div>
        )}

        <nav
          id="file-list"
          aria-label="Workspace files"
          className="flex max-h-64 flex-col gap-1 overflow-y-auto rounded-xl border border-line bg-bg-subtle/40 p-2"
        >
          {searchQuery.trim() ? (
            searchMatches.length === 0 ? (
              <p className="m-0 py-6 text-center text-xs text-muted">
                No matching files.
              </p>
            ) : (
              searchMatches.map((m) => {
                const attached = attachments.includes(m.path);
                return (
                  <button
                    key={m.path}
                    type="button"
                    aria-pressed={attached}
                    onClick={() => onToggleAttachment(m.path)}
                    className={cn(
                      'flex cursor-pointer items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-left text-xs',
                      attached
                        ? 'bg-selected text-ink'
                        : 'text-ink-soft hover:bg-hover',
                    )}
                  >
                    <span className="truncate font-mono">{m.path}</span>
                    <Badge
                      variant={attached ? 'accent' : 'mono'}
                      size="xs"
                    >
                      {attached ? 'Attached' : formatBytes(m.size)}
                    </Badge>
                  </button>
                );
              })
            )
          ) : entries.length === 0 ? (
            <p className="m-0 py-6 text-center text-xs text-muted">
              No files or subfolders here.
            </p>
          ) : (
            entries.map((entry) => {
              const fullPath = dirPath
                ? `${dirPath}/${entry.name}`
                : entry.name;
              if (entry.kind === 'dir') {
                return (
                  <button
                    key={fullPath}
                    type="button"
                    onClick={() => void loadDir(fullPath)}
                    className="flex cursor-pointer items-center gap-2 rounded-lg px-2.5 py-1.5 text-left font-mono text-xs text-ink hover:bg-hover"
                  >
                    <Folder className="h-3.5 w-3.5 shrink-0 text-accent" />
                    <span>{`${entry.name}/`}</span>
                  </button>
                );
              }
              const attached = attachments.includes(fullPath);
              return (
                <button
                  key={fullPath}
                  type="button"
                  aria-pressed={attached}
                  onClick={() => onToggleAttachment(fullPath)}
                  className={cn(
                    'flex cursor-pointer items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-left text-xs',
                    attached
                      ? 'bg-selected text-ink'
                      : 'text-ink-soft hover:bg-hover',
                  )}
                >
                  <span className="flex min-w-0 items-center gap-2 font-mono">
                    <FileCode2 className="h-3.5 w-3.5 shrink-0 text-muted" />
                    <span className="truncate">{entry.name}</span>
                  </span>
                  <Badge variant={attached ? 'accent' : 'mono'} size="xs">
                    {attached
                      ? 'Attached'
                      : entry.size != null
                        ? formatBytes(entry.size)
                        : 'Attach'}
                  </Badge>
                </button>
              );
            })
          )}
        </nav>

        <div className="flex justify-end">
          <Button
            id="file-close"
            variant="primary"
            size="sm"
            onClick={() => onOpenChange(false)}
          >
            Done
          </Button>
        </div>
      </div>
    </Modal>
  );
}

// ----------------------------------------------------------------------------
// 5. Subagent Tasks & Live Auto-Updating Child Transcript Modals
// ----------------------------------------------------------------------------

/** The notice for a subagent that could not be stopped. */
export function stopFailed(err: unknown) {
  return {
    tone: 'error' as const,
    title: 'Could not stop the subagent',
    description: err instanceof Error ? err.message : 'Request failed',
  };
}

export function isSubagentLive(status: string): boolean {
  return (
    status === 'running' ||
    status === 'working' ||
    status === 'waiting_approval' ||
    status === 'waiting_for_slot'
  );
}

export function SubagentTasksModal({
  open,
  onOpenChange,
  sessionId,
  onInspectSubagent,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  sessionId: string | null;
  onInspectSubagent: (item: SubagentSnapshot) => void;
}) {
  const { pushToast } = useToast();
  const [items, setItems] = useState<SubagentSnapshot[]>([]);
  const [loading, setLoading] = useState(false);

  const load = useCallback(async () => {
    if (!sessionId) return;
    setLoading(true);
    try {
      await recoverSubagents(sessionId).catch(() => {});
      const res = await getSubagents(sessionId);
      setItems(res.subagents ?? []);
    } finally {
      setLoading(false);
    }
  }, [sessionId]);

  useEffect(() => {
    if (open && sessionId) {
      void load();
    }
  }, [open, sessionId, load]);

  return (
    <Modal
      id="tasks-dialog"
      open={open}
      onOpenChange={onOpenChange}
      size="lg"
      icon={<Bot className="h-4 w-4" />}
      title="Subagent tasks"
      headerRight={
        <Button
          variant="ghost"
          size="xs"
          leftIcon={<RefreshCw className="h-3.5 w-3.5" />}
          onClick={() => void load()}
        >
          Refresh
        </Button>
      }
    >
      <div id="tasks-list" className="flex flex-col gap-2">
        {loading ? (
          <div className="py-8 text-center text-xs text-muted">
            Loading subagent tasks…
          </div>
        ) : items.length === 0 ? (
          <div className="py-8 text-center text-xs text-muted">
            No subagent tasks in this chat yet.
          </div>
        ) : (
          items.map((item) => {
            const live = isSubagentLive(item.status);
            return (
              <div
                key={item.session_id}
                className="card flex items-center justify-between gap-3 rounded-xl border border-line bg-bg-subtle/50 p-3"
              >
                <div className="min-w-0">
                  <div className="flex items-center gap-2">
                    <span className="truncate text-xs font-semibold text-ink">
                      {item.description}
                    </span>
                    <Badge
                      variant={live ? 'live' : 'neutral'}
                      size="xs"
                      dot={live}
                      pulse={live}
                    >
                      {item.status.replace('_', ' ')}
                    </Badge>
                  </div>
                  {(item.summary || item.error) && (
                    <p className="m-0 mt-1 text-xs text-muted">
                      {item.error || item.summary}
                    </p>
                  )}
                </div>
                <div className="flex shrink-0 items-center gap-1.5">
                  <Button
                    variant="secondary"
                    size="xs"
                    onClick={() => {
                      onOpenChange(false);
                      onInspectSubagent(item);
                    }}
                  >
                    Transcript
                  </Button>
                  {live && sessionId && (
                    <Button
                      variant="danger"
                      size="xs"
                      onClick={async () => {
                        try {
                          await stopSubagent(
                            sessionId,
                            item.call_id ?? item.id ?? item.session_id,
                          );
                        } catch (err) {
                          pushToast(stopFailed(err));
                        }
                        await load();
                      }}
                    >
                      Stop
                    </Button>
                  )}
                </div>
              </div>
            );
          })
        )}
      </div>
    </Modal>
  );
}

export function SubagentTranscriptModal({
  open,
  onOpenChange,
  parentSessionId,
  subagent,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  parentSessionId: string | null;
  subagent: SubagentSnapshot | null;
}) {
  const { pushToast } = useToast();
  const [entries, setEntries] = useState<TranscriptEntry[]>([]);
  const [followup, setFollowup] = useState('');
  const [sending, setSending] = useState(false);

  const loadTranscript = useCallback(async () => {
    if (!subagent) return;
    try {
      const page = await getSessionHistory(subagent.session_id);
      setEntries(
        (page.entries ?? []).filter((e) => e.message.role !== 'system'),
      );
    } catch {
      // Ignore transient load error
    }
  }, [subagent]);

  // Live auto-refresh whenever subagent status, actions, or total_tokens advance
  useEffect(() => {
    if (!open || !subagent) return;
    void loadTranscript();
  }, [
    open,
    subagent?.session_id,
    subagent?.status,
    subagent?.actions,
    subagent?.total_tokens,
    loadTranscript,
  ]);

  const live = Boolean(subagent && isSubagentLive(subagent.status));

  return (
    <Modal
      id="subagent-dialog"
      open={open}
      onOpenChange={onOpenChange}
      size="xl"
      icon={<Bot className="h-4 w-4" />}
      title={subagent?.description || 'Subagent transcript'}
      description={
        subagent
          ? `${subagent.status.replace('_', ' ')}${subagent.model ? ` · ${subagent.model}` : ''}${typeof subagent.actions === 'number' ? ` · ${subagent.actions} actions` : ''}`
          : undefined
      }
      headerRight={
        <div className="flex items-center gap-1.5">
          {live && (
            <Badge variant="live" size="xs" dot pulse>
              Live
            </Badge>
          )}
          {live && parentSessionId && subagent && (
            <Button
              variant="danger"
              size="xs"
              leftIcon={<Square className="h-3 w-3" />}
              onClick={() =>
                void stopSubagent(
                  parentSessionId,
                  subagent.call_id ?? subagent.id ?? subagent.session_id,
                ).catch((err) => pushToast(stopFailed(err)))
              }
            >
              Stop
            </Button>
          )}
          <Button
            variant="ghost"
            size="xs"
            leftIcon={<RefreshCw className="h-3.5 w-3.5" />}
            onClick={() => void loadTranscript()}
          >
            Refresh
          </Button>
        </div>
      }
      footer={
        <form
          className="flex w-full items-center gap-2"
          onSubmit={async (e) => {
            e.preventDefault();
            if (!followup.trim() || !parentSessionId || !subagent) return;
            setSending(true);
            try {
              await messageSubagent(
                parentSessionId,
                subagent.session_id,
                followup.trim(),
              );
              setFollowup('');
              pushToast({
                tone: 'success',
                title: 'Follow-up sent to subagent',
              });
            } catch (err) {
              pushToast({
                tone: 'error',
                title: 'Could not message subagent',
                description:
                  err instanceof Error ? err.message : 'Request failed',
              });
            } finally {
              setSending(false);
            }
          }}
        >
          <input
            type="text"
            value={followup}
            onChange={(e) => setFollowup(e.target.value)}
            placeholder="Send a follow-up message to this subagent…"
            aria-label="Message subagent"
            className="h-8 flex-1 rounded-lg border border-line-strong bg-surface px-3 text-xs text-ink"
          />
          <Button
            type="submit"
            variant="primary"
            size="sm"
            loading={sending}
            disabled={!followup.trim()}
            leftIcon={<Send className="h-3.5 w-3.5" />}
          >
            Send
          </Button>
        </form>
      }
    >
      <div id="subagent-messages" className="flex flex-col gap-2.5">
        {entries.length === 0 ? (
          <div className="py-10 text-center text-xs text-muted">
            No messages recorded yet.
          </div>
        ) : (
          entries.map((entry) => {
            const msg = entry.message;
            return (
              <div
                key={entry.seq}
                className="rounded-xl border border-line bg-bg-subtle/55 p-3 text-xs"
              >
                <div className="mb-1.5 flex items-center justify-between gap-2">
                  <span className="text-[10.5px] font-semibold tracking-wider text-faint uppercase">
                    {msg.role}
                  </span>
                  {entry.tool_outcome && (
                    <Badge
                      variant={
                        entry.tool_outcome === 'ok' ? 'success' : 'danger'
                      }
                      size="xs"
                    >
                      {entry.tool_outcome}
                    </Badge>
                  )}
                </div>

                {msg.reasoning && (
                  <details className="mb-2 border-l-2 border-line-strong bg-surface/60 py-1 pr-2.5 pl-2.5 text-muted">
                    <summary className="cursor-pointer font-medium select-none">
                      Reasoning
                    </summary>
                    <pre className="m-0 mt-1.5 whitespace-pre-wrap font-mono text-[11px] [overflow-wrap:anywhere]">
                      {msg.reasoning}
                    </pre>
                  </details>
                )}

                {msg.content && <MarkdownProse content={msg.content} />}

                {msg.tool_calls && msg.tool_calls.length > 0 && (
                  <div className="mt-2 flex flex-col gap-1.5">
                    {msg.tool_calls.map((call, idx) => {
                      const desc = describeToolCall(call);
                      const diffInfo = diffFromToolCall(desc.name, desc.args);
                      return (
                        <details
                          key={call.id ?? idx}
                          className="overflow-hidden rounded-lg border border-line bg-surface"
                        >
                          <summary className="flex cursor-pointer items-center justify-between gap-2 px-2.5 py-1.5 select-none">
                            <span className="flex min-w-0 items-center gap-1.5">
                              <Badge variant="mono" size="xs">
                                {desc.verb}
                              </Badge>
                              <span className="truncate font-mono text-ink-soft">
                                {desc.target || desc.name}
                              </span>
                            </span>
                            {diffInfo && (
                              <span className="shrink-0 font-mono text-[10.5px] tabular-nums">
                                <span className="text-green">
                                  +{diffInfo.added}
                                </span>{' '}
                                <span className="text-rose">
                                  -{diffInfo.removed}
                                </span>
                              </span>
                            )}
                          </summary>
                          <div className="border-t border-line bg-code-bg p-2">
                            {diffInfo ? (
                              <UnifiedDiffView
                                diffText={diffInfo.diff}
                                path={diffInfo.path}
                              />
                            ) : (
                              <pre className="m-0 overflow-x-auto font-mono text-[11px] text-muted">
                                {call.function.arguments || '{}'}
                              </pre>
                            )}
                          </div>
                        </details>
                      );
                    })}
                  </div>
                )}
              </div>
            );
          })
        )}
      </div>
    </Modal>
  );
}
