// Live subagent panel below the composer, /tasks modal, transcript viewer, and subagent approvals.
const { boot, response, deferred, chat, entry } = require('./harness.cjs');
let app;
afterEach(() => app?.cleanup());

async function ready(options) {
  app = await boot(options);
  await app.login();
  await app.open();
  return app;
}

const route = (path, value, status = 200, method = 'GET') =>
  app.override(c => c.path === path && c.method === method, () => response(value, status));
const post = path => app.posts(path).at(-1)?.body;
const text = id => app.get(id).textContent;

function sampleSubagent(overrides = {}) {
  return {
    call_id: 'call-1',
    session_id: 'child-11111111',
    parent_id: 'one',
    description: 'Explore auth',
    model: 'qwen3-32b',
    isolation: 'readonly',
    mode: 'background',
    status: 'running',
    activity: 'read_file src/auth.rs',
    actions: 3,
    round: 2,
    reporting: false,
    context_used: 18000,
    context_window: 64000,
    total_tokens: 24000,
    elapsed_ms: 125000,
    finished_at_epoch_ms: null,
    summary: null,
    error: null,
    ...overrides,
  };
}

describe('subagent panel, /tasks, transcript viewer, and approvals', () => {
  test('renders live subagent panel below composer, formats metrics, and stops a running agent', async () => {
    await ready();
    const statusBody = {
      workspace: '/tmp/ws',
      root: '/tmp/ws',
      approval_mode: 'ask',
      approval_ceiling: 'ask',
      approval_locked: false,
      state: { phase: 'idle', session: 'one' },
      states: [{ phase: 'idle', session: 'one' }],
      subagents: [
        sampleSubagent(),
        sampleSubagent({
          call_id: 'call-wait',
          session_id: 'child-wait1111',
          description: 'Queued reviewer',
          status: 'waiting_for_slot',
          activity: 'waiting for slot (1/1 busy)',
          actions: 0,
          context_used: 0,
          context_window: null,
          total_tokens: 0,
          elapsed_ms: 0,
          slot_in_use: 1,
          slot_limit: 1,
          queue_position: 1,
          wait_elapsed_ms: 3100,
        }),
        sampleSubagent({
          call_id: 'call-wait-bare',
          session_id: 'child-wait2222',
          description: 'Queued helper',
          status: 'waiting_for_slot',
          activity: '',
          actions: 0,
          context_used: 0,
          context_window: null,
          total_tokens: 0,
          elapsed_ms: 0,
          slot_in_use: undefined,
          slot_limit: 1,
          wait_elapsed_ms: 0,
        }),
        sampleSubagent({
          call_id: 'call-2',
          session_id: 'child-22222222',
          description: 'Check tests',
          status: 'failed',
          activity: '',
          actions: 1,
          context_used: 500,
          context_window: null,
          total_tokens: 0,
          elapsed_ms: 42000,
          error: 'timed out',
        }),
      ],
      subagent_version: 2,
      subagent_approvals: [],
      max_concurrent_runs: 4,
    };
    route('/api/status', statusBody);
    route('/api/sessions/one/subagents/call-1/stop', { stopped: true }, 200, 'POST');
    await app.poll();

    expect(app.get('subagents-panel').hidden).toBe(false);
    const rows = app.get('subagents-list').querySelectorAll('.subagent-row');
    expect(rows).toHaveLength(4);
    expect(rows[0].textContent).toContain('Explore auth');
    expect(rows[0].textContent).toContain('3 actions');
    expect(rows[0].textContent).toContain('18.0k/64.0k');
    expect(rows[0].textContent).toContain('24.0k tok');
    expect(rows[0].textContent).toContain('2m 05s');
    expect(rows[1].textContent).toContain('Queued reviewer');
    expect(rows[1].textContent).toContain('1/1 slots busy');
    expect(rows[1].textContent).toContain('wait 3.1s');
    expect([...rows[1].querySelectorAll('button')].some(b => b.textContent === 'Stop')).toBe(true);
    expect(rows[2].textContent).toContain('0/1 slots busy');
    expect(rows[3].textContent).toContain('1 action');
    expect(rows[3].textContent).toContain('500');
    expect(rows[3].textContent).toContain('42s');

    // Stop button on running subagent
    const stopBtn = [...rows[0].querySelectorAll('button')].find(b => b.textContent === 'Stop');
    stopBtn.click();
    await app.flush();
    expect(text('toast')).toContain('Stop requested');

    // Stop error path
    route('/api/sessions/one/subagents/call-1/stop', { error: 'Stop failed' }, 500, 'POST');
    stopBtn.click();
    await app.flush();
    expect(text('error')).toContain('Stop failed');
  });

  test('opens subagent transcript, sends follow-up messages, stops, and handles errors', async () => {
    await ready();
    route('/api/status', {
      workspace: '/tmp/ws',
      approval_mode: 'ask',
      states: [{ phase: 'idle', session: 'one' }],
      subagents: [sampleSubagent({ context_used: 0, context_window: null, elapsed_ms: 0 })],
      subagent_approvals: [],
    });
    route('/api/sessions/child-11111111/messages', {
      entries: [
        entry(1, 'system', 'sys'),
        entry(2, 'user', 'Inspect auth'),
        {
          seq: 3,
          active: true,
          message: {
            role: 'assistant',
            content: 'Checking now',
            tool_calls: [{ id: 'tc1', function: { name: 'read_file', arguments: '{"path":"a.rs"}' } }],
          },
        },
      ],
      next_before: null,
    });
    route('/api/sessions/one/subagents/child-11111111/message', { accepted: true }, 200, 'POST');
    route('/api/sessions/one/subagents/call-1/stop', { stopped: true }, 200, 'POST');
    await app.poll();

    const inspectBtn = [...app.get('subagents-list').querySelectorAll('button')].find(b => b.textContent === 'Inspect');
    inspectBtn.click();
    await app.flush();

    expect(app.get('subagent-dialog').open).toBe(true);
    expect(text('subagent-title')).toBe('Explore auth');
    expect(text('subagent-messages')).toContain('Inspect auth');
    expect(text('subagent-messages')).toContain('read_file');

    // Empty message submit is ignored
    app.get('subagent-message-input').value = '   ';
    app.get('subagent-message-form').dispatchEvent(new Event('submit', { cancelable: true }));
    await app.flush();
    expect(post('/api/sessions/one/subagents/child-11111111/message')).toBeUndefined();

    // Valid follow-up message
    app.get('subagent-message-input').value = 'Check error paths too';
    app.get('subagent-message-form').dispatchEvent(new Event('submit', { cancelable: true }));
    await app.flush();
    expect(post('/api/sessions/one/subagents/child-11111111/message')).toEqual({ message: 'Check error paths too' });
    expect(text('toast')).toContain('Follow-up sent');

    // Error follow-up message
    route('/api/sessions/one/subagents/child-11111111/message', { error: 'Send boom' }, 500, 'POST');
    app.get('subagent-message-input').value = 'Retry';
    app.get('subagent-message-form').dispatchEvent(new Event('submit', { cancelable: true }));
    await app.flush();
    expect(text('error')).toContain('Send boom');

    // Refresh empty transcript & error transcript
    route('/api/sessions/child-11111111/messages', { entries: [], next_before: null });
    await app.click('subagent-refresh');
    expect(text('subagent-messages')).toContain('No messages recorded');

    route('/api/sessions/child-11111111/messages', { error: 'Load failed' }, 500);
    await app.click('subagent-refresh');
    expect(text('subagent-messages')).toContain('Could not load transcript');

    // Stop from inside dialog & close
    await app.click('subagent-stop');
    expect(app.get('subagent-stop').hidden).toBe(true);
    await app.click('subagent-close');
    expect(app.get('subagent-dialog').open).toBe(false);

    // Guards when closed
    await app.click('subagent-refresh');
    await app.click('subagent-stop');
    app.get('subagent-message-form').dispatchEvent(new Event('submit', { cancelable: true }));
    await app.flush();
  });

  test('/tasks command opens tasks modal, lists agents, and handles empty/error/no-chat states', async () => {
    app = await boot();
    route('/api/commands', {
      commands: [{ name: '/tasks', summary: 'List subagents', usage: '/tasks' }],
    });
    await app.login();

    // No chat selected yet -> notice
    await app.click('palette-open');
    await app.type('palette-input', '/tasks');
    app.get('palette-list').querySelector('button').click();
    await app.flush();
    expect(text('toast')).toContain('Open a chat');

    // Open a chat and test empty list, populated list, stop, transcript, error
    await app.open();
    route('/api/sessions/one/subagents', { subagents: [] });
    await app.click('palette-open');
    await app.type('palette-input', '/tasks');
    app.get('palette-list').querySelector('button').click();
    await app.flush();
    expect(app.get('tasks-dialog').open).toBe(true);
    expect(text('tasks-list')).toContain('No subagent tasks');

    route('/api/sessions/one/subagents', {
      subagents: [
        sampleSubagent(),
        sampleSubagent({ call_id: 'call-done', session_id: 'child-done', status: 'completed', summary: 'All clear' }),
      ],
    });
    route('/api/sessions/one/subagents/call-1/stop', { stopped: true }, 200, 'POST');
    route('/api/sessions/child-11111111/messages', { entries: [entry(1, 'assistant', 'Found it')], next_before: null });
    await app.click('tasks-refresh');
    expect(text('tasks-list')).toContain('Explore auth');
    expect(text('tasks-list')).toContain('All clear');

    // Stop from tasks modal
    const stopBtn = [...app.get('tasks-list').querySelectorAll('button')].find(b => b.textContent === 'Stop');
    stopBtn.click();
    await app.flush();

    // Open transcript from tasks modal
    const trBtn = [...app.get('tasks-list').querySelectorAll('button')].find(b => b.textContent === 'Transcript');
    trBtn.click();
    await app.flush();
    expect(app.get('tasks-dialog').open).toBe(false);
    expect(app.get('subagent-dialog').open).toBe(true);
    await app.click('subagent-close');

    // Tasks error path & close
    route('/api/sessions/one/subagents', { error: 'Tasks boom' }, 500);
    await app.click('tasks-refresh');
    expect(text('tasks-list')).toContain('Could not load tasks');
    await app.click('tasks-close');
    expect(app.get('tasks-dialog').open).toBe(false);
  });

  test('routes pending subagent approvals to the approval card and posts user decision', async () => {
    await ready();
    route('/api/status', {
      workspace: '/tmp/ws',
      approval_mode: 'ask',
      states: [{ phase: 'idle', session: 'one' }],
      subagents: [sampleSubagent({ status: 'waiting_approval' })],
      subagent_approvals: [
        {
          id: 'sub-app-1',
          session_id: 'one',
          subagent_description: 'Explore auth',
          tool: 'shell',
          description: 'shell · git status',
        },
      ],
    });
    route('/api/approval', { accepted: true }, 200, 'POST');
    await app.poll();

    expect(app.get('approval').hidden).toBe(false);
    expect(app.get('approval-source').hidden).toBe(false);
    expect(text('approval-source')).toContain('Explore auth');
    expect(text('action')).toBe('shell · git status');

    await app.click('allow');
    expect(post('/api/approval')).toEqual({
      run_id: '',
      approval_id: 'sub-app-1',
      allow: true,
    });
  });
  test('a running subagent keeps its Stop button while its time ticks, and loses it when done', async () => {
    await ready();
    const show = async subagents => { route('/api/status', { workspace: '/tmp/ws', approval_mode: 'ask', states: [{ phase: 'idle', session: 'one' }], subagents, subagent_approvals: [] }); await app.poll(); };
    const buttons = () => [...app.get('subagents-list').querySelectorAll('button')];
    await show([sampleSubagent()]);
    const [inspect, stop] = buttons(), label = stop.firstChild;
    await show([sampleSubagent({ elapsed_ms: 126000 })]);
    expect(text('subagents-list')).toContain('2m 06s');
    expect(buttons()).toEqual([inspect, stop]); expect(buttons()[1]).toBe(stop); expect(stop.firstChild).toBe(label);
    await show([sampleSubagent({ elapsed_ms: 127000, status: 'completed' })]);
    expect(buttons()).toHaveLength(1); expect(buttons()[0]).toBe(inspect);
    await show([sampleSubagent({ session_id: 'child-other' })]);
    expect(buttons()).toHaveLength(2); expect(buttons()[0]).not.toBe(inspect);
  });
  test('a stop that matched nothing says so, and only the Tasks list reloads after a stop', async () => {
    await ready();
    route('/api/status', { workspace: '/tmp/ws', approval_mode: 'ask', states: [{ phase: 'idle', session: 'one' }], subagents: [sampleSubagent()], subagent_approvals: [] });
    route('/api/sessions/one/subagents/call-1/stop', { stopped: false }, 200, 'POST');
    await app.poll();
    const listLoads = () => app.calls.filter(c => c.method === 'GET' && c.path.endsWith('/subagents'));
    [...app.get('subagents-list').querySelectorAll('button')].find(b => b.textContent === 'Stop').click();
    await app.flush();
    expect(text('toast')).toBe('That subagent is no longer running; nothing was stopped.');
    expect(listLoads()).toHaveLength(0);

    route('/api/sessions/one/subagents', { subagents: [sampleSubagent({ model: null })] });
    await app.click('palette-open');
    await app.type('palette-input', '/tasks');
    app.get('palette-list').querySelector('button').click();
    await app.flush();
    expect([...app.get('tasks-list').querySelectorAll('.tag')].map(t => t.textContent)).toEqual(['running', 'read_file src/auth.rs · 3 actions · 18.0k/64.0k · 24.0k tok · 2m 05s']);
    [...app.get('tasks-list').querySelectorAll('button')].find(b => b.textContent === 'Stop').click();
    await app.flush();
    expect(post('/api/sessions/one/subagents/call-1/stop')).toEqual({});
    expect(listLoads().map(c => c.path)).toEqual(['/api/sessions/one/subagents', '/api/sessions/one/subagents']);
  });

  test('the Tasks list has the host look for tasks a restart cut short, and loads when it cannot', async () => {
    await ready();
    const recover = '/api/sessions/one/subagents/recover';
    let status = 'running';
    app.override(c => c.path === recover && c.method === 'POST', () => { status = 'failed'; return response({ recovered: 1 }); });
    app.override(c => c.path === '/api/sessions/one/subagents', () => response({ subagents: [sampleSubagent({ status })] }));
    await app.click('palette-open');
    await app.type('palette-input', '/tasks');
    app.get('palette-list').querySelector('button').click();
    await app.flush();
    expect(app.get('tasks-list').querySelector('.tag').textContent).toBe('failed');

    route(recover, { error: 'The chat is in use' }, 409, 'POST');
    await app.click('tasks-refresh');
    expect(app.posts(recover)).toHaveLength(2);
    expect(text('tasks-list')).toContain('Explore auth');
    expect(app.get('error').hidden).toBe(true);
  });

  test('a transcript turn with only tool calls shows the calls without an empty body', async () => {
    await ready();
    route('/api/status', { workspace: '/tmp/ws', approval_mode: 'ask', states: [{ phase: 'idle', session: 'one' }], subagents: [sampleSubagent()], subagent_approvals: [] });
    route('/api/sessions/child-11111111/messages', {
      entries: [entry(1, 'assistant', '', true, { tool_calls: [{ id: 't', function: { name: 'list_files', arguments: '{}' } }] })],
      next_before: null,
    });
    await app.poll();
    [...app.get('subagents-list').querySelectorAll('button')].find(b => b.textContent === 'Inspect').click();
    await app.flush();
    const turn = app.get('subagent-messages').querySelector('article');
    expect(turn.querySelector('.prose')).toBeNull();
    expect(turn.querySelector('.tool-step .tool-pill').textContent).toContain('list');
  });

  test('stale tasks and transcript responses or errors after refresh, chat switch, or close are ignored', async () => {
    await ready({ chats: [chat(), chat('two', 'Second chat')] });
    route('/api/commands', {
      commands: [{ name: '/tasks', summary: 'List subagents', usage: '/tasks' }],
    });
    await app.login();
    await app.open('one');

    // Stale tasks response from an earlier load is ignored when a newer refresh completes.
    const slowTasks = deferred();
    app.override(c => c.path === '/api/sessions/one/subagents', () => slowTasks.promise);
    await app.click('palette-open');
    await app.type('palette-input', '/tasks');
    app.get('palette-list').querySelector('button').click();
    await app.flush();

    route('/api/sessions/one/subagents', { subagents: [sampleSubagent({ description: 'Fresh task' })] });
    await app.click('tasks-refresh');
    slowTasks.resolve(response({ subagents: [sampleSubagent({ description: 'Stale task' })] }));
    await app.flush();
    expect(text('tasks-list')).toContain('Fresh task');
    expect(text('tasks-list')).not.toContain('Stale task');

    // Stale tasks error after closing dialog does not surface an error banner.
    const errTasks = deferred();
    app.override(c => c.path === '/api/sessions/one/subagents', () => errTasks.promise);
    await app.click('tasks-refresh');
    await app.click('tasks-close');
    errTasks.resolve(response({ error: 'Late tasks error' }, 500));
    await app.flush();
    expect(app.get('error').hidden).toBe(true);

    // Refreshing tasks when no chat is selected is a safe no-op.
    await app.click('new');
    await app.click('tasks-refresh');
    await app.open('one');

    // Stale transcript response and stale transcript error after closing dialog are ignored.
    route('/api/status', {
      workspace: '/tmp/ws',
      approval_mode: 'ask',
      states: [{ phase: 'idle', session: 'one' }],
      subagents: [sampleSubagent()],
      subagent_approvals: [],
    });
    const slowTranscript = deferred();
    app.override(c => c.path === '/api/sessions/child-11111111/messages', () => slowTranscript.promise);
    await app.poll();
    [...app.get('subagents-list').querySelectorAll('button')].find(b => b.textContent === 'Inspect').click();
    await app.flush();

    route('/api/sessions/child-11111111/messages', { entries: [entry(1, 'assistant', 'Fresh transcript')], next_before: null });
    await app.click('subagent-refresh');
    slowTranscript.resolve(response({ entries: [entry(1, 'assistant', 'Stale transcript')], next_before: null }));
    await app.flush();
    expect(text('subagent-messages')).toContain('Fresh transcript');
    expect(text('subagent-messages')).not.toContain('Stale transcript');

    const errTranscript = deferred();
    app.override(c => c.path === '/api/sessions/child-11111111/messages', () => errTranscript.promise);
    await app.click('subagent-refresh');
    await app.click('subagent-close');
    errTranscript.resolve(response({ error: 'Late transcript error' }, 500));
    await app.flush();
    expect(app.get('error').hidden).toBe(true);
  });

  test('unchanged status polls keep existing subagent row DOM nodes intact', async () => {
    await ready();
    route('/api/status', {
      workspace: '/tmp/ws',
      approval_mode: 'ask',
      states: [{ phase: 'idle', session: 'one' }],
      subagents: [sampleSubagent()],
      subagent_approvals: [],
    });
    await app.poll();
    const rowBefore = app.get('subagents-list').querySelector('.subagent-row');
    expect(rowBefore).not.toBeNull();
    await app.poll();
    expect(app.get('subagents-list').querySelector('.subagent-row')).toBe(rowBefore);
  });
});
