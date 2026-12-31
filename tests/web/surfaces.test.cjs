// The web client against the host's contract. Responses come from the fixtures
// the Rust tests write (tests/web/fixtures), so a contract change fails both.
const { boot, response, deferred, chat, entry, fixture } = require('./harness.cjs');
let app;
afterEach(() => app?.cleanup());
async function ready(options) { app = await boot(options); await app.login(); await app.open(); return app; }
const route = (path, value, status = 200, method = 'GET') => app.override(c => c.path === path && c.method === method, () => response(value, status));
const post = path => app.posts(path).at(-1)?.body;
const text = id => app.get(id).textContent;
async function command(usage) {
  await app.click('palette-open'); await app.type('palette-input', usage);
  [...app.get('palette-list').querySelectorAll('button')].find(b => b.firstChild.textContent.startsWith(usage)).click(); await app.flush();
}

describe('command palette', () => {
  test('is built from GET /api/commands, not a hard-coded list', async () => {
    await ready();
    expect(app.calls.some(c => c.path === '/api/commands')).toBe(true);
    await app.click('palette-open');
    const labels = [...app.get('palette-list').querySelectorAll('button span')].map(n => n.textContent);
    for (const command of fixture('commands').commands) expect(labels).toContain(command.usage);
    expect(labels).toContain('First chat');
    await app.type('palette-input', 'plan mode');
    expect(app.get('palette-list').querySelectorAll('button')).toHaveLength(1);
    await app.type('palette-input', 'zzzz');
    expect(text('palette-list')).toContain('No matching');
  });

  test('every command the host lists has a client action or says it is terminal-only', async () => {
    await ready();
    const names = fixture('commands').commands.map(c => c.name);
    for (const name of names) {
      await app.click('palette-open');
      await app.type('palette-input', fixture('commands').commands.find(c => c.name === name).usage);
      app.get('palette-list').querySelector('button')?.click(); await app.flush();
      expect(text('toast')).not.toContain('only available in the terminal');
    }
  });

  test('an unknown host command is reported, not run', async () => {
    app = await boot();
    app.override(c => c.path === '/api/commands', () => response({ commands: [{ name: '/frobnicate', summary: 'Nope', usage: '/frobnicate' }] }));
    await app.login(); await app.click('palette-open'); await app.type('palette-input', 'frob');
    app.get('palette-list').querySelector('button').click(); await app.flush();
    expect(text('toast')).toContain('/frobnicate is only available in the terminal');
  });

  test.each([['the first entry', 0], ['an entry the person moved to', 1]])('a palette opened before the command list arrives fills in, with %s selected', async (_, moves) => {
    app = await boot();
    const list = deferred();
    app.override(c => c.path === '/api/commands', () => list.promise);
    await app.login(); await app.click('palette-open');
    expect(text('palette-list')).not.toContain('/status');
    if (moves) app.get('palette-input').dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true, cancelable: true }));
    list.resolve(response(fixture('commands'))); await app.flush();
    expect(text('palette-list')).toContain('/status');
    const selected = app.get('palette-list').querySelector('[aria-selected="true"]').firstChild.textContent;
    expect(selected).toBe(moves ? 'Host diagnostics' : '/status');
  });

  test('an older host without the route still gets the local entries', async () => {
    app = await boot();
    app.override(c => c.path === '/api/commands', () => response({ error: 'Not found' }, 404));
    await app.login(); await app.click('palette-open');
    expect(text('palette-list')).toContain('Host diagnostics');
  });

  test('palette entries list the options the host documents for a command', async () => {
    await ready();
    const model = fixture('commands').commands.find(c => c.name === '/model');
    expect(model.options.length).toBeGreaterThan(0);
    await app.click('palette-open');
    await app.type('palette-input', model.usage);
    const button = app.get('palette-list').querySelector('button');
    expect(button.textContent).toContain(model.options.map(o => o.term).join(' · '));
    // The full list, with what each option does, is the entry's title.
    expect(button.title).toBe(model.options.map(o => `${o.term} — ${o.description}`).join('\n'));
    // Options are searchable too: a flag alone finds the command.
    await app.type('palette-input', '--keep-files');
    expect(app.get('palette-list').querySelector('button').textContent).toContain('/rewind');
  });

  test('an older host that documents no options still lists the command', async () => {
    app = await boot();
    // One entry without the key at all, one with an empty list: both render.
    app.override(c => c.path === '/api/commands', () => response({ commands: [{ name: '/model', summary: 'Switch model or view server models', usage: '/model [name]' }, { name: '/clear', summary: 'Clear the conversation', usage: '/clear', options: [] }] }));
    await app.login(); await app.open();
    await app.click('palette-open');
    await app.type('palette-input', '/model');
    const button = app.get('palette-list').querySelector('button');
    expect(button.textContent).toContain('/model [name]');
    expect(button.textContent).toContain('Switch model or view server models');
    expect(button.title).toBe('');
    await app.type('palette-input', '/clear');
    const cleared = app.get('palette-list').querySelector('button');
    expect(cleared.textContent).toContain('/clear');
    expect(cleared.title).toBe('');
  });

  test('keyboard: ctrl+k toggles, arrows move, enter runs, hidden app ignores it', async () => {
    app = await boot();
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'k', ctrlKey: true }));
    expect(app.get('palette-dialog').open).toBe(false);
    await app.login(); await app.open();
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'k', metaKey: true })); await app.flush();
    expect(app.get('palette-dialog').open).toBe(true);
    const key = k => { app.get('palette-input').dispatchEvent(new KeyboardEvent('keydown', { key: k, bubbles: true, cancelable: true })); return app.flush(); };
    await key('ArrowDown');
    expect(app.get('palette-list').querySelectorAll('button')[1].getAttribute('aria-selected')).toBe('true');
    await key('ArrowUp'); await key('ArrowUp');
    expect(app.get('palette-list').querySelector('button:last-child').getAttribute('aria-selected')).toBe('true');
    await app.type('palette-input', 'zzzz'); await key('ArrowDown'); await key('Enter');
    expect(app.get('palette-dialog').open).toBe(true);
    await app.type('palette-input', 'activity panel'); await key('Enter');
    expect(app.get('inspector').hidden).toBe(false);
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'k', ctrlKey: true })); await app.flush();
    expect(app.get('palette-dialog').open).toBe(true);
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'k', ctrlKey: true })); await app.flush();
    expect(app.get('palette-dialog').open).toBe(false);
  });

  const choose = async usage => { await app.click('palette-open'); await app.type('palette-input', usage); app.get('palette-list').querySelector('button').click(); await app.flush(); };
  test('commands drive the real controls, and refuse when the control is unavailable', async () => {
    await ready();
    await choose('/plan'); expect(app.get('plan-toggle').getAttribute('aria-pressed')).toBe('true');
    await choose('/status'); expect(app.get('inspector').hidden).toBe(false);
    await choose('/retry'); expect(text('toast')).toContain('not available');
    await choose('/rewind'); expect(app.get('manage-dialog').open).toBe(true);
    await app.click('dialog-cancel');
    await choose('/clear'); expect(text('dialog-title')).toBe('Clear this conversation?');
    await app.click('dialog-cancel');
    await app.click('new'); expect(app.get('title').textContent).toBe('New conversation');
    await choose('/escalate'); expect(text('toast')).toContain('Open a chat');
    await choose('/attach'); expect(app.get('file-dialog').open).toBe(false);
  });

  test('local entries: export, folder chooser, doctor', async () => {
    await ready(); route('/api/diagnostics', fixture('diagnostics'));
    await app.click('palette-open'); await app.type('palette-input', 'export');
    app.override(c => c.path === '/api/sessions/one/messages', () => response({ entries: [entry(1)], next_before: null }));
    app.get('palette-list').querySelector('button').click(); await app.flush();
    expect(app.get('export-dialog').open).toBe(true);
    await app.click('new');
    await app.click('palette-open'); await app.type('palette-input', 'workspace folder');
    app.get('palette-list').querySelector('button').click(); await app.flush();
    expect(app.get('folder-dialog').open).toBe(true);
    await app.click('palette-open'); await app.type('palette-input', 'diagnostics');
    app.get('palette-list').querySelector('button').click(); await app.flush();
    expect(app.get('doctor-dialog').open).toBe(true);
  });

  test('clicking the chat entry opens that chat; the toolbar button opens the palette', async () => {
    app = await boot({ chats: [chat(), chat('two', 'Second chat')] }); await app.login(); await app.open();
    await app.click('palette-open'); await app.type('palette-input', 'second');
    app.get('palette-list').querySelector('button').click(); await app.flush();
    expect(app.get('title').textContent).toBe('Second chat');
  });
});

describe('approval card', () => {
  const awaiting = async name => {
    app.state.states = fixture(name).states.map(s => ({ ...s, session: 'one', run_id: 'run-one' }));
    await app.poll();
  };
  test('shows what a grant covers as visible text on the button, and sends scope grant', async () => {
    await ready(); await awaiting('status');
    const grant = app.get('allow-grant');
    expect(grant.hidden).toBe(false);
    expect(grant.textContent).toBe('Allow `cargo test` with any arguments for this chat');
    expect(grant.title).toBe('');
    expect(text('action')).toBe(fixture('status').states[0].approval.description);
    route('/api/approval', {}, 200, 'POST'); await app.click('allow-grant');
    expect(post('/api/approval')).toEqual({ run_id: 'run-one', approval_id: fixture('status').states[0].approval.id, allow: true, scope: 'grant' });
  });
  test('offers no grant button when the host offers no grant', async () => {
    await ready(); await awaiting('status_no_grant');
    expect(app.get('allow-grant').hidden).toBe(true);
    expect(app.get('allow').hidden).toBe(false);
  });
  test('a grant failure is reported and the buttons come back', async () => {
    await ready(); await awaiting('status');
    route('/api/approval', { error: 'No grant was offered' }, 400, 'POST'); await app.click('allow-grant');
    expect(text('error')).toContain('No grant was offered');
    expect(app.get('allow-grant').disabled).toBe(false);
  });
});

