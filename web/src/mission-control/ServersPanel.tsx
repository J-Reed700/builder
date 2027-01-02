import {
  useCallback,
  useEffect,
  useId,
  useRef,
  useState,
  type FormEvent,
  type InputHTMLAttributes,
  type ReactNode,
} from 'react';
import {
  AlertCircle,
  ArrowLeft,
  CheckCircle2,
  ChevronDown,
  Cpu,
  Pencil,
  Plug,
  Plus,
  RotateCcw,
  Server,
  Trash2,
  X,
} from 'lucide-react';
import {
  Badge,
  Button,
  SearchableCombobox,
  SegmentedControl,
  StudioSelect,
  Switch,
  cn,
  useToast,
} from '../components/ui';
import { changeServers, getServers, testServer } from '../lib/api';
import {
  API_LABELS,
  draftFrom,
  formOf,
  hostOf,
  movedElsewhere,
  newDraft,
  signInOf,
  suggestedName,
  type ServerDraft,
  type SignInChoice,
} from '../lib/servers';
import type {
  ModelServer,
  ProfileEntry,
  ServerApi,
  ServerChange,
  ServerPreset,
  ServerTestResponse,
  ServersResponse,
} from '../lib/types';

const INPUT =
  'h-8.5 w-full min-w-0 rounded-lg border border-line-strong bg-surface px-3 text-[13px] text-ink placeholder:text-faint focus:border-accent focus:outline-none read-only:text-muted';

function signInLabel(server: ModelServer): string {
  switch (server.sign_in.kind) {
    case 'key':
      return 'API key saved';
    case 'env':
      return `Key from ${server.sign_in.env ?? 'the environment'}`;
    case 'basic':
      return 'User name and password saved';
    case 'custom':
      return 'Sign-in saved';
    case 'none':
      return 'No sign-in';
  }
}

function Field({
  label,
  hint,
  children,
}: {
  label: string;
  hint?: ReactNode;
  children: (id: string) => ReactNode;
}) {
  const id = useId();
  return (
    <div className="flex min-w-0 flex-col gap-1.5">
      <label htmlFor={id} className="text-xs font-medium text-ink-soft">
        {label}
      </label>
      {children(id)}
      {hint && <p className="m-0 text-xs text-muted">{hint}</p>}
    </div>
  );
}

/** A field whose text is an address, a name or a secret, and never prose. */
function CodeInput(props: InputHTMLAttributes<HTMLInputElement>) {
  return (
    <input
      type="text"
      autoComplete="off"
      autoCapitalize="none"
      autoCorrect="off"
      spellCheck={false}
      {...props}
      className={cn(INPUT, props.className)}
    />
  );
}

function Problem({ children }: { children: ReactNode }) {
  return (
    <div
      role="alert"
      className="flex items-start gap-2 rounded-xl border border-rose-line bg-rose-soft px-3 py-2 text-xs text-rose [overflow-wrap:anywhere]"
    >
      <AlertCircle className="mt-px h-3.5 w-3.5 shrink-0" />
      <span>{children}</span>
    </div>
  );
}

const messageOf = (error: unknown) =>
  error instanceof Error ? error.message : 'The request failed';

export interface ServersPanelProps {
  /** Whether this client may change the host's servers. */
  editable: boolean;
  /** What is listed where they cannot be changed. */
  profiles: ProfileEntry[];
  defaultProfile: string;
  activeProfile: string;
  hasChat: boolean;
  /** Kept by the caller, so that closing the dialog does not lose it. */
  draft: ServerDraft | null;
  onDraftChange: (
    change: (draft: ServerDraft | null) => ServerDraft | null,
  ) => void;
  /** After the servers changed. */
  onChanged: () => Promise<void> | void;
  /** Use this server in the open chat, or in the new one. */
  onUse: (name: string) => Promise<void> | void;
}

