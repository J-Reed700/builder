// What the composer makes of a slash command (web/src/lib/slash.ts), the
// permission mode a browser keeps for each chat (web/src/lib/approvalMemory.ts),
// and copying without the clipboard API (web/src/lib/clipboard.ts).

describe('slash commands', () => {
  let slash;
  const commands = [
    { name: '/compact', summary: 'Summarize older messages' },
    { name: '/undo', summary: 'Undo turns' },
    { name: '/model', summary: 'Switch model' },
    { name: '/recompute', summary: 'Nothing like it' },
  ];
  beforeAll(async () => {
    slash = await import('../../web/src/lib/slash.ts');
  });

  test('a known command is found in any case, with its arguments', () => {
    expect(slash.parseSlash('  /Undo  2 ', commands)).toEqual({
      kind: 'command',
      command: commands[1],
      args: '2',
    });
    expect(slash.parseSlash('/undo', commands)).toMatchObject({ args: '' });
  });

  test('a lone unknown word is a slip, and anything longer is a message', () => {
    expect(slash.parseSlash('/udno', commands)).toEqual({
      kind: 'unknown',
      name: '/udno',
    });
    for (const text of ['/etc/hosts is wrong', '/tmp broke', 'undo', '/']) {
      expect(slash.parseSlash(text, commands)).toEqual({ kind: 'message' });
    }
  });

  test('names come before summaries, and the best name first', () => {
    const names = (query) =>
      slash.rankCommands(query, commands).map((command) => command.name);
    expect(names('')).toHaveLength(4);
    expect(names('comp')).toEqual(['/compact', '/recompute']);
    expect(names('undo')).toEqual(['/undo']);
    expect(names('summ')).toEqual(['/compact']);
    expect(names('zzz')).toEqual([]);
  });
});

describe('the permission mode of a chat', () => {
  let memory;
  const KEY = 'buildog-approval-modes';
  beforeAll(async () => {
    memory = await import('../../web/src/lib/approvalMemory.ts');
  });
  beforeEach(() => localStorage.clear());

  test('is never more than the host allows', () => {
    expect(memory.clampApproval('trust', 'ask')).toBe('ask');
    expect(memory.clampApproval('read-only', 'trust')).toBe('read-only');
    expect(memory.clampApproval('trust', 'unheard-of')).toBe('unheard-of');
    expect(memory.clampApproval('unheard-of', 'ask')).toBe('unheard-of');
  });

  test('is kept per chat, and the newest 200 chats are kept', () => {
    expect(memory.savedApproval('a')).toBeNull();
    memory.rememberApproval('a', 'trust');
    memory.rememberApproval('a', 'read-only');
    expect(memory.savedApproval('a')).toBe('read-only');
    for (let i = 0; i < 200; i += 1) memory.rememberApproval(`c${i}`, 'ask');
    expect(memory.savedApproval('a')).toBeNull();
    expect(memory.savedApproval('c0')).toBe('ask');
  });

  test('survives damaged or unavailable storage', () => {
    for (const bad of ['{', '{}', '[["a","root"],[1,"ask"],3]']) {
      localStorage.setItem(KEY, bad);
      expect(memory.savedApproval('a')).toBeNull();
    }
    jest.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
      throw new Error('full');
    });
    expect(() => memory.rememberApproval('a', 'ask')).not.toThrow();
  });
});

describe('copying text', () => {
  let copyText;
  const clipboard = (value) =>
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value });
  beforeAll(async () => {
    ({ copyText } = await import('../../web/src/lib/clipboard.ts'));
  });
  afterEach(() => {
    delete navigator.clipboard;
    delete document.execCommand;
    document.body.replaceChildren();
  });

  test('uses the clipboard when there is one', async () => {
    const writeText = jest.fn(async () => {});
    clipboard({ writeText });
    await expect(copyText('hello')).resolves.toBe(true);
    expect(writeText).toHaveBeenCalledWith('hello');
  });

  test('falls back to a hidden field inside the open dialog', async () => {
    clipboard({ writeText: jest.fn(async () => { throw new Error('denied'); }) });
    document.body.innerHTML = '<div role="dialog"><button>Copy</button></div>';
    const button = document.querySelector('button');
    button.focus();
    let copied;
    document.execCommand = jest.fn(() => {
      copied = document.querySelector('[role="dialog"] textarea').value;
      return true;
    });
    await expect(copyText('hello')).resolves.toBe(true);
    expect(copied).toBe('hello');
    expect(document.querySelector('textarea')).toBeNull();
    expect(document.activeElement).toBe(button);
  });

  test('says so when nothing works', async () => {
    document.execCommand = () => {
      throw new Error('gone');
    };
    await expect(copyText('hello')).resolves.toBe(false);
    jest.spyOn(document, 'activeElement', 'get').mockReturnValue(null);
    document.execCommand = () => false;
    await expect(copyText('hello')).resolves.toBe(false);
  });
});

test('shortcuts name the key this keyboard has', async () => {
  const { shortcutLabel } = await import('../../web/src/lib/shortcut.ts');
  const before = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
  const on = platform => {
    Object.defineProperty(globalThis, 'navigator', { value: { platform }, configurable: true });
    return shortcutLabel('↵ / ⌘↵');
  };
  try {
    expect(on('MacIntel')).toBe('↵ / ⌘↵');
    expect(on('Win32')).toBe('↵ / Ctrl+↵');
  } finally {
    if (before) Object.defineProperty(globalThis, 'navigator', before);
    else delete globalThis.navigator;
  }
});