describe('inspector', () => {
  test('lists session facts, usage, steps and tool calls, and scrolls to a call', async () => {
    await ready();
    const call = { id: 'c', type: 'function', function: { name: 'read_file', arguments: JSON.stringify({ path: 'a.rs', start_line: 3, end_line: 9 }) } };
    app.messages.get('one').push(entry(3, 'assistant', 'looking', true, { tool_calls: [call, { id: 'd', type: 'function', function: { name: 'mcp__x__y', arguments: 'not json' } }] }));
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'running', notices: [], transcript_version: 1, todos: [{ content: 'Do it', status: 'in_progress' }, { content: 'Done', status: 'completed' }], usage: fixture('status_usage').states[0].usage }];
    await app.poll(); await app.click('inspector-toggle');
    expect(app.get('inspector').hidden).toBe(false);
    const meta = text('inspector-meta');
    for (const expected of ['qwen-remote', 'Prompt120 tokens', 'Output30 tokens', 'Cached83%', '42.5 tok/s']) expect(meta).toContain(expected);
    expect(text('inspector-steps-count')).toBe('1/2');
    expect(text('inspector-activity')).toContain('a.rs:3-9');
    expect(app.get('inspector-badge').textContent).toBe('2');
    const target = app.get('messages').querySelector('article[data-seq="3"]'); target.scrollIntoView = jest.fn();
    app.get('inspector-activity').querySelector('button').click();
    expect(target.scrollIntoView).toHaveBeenCalled();
    app.get('messages').querySelector('article[data-seq="3"]').scrollIntoView = undefined;
    app.get('inspector-activity').querySelector('button').click();
    await app.click('inspector-close'); expect(app.get('inspector').hidden).toBe(true);
  });
  test('empty and null usage render without errors; plan mode is listed', async () => {
    await ready(); await app.click('plan-toggle');
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: [], usage: { prompt_tokens: null, completion_tokens: null, cached_tokens: null, tok_per_sec: null } }];
    await app.poll(); await app.click('inspector-toggle');
    expect(text('inspector-meta')).toContain('Plan (read-only)');
    expect(text('inspector-meta')).not.toContain('Prompt');
    expect(text('inspector-activity')).toContain('No tool activity');
    expect(app.get('plan-banner').hidden).toBe(false);
    await app.click('execute-plan'); expect(app.get('plan-banner').hidden).toBe(true);
  });
  test('research that runs commands reads as shell, with its operation and first text detail', async () => {
    await ready();
    const call = (name, args) => ({ id: name, type: 'function', function: { name, arguments: args && JSON.stringify(args) } });
    app.messages.get('one').push(entry(3, 'assistant', '', true, { tool_calls: [
      call('research', { request: { operation: 'verify', criterion: 7, command: '  cargo test  ' } }),
      call('research', { request: { operation: 'recall', key: 42 } }),
      call('research', { request: {} }),
      call('research', { request: 'flat', query: 'top level' }),
      call('write_file', { path: 'out.rs' }),
      call('subagent', { description: 'Explore' }),
      call('read_file', { path: 'a.rs', start_line: 5 }),
      call('list_files'),
      { id: 'n', type: 'function', function: { name: 'search', arguments: 'null' } },
    ] }));
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: [], transcript_version: 3 }];
    await app.poll(); await app.click('inspector-toggle');
    const rows = [...app.get('inspector-activity').querySelectorAll('button')].reverse()
      .map(b => [b.querySelector('.tool-verb').dataset.kind, b.querySelector('.tool-verb').textContent, b.querySelector('.tool-target').textContent]);
    expect(rows).toEqual([
      ['shell', 'research', 'verify · cargo test'], ['read', 'research', 'recall'], ['read', 'research', '?'],
      ['read', 'research', 'top level'], ['write', 'write', 'out.rs'], ['agent', 'agent', 'Explore'],
      ['read', 'read', 'a.rs:5'], ['read', 'list', 'list_files'], ['read', 'search', 'search'],
    ]);
    expect([...app.get('messages').querySelectorAll('.tool-pill')][0].textContent).toBe('researchverify · cargo test');
  });
  test('saved steps show when the run reports none, and a chat still loading shows none of the last chat\'s folder', async () => {
    await ready({ chats: [chat('one', 'First chat', { folder: 'pkg' }), chat('two', 'Second chat', { folder: 'lib' })] });
    app.details.get('one').todos = [{ content: 'Saved step', status: 'completed' }, { content: 'Next', status: 'pending' }];
    await app.open(); await app.click('inspector-toggle');
    expect(app.get('inspector-steps-card').hidden).toBe(false);
    expect(text('inspector-steps-count')).toBe('1/2');
    expect(text('inspector-steps')).toBe('Saved stepNext');
    expect(text('inspector-meta')).toContain('Folderpkg');
    const pending = deferred(); app.override(c => c.path === '/api/sessions/two', () => pending.promise);
    await app.open('two');
    expect(text('inspector-meta')).toContain('Folderworkspace root');
    pending.resolve(response(app.details.get('two'))); await app.flush();
    expect(text('inspector-meta')).toContain('Folderlib');
  });
  test('a host without profiles asks for the default catalog and shows the profile as a dash', async () => {
    app = await boot({ chats: [], overrides: [{ match: c => c.path === '/api/profiles', handle: () => response({ default_profile: null, profiles: [] }) }] });
    await app.login();
    expect([...app.calls.findLast(c => c.path === '/api/models').query.keys()]).toEqual([]);
    expect(app.get('model').value).toBe('qwen3');
    await app.click('inspector-toggle');
    expect(text('inspector-meta')).toContain('Profile—');
  });
});

describe('a chat started read-only', () => {
  const open = async () => {
    app = await boot({ chats: [chat(), chat('two', 'Second chat')], status: { approval_ceiling: 'trust' } });
    app.details.get('one').approval_locked = true;
    await app.login(); await app.open('two'); await app.change('approval-mode', 'trust'); await app.open();
  };
  test('shows and sends read-only, and the person\'s own choice returns in an unlocked chat', async () => {
    await open();
    const select = app.get('approval-mode');
    expect([select.value, select.disabled]).toEqual(['read-only', true]);
    expect(select.title).toContain('--approval read-only');
    expect(text('undo')).toBe('Undo last turn (read-only)');
    route('/api/run', { session: 'one' }, 202, 'POST');
    await app.type('prompt', 'look only'); await app.submit('composer');
    expect(post('/api/run').approval).toBe('read-only');
    expect([select.value, select.disabled]).toEqual(['read-only', true]);
    await app.open('two');
    expect([select.value, select.disabled, select.title]).toEqual(['trust', false, '']);
    expect(text('undo')).toBe('Undo last turn and restore files');
  });
  test('a choice the host no longer allows comes back as the most it allows after a locked chat', async () => {
    await open();
    app.state.approval_ceiling = 'ask'; await app.poll();
    const select = app.get('approval-mode');
    expect(select.querySelector('option[value="trust"]').disabled).toBe(true);
    await app.open('two');
    expect(select.value).toBe('ask');
    expect(select.disabled).toBe(false);
    expect(select.title).toContain('caps permissions at ask');
  });
});

describe('plan mode and attachments', () => {
  test('a run carries plan_mode and the chosen attachments', async () => {
    await ready();
    route('/api/run', { session: 'one' }, 202, 'POST');
    route('/api/files', fixture('files'));
    await app.click('plan-toggle'); await app.click('attach-open');
    expect(app.calls.find(c => c.path === '/api/files').query.get('path')).toBe('');
    expect(app.get('file-dialog').open).toBe(true);
    const buttons = () => [...app.get('file-list').querySelectorAll('button')];
    expect(buttons().map(b => b.textContent)).toEqual(['util/', 'lib.rs14 B', 'main.rs13 B']);
    buttons()[1].click(); await app.flush();
    expect(buttons()[1].getAttribute('aria-pressed')).toBe('true');
    expect(text('attachments')).toContain('src/lib.rs');
    buttons()[1].click(); await app.flush();
    expect(app.get('attachments').hidden).toBe(true);
    buttons()[1].click(); await app.flush();
    await app.click('file-close');
    await app.type('prompt', 'with files'); await app.submit('composer');
    expect(post('/api/run')).toMatchObject({ plan_mode: true, attachments: ['src/lib.rs'] });
    expect(app.get('attachments').hidden).toBe(true);
  });
  test('a chat opens in the plan mode saved with it, and every run says which mode it wants', async () => {
    app = await boot(); await app.login();
    route('/api/sessions/one', { ...fixture('session'), plan_mode: true });
    route('/api/run', { session: 'one' }, 202, 'POST');
    await app.open();
    expect(app.get('plan-toggle').getAttribute('aria-pressed')).toBe('true');
    await app.type('prompt', 'next step'); await app.submit('composer');
    expect(post('/api/run').plan_mode).toBe(true);
    expect(app.get('plan-toggle').getAttribute('aria-pressed')).toBe('true');
    await app.click('plan-toggle');
    await app.type('prompt', 'now build it'); await app.submit('composer');
    expect(post('/api/run').plan_mode).toBe(false);
    await app.click('new');
    expect(app.get('plan-toggle').getAttribute('aria-pressed')).toBe('false');
  });
  test('the toggle is saved with the chat, the last choice last, and not for a new chat', async () => {
    await ready();
    const saves = () => app.posts('/api/sessions/one').map(c => c.body);
    app.get('plan-toggle').click(); app.get('plan-toggle').click(); await app.click('plan-toggle');
    expect(saves().at(-1)).toEqual({ action: 'plan_mode', on: true });
    expect(app.details.get('one').plan_mode).toBe(true);
    await app.click('execute-plan');
    expect(app.details.get('one').plan_mode).toBe(false);
    const count = saves().length;
    await app.click('new'); await app.click('plan-toggle');
    expect(app.get('plan-toggle').getAttribute('aria-pressed')).toBe('true');
    expect(saves()).toHaveLength(count);
  });
  test('a toggle while the chat runs is saved when the run is over', async () => {
    await ready();
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'running', transcript_version: 1 }]; await app.poll();
    await app.click('plan-toggle');
    expect(app.posts('/api/sessions/one')).toHaveLength(0);
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', transcript_version: 2 }];
    await app.poll();
    expect(app.posts('/api/sessions/one').map(c => c.body)).toEqual([{ action: 'plan_mode', on: true }]);
    await app.poll();
    expect(app.posts('/api/sessions/one')).toHaveLength(1);
  });
  test('a save the host refuses is tried again, then said', async () => {
    await ready();
    route('/api/sessions/one', { error: 'Pause this chat' }, 409, 'POST');
    await app.click('plan-toggle');
    expect(app.get('error').hidden).toBe(true);
    for (let i = 0; i < 8; i++) await app.poll();
    expect(text('error')).toContain('Plan mode was not saved: Pause this chat');
    expect(app.posts('/api/sessions/one')).toHaveLength(5);
    expect(app.get('plan-toggle').getAttribute('aria-pressed')).toBe('true');
    // Not this connection's to say any more.
    const answer = deferred();
    app.override(c => c.path === '/api/sessions/one' && c.method === 'POST', () => answer.promise);
    await app.click('plan-toggle'); await app.click('disconnect');
    answer.resolve(response({ error: 'late' }, 409)); await app.flush();
    expect(app.get('error').hidden).toBe(true);
  });
  test('auto-execute plan leaves plan mode and posts auto_execute with optional instructions', async () => {
    await ready();
    route('/api/run', { session: 'one' }, 202, 'POST');
    await app.click('plan-toggle');
    await app.click('auto-execute-plan');
    expect(app.get('plan-banner').hidden).toBe(true);
    expect(post('/api/run')).toMatchObject({
      auto_execute: true,
      operation: { action: 'message', prompt: 'Execute the approved plan cleanly and verify your changes.' },
    });
    expect(post('/api/run').plan_mode).toBe(false);
    await app.click('plan-toggle');
    await app.type('prompt', 'focus on tests');
    await app.click('auto-execute-plan');
    expect(post('/api/run')).toMatchObject({
      auto_execute: true,
      operation: { action: 'message', prompt: expect.stringContaining('focus on tests') },
    });
  });
  test('browsing folders goes down and up, scoped to the chat folder; chips can be removed', async () => {
    await ready({ chats: [chat('one', 'First chat', { folder: 'pkg' })] });
    route('/api/files', { ...fixture('files'), path: '' });
    await app.click('attach-open');
    expect(app.calls.findLast(c => c.path === '/api/files').query.get('workspace')).toBe('pkg');
    expect(app.get('file-up').disabled).toBe(true);
    app.override(c => c.path === '/api/files', () => response({ ...fixture('files'), path: 'util' }));
    app.get('file-list').querySelector('button').click(); await app.flush();
    expect(app.calls.findLast(c => c.path === '/api/files').query.get('path')).toBe('util');
    expect(app.get('file-up').disabled).toBe(false);
    app.override(c => c.path === '/api/files', () => response({ path: '', entries: [{ name: 'x.txt', kind: 'file', size: 5 }] }));
    await app.click('file-up');
    app.get('file-list').querySelector('button').click(); await app.flush();
    app.get('attachments').querySelector('button').click();
    expect(app.get('attachments').hidden).toBe(true);
    app.override(c => c.path === '/api/files', () => response({ path: '', entries: [] }));
    await app.click('file-up'); await app.click('attach-open');
    expect(text('file-list')).toContain('No files');
  });
  test('errors and stale answers: a refused path is shown, a closed dialog ignores late listings', async () => {
    await ready(); const late = deferred();
    route('/api/files', { error: 'That path is hidden' }, 403); await app.click('attach-open');
    expect(text('error')).toContain('hidden');
    app.override(c => c.path === '/api/files', () => late.promise);
    await app.click('attach-open'); await app.click('file-close');
    late.resolve(response(fixture('files'))); await app.flush();
    expect(app.get('file-dialog').open).toBe(false);
    app.get('file-dialog').dispatchEvent(new Event('cancel'));
    const gone = deferred(); app.override(c => c.path === '/api/files', () => gone.promise);
    await app.click('attach-open'); await app.click('file-close'); gone.reject(new Error('late')); await app.flush();
  });
  test('attachments are dropped when another chat opens', async () => {
    await ready({ chats: [chat(), chat('two', 'Second chat')] }); route('/api/files', fixture('files'));
    await app.click('attach-open'); app.get('file-list').querySelectorAll('button')[1].click(); await app.flush();
    await app.open('two'); expect(app.get('attachments').hidden).toBe(true);
  });
  test('a cut-short listing says so; sizes read in MB, and a file of unknown size offers Attach', async () => {
    await ready();
    route('/api/files', { path: '', entries: [{ name: 'big.bin', kind: 'file', size: 3 * 1048576 }, { name: 'pipe', kind: 'file', size: null }], truncated: true });
    await app.click('attach-open');
    expect([...app.get('file-list').querySelectorAll('button')].map(b => b.textContent)).toEqual(['big.bin3.0 MB', 'pipeAttach']);
    expect(text('file-list')).toContain('This list was cut short; not every entry is shown.');
  });
});