export function ServersPanel({
  editable,
  profiles,
  defaultProfile,
  activeProfile,
  hasChat,
  draft,
  onDraftChange,
  onChanged,
  onUse,
}: ServersPanelProps) {
  const { pushToast } = useToast();
  const [listing, setListing] = useState<ServersResponse | null>(null);
  const [loadError, setLoadError] = useState('');
  const [busy, setBusy] = useState('');
  const [removing, setRemoving] = useState('');
  const [problem, setProblem] = useState('');

  const load = useCallback(async () => {
    setLoadError('');
    try {
      setListing(await getServers());
    } catch (error) {
      setLoadError(messageOf(error));
    }
  }, []);
  useEffect(() => {
    if (editable) void load();
  }, [editable, load]);

  /** Whether the host accepted the change. */
  const change = async (what: ServerChange, name: string): Promise<boolean> => {
    setBusy(name);
    setProblem('');
    try {
      setListing(await changeServers(what));
    } catch (error) {
      setProblem(messageOf(error));
      setBusy('');
      return false;
    }
    // The change is made. That the rest of the page could not read it yet must
    // not look as if it was refused.
    try {
      await onChanged();
    } catch (error) {
      pushToast({
        tone: 'warning',
        title: 'The change is saved, but the page could not refresh',
        description: messageOf(error),
      });
    }
    setBusy('');
    return true;
  };

  if (!editable) {
    return (
      <div className="flex flex-col gap-3">
        <p className="m-0 text-xs text-muted">
          Servers are set up on the computer Buildog runs on: in its desktop
          app, or with <code className="font-mono">buildog config</code>.
        </p>
        <ul className="m-0 flex list-none flex-col gap-2 p-0">
          {profiles.map((profile) => (
            <li
              key={profile.name}
              className="flex flex-col gap-1 rounded-xl border border-line bg-bg-subtle/45 p-3.5"
            >
              <div className="flex flex-wrap items-center gap-2">
                <span className="text-[13px] font-semibold text-ink">
                  {profile.name}
                </span>
                {profile.name === defaultProfile && (
                  <Badge variant="accent" size="xs">
                    New chats
                  </Badge>
                )}
              </div>
              <span className="font-mono text-xs break-all text-muted">
                {[profile.endpoint, profile.model].filter(Boolean).join(' · ')}
              </span>
            </li>
          ))}
        </ul>
      </div>
    );
  }

  if (loadError && !listing) {
    return (
      <div className="flex flex-col items-start gap-3">
        <Problem>{loadError}</Problem>
        <Button
          type="button"
          size="sm"
          leftIcon={<RotateCcw className="h-3.5 w-3.5" />}
          onClick={() => void load()}
        >
          Try again
        </Button>
      </div>
    );
  }
  if (!listing) {
    return (
      <p role="status" className="m-0 py-8 text-center text-xs text-muted">
        Loading servers…
      </p>
    );
  }

  if (draft) {
    return (
      <ServerEditor
        draft={draft}
        listing={listing}
        problem={problem}
        saving={busy !== ''}
        onDraftChange={onDraftChange}
        onCancel={() => {
          setProblem('');
          onDraftChange(() => null);
        }}
        onSave={async (form) => {
          const saved = await change(
            { action: 'save', server: form, default: draft.useForNew },
            form.name,
          );
          if (!saved) return;
          onDraftChange(() => null);
          pushToast({ tone: 'success', title: `Saved ${form.name}` });
          if (draft.useForNew && !hasChat) await onUse(form.name);
        }}
      />
    );
  }

  return (
    <div className="flex flex-col gap-3">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <p className="m-0 max-w-md text-xs text-muted">
          Where your models run: on this computer, on your own server, or with a
          provider.
        </p>
        <Button
          id="server-add"
          type="button"
          variant="primary"
          size="sm"
          leftIcon={<Plus className="h-3.5 w-3.5" />}
          onClick={() => {
            setProblem('');
            setRemoving('');
            onDraftChange(() => newDraft());
          }}
        >
          Add a server
        </Button>
      </div>

      {problem && <Problem>{problem}</Problem>}

      <ul
        id="servers-list"
        aria-label="Model servers"
        className="m-0 flex list-none flex-col gap-2 p-0"
      >
        {listing.servers.map((server) => {
          const active = server.name === activeProfile;
          return (
            <li
              key={server.name}
              aria-label={server.name}
              className={cn(
                'flex flex-col gap-3 rounded-xl border p-3.5',
                active
                  ? 'border-accent/60 bg-selected/60'
                  : 'border-line bg-bg-subtle/45',
              )}
            >
              <div className="flex items-start gap-3">
                <Server className="mt-0.5 h-4 w-4 shrink-0 text-muted" />
                <div className="flex min-w-0 flex-1 flex-col gap-1">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <span className="text-[13px] font-semibold break-all text-ink">
                      {server.name}
                    </span>
                    {active && (hasChat || !server.default) && (
                      <Badge variant="success" size="xs">
                        This chat
                      </Badge>
                    )}
                    {server.default && (
                      <Badge variant="accent" size="xs">
                        New chats
                      </Badge>
                    )}
                    {!server.chat && (
                      <Badge variant="neutral" size="xs">
                        Embeddings only
                      </Badge>
                    )}
                  </div>
                  <span className="font-mono text-xs break-all text-ink-soft">
                    {server.managed
                      ? 'Started by Buildog on this computer'
                      : server.base_url}
                  </span>
                  <span className="text-xs break-all text-muted">
                    {[server.model, !server.managed && signInLabel(server)]
                      .filter(Boolean)
                      .join(' · ')}
                  </span>
                </div>
              </div>

              {removing === server.name ? (
                <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-rose-line bg-rose-soft px-3 py-2">
                  <span className="text-xs text-rose">
                    Remove {server.name} and its saved sign-in? Chats that used
                    it stay.
                  </span>
                  <div className="flex gap-1.5">
                    <Button
                      type="button"
                      size="xs"
                      onClick={() => setRemoving('')}
                    >
                      Keep it
                    </Button>
                    <Button
                      type="button"
                      variant="danger"
                      size="xs"
                      loading={busy === server.name}
                      onClick={async () => {
                        await change(
                          { action: 'remove', name: server.name },
                          server.name,
                        );
                        setRemoving('');
                      }}
                    >
                      Remove
                    </Button>
                  </div>
                </div>
              ) : (
                <div className="flex flex-wrap items-center gap-1.5">
                  {server.chat && !active && (hasChat || server.default) && (
                    <Button
                      type="button"
                      size="xs"
                      disabled={busy !== ''}
                      onClick={() => void onUse(server.name)}
                    >
                      Use in this chat
                    </Button>
                  )}
                  {server.chat && !server.default && (
                    <Button
                      type="button"
                      size="xs"
                      loading={busy === server.name}
                      disabled={busy !== ''}
                      onClick={async () => {
                        const changed = await change(
                          { action: 'set_default', name: server.name },
                          server.name,
                        );
                        if (changed && !hasChat) await onUse(server.name);
                      }}
                    >
                      Use for new chats
                    </Button>
                  )}
                  <span className="flex-1" />
                  {!server.managed && (
                    <Button
                      type="button"
                      variant="ghost"
                      size="xs"
                      aria-label={`Edit ${server.name}`}
                      disabled={busy !== ''}
                      leftIcon={<Pencil className="h-3 w-3" />}
                      onClick={() => {
                        setProblem('');
                        onDraftChange(() => draftFrom(server));
                      }}
                    >
                      Edit
                    </Button>
                  )}
                  {!server.default && (
                    <Button
                      type="button"
                      variant="ghost"
                      size="xs"
                      aria-label={`Remove ${server.name}`}
                      disabled={busy !== ''}
                      leftIcon={<Trash2 className="h-3 w-3" />}
                      onClick={() => {
                        setProblem('');
                        setRemoving(server.name);
                      }}
                    >
                      Remove
                    </Button>
                  )}
                </div>
              )}
            </li>
          );
        })}
      </ul>
    </div>
  );
}

