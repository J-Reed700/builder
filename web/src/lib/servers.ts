import type { ModelServer, ServerApi, ServerForm, ServerSignIn } from './types';

/** What is typed into the form of a model server, before it is saved. */
export interface ServerDraft {
  /** The saved server being changed, or `null` for a new one. */
  editing: ModelServer | null;
  /** The preset a new server starts from, or none. */
  preset: string;
  name: string;
  api: ServerApi;
  address: string;
  model: string;
  signIn: SignInChoice;
  key: string;
  user: string;
  password: string;
  headers: Array<{ id: number; name: string; value: string; saved: boolean }>;
  useForNew: boolean;
}

export type SignInChoice = ServerSignIn['kind'];

export const API_LABELS: Record<ServerApi, string> = {
  openai: 'OpenAI-compatible',
  'openai-responses': 'OpenAI Responses',
  anthropic: 'Anthropic Messages',
  gemini: 'Google Gemini',
};

export function newDraft(): ServerDraft {
  return {
    editing: null,
    preset: '',
    name: '',
    api: 'openai',
    address: '',
    model: '',
    signIn: 'none',
    key: '',
    user: '',
    password: '',
    headers: [],
    useForNew: true,
  };
}

export function draftFrom(server: ModelServer): ServerDraft {
  return {
    ...newDraft(),
    editing: server,
    name: server.name,
    api: server.api,
    address: server.base_url,
    model: server.model,
    signIn: server.sign_in.kind === 'none' ? 'none' : 'saved',
    headers: server.headers.map((name, id) => ({
      id,
      name,
      value: '',
      saved: true,
    })),
    useForNew: false,
  };
}

/** Whether `url`'s host is local, matching `builder_config::host::is_local_url`. */
function isLocalHost(url: URL): boolean {
  const host = url.hostname
    .replace(/^\[|\]$/g, '')
    .replace(/\.$/, '')
    .toLowerCase();
  if (
    host === 'localhost' ||
    host.endsWith('.localhost') ||
    host.endsWith('.local') ||
    host.endsWith('.internal')
  ) {
    return true;
  }
  const isLocalOctets = (a: number, b: number, exactZero: boolean) =>
    exactZero ||
    a === 10 ||
    a === 127 ||
    (a === 169 && b === 254) ||
    (a === 172 && b >= 16 && b <= 31) ||
    (a === 192 && b === 168);
  const v4 = host.match(/^(\d+)\.(\d+)\.(\d+)\.(\d+)$/);
  if (v4) {
    return isLocalOctets(Number(v4[1]), Number(v4[2]), host === '0.0.0.0');
  }
  if (host.includes(':')) {
    if (host === '::1' || host === '::') return true;
    const mapped = host.match(/^::ffff:([0-9a-f]{1,4}):([0-9a-f]{1,4})$/);
    if (mapped) {
      const hi = parseInt(mapped[1], 16);
      const lo = parseInt(mapped[2], 16);
      return isLocalOctets(hi >> 8, hi & 0xff, hi === 0 && lo === 0);
    }
    const first = parseInt(host.split(':')[0] || '0', 16);
    return (first & 0xfe00) === 0xfc00 || (first & 0xffc0) === 0xfe80;
  }
  return false;
}

/** The address as a URL, with the same default scheme as the host. */
function parsed(address: string): URL | null {
  const typed = address.trim();
  if (!typed) return null;
  try {
    if (typed.includes('://')) return new URL(typed);
    const probe = new URL(`http://${typed}`);
    return isLocalHost(probe) ? probe : new URL(`https://${typed}`);
  } catch {
    return null;
  }
}

export function hostOf(address: string): string {
  return parsed(address)?.host || address;
}

/**
 * Whether the address was changed to another server than the one the saved
 * sign-in and headers belong to. The host refuses to send them there.
 */
export function movedElsewhere(draft: ServerDraft): boolean {
  const { editing } = draft;
  if (!editing) return false;
  if (editing.sign_in.kind === 'none' && editing.headers.length === 0) {
    return false;
  }
  const typed = parsed(draft.address);
  const saved = parsed(editing.base_url);
  if (!typed || !saved) return false;
  return typed.origin !== saved.origin;
}

/** The sign-in in effect: a saved one does not go along to another server. */
export function signInOf(draft: ServerDraft): SignInChoice {
  if (draft.signIn !== 'saved' || !movedElsewhere(draft)) return draft.signIn;
  return draft.editing?.sign_in.kind === 'basic' ? 'basic' : 'key';
}

/** A free name for a new server: its provider's, or its host's. */
export function suggestedName(draft: ServerDraft, taken: string[]): string {
  const labels = (parsed(draft.address)?.hostname ?? '').split('.');
  // `example` of models.example.com; a number says nothing.
  const host = labels.length > 1 ? labels[labels.length - 2] : labels[0];
  const name =
    draft.preset || (/^[a-z][\w-]*$/i.test(host) ? host : 'my-server');
  for (let n = 1; ; n += 1) {
    const candidate = n === 1 ? name : `${name}-${n}`;
    if (!taken.includes(candidate)) return candidate;
  }
}

/**
 * What to say of a server that gave no list of models, or `null` when there is
 * nothing to do about it.
 */
export function serverProblem(
  error: string | null | undefined,
  server: string,
  endpoint: string | null | undefined,
): { title: string; detail: string } | null {
  // Some servers answer chats and have no list of models.
  if (!error || /\b(404|405|501)\b/.test(error)) return null;
  if (/\b(401|403)\b/.test(error)) {
    return {
      title: `The model server “${server}” refused the sign-in.`,
      detail: 'Check its key, or its user name and password.',
    };
  }
  const title = `The model server “${server}” is not answering.`;
  if (/connection refused/i.test(error)) {
    return {
      title,
      detail: `Nothing is running at ${endpoint || 'its address'}. Start it, or choose another server.`,
    };
  }
  return { title, detail: error };
}

/** What the host is sent for `draft`. */
export function formOf(draft: ServerDraft, name: string): ServerForm {
  const kind = signInOf(draft);
  const moved = movedElsewhere(draft);
  const signIn: ServerSignIn =
    kind === 'key'
      ? { kind, key: draft.key.trim() }
      : kind === 'basic'
        ? { kind, user: draft.user.trim(), password: draft.password }
        : { kind };
  return {
    name: draft.editing ? draft.editing.name : name,
    existing: draft.editing !== null,
    ...(draft.preset ? { preset: draft.preset } : {}),
    api: draft.api,
    base_url: draft.address.trim(),
    model: draft.model.trim(),
    sign_in: signIn,
    headers: Object.fromEntries(
      draft.headers.map((header) => [
        header.name.trim(),
        // A saved value stays with its own server.
        header.saved && !moved && !header.value ? null : header.value,
      ]),
    ),
  };
}