describe('undo and its confirmation', () => {
  const undo = async () => { await app.click('undo'); await app.submit('manage-form'); };
  test('asks first, lists the files, and resends with confirm only when confirmed', async () => {
    await ready();
    let tries = 0;
    app.override(c => c.path === '/api/sessions/one' && c.method === 'POST', c => { tries++; return c.body.confirm ? response(fixture('undo')) : response(fixture('undo_confirmation'), 409); });
    await undo();
    expect(app.posts('/api/sessions/one')[0].body).toEqual({ action: 'undo', expected_tip: 2, turns: 1, restore_files: true });
    expect(tries).toBe(1);
    expect(app.get('manage-dialog').open).toBe(true);
    expect(app.get('dialog-files').hidden).toBe(false);
    expect([...app.get('dialog-files').children].map(n => n.textContent)).toEqual(fixture('undo_confirmation').files);
    expect(text('dialog-confirm')).toBe('Restore these files');
    expect(app.get('error').hidden).toBe(true);
    await app.submit('manage-form');
    expect(app.posts('/api/sessions/one')[1].body).toEqual({ action: 'undo', expected_tip: 2, turns: 1, restore_files: true, confirm: true });
    expect(text('toast')).toBe('Undid 1 turn(s); restored 1 file(s).');
  });
  test('declining the list sends nothing more, and a fresh dialog starts unconfirmed', async () => {
    await ready();
    route('/api/sessions/one', fixture('undo_confirmation'), 409, 'POST');
    await undo(); await app.click('dialog-cancel');
    expect(app.posts('/api/sessions/one')).toHaveLength(1);
    await undo();
    expect(app.posts('/api/sessions/one')[1].body.confirm).toBeUndefined();
  });
  test('a long list is cut off, and other failures are plain errors', async () => {
    await ready();
    const files = Array.from({ length: 60 }, (_, i) => `f${i}.rs`);
    route('/api/sessions/one', { error: 'confirm', needs_confirmation: true, files }, 409, 'POST');
    await undo();
    expect(app.get('dialog-files').children).toHaveLength(51);
    expect(app.get('dialog-files').lastChild.textContent).toBe('…and 10 more');
    await app.click('dialog-cancel');
    route('/api/sessions/one', { error: 'Restoring files is not allowed by this host' }, 403, 'POST');
    await undo();
    expect(app.get('manage-dialog').open).toBe(false);
    expect(text('error')).toContain('not allowed by this host');
    route('/api/sessions/one', { error: 'confirm', needs_confirmation: true, files: ['a'] }, 409, 'POST');
    await app.click('rewind'); await app.submit('manage-form');
    // A rewind that restores files is confirmed as an undo is.
    expect(text('dialog-description')).toBe('Rewinding this turn will restore or delete 1 file(s) in the workspace:');
    expect(app.get('keep-files-option').hidden).toBe(true);
    await app.submit('manage-form');
    expect(post('/api/sessions/one')).toEqual({ action: 'rewind', expected_tip: 2, restore_files: true, confirm: true });
  });
  test.each([['host', { status: { approval_locked: true } }], ['chat', {}]])('a read-only %s undoes the turn without asking to restore files', async (scope, options) => {
    await ready(options);
    if (scope === 'chat') { app.details.get('one').approval_locked = true; await app.open(); }
    expect(text('undo')).toBe('Undo last turn (read-only)');
    expect(text('rewind')).toBe('Rewind last turn (read-only)');
    await app.click('rewind');
    expect(app.get('keep-files-option').hidden).toBe(true);
    await app.click('dialog-cancel');
    await app.click('undo');
    expect(text('dialog-title')).toBe('Undo the last turn?');
    expect(text('dialog-description')).toContain('Read-only: files will not be restored.');
    route('/api/sessions/one', { ...fixture('undo'), restored: [] }, 200, 'POST');
    await app.submit('manage-form');
    expect(post('/api/sessions/one')).toEqual({ action: 'undo', expected_tip: 2, turns: 1, restore_files: false });
    expect(text('toast')).toBe('Undid 1 turn(s); no files restored.');
  });
});

const models = () => ({ ...fixture('models'), models: [...fixture('models').models, { id: 'qwen3-small', context_window: null }] });
describe('settings dialog', () => {
  const open = async (chatOverrides = [{ key: 'stream', value: 'false' }]) => {
    await ready(); app.details.get('one').overrides = chatOverrides; app.details.get('one').model = 'qwen3'; app.details.get('one').profile = 'local';
    await app.poll(); route('/api/models', models());
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: [], transcript_version: 9 }]; await app.poll();
    await app.click('settings-open');
  };
  test('lists the session profile catalog and chooses a model through set_overrides', async () => {
    await open();
    expect(app.calls.findLast(c => c.path === '/api/models').query.get('session')).toBe('one');
    const cards = [...app.get('models-list').querySelectorAll('.card')];
    expect(cards[0].textContent).toContain('32.8k context');
    expect(cards[0].querySelector('button').disabled).toBe(true);
    expect(text('models-meta')).toContain('active model qwen3');
    route('/api/sessions/one', {}, 200, 'POST');
    cards[1].querySelector('button').click(); await app.flush();
    expect(post('/api/sessions/one')).toEqual({ action: 'set_overrides', model: 'qwen3-small' });
    expect(text('settings-status')).toContain('qwen3-small');
    expect(text('overrides-list')).toContain('stream = false');
  });
  test('sets, removes and clears overrides; the host refusing a key is shown', async () => {
    await open(); route('/api/sessions/one', {}, 200, 'POST');
    await app.type('ovr-set', 'temperature=0.2'); await app.submit('overrides-form');
    expect(post('/api/sessions/one')).toEqual({ action: 'set_overrides', set: ['temperature=0.2'] });
    expect(app.get('ovr-set').value).toBe('');
    await app.submit('overrides-form'); expect(app.posts('/api/sessions/one')).toHaveLength(1);
    app.get('overrides-list').querySelector('button').click(); await app.flush();
    expect(post('/api/sessions/one')).toEqual({ action: 'set_overrides', unset: ['stream'] });
    await app.click('overrides-clear');
    expect(post('/api/sessions/one')).toEqual({ action: 'set_overrides', clear: true });
    route('/api/sessions/one', { error: 'base_url is endpoint-bound' }, 400, 'POST');
    await app.type('ovr-set', 'base_url=http://x'); await app.submit('overrides-form');
    expect(text('error')).toContain('base_url');
    expect(app.posts('/api/sessions/one').at(-1).body.set).toEqual(['base_url=http://x']);
    // A refused setting stays in the field to be corrected.
    expect(app.get('ovr-set').value).toBe('base_url=http://x');
  });
  test('no overrides is said plainly', async () => {
    await open([]);
    expect(text('overrides-list')).toContain('No overrides');
  });
  test('switch profile takes the profile whole; escalate reports cleared overrides', async () => {
    await open(); route('/api/sessions/one', fixture('session'), 200, 'POST');
    await app.change('settings-profile', 'other'); await app.click('switch-profile');
    expect(post('/api/sessions/one')).toEqual({ action: 'switch_profile', profile: 'other' });
    expect(text('settings-status')).toContain('cleared');
    route('/api/sessions/one', fixture('escalate'), 200, 'POST'); await app.click('escalate-btn');
    expect(post('/api/sessions/one')).toEqual({ action: 'escalate' });
    expect(text('toast')).toBe(`Escalated to ${fixture('escalate').profile} (${fixture('escalate').model}); this chat's overrides were cleared.`);
    route('/api/sessions/one', { ...fixture('escalate'), overrides_cleared: false }, 200, 'POST'); await app.click('escalate-btn');
    expect(app.get('toast').lastElementChild.textContent).toBe(`Escalated to ${fixture('escalate').profile} (${fixture('escalate').model}).`);
    route('/api/sessions/one', { error: 'Nothing to escalate to' }, 409, 'POST'); await app.click('escalate-btn');
    expect(text('error')).toContain('Nothing to escalate to');
    route('/api/sessions/one', { error: 'Unknown profile' }, 404, 'POST'); await app.click('switch-profile');
    expect(text('error')).toContain('Unknown profile');
  });
  test('without a chat only the catalog shows; failures and empty catalogs are handled', async () => {
    app = await boot({ chats: [] }); await app.login();
    route('/api/models', fixture('models')); await app.click('settings-open');
    expect(app.calls.findLast(c => c.path === '/api/models').query.has('session')).toBe(false);
    expect(app.get('session-settings').hidden).toBe(true);
    expect(app.get('models-list').querySelector('button')).toBeNull();
    expect(text('models-meta')).toContain('open a chat');
    route('/api/models', { profile: 'local', models: [] }); await app.click('settings-open');
    expect(text('models-list')).toContain('no models');
    route('/api/models', { error: 'Profile unreachable' }, 502); await app.click('settings-open');
    expect(text('error')).toContain('unreachable');
    await app.click('settings-close'); expect(app.get('settings-dialog').open).toBe(false);
    await app.click('escalate-btn'); expect(text('toast')).toContain('Open a chat');
  });
  test('a late catalog from a closed dialog is ignored', async () => {
    await ready(); const late = deferred();
    app.override(c => c.path === '/api/models', () => late.promise);
    await app.click('settings-open');
    app.override(c => c.path === '/api/models', () => response(fixture('models')));
    await app.click('settings-open');
    late.resolve(response({ profile: 'stale', models: [] })); await app.flush();
    expect(text('models-meta')).not.toContain('stale');
  });
  test('a model chosen while the chat is still loading is sent, and the catalog says the active model is not known yet', async () => {
    await ready({ chats: [chat(), chat('two', 'Second chat')] });
    const pending = deferred(); app.override(c => c.path === '/api/sessions/two' && c.method === 'GET', () => pending.promise);
    await app.open('two');
    route('/api/sessions/two', {}, 200, 'POST'); await app.change('model', 'qwen3');
    expect(post('/api/sessions/two')).toEqual({ action: 'set_overrides', model: 'qwen3' });
    expect(text('toast')).toBe('Model switched to qwen3.');
    await app.click('settings-open');
    expect(text('models-meta')).toBe('Profile local · active model …');
    pending.resolve(response(app.details.get('two'))); await app.flush();
    expect(text('title')).toBe('Second chat');
  });
  test('escalating from the palette with the dialog closed reloads nothing in it, nor a chat left meanwhile', async () => {
    await ready(); const pending = deferred();
    app.override(c => c.path === '/api/sessions/one' && c.method === 'POST', () => pending.promise);
    await command('/escalate');
    expect(post('/api/sessions/one')).toEqual({ action: 'escalate' });
    await app.click('new');
    const reads = () => app.calls.filter(c => c.path.startsWith('/api/sessions/one') && c.method === 'GET').length, before = reads();
    pending.resolve(response(fixture('escalate'))); await app.flush();
    expect(reads()).toBe(before);
    expect(text('title')).toBe('New conversation');
    expect(text('toast')).toContain(`Escalated to ${fixture('escalate').profile}`);
  });
  test('a change that finishes after the dialog closed does not reload the roles', async () => {
    await open(); const pending = deferred();
    app.override(c => c.path === '/api/sessions/one' && c.method === 'POST', () => pending.promise);
    await app.click('overrides-clear'); await app.click('settings-close');
    const loads = () => app.calls.filter(c => c.path === '/api/sessions/one/routing').length, before = loads();
    pending.resolve(response(fixture('session'))); await app.flush();
    expect(loads()).toBe(before);
    expect(text('settings-status')).toBe('Session overrides cleared.');
  });
});