function ServerEditor({
  draft,
  listing,
  problem,
  saving,
  onDraftChange,
  onCancel,
  onSave,
}: {
  draft: ServerDraft;
  listing: ServersResponse;
  problem: string;
  saving: boolean;
  onDraftChange: ServersPanelProps['onDraftChange'];
  onCancel: () => void;
  onSave: (form: ReturnType<typeof formOf>) => Promise<void>;
}) {
  const [missing, setMissing] = useState('');
  const [testing, setTesting] = useState(false);
  const [tested, setTested] = useState<{
    what: string;
    answer: ServerTestResponse;
  } | null>(null);
  const [advanced, setAdvanced] = useState(draft.headers.length > 0);
  const editing = draft.editing;
  const moved = movedElsewhere(draft);
  const signIn = signInOf(draft);
  const name =
    draft.name.trim() ||
    suggestedName(
      draft,
      listing.servers.map((server) => server.name),
    );

  const edit = (change: Partial<ServerDraft>) => {
    setMissing('');
    onDraftChange((prev) => (prev ? { ...prev, ...change } : prev));
  };

  // What a test was made with. Its answer says nothing about anything else.
  const connectionOf = (of: ServerDraft) =>
    JSON.stringify({ ...formOf(of, ''), model: '' });
  const connection = connectionOf(draft);
  const connectionRef = useRef(connection);
  connectionRef.current = connection;
  const answer = tested?.what === connection ? tested.answer : null;
  const models = answer?.ok ? answer.models : [];

  const keepsHeader = (header: ServerDraft['headers'][number]) =>
    header.saved && !moved;

  const incomplete = (): string => {
    if (!draft.address.trim()) return 'Enter the server’s address.';
    if (signIn === 'key' && !draft.key.trim()) return 'Enter the API key.';
    if (signIn === 'basic' && !draft.user.trim()) return 'Enter the user name.';
    if (
      draft.headers.some(
        (header) =>
          !header.name.trim() || (!keepsHeader(header) && !header.value),
      )
    ) {
      setAdvanced(true);
      return 'Give every header a name and a value, or remove it.';
    }
    return '';
  };

  const runTest = async () => {
    const lacks = incomplete();
    setMissing(lacks);
    if (lacks) return;
    setTesting(true);
    const asked = connection;
    let result: ServerTestResponse;
    try {
      result = await testServer(formOf(draft, name));
    } catch (error) {
      result = { ok: false, base_url: draft.address, error: messageOf(error) };
    }
    setTesting(false);
    // Changed while the server was asked.
    if (connectionRef.current !== asked) return;
    const next: ServerDraft = {
      ...draft,
      address: result.base_url || draft.address,
    };
    setTested({ what: connectionOf(next), answer: result });
    const first = result.ok ? (result.models[0]?.id ?? '') : '';
    // The form may have been left meanwhile, and another server's opened.
    onDraftChange((prev) =>
      prev && connectionOf(prev) === asked
        ? { ...prev, address: next.address, model: prev.model || first }
        : prev,
    );
  };

  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (saving) return;
    const lacks =
      incomplete() ||
      (draft.model.trim()
        ? ''
        : 'Choose a model. Test the connection to list the ones it has.');
    setMissing(lacks);
    if (!lacks) void onSave(formOf(draft, name));
  };

  const pickPreset = (id: string) => {
    const preset = listing.presets.find((item) => item.id === id);
    edit({
      preset: preset?.id ?? '',
      api: preset?.api ?? 'openai',
      address: preset?.base_url ?? '',
      model: preset?.model ?? '',
      signIn: preset && !preset.local ? 'key' : 'none',
    });
  };

  const signInOptions: Array<{ value: SignInChoice; label: string }> = [
    ...(editing && !moved && editing.sign_in.kind !== 'none'
      ? [
          {
            value: 'saved' as const,
            label:
              editing.sign_in.kind === 'env'
                ? `From ${editing.sign_in.env ?? 'the environment'}`
                : 'Keep the saved one',
          },
        ]
      : []),
    { value: 'none', label: 'None' },
    { value: 'key', label: 'API key' },
    { value: 'basic', label: 'User and password' },
  ];

  const presetOptions = (presets: ServerPreset[], group: string) =>
    presets.map((preset) => ({
      value: preset.id,
      label: preset.name,
      subtitle: hostOf(preset.base_url),
      group,
    }));

  return (
    <form
      id="server-form"
      aria-label={editing ? `Edit ${editing.name}` : 'Add a server'}
      onSubmit={submit}
      className="flex flex-col gap-4"
      noValidate
    >
      <div className="flex items-center gap-2">
        <Button
          type="button"
          variant="ghost"
          size="icon-sm"
          aria-label="Back to servers"
          onClick={onCancel}
        >
          <ArrowLeft className="h-4 w-4" />
        </Button>
        <h3 className="m-0 text-sm font-semibold text-ink">
          {editing ? `Edit ${editing.name}` : 'Add a server'}
        </h3>
      </div>

      {!editing && (
        <div className="flex flex-col gap-1.5">
          <span className="text-xs font-medium text-ink-soft">Kind</span>
          <SearchableCombobox
            size="md"
            ariaLabel="Kind of server"
            value={draft.preset || 'own'}
            onValueChange={pickPreset}
            searchPlaceholder="Search providers…"
            triggerClassName="w-full"
            options={[
              {
                value: 'own',
                label: 'Your own server',
                subtitle: 'llama.cpp, vLLM, a gateway…',
                group: 'Your server',
              },
              ...presetOptions(
                listing.presets.filter((preset) => preset.local),
                'On this computer',
              ),
              ...presetOptions(
                listing.presets.filter((preset) => !preset.local),
                'Providers',
              ),
            ]}
          />
        </div>
      )}

      <Field
        label="Address"
        hint={
          moved
            ? undefined
            : 'The part before /chat/completions. It usually ends in /v1.'
        }
      >
        {(id) => (
          <CodeInput
            id={id}
            autoFocus
            inputMode="url"
            value={draft.address}
            placeholder="https://models.example.com/v1"
            className="font-mono text-xs"
            onChange={(event) => edit({ address: event.target.value })}
          />
        )}
      </Field>

      <div className="flex flex-col gap-2">
        <span className="text-xs font-medium text-ink-soft">Sign-in</span>
        <SegmentedControl<SignInChoice>
          ariaLabel="Sign-in"
          className="flex-wrap"
          value={signIn}
          onValueChange={(next) => edit({ signIn: next })}
          options={signInOptions}
        />
        {moved && editing && (
          <p className="m-0 text-xs text-amber">
            This is another server, so it needs its own sign-in. The saved one
            is only ever sent to {hostOf(editing.base_url)}.
          </p>
        )}
        {signIn === 'key' && (
          <CodeInput
            type="password"
            aria-label="API key"
            placeholder="API key"
            autoComplete="new-password"
            value={draft.key}
            className="font-mono text-xs"
            onChange={(event) => edit({ key: event.target.value })}
          />
        )}
        {signIn === 'basic' && (
          <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
            <CodeInput
              aria-label="User name"
              placeholder="User name"
              value={draft.user}
              onChange={(event) => edit({ user: event.target.value })}
            />
            <CodeInput
              type="password"
              aria-label="Password"
              placeholder="Password"
              autoComplete="new-password"
              value={draft.password}
              onChange={(event) => edit({ password: event.target.value })}
            />
          </div>
        )}
      </div>

      <div className="flex flex-col gap-2">
        <Button
          id="server-test"
          type="button"
          size="sm"
          className="self-start"
          loading={testing}
          leftIcon={<Plug className="h-3.5 w-3.5" />}
          onClick={() => void runTest()}
        >
          Test connection
        </Button>
        {answer &&
          (answer.ok ? (
            <p
              role="status"
              className="m-0 flex items-center gap-2 text-xs text-green"
            >
              <CheckCircle2 className="h-3.5 w-3.5 shrink-0" />
              {answer.models.length === 0
                ? 'Connected. The server lists no models, so type the model’s name.'
                : `Connected. ${answer.models.length} ${answer.models.length === 1 ? 'model' : 'models'} found.`}
            </p>
          ) : (
            <Problem>{answer.error}</Problem>
          ))}
      </div>

      <div
        className={cn(
          'grid grid-cols-1 gap-4',
          !editing && 'sm:grid-cols-2',
        )}
      >
        <div className="flex min-w-0 flex-col gap-1.5">
          <span className="text-xs font-medium text-ink-soft">Model</span>
          <SearchableCombobox
            size="md"
            ariaLabel="Model"
            value={draft.model}
            onValueChange={(model) => edit({ model })}
            allowCustomValue
            triggerIcon={<Cpu className="h-3.5 w-3.5" />}
            triggerClassName="w-full"
            placeholder="Choose a model…"
            searchPlaceholder="Search, or type a model’s name…"
            emptyText={
              models.length === 0
                ? 'Test the connection to list the models, or type a name.'
                : 'No matching models.'
            }
            options={models.map((model) => ({
              value: model.id,
              label: model.id,
              contextWindow: model.context_window,
            }))}
          />
          {models.length > 0 &&
            draft.model &&
            !models.some((model) => model.id === draft.model) && (
              <p className="m-0 text-xs text-amber">
                The server does not list this model.
              </p>
            )}
        </div>

        {!editing && (
          <Field label="Name">
            {(id) => (
              <CodeInput
                id={id}
                value={draft.name}
                placeholder={name}
                onChange={(event) => edit({ name: event.target.value })}
              />
            )}
          </Field>
        )}
      </div>

      {!editing?.default && editing?.chat !== false && (
        <Switch
          label="Use for new chats"
          checked={draft.useForNew}
          onCheckedChange={(useForNew) => edit({ useForNew })}
        />
      )}

      <div className="rounded-xl border border-line bg-bg-subtle/40">
        <button
          type="button"
          aria-expanded={advanced}
          onClick={() => setAdvanced((open) => !open)}
          className="flex w-full cursor-pointer items-center justify-between px-3.5 py-2.5 text-xs font-medium text-muted hover:text-ink"
        >
          Advanced
          <ChevronDown
            className={cn(
              'h-3.5 w-3.5 transition-transform',
              advanced && 'rotate-180',
            )}
          />
        </button>
        {advanced && (
          <div className="flex flex-col gap-4 border-t border-line px-3.5 py-3">
            <div className="flex flex-col gap-1.5">
              <span className="text-xs font-medium text-ink-soft">
                API it speaks
              </span>
              <StudioSelect
                ariaLabel="API it speaks"
                value={draft.api}
                onValueChange={(api) => edit({ api: api as ServerApi })}
                options={Object.entries(API_LABELS).map(([value, label]) => ({
                  value,
                  label,
                }))}
              />
            </div>

            <div className="flex flex-col gap-2">
              <span className="text-xs font-medium text-ink-soft">
                Extra headers
              </span>
              {draft.headers.map((header) => {
                const change = (to: Partial<typeof header>) =>
                  edit({
                    headers: draft.headers.map((item) =>
                      item.id === header.id ? { ...item, ...to } : item,
                    ),
                  });
                return (
                  <div key={header.id} className="flex items-center gap-2">
                    <CodeInput
                      aria-label="Header name"
                      placeholder="X-Header"
                      value={header.name}
                      readOnly={header.saved}
                      className="font-mono text-xs"
                      onChange={(event) => change({ name: event.target.value })}
                    />
                    <CodeInput
                      type="password"
                      autoComplete="new-password"
                      aria-label={`Value of ${header.name || 'the header'}`}
                      placeholder={keepsHeader(header) ? 'Saved' : 'Value'}
                      value={header.value}
                      className="font-mono text-xs"
                      onChange={(event) =>
                        change({ value: event.target.value })
                      }
                    />
                    <Button
                      type="button"
                      variant="ghost"
                      size="icon-sm"
                      aria-label={`Remove ${header.name || 'the header'}`}
                      onClick={() =>
                        edit({
                          headers: draft.headers.filter(
                            (item) => item.id !== header.id,
                          ),
                        })
                      }
                    >
                      <X className="h-3.5 w-3.5" />
                    </Button>
                  </div>
                );
              })}
              <Button
                type="button"
                size="xs"
                className="self-start"
                leftIcon={<Plus className="h-3 w-3" />}
                onClick={() =>
                  edit({
                    headers: [
                      ...draft.headers,
                      {
                        id:
                          Math.max(0, ...draft.headers.map((h) => h.id)) + 1,
                        name: '',
                        value: '',
                        saved: false,
                      },
                    ],
                  })
                }
              >
                Add a header
              </Button>
            </div>
          </div>
        )}
      </div>

      {(missing || problem) && <Problem>{missing || problem}</Problem>}

      <div className="flex justify-end gap-2">
        <Button type="button" size="md" onClick={onCancel}>
          Cancel
        </Button>
        <Button
          id="server-save"
          type="submit"
          variant="primary"
          size="md"
          loading={saving}
        >
          Save
        </Button>
      </div>
    </form>
  );
}