describe('composer model list', () => {
  test('drops repeats and blanks, and falls back to the profile model, or to nothing, when the catalog is empty or offline', async () => {
    app = await boot({ chats: [], overrides: [{ match: c => c.path === '/api/profiles', handle: () => response({ default_profile: 'local', profiles: [{ name: 'local', model: 'fixture' }, { name: 'bare', model: '' }] }) }] });
    route('/api/models', { profile: 'local', models: [{ id: 'a' }, { id: 'a' }, { id: '' }, { id: 'b' }] });
    await app.login();
    const options = () => [...app.get('model').options].map(o => o.value);
    expect(options()).toEqual(['fixture', 'a', 'b']);
    route('/api/models', { profile: 'local', models: [] }); await app.change('profile', 'local');
    expect(options()).toEqual(['fixture']);
    expect(app.get('model').value).toBe('fixture');
    await app.change('profile', 'bare'); expect(options()).toEqual([]);
    route('/api/models', { error: 'offline' }, 502); await app.change('profile', 'bare'); expect(options()).toEqual([]);
  });
  test('a new chat shows the model it will run', async () => {
    app = await boot({ chats: [], overrides: [{ match: c => c.path === '/api/profiles', handle: () => response({ default_profile: 'local', profiles: [{ name: 'local', model: 'unlisted' }, { name: 'bare', model: '' }] }) }] });
    route('/api/models', { profile: 'local', models: [{ id: 'a' }, { id: 'b' }] });
    route('/api/run', { error: 'stopped here' }, 500, 'POST');
    await app.login();
    expect([...app.get('profile').options].map(o => o.text)).toEqual(['local', 'bare']);
    const sent = async () => { await app.type('prompt', 'hello'); await app.submit('composer'); return post('/api/run').model; };
    expect(app.get('model').value).toBe('unlisted');
    expect(await sent()).toBeUndefined();
    await app.change('profile', 'bare');
    expect(app.get('model').value).toBe('a');
    expect(await sent()).toBe('a');
  });
});

// The recorded memory is a finding with no evidence; these variants differ only in the stored fields.
const [recorded] = fixture('memories').memories;
const richMemories = () => ({ memories: [
  { ...recorded, stale: false, key: 'test-runner', text: 'Tests run with cargo test.', pinned: true, evidence: 'command', confidence: 0.92 },
  { ...recorded, stale: false, key: 'style', kind: 'preference', text: 'Prefer small commits.', evidence: 'user', confidence: 0.5 },
] });

describe('memory dialog', () => {
  test('a stale lead is marked and keeps its stored kind', async () => {
    await ready(); route('/api/memories', { memories: [{ ...recorded, stale: true }] }); await app.click('memory-open');
    const card = app.get('memory-list').querySelector('.card');
    expect(card.classList.contains('stale')).toBe(true);
    expect([...card.querySelectorAll('.tag')].map(t => [t.textContent, t.getAttribute('data-tone')])).toEqual([['finding', 'accent'], ['stale', 'rose'], ['40%', null]]);
  });
  test('a plain listing marks a stale note, and a note without evidence shows no evidence tag', async () => {
    await ready(); route('/api/memories', fixture('memories')); await app.click('memory-open');
    const tags = [...app.get('memory-list').querySelectorAll('.tag')].map(t => t.textContent);
    expect(tags).toEqual(['finding', 'stale', '40%']);
    expect(text('memory-list')).not.toContain('null');
  });
  test('lists only real kinds with their tones, pinned and evidence', async () => {
    await ready(); route('/api/memories', richMemories());
    await app.click('memory-open');
    const cards = [...app.get('memory-list').querySelectorAll('.card')];
    const tags = card => [...card.querySelectorAll('.tag')].map(t => [t.textContent, t.getAttribute('data-tone')]);
    expect(tags(cards[0])).toEqual([['finding', 'accent'], ['pinned', 'amber'], ['command', null], ['92%', null]]);
    expect(tags(cards[1])).toEqual([['preference', 'violet'], ['user', null], ['50%', null]]);
    expect(cards[0].textContent).toContain('Tests run with cargo test.');
    expect(text('memory-meta')).toBe('2 project memories');
    expect(app.get('memory-list').textContent).not.toMatch(/fact|convention|pitfall|rev #/);
    expect(app.calls.findLast(c => c.path === '/api/memories').query.has('scope')).toBe(false);
  });
  test('searches, pins, unpins, and forgets only after a second explicit click', async () => {
    await ready(); route('/api/memories', richMemories()); route('/api/memories', fixture('memories_post').pin, 200, 'POST');
    await app.click('memory-open');
    await app.type('memory-search', 'cargo'); await jest.advanceTimersByTimeAsync(250);
    expect(app.calls.findLast(c => c.path === '/api/memories' && c.method === 'GET').query.get('query')).toBe('cargo');
    await app.type('memory-search', ''); await jest.advanceTimersByTimeAsync(250);
    const buttons = i => [...app.get('memory-list').querySelectorAll('.card')[i].querySelectorAll('button')];
    buttons(0)[0].click(); await app.flush();
    expect(post('/api/memories')).toEqual({ action: 'unpin', key: 'test-runner' });
    buttons(1)[0].click(); await app.flush();
    expect(post('/api/memories')).toEqual({ action: 'pin', key: 'style' });
    buttons(1)[1].click(); await app.flush();
    expect(app.posts('/api/memories')).toHaveLength(2);
    expect(buttons(1)[1].textContent).toBe('Confirm forget');
    buttons(1)[1].click(); await app.flush();
    expect(post('/api/memories')).toEqual({ action: 'forget', key: 'style' });
  });
  test('typing searches once after a pause, and only the newest answer is shown', async () => {
    await ready(); route('/api/memories', richMemories());
    await app.click('memory-open');
    const searches = () => app.calls.filter(c => c.path === '/api/memories' && c.method === 'GET' && c.query.has('query'));
    for (const word of ['c', 'ca', 'car']) await app.type('memory-search', word);
    await jest.advanceTimersByTimeAsync(249); expect(searches()).toHaveLength(0);
    await jest.advanceTimersByTimeAsync(1); expect(searches().map(c => c.query.get('query'))).toEqual(['car']);
    // An older answer that arrives after a newer one is dropped.
    const slow = deferred(), fast = richMemories().memories[1];
    app.override(c => c.path === '/api/memories' && c.method === 'GET' && c.query.get('query') === 'slow', () => slow.promise);
    app.override(c => c.path === '/api/memories' && c.method === 'GET' && c.query.get('query') === 'fast', () => response({ memories: [fast] }));
    await app.type('memory-search', 'slow'); await jest.advanceTimersByTimeAsync(250);
    await app.type('memory-search', 'fast'); await jest.advanceTimersByTimeAsync(250);
    expect(text('memory-meta')).toBe('1 project memory match');
    slow.resolve(response(richMemories())); await app.flush();
    expect(text('memory-meta')).toBe('1 project memory match');
    expect(app.get('memory-list').querySelectorAll('.card')).toHaveLength(1);
  });
  test('a forget that went through is not still armed when the same key is listed again, and the dialogs arm their own', async () => {
    await ready();
    const same = { ...richMemories().memories[1], key: 'schedule-1' };
    route('/api/memories', { memories: [same] }); route('/api/memories', { forgotten: true }, 200, 'POST');
    route('/api/schedules', fixture('schedules')); route('/api/schedules/schedule-1', {}, 200, 'POST');
    await app.click('memory-open');
    const forget = () => app.get('memory-list').querySelectorAll('button')[1];
    forget().click(); await app.flush(); expect(forget().textContent).toBe('Confirm forget');
    forget().click(); await app.flush();
    expect(post('/api/memories')).toEqual({ action: 'forget', key: 'schedule-1' });
    expect(forget().textContent).toBe('Forget');
    // Arming a schedule's delete does not arm a memory that shares its name.
    await app.click('schedules-open');
    app.get('schedules-list').querySelectorAll('.card')[0].querySelectorAll('button')[1].click(); await app.flush();
    await app.type('memory-search', 'x'); await jest.advanceTimersByTimeAsync(250);
    expect(forget().textContent).toBe('Forget');
  });
  test('consolidate reports the counts; failures and empties are shown; folder scopes the calls', async () => {
    await ready({ chats: [chat('one', 'First chat', { folder: 'pkg' })] });
    route('/api/memories', { memories: [] });
    await app.click('memory-open');
    expect(text('memory-list')).toContain('No memories');
    expect(app.calls.findLast(c => c.path === '/api/memories').query.get('workspace')).toBe('pkg');
    route('/api/memories', { report: fixture('memories_post').consolidate.report }, 200, 'POST'); await app.click('memory-consolidate');
    expect(post('/api/memories')).toEqual({ action: 'consolidate', workspace: 'pkg' });
    expect(text('memory-status')).toBe('Checked 1 note. Nothing to remove.\nKept 1 stale: 1 pinned or protected. To remove them sooner, use Remove stale notes, or Forget for one.');
    route('/api/memories', { error: 'Memory changes are not allowed' }, 403, 'POST'); await app.click('memory-consolidate');
    expect(text('memory-status')).toContain('not allowed');
    route('/api/memories', { error: 'boom' }, 500); await app.click('memory-open');
    expect(text('error')).toContain('boom');
    route('/api/memories', { memories: [richMemories().memories[1]] }); await app.type('memory-search', 'x'); await jest.advanceTimersByTimeAsync(250);
    expect(text('memory-meta')).toBe('1 project memory match');
    await app.click('memory-close');
  });
  test('consolidate shows it is running, then what it removed and why stale notes stayed', async () => {
    await ready(); route('/api/memories', richMemories()); await app.click('memory-open');
    const trigger = app.get('memory-consolidate'), result = app.get('memory-status'), running = deferred();
    app.override(c => c.path === '/api/memories' && c.method === 'POST', () => running.promise);
    await app.click('memory-consolidate');
    expect([trigger.disabled, trigger.textContent, result.hidden]).toEqual([true, 'Consolidating…', true]);
    running.resolve(response({ report: {
      ...fixture('memories_post').consolidate.report, scanned: 61, merged_duplicates: 1, pruned_stale: 2, pruned_capacity: 3,
      kept_stale_changed: 28, kept_stale_unverifiable: 4, kept_stale_protected: 1,
    } })); await app.flush();
    expect([trigger.disabled, trigger.textContent, result.hidden]).toEqual([false, 'Consolidate', false]);
    expect(result.textContent).toBe('Checked 61 notes. Removed 6: 1 merged into a near-duplicate, 2 expired, 3 over the project limit.\n'
      + "Kept 33 stale: 28 whose source changed less than 7 days ago, 4 that can't be checked (removed after 30 days unconfirmed), 1 pinned or protected. To remove them sooner, use Remove stale notes, or Forget for one.");
  });
  test('a failed consolidate says so inside the dialog, and the next success clears it; an older host reports no stale counts', async () => {
    await ready(); route('/api/memories', richMemories()); await app.click('memory-open');
    const trigger = app.get('memory-consolidate'), result = app.get('memory-status');
    route('/api/memories', { error: 'Memory changes are not allowed' }, 403, 'POST'); await app.click('memory-consolidate');
    expect(result.textContent).toContain('Could not consolidate: Memory changes are not allowed');
    expect([result.hidden, result.getAttribute('data-tone'), trigger.disabled]).toEqual([false, 'refused', false]);
    route('/api/memories', { report: { scanned: 2, merged_duplicates: 0, pruned_stale: 0, pruned_capacity: 0, preserved_pins: 1 } }, 200, 'POST');
    await app.click('memory-consolidate');
    expect(result.textContent).toBe('Checked 2 notes. Nothing to remove.');
    expect(result.hasAttribute('data-tone')).toBe(false);
    // Closed before the answer, the dialog cannot show it, so the page does.
    expect(app.get('error').hidden).toBe(true);
    const pending = deferred(); app.override(c => c.path === '/api/memories' && c.method === 'POST', () => pending.promise);
    await app.click('memory-consolidate'); await app.click('memory-close');
    pending.resolve(response({ error: 'The host went away' }, 502)); await app.flush();
    expect(text('error')).toContain('The host went away');
  });
  const staleList = removable_stale => ({ ...fixture('memories'), removable_stale });
  const removal = report => ({ report: { ...fixture('memories_post').remove_stale.report, kept_protected: 0, ...report } });
  test('remove stale notes asks first, runs alone, then says what went and why the rest stayed', async () => {
    await ready({ chats: [chat('one', 'First chat', { folder: 'pkg' })] }); route('/api/memories', staleList(5)); await app.click('memory-open');
    const remove = app.get('memory-remove-stale'), consolidate = app.get('memory-consolidate'), confirm = app.get('memory-confirm'), result = app.get('memory-status');
    expect([remove.disabled, confirm.hidden]).toEqual([false, true]);
    await app.click('memory-remove-stale');
    expect(confirm.hidden).toBe(false);
    expect(text('memory-confirm-text')).toBe("Remove 5 stale notes from this project? This can't be undone. Pinned notes and your corrections are kept.");
    expect(text('memory-confirm-remove')).toBe('Remove 5 notes');
    expect(document.activeElement).toBe(app.get('memory-confirm-cancel'));
    await app.click('memory-confirm-cancel');
    expect([confirm.hidden, document.activeElement]).toEqual([true, remove]);
    expect(app.posts('/api/memories')).toHaveLength(0);

    const pending = deferred();
    app.override(c => c.path === '/api/memories' && c.method === 'POST', () => pending.promise);
    await app.click('memory-remove-stale'); await app.click('memory-confirm-remove');
    expect(post('/api/memories')).toEqual({ action: 'remove_stale', confirmed: 5, workspace: 'pkg' });
    expect([remove.disabled, remove.textContent, consolidate.disabled, confirm.hidden]).toEqual([true, 'Removing…', true, true]);
    // A search meanwhile does not hand the buttons back.
    await app.type('memory-search', 'cargo'); await jest.advanceTimersByTimeAsync(250);
    expect([remove.disabled, consolidate.disabled]).toEqual([true, true]);
    route('/api/memories', staleList(0));
    pending.resolve(response(removal({ removed: 5, kept_unreadable: 2, kept_protected: 1, kept_changed: 1 }))); await app.flush();
    expect(result.textContent).toBe("Removed 5 stale notes.\nKept 4 stale: 2 whose source can't be read right now, which may be temporary, 1 pinned or protected, 1 edited or pinned in the meantime. Use Forget to remove one anyway.");
    expect([remove.disabled, remove.textContent, consolidate.disabled, document.activeElement]).toEqual([true, 'Remove stale notes', false, result]);
  });
  test('remove stale notes is off with nothing to remove, on an older host, and until the notes load', async () => {
    await ready(); const remove = app.get('memory-remove-stale');
    route('/api/memories', staleList(0)); await app.click('memory-open'); expect(remove.disabled).toBe(true);
    route('/api/memories', richMemories()); await app.click('memory-open'); expect(remove.disabled).toBe(true);
    route('/api/memories', staleList(1)); await app.click('memory-open'); expect(remove.disabled).toBe(false);
    await app.click('memory-remove-stale'); expect(text('memory-confirm-text')).toContain('Remove 1 stale note from');
    // The number asked about changed under the question, so it is withdrawn.
    route('/api/memories', staleList(3)); await app.type('memory-search', 'x'); await jest.advanceTimersByTimeAsync(250);
    expect([app.get('memory-confirm').hidden, remove.disabled]).toEqual([true, false]);
    route('/api/memories', { error: 'boom' }, 500); await app.click('memory-open'); expect(remove.disabled).toBe(true);
  });
  test('a failed removal is shown in the dialog and the list is read again', async () => {
    await ready(); route('/api/memories', staleList(1)); await app.click('memory-open');
    route('/api/memories', { error: '2 notes are stale now, not 1, so nothing was removed. Check the notes and try again' }, 409, 'POST');
    route('/api/memories', staleList(2));
    await app.click('memory-remove-stale'); await app.click('memory-confirm-remove');
    const result = app.get('memory-status');
    expect(result.textContent).toBe('Could not remove stale notes: 2 notes are stale now, not 1, so nothing was removed. Check the notes and try again');
    expect([result.hidden, result.getAttribute('data-tone'), app.get('memory-remove-stale').disabled]).toEqual([false, 'refused', false]);
    route('/api/memories', removal({}), 200, 'POST');
    await app.click('memory-remove-stale'); expect(text('memory-confirm-remove')).toBe('Remove 2 notes');
    await app.click('memory-confirm-remove');
    expect(result.textContent).toBe('Nothing to remove.'); expect(result.hasAttribute('data-tone')).toBe(false);
  });
  test('a failed forget click-through reports and an unknown kind has no tone', async () => {
    await ready();
    route('/api/memories', { memories: [{ ...richMemories().memories[1], kind: 'other' }] });
    await app.click('memory-open');
    expect(app.get('memory-list').querySelector('.tag').getAttribute('data-tone')).toBeNull();
    route('/api/memories', { error: 'Unknown memory' }, 404, 'POST');
    const buttons = () => [...app.get('memory-list').querySelectorAll('button')];
    buttons()[1].click(); await app.flush(); buttons()[1].click(); await app.flush();
    expect(text('error')).toContain('Unknown memory');
  });
  test('pin and forget carry the chat folder; consolidating at the workspace root sends no folder', async () => {
    await ready({ chats: [chat('one', 'First chat', { folder: 'pkg' }), chat('two', 'Root chat')] });
    route('/api/memories', richMemories()); route('/api/memories', {}, 200, 'POST');
    await app.click('memory-open');
    app.get('memory-list').querySelector('button').click(); await app.flush();
    expect(post('/api/memories')).toEqual({ action: 'unpin', key: 'test-runner', workspace: 'pkg' });
    await app.click('memory-close'); await app.open('two');
    route('/api/memories', { report: fixture('memories_post').consolidate.report }, 200, 'POST');
    await app.click('memory-open'); await app.click('memory-consolidate');
    expect(post('/api/memories')).toEqual({ action: 'consolidate' });
    expect(text('memory-status')).toContain('Checked 1 note.');
  });
});

describe('schedules dialog', () => {
  test('lists schedules with state, cadence, next run and last status; pause, resume, delete', async () => {
    await ready(); route('/api/schedules', fixture('schedules')); route('/api/schedules/schedule-1', fixture('schedules').schedules[0], 200, 'POST'); route('/api/schedules/schedule-2', { deleted: true }, 200, 'POST');
    await app.click('schedules-open');
    const cards = [...app.get('schedules-list').querySelectorAll('.card')];
    expect(cards[0].textContent).toContain('Run the tests');
    expect(cards[0].textContent).toContain('Every 1h');
    expect(cards[1].textContent).toContain('America/Chicago');
    expect(cards[0].textContent).not.toContain('last ');
    expect(cards[1].textContent).toContain('paused');
    // The access a schedule runs with is shown, so a resume is an informed one.
    expect(cards[0].textContent).toContain('access read-only');
    
    cards[0].querySelectorAll('button')[0].click(); await app.flush();
    expect(post('/api/schedules/schedule-1')).toEqual({ action: 'pause' });
    app.get('schedules-list').querySelectorAll('.card')[1].querySelectorAll('button')[0].click(); await app.flush();
    expect(post('/api/schedules/schedule-2')).toEqual({ action: 'resume' });
    const del = () => app.get('schedules-list').querySelectorAll('.card')[1].querySelectorAll('button')[1];
    del().click(); await app.flush(); expect(app.posts('/api/schedules/schedule-2')).toHaveLength(1);
    expect(del().textContent).toBe('Confirm delete');
    del().click(); await app.flush();
    expect(post('/api/schedules/schedule-2')).toEqual({ action: 'delete' });
  });
  test('creation carries one request id across a retry and a new one after success', async () => {
    await ready({ chats: [chat('one', 'First chat', { folder: 'pkg' })] }); route('/api/schedules', { schedules: [] });
    await app.click('schedules-open');
    expect(app.calls.findLast(c => c.path === '/api/schedules').query.get('workspace')).toBe('pkg');
    expect(text('schedules-list')).toContain('No schedules');
    await app.type('sched-cadence', ' every 2h '); await app.type('sched-prompt', ' check ');
    route('/api/schedules', { error: 'limit' }, 409, 'POST'); await app.submit('schedule-add-form');
    expect(text('error')).toContain('limit');
    route('/api/schedules', { id: 'new' }, 201, 'POST'); await app.submit('schedule-add-form');
    const [first, second] = app.posts('/api/schedules');
    expect(first.body.request_id).toBe(second.body.request_id);
    expect(second.body).toEqual({ request_id: first.body.request_id, workspace: 'pkg', cadence: 'every 2h', prompt: 'check' });
    expect(app.get('sched-cadence').value).toBe('');
    await app.type('sched-cadence', 'every 1d'); await app.type('sched-prompt', 'again'); await app.submit('schedule-add-form');
    expect(app.posts('/api/schedules')[2].body.request_id).not.toBe(first.body.request_id);
    expect(app.posts('/api/schedules')[2].body.profile).toBeUndefined();
  });
  test('editing the form after an attempt gets a new request id, since the host answers a reused id with another body as a conflict', async () => {
    await ready(); route('/api/schedules', { schedules: [] });
    await app.click('schedules-open');
    await app.type('sched-cadence', 'every 2h'); await app.type('sched-prompt', 'check');
    route('/api/schedules', { error: 'host is restarting' }, 503, 'POST'); await app.submit('schedule-add-form');
    await app.type('sched-prompt', 'check twice'); await app.submit('schedule-add-form');
    await app.change('sched-profile', 'other'); await app.submit('schedule-add-form');
    const ids = app.posts('/api/schedules').map(c => c.body.request_id);
    expect(new Set(ids).size).toBe(3);
  });
  test('load, action and delete failures are shown', async () => {
    await ready(); route('/api/schedules', { error: 'Schedules unavailable' }, 500);
    await app.click('schedules-open'); expect(text('error')).toContain('unavailable');
    route('/api/schedules', fixture('schedules')); await app.click('schedules-open');
    route('/api/schedules/schedule-1', { error: 'Changing schedules is not allowed' }, 403, 'POST');
    app.get('schedules-list').querySelector('button').click(); await app.flush();
    expect(text('error')).toContain('not allowed');
    const del = () => app.get('schedules-list').querySelectorAll('.card')[0].querySelectorAll('button')[1];
    del().click(); await app.flush(); route('/api/schedules', { error: 'gone' }, 500); del().click(); await app.flush();
    await app.click('schedules-close');
  });
});

describe('schedule statuses', () => {
  test('the last run status is shown with a tone', async () => {
    await ready();
    const [first] = fixture('schedules').schedules;
    route('/api/schedules', { schedules: [{ ...first, last_status: 'succeeded' }, { ...first, id: 'x', last_status: 'failed' }] });
    await app.click('schedules-open');
    const tags = [...app.get('schedules-list').querySelectorAll('.tag')].filter(t => t.textContent.startsWith('last')).map(t => [t.textContent, t.getAttribute('data-tone')]);
    expect(tags).toEqual([['last succeeded', 'green'], ['last failed', 'rose']]);
  });
  test('a completed schedule offers only delete, with no tone and no next run', async () => {
    await ready(); const [first] = fixture('schedules').schedules;
    route('/api/schedules', { schedules: [{ ...first, state: 'completed', next_due: null }] });
    await app.click('schedules-open');
    const card = app.get('schedules-list').querySelector('.card');
    expect([...card.querySelectorAll('button')].map(b => b.textContent)).toEqual(['Delete']);
    expect([card.querySelector('.tag').textContent, card.querySelector('.tag').getAttribute('data-tone')]).toEqual(['completed', null]);
    expect(card.textContent).not.toContain('next ');
  });
});

describe('doctor dialog', () => {
  test('shows each check with its status tone and refreshes', async () => {
    const [ok, second] = fixture('diagnostics').checks;
    await ready(); route('/api/diagnostics', { checks: [ok, { ...second, status: 'warn' }, { ...second, name: 'mcp server git', status: 'fail', detail: 'failed to start' }] });
    await app.click('doctor-open');
    const tones = [...app.get('doctor-body').querySelectorAll('.tag')].map(t => [t.textContent, t.getAttribute('data-tone')]);
    expect(tones).toEqual([['ok', 'green'], ['warn', 'amber'], ['fail', 'rose']]);
    expect(text('doctor-body')).toContain(`${ok.name}`);
    expect(text('doctor-body')).toContain('failed to start');
    route('/api/diagnostics', { checks: [] }); await app.click('doctor-refresh');
    expect(text('doctor-body')).toContain('no checks');
    route('/api/diagnostics', { error: 'doctor failed' }, 500); await app.click('doctor-refresh');
    expect(text('error')).toContain('doctor failed');
    await app.click('doctor-open'); await app.click('doctor-close');
    expect(app.get('doctor-dialog').open).toBe(false);
  });
});

describe('markdown', () => {
  const render = async content => {
    await ready(); app.messages.get('one').push(entry(3, 'assistant', content)); app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: [], transcript_version: 3 }];
    await app.poll(); return app.get('messages').querySelector('article[data-seq="3"] .prose');
  };
  test('renders blocks from text nodes only', async () => {
    const prose = await render('# Title\n\nA **bold** *em* ~~del~~ `code` line\nsecond\n\n---\n\n> quoted\n> more\n\n- a\n- b\n\n1. one\n2. two\n\n| h1 | h2 |\n|---|---|\n| c1 | c2 |\n\n```diff\n+add\n-del\n@@ hunk\n context\n```\n\n```\nplain\n```\n\n<img src=x onerror=alert(1)>');
    for (const selector of ['h1', 'strong', 'em', 'del', 'code', 'hr', 'blockquote', 'ul li', 'ol li', 'table th', 'table td', '.diff-add', '.diff-del', '.diff-hunk', '.code-block']) expect(prose.querySelector(selector)).not.toBeNull();
    expect(prose.querySelector('img')).toBeNull();
    expect(prose.textContent).toContain('<img src=x onerror=alert(1)>');
    const copy = prose.querySelector('.code-block button'); copy.click(); await app.flush();
    expect(copy.textContent).toBe('Copied');
    navigator.clipboard.writeText.mockRejectedValueOnce(new Error('no')); copy.click(); await app.flush();
    expect(text('error')).toContain('Clipboard unavailable');
  });
  test('R6: link text may not disagree with the target', async () => {
    const prose = await render([
      'ok [docs](https://example.com/guide) end',
      '[example.com](https://example.com/x) same host',
      '[https://good.com/page](https://evil.example/login) disguised',
      '[creds](https://user:pass@example.com/) hidden credentials',
      '[bad](https://exa mple) unparseable',
    ].join('\n\n'));
    const links = [...prose.querySelectorAll('a')];
    expect(links.map(a => a.textContent)).toEqual(['docs', 'example.com']);
    expect(links.every(a => a.rel === 'noopener noreferrer' && a.target === '_blank')).toBe(true);
    expect(prose.querySelector('.link-host').textContent).toBe(' (example.com)');
    expect(prose.textContent).toContain('https://good.com/page (not linked, it points to https://evil.example/login)');
    expect(prose.textContent).toContain('creds (link removed: https://user:pass@example.com/)');
    expect(prose.textContent).toContain('[bad](https://exa mple)');
    expect(links.some(a => a.href.includes('evil'))).toBe(false);
  });
  test('a non-http target in link syntax is never made a link', async () => {
    const prose = await render('[x](https://a.b/c) and [y](javascript:alert(1))');
    expect(prose.querySelectorAll('a')).toHaveLength(1);
  });
  test('a line that ends in formatting ends with that element', async () => {
    const prose = await render('ends in **bold**');
    expect(prose.textContent).toBe('ends in bold');
    expect(prose.querySelector('p').lastChild.nodeName).toBe('STRONG');
  });
  test('tool results, reasoning, system and rewound messages render folded', async () => {
    await ready();
    app.messages.get('one').push(entry(3, 'assistant', '', true, { reasoning: 'hmm' }), entry(4, 'tool', 'Blocked: no'), entry(5, 'tool', 'ok'), entry(6, 'system', 'rules'), entry(7, 'user', 'old', false), entry(8, 'tool', ''));
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: [], transcript_version: 3 }];
    await app.poll();
    const m = text('messages');
    for (const expected of ['Thought process', 'Tool blocked / error', 'Tool result · 1 line', 'Workspace instructions', 'REWOUND', 'Tool result · 0 lines']) expect(m).toContain(expected);
    app.state.states = [{ session: 'one', run_id: 'r2', phase: 'running', notices: [], preview: 'streaming **now**', preview_limited: true }]; await app.poll();
    expect(app.get('preview').querySelector('strong').textContent).toBe('now');
  });
});

describe('polling', () => {
  const statusCalls = () => app.calls.filter(c => c.path === '/api/status').length;
  test('backs off while nothing changes, and returns to full speed on activity or a running chat', async () => {
    await ready();
    const before = statusCalls();
    for (let i = 0; i < 8; i++) await jest.advanceTimersByTimeAsync(1200);
    const idle = statusCalls() - before;
    expect(idle).toBeLessThan(8);
    expect(idle).toBeGreaterThan(2);
    document.dispatchEvent(new Event('pointerdown')); await app.flush();
    const woke = statusCalls();
    await jest.advanceTimersByTimeAsync(1200); expect(statusCalls()).toBe(woke + 1);
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'running', notices: [] }];
    await jest.advanceTimersByTimeAsync(10000);
    const running = statusCalls();
    for (let i = 0; i < 5; i++) await jest.advanceTimersByTimeAsync(1200);
    expect(statusCalls() - running).toBeGreaterThanOrEqual(5);
  });
  test('a hidden page polls rarely and refreshes at once when it returns', async () => {
    await ready();
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => true });
    try {
      await jest.advanceTimersByTimeAsync(1300);
      const before = statusCalls();
      await jest.advanceTimersByTimeAsync(20000); expect(statusCalls()).toBe(before);
      await jest.advanceTimersByTimeAsync(11000); expect(statusCalls()).toBe(before + 1);
      Object.defineProperty(document, 'hidden', { configurable: true, get: () => false });
      document.dispatchEvent(new Event('visibilitychange')); await app.flush();
      expect(statusCalls()).toBe(before + 2);
    } finally { delete document.hidden; }
  });
  test('a page that becomes hidden does not refresh on the change', async () => {
    await ready();
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => true });
    try {
      const before = statusCalls();
      document.dispatchEvent(new Event('visibilitychange')); await app.flush();
      expect(statusCalls()).toBe(before);
    } finally { delete document.hidden; }
  });
  test('metadata is refetched when the run changes, not for every notice', async () => {
    await ready();
    const infos = () => app.calls.filter(c => c.path === '/api/sessions/one' && c.method === 'GET').length;
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'running', notices: ['a'], transcript_version: 1 }]; await app.poll();
    const base = infos();
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'running', notices: ['a', 'b'], transcript_version: 1 }]; await app.poll();
    expect(infos()).toBe(base);
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: ['a', 'b'], transcript_version: 2 }]; await app.poll();
    expect(infos()).toBe(base + 1);
  });
});

describe('misc contract edges', () => {
  test('the jump button follows the scroll position, and notices dismiss on click', async () => {
    await ready();
    const pane = document.querySelector('.conversation');
    Object.defineProperty(pane, 'scrollHeight', { configurable: true, value: 1000 });
    Object.defineProperty(pane, 'clientHeight', { configurable: true, value: 100 });
    pane.scrollTop = 0; pane.dispatchEvent(new Event('scroll'));
    expect(app.get('jump-latest').hidden).toBe(false);
    await app.click('jump-latest');
    expect(app.get('jump-latest').hidden).toBe(true);
    // A message box that grows leaves the latest message in view, and a reader further up in place.
    pane.scrollTop = 700; app.resizeComposer();
    expect(pane.scrollTop).toBe(1000);
    pane.scrollTop = 0; pane.dispatchEvent(new Event('scroll')); app.resizeComposer();
    expect(pane.scrollTop).toBe(0);
    app.get('toast').hidden = false; await app.click('toast');
    expect(app.get('toast').hidden).toBe(true);
  });
  test('a gateway poll is skipped while the page is hidden', async () => {
    app = await boot({ gateway: { mode: 'gateway', connected: false, paired: false } });
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => true });
    try { const before = app.calls.length; await jest.advanceTimersByTimeAsync(3100); expect(app.calls.length).toBe(before); } finally { delete document.hidden; }
  });
  test('the host ceiling dialog restrictions and disconnect close every new dialog', async () => {
    await ready(); route('/api/models', fixture('models')); await app.click('settings-open');
    await app.click('disconnect');
    expect(app.get('settings-dialog').open).toBe(false);
  });
});

describe('hostile strings in host data are text', () => {
  test('memory text, schedule prompts and folder names never become markup', async () => {
    const hostile = '<img src=x onerror=alert(1)><script>boom()</script>';
    await ready();
    route('/api/memories', { memories: [{ ...recorded, key: hostile, text: hostile, summary: hostile }] });
    route('/api/schedules', { schedules: fixture('schedules').schedules.map(s => ({ ...s, prompt: hostile, access: 'trust' })) });
    await app.click('memory-open');
    expect(app.get('memory-list').querySelector('img, script')).toBeNull();
    await app.click('schedules-open');
    const list = app.get('schedules-list');
    expect(list.querySelector('img, script')).toBeNull();
    expect(list.textContent).toContain(hostile);
    expect(list.textContent).toContain('access trust');
  });
});

test('every remote command row has a client handler', () => {
  const source = require('fs').readFileSync(require('path').join(__dirname, '../../remote/web/js/areas/shell.js'), 'utf8');
  const keys = new Set([...source.slice(source.indexOf('COMMAND_ACTIONS')).matchAll(/'(\/[a-z-]+)':/g)].map(m => m[1]));
  for (const row of fixture('commands').commands) {
    expect([row.name, keys.has(row.name)]).toEqual([row.name, true]);
  }
});

describe('role routing in the settings dialog', () => {
  const open = async () => {
    await ready(); app.details.get('one').model = 'qwen3'; app.details.get('one').profile = 'local';
    await app.poll(); route('/api/models', models());
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: [], transcript_version: 9 }]; await app.poll();
    await app.click('settings-open');
  };
  test('renders one dropdown per role from the server targets, and the stall toggle', async () => {
    await open();
    const routing = fixture('routing');
    expect(app.calls.findLast(c => c.path === '/api/sessions/one/routing')).toBeTruthy();
    expect([...app.get('routing-roles').querySelectorAll('select')].map(s => s.id)).toEqual(routing.roles.map(r => `routing-${r.role}`));
    const reviewer = app.get('routing-reviewer');
    expect(reviewer.value).toBe('cloud/');
    const values = [...reviewer.options].map(o => o.value);
    expect(values[0]).toBe('');
    for (const t of routing.targets) { expect(values).toContain(`${t.profile}/`); for (const m of t.models) expect(values).toContain(`${t.profile}/${m}`); }
    expect(app.get('routing-stall').checked).toBe(routing.escalate_on_stall);
    expect(app.get('routing-cycles').value).toBe(String(routing.max_review_cycles));
  });
  test('each dropdown is labelled by its role', async () => {
    await open();
    for (const role of fixture('routing').roles) {
      const labels = [...app.get(`routing-${role.role}`).labels];
      expect(labels.map(l => l.textContent)).toEqual([role.role]);
      expect(labels[0].isConnected).toBe(true);
    }
  });
  test('the roles of the chat that was open are gone while the models load', async () => {
    await open();
    expect(app.get('routing-roles').querySelectorAll('select')).toHaveLength(4);
    await app.click('settings-close');
    const pending = deferred(); app.override(c => c.path === '/api/models', () => pending.promise);
    await app.click('settings-open');
    expect(app.get('routing-roles').querySelectorAll('select')).toHaveLength(0);
    expect(app.get('routing-stall').disabled).toBe(true);
    pending.resolve(response(models())); await app.flush();
    expect(app.get('routing-roles').querySelectorAll('select')).toHaveLength(4);
    expect(app.get('routing-stall').disabled).toBe(false);
  });
  test('choosing, unsetting and toggling send the set_overrides request the host reads', async () => {
    await open(); route('/api/sessions/one', {}, 200, 'POST');
    await app.change('routing-planner', 'cloud/qwen3:8b');
    expect(post('/api/sessions/one')).toEqual({ action: 'set_overrides', set: ['routing.planner=cloud/qwen3:8b'] });
    await app.change('routing-reviewer', '');
    expect(post('/api/sessions/one')).toEqual({ action: 'set_overrides', set: ['routing.reviewer=unset'] });
    expect(text('routing-status')).toBe('reviewer is unset for this chat.');
    app.get('routing-stall').checked = false; await app.change('routing-stall', 'x');
    expect(post('/api/sessions/one')).toEqual({ action: 'set_overrides', set: ['routing.escalate_on_stall=false'] });
    await app.change('routing-cycles', '5');
    expect(post('/api/sessions/one')).toEqual({ action: 'set_overrides', set: ['routing.max_review_cycles=5'] });
    expect(text('routing-status')).toBe('Automated review cycles set to 5.');
  });
  test('a session change that cannot reload the roles says so beside them and still reports the change', async () => {
    await open();
    route('/api/sessions/one', fixture('session'), 200, 'POST');
    route('/api/sessions/one/routing', { error: 'host is restarting' }, 503);
    await app.click('overrides-clear');
    expect(text('settings-status')).toContain('cleared');
    expect(text('routing-status')).toContain('host is restarting');
  });
  test('a target the host refuses is shown inline and the control returns to what is stored', async () => {
    await open();
    route('/api/sessions/one', { error: "routing.planner cannot be set: planner routes to unknown profile 'clod'" }, 400, 'POST');
    await app.change('routing-planner', 'broken/');
    expect(text('routing-status')).toContain('unknown profile');
    expect(app.get('routing-status').getAttribute('data-tone')).toBe('refused');
    expect(app.get('routing-planner').value).toBe('');
  });
  test.each([['stored', 200], ['refused', 400]])('a change %s before an earlier one arrives shows both', async (_, status) => {
    await open();
    const slow = deferred(), routing = fixture('routing');
    app.override(c => c.path === '/api/sessions/one' && c.method === 'POST', c =>
      c.body.set[0].startsWith('routing.escalate_on_stall') ? slow.promise : response(status === 200 ? fixture('session') : { error: 'unknown profile' }, status));
    app.get('routing-stall').checked = !routing.escalate_on_stall; await app.change('routing-stall', 'x');
    await app.change('routing-planner', 'cloud/qwen3:8b');
    route('/api/sessions/one/routing', { ...routing, escalate_on_stall: !routing.escalate_on_stall });
    slow.resolve(response(fixture('session'))); await app.flush();
    expect(app.get('routing-stall').checked).toBe(!routing.escalate_on_stall);
    expect(text('routing-status')).toContain(status === 200 ? 'planner now goes to' : 'unknown profile');
  });
  test('a refusal stays on screen when the roles cannot be read again after it', async () => {
    await open();
    const slow = deferred();
    app.override(c => c.path === '/api/sessions/one' && c.method === 'POST', c =>
      c.body.set[0].startsWith('routing.escalate_on_stall') ? slow.promise : response({ error: 'unknown profile' }, 400));
    await app.change('routing-stall', 'x'); await app.change('routing-planner', 'broken/');
    route('/api/sessions/one/routing', { error: 'host is restarting' }, 503);
    slow.resolve(response(fixture('session'))); await app.flush();
    expect(text('routing-status')).toContain('unknown profile');
  });
  test('a refusal stays on screen when an unrelated setting changes', async () => {
    await open();
    route('/api/sessions/one', { error: "routing.planner cannot be set: planner routes to unknown profile 'clod'" }, 400, 'POST');
    await app.change('routing-planner', 'broken/');
    route('/api/sessions/one', fixture('session'), 200, 'POST');
    await app.click('overrides-clear');
    expect(text('routing-status')).toContain('unknown profile');
  });
  test('when the roles cannot be loaded the stall toggle is off and disabled, not left as clicked', async () => {
    await ready(); app.details.get('one').model = 'qwen3'; app.details.get('one').profile = 'local';
    await app.poll(); route('/api/models', models());
    route('/api/sessions/one/routing', { error: 'host is restarting' }, 503);
    await app.click('settings-open');
    expect(text('routing-status')).toContain('host is restarting');
    expect(app.get('routing-stall').checked).toBe(false);
    expect(app.get('routing-stall').disabled).toBe(true);
  });
  test('without a chat the role section is hidden', async () => {
    app = await boot(); await app.login(); route('/api/models', models());
    await app.click('settings-open');
    expect(app.get('routing-section').hidden).toBe(true);
  });
  test('a stored target admission now refuses is shown beside its role', async () => {
    app = await boot({ routing: { ...fixture('routing'), roles: fixture('routing').roles.map(r => r.role === 'reviewer' ? { ...r, refusal: "routes to unknown profile 'clod'" } : r) } });
    await app.login(); await app.open();
    await app.click('settings-open');
    expect(text('routing-roles')).toContain("Refused: routes to unknown profile 'clod'");
  });
  test('a stored target the host no longer lists is still shown, and missing cycles read as the default', async () => {
    const roles = fixture('routing').roles.map(r => r.role === 'planner' ? { ...r, target: 'retired/old-model' } : r);
    app = await boot({ routing: { ...fixture('routing'), roles, escalate_on_stall: false, max_review_cycles: null } });
    await app.login(); await app.open(); await app.click('settings-open');
    expect(app.get('routing-planner').value).toBe('retired/old-model');
    expect([...app.get('routing-planner').options].at(-1).textContent).toBe('retired/old-model');
    expect(app.get('routing-cycles').value).toBe('3');
    route('/api/sessions/one', {}, 200, 'POST');
    app.get('routing-stall').checked = true; await app.change('routing-stall', 'x');
    expect(post('/api/sessions/one')).toEqual({ action: 'set_overrides', set: ['routing.escalate_on_stall=true'] });
    expect(text('routing-status')).toBe('Stall escalation is on.');
  });
  test('a late role list from an earlier opening is ignored', async () => {
    await open(); await app.click('settings-close');
    const late = deferred(); app.override(c => c.path === '/api/sessions/one/routing', () => late.promise);
    await app.click('settings-open');
    app.override(c => c.path === '/api/sessions/one/routing', () => response(fixture('routing')));
    await app.click('settings-open');
    late.resolve(response({ ...fixture('routing'), roles: [] })); await app.flush();
    expect(app.get('routing-roles').querySelectorAll('select')).toHaveLength(4);
  });
  test('empty, non-numeric, or zero routing cycles are rejected locally without posting NaN', async () => {
    await open();
    for (const bad of ['', '   ', 'abc', '0', '-2', '1.5']) {
      await app.change('routing-cycles', bad);
      expect(text('routing-status')).toContain('whole number of at least 1');
      expect(app.get('routing-status').getAttribute('data-tone')).toBe('refused');
      expect(app.get('routing-cycles').value).toBe(String(fixture('routing').max_review_cycles));
    }
    expect(app.posts('/api/sessions/one')).toHaveLength(0);
  });
  test('stale override, routing, escalate, and switch-profile completions after switching chats are ignored', async () => {
    app = await boot({ chats: [chat(), chat('two', 'Second chat')] });
    await app.login(); await app.open('one');
    await app.click('settings-open');

    // Stale setOverrides completion after switching to chat two.
    const slowOverride = deferred();
    app.override(c => c.path === '/api/sessions/one' && c.method === 'POST', () => slowOverride.promise);
    await app.click('overrides-clear');
    await app.open('two');
    slowOverride.resolve(response(fixture('session'))); await app.flush();
    expect(text('title')).toBe('Second chat');

    // Stale changeRouting success and error after switching chats.
    await app.open('one');
    await app.click('settings-open');
    const slowRoute = deferred();
    app.override(c => c.path === '/api/sessions/one' && c.method === 'POST', () => slowRoute.promise);
    await app.change('routing-cycles', '4');
    await app.open('two');
    slowRoute.resolve(response(fixture('session'))); await app.flush();
    expect(text('routing-status')).not.toContain('set to 4');

    await app.open('one');
    await app.click('settings-open');
    const errRoute = deferred();
    app.override(c => c.path === '/api/sessions/one' && c.method === 'POST', () => errRoute.promise);
    await app.change('routing-cycles', '4');
    await app.open('two');
    errRoute.resolve(response({ error: 'Late routing refusal' }, 400)); await app.flush();
    expect(text('routing-status')).not.toContain('Late routing refusal');

    // Stale escalate error after switching chats does not show error on the new chat.
    await app.open('one');
    const errEscalate = deferred();
    app.override(c => c.path === '/api/sessions/one' && c.method === 'POST', () => errEscalate.promise);
    await app.click('escalate-btn');
    await app.open('two');
    errEscalate.resolve(response({ error: 'Late escalate failure' }, 409)); await app.flush();
    expect(app.get('error').hidden).toBe(true);

    // Stale switch-profile completion after switching chats does not overwrite chat two's info.
    await app.open('one');
    await app.click('settings-open');
    const slowSwitch = deferred();
    app.override(c => c.path === '/api/sessions/one' && c.method === 'POST', () => slowSwitch.promise);
    await app.change('settings-profile', 'other');
    await app.click('switch-profile');
    await app.open('two');
    slowSwitch.resolve(response({ ...fixture('session'), id: 'one', profile: 'other' })); await app.flush();
    expect(text('title')).toBe('Second chat');
    expect(text('settings-status')).not.toContain('Switched to other');
  });
  test('changeRouting surfaces loadRouting errors and drops stale status when superseded during reload', async () => {
    await open();
    route('/api/sessions/one', {}, 200, 'POST');
    route('/api/sessions/one/routing', { error: 'routing reload down' }, 503);
    await app.change('routing-cycles', '4');
    expect(text('routing-status')).toContain('routing reload down');
    expect(app.get('routing-status').getAttribute('data-tone')).toBe('refused');

    // Superseding changeRouting while its loadRouting is in flight prevents stale status write.
    const slowReload = deferred();
    app.override(c => c.path === '/api/sessions/one/routing', () => slowReload.promise);
    await app.change('routing-cycles', '4');
    route('/api/sessions/one/routing', { ...fixture('routing'), max_review_cycles: 6 });
    await app.change('routing-cycles', '6');
    slowReload.resolve(response({ ...fixture('routing'), max_review_cycles: 4 }));
    await app.flush();
    expect(text('routing-status')).toBe('Automated review cycles set to 6.');
  });
  test('closing the settings dialog while models load skips loadRouting in openSettings, escalate, and switch-profile', async () => {
    await ready();
    const pendingModels = deferred();
    app.override(c => c.path === '/api/models', () => pendingModels.promise);
    const routingCalls = () => app.calls.filter(c => c.path === '/api/sessions/one/routing').length;

    // openSettings closed while loadModels is pending.
    await app.click('settings-open');
    await app.click('settings-close');
    const beforeOpen = routingCalls();
    pendingModels.resolve(response(models())); await app.flush();
    expect(routingCalls()).toBe(beforeOpen);

    // escalate with dialog closed while loadModels is pending.
    route('/api/models', models());
    await app.click('settings-open');
    const escModels = deferred();
    app.override(c => c.path === '/api/models', () => escModels.promise);
    route('/api/sessions/one', fixture('escalate'), 200, 'POST');
    const beforeEsc = routingCalls();
    await app.click('escalate-btn');
    await app.click('settings-close');
    escModels.resolve(response(models())); await app.flush();
    expect(routingCalls()).toBe(beforeEsc);

    // switch-profile with dialog closed while loadModels is pending.
    route('/api/models', models());
    await app.click('settings-open');
    const swModels = deferred();
    app.override(c => c.path === '/api/models', () => swModels.promise);
    route('/api/sessions/one', { ...fixture('session'), profile: 'other' }, 200, 'POST');
    const beforeSw = routingCalls();
    await app.change('settings-profile', 'other');
    await app.click('switch-profile');
    await app.click('settings-close');
    swModels.resolve(response(models())); await app.flush();
    expect(routingCalls()).toBe(beforeSw);
  });
});

describe('composer live model picker and theme toggle', () => {
  test('populates live models for new chats, resyncs on profile change, and sends chosen model on run', async () => {
    app = await boot({ chats: [] });
    route('/api/models', { profile: 'local', models: [{ id: 'fixture', context_window: 32768 }, { id: 'qwen4-35b', context_window: 131072 }] });
    await app.login();
    expect(app.calls.findLast(c => c.path === '/api/models').query.get('profile')).toBe('local');
    expect([...app.get('model').options].map(o => o.value)).toEqual(['fixture', 'qwen4-35b']);
    expect(app.get('model').value).toBe('fixture');
    await app.change('model', 'qwen4-35b');
    route('/api/run', { session: 'one' }, 202, 'POST');
    await app.type('prompt', 'hello'); await app.submit('composer');
    expect(post('/api/run').model).toBe('qwen4-35b');
    await app.click('new');
    route('/api/models', { profile: 'other', models: [{ id: 'other-live', context_window: 65536 }] });
    await app.change('profile', 'other');
    expect(app.calls.findLast(c => c.path === '/api/models').query.get('profile')).toBe('other');
    // It runs the profile's own model unless another is chosen.
    expect(app.get('model').value).toBe('second');
    expect([...app.get('model').options].map(o => o.value)).toContain('other-live');
  });

  test('switches model on an open chat via set_overrides and falls back cleanly on catalog failure', async () => {
    await ready();
    route('/api/models', { profile: 'local', models: [{ id: 'qwen3', context_window: 32768 }, { id: 'qwen4', context_window: 131072 }] });
    await app.open();
    route('/api/sessions/one', {}, 200, 'POST');
    await app.change('model', 'qwen4');
    expect(post('/api/sessions/one')).toEqual({ action: 'set_overrides', model: 'qwen4' });
    expect(text('toast')).toBe('Model switched to qwen4.');
    // Failing catalog keeps fallback model and ignores stale errors after a newer sync.
    const lateErr = deferred(), lateOk = deferred();
    app.override(c => c.path === '/api/models', () => lateErr.promise);
    await app.click('new');
    app.override(c => c.path === '/api/models', () => lateOk.promise);
    await app.change('profile', 'other');
    lateErr.reject(new Error('stale')); await app.flush();
    app.override(c => c.path === '/api/models', () => response({ error: 'offline' }, 502));
    await app.change('profile', 'local');
    lateOk.resolve(response({ profile: 'other', models: [{ id: 'late-id' }] })); await app.flush();
    expect(app.get('model').value).toBe('fixture');
  });

  test('theme toggle switches light and dark, persists preference, and restores on boot', async () => {
    app = await boot({ theme: 'light' });
    expect(document.documentElement.dataset.theme).toBe('light');
    expect(app.get('theme-toggle').querySelector('svg.icon')).not.toBeNull();
    expect(app.get('theme-toggle').getAttribute('aria-pressed')).toBe('true');
    await app.click('theme-toggle');
    expect(document.documentElement.dataset.theme).toBe('dark');
    expect(app.get('theme-toggle').querySelector('svg.icon')).not.toBeNull();
    expect(localStorage.getItem('builder-remote-theme')).toBe('dark');
    await app.click('theme-toggle');
    expect(document.documentElement.dataset.theme).toBe('light');
    expect(localStorage.getItem('builder-remote-theme')).toBe('light');
  });
});
