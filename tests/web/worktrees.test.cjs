const { boot, response, deferred, chat, entry } = require('./harness.cjs');

let app;
afterEach(() => app?.cleanup());

const route = (path, value, status = 200, method = 'GET') =>
  app.override(c => c.path === path && c.method === method, () => response(value, status));
const counted = () => app.calls.filter(c => c.path === '/api/worktrees').length;

// As the host sends one in its status.
const subagent = (session_id, overrides = {}) => ({
  call_id: `call-${session_id}`, session_id, parent_id: 'one', description: `Task ${session_id}`,
  model: 'fixture', isolation: 'worktree', mode: 'background', status: 'running', activity: '',
  actions: 0, round: 0, reporting: false, context_used: 0, context_window: null, total_tokens: 0,
  elapsed_ms: 0, slot_in_use: null, slot_limit: null, queue_position: null, wait_elapsed_ms: 0,
  finished_at_epoch_ms: null, summary: null, error: null, ...overrides,
});
const slots = (in_use, limit, queued) => [{ endpoint_key: 'http://127.0.0.1:8080/v1', in_use, limit, queued }];

async function ready(status) {
  app = await boot({ chats: [chat('one', 'Agents'), chat('two', 'Other')], status: { subagent_version: 1, ...status } });
}
async function next(status) {
  Object.assign(app.state, status, { subagent_version: app.state.subagent_version + 1 });
  await app.poll();
}

describe('subagents and their worktrees', () => {
  test('a card shows what a working subagent has changed, and opens its diff', async () => {
    await ready({ subagents: [
      subagent('auth', { total_tokens: 14200, activity: 'edit_file src/auth.rs', elapsed_ms: 11200 }),
      subagent('review', { status: 'waiting_approval' }),
      subagent('reader', { isolation: 'readonly' }),
      subagent('gone', { status: 'failed' }),
      subagent('elsewhere', { parent_id: 'two' }),
    ] });
    route('/api/worktrees', { worktrees: [{ session_id: 'auth', changes: { files: 2, added: 38, removed: 12 } }] });
    route('/api/worktrees/auth/diff', {
      is_git: true, truncated: false, summary: { files: 1, added: 1, removed: 1 },
      files: [{ path: 'src/auth.rs', status: 'M', added: 1, removed: 1, diff: '@@ -1,1 +1,1 @@\n-old\n+new\n' }],
    });
    await app.login();
    await app.open('one');

    // Only a subagent that still works has a worktree.
    const cards = [...app.get('worktree-swimlanes').querySelectorAll('.wt-card')];
    expect(cards.map(card => card.textContent)).toEqual([
      'Task authWorking2 files · +38 -12 · 11.2s · 14.2k tok · edit_file src/auth.rs',
      'Task reviewNeeds approval',
    ]);
    expect(app.calls.find(c => c.path === '/api/worktrees').query.get('session')).toBe('one');

    cards[0].click();
    await app.flush();
    expect(app.get('inspector').hidden).toBe(false);
    expect(app.get('changes-summary').textContent).toBe('Worktree · 1 file · +1 -1');
    expect(cards[0].classList.contains('selected')).toBe(true);

    // A comment says which copy of the file it is about.
    app.get('changes-list').querySelector('.diff-split-cell.diff-add').click();
    app.get('changes-list').querySelector('.inline-comment-input').value = 'Rename';
    app.get('changes-list').querySelector('.inline-comment-attach').click();
    expect(app.get('attached-comments').textContent).toContain('src/auth.rs:1 in the worktree of subagent "Task auth": Rename');

    await app.click('changes-worktree-back');
    expect(app.get('changes-worktree-back').hidden).toBe(true);
    expect(cards[0].classList.contains('selected')).toBe(false);

    route('/api/worktrees/auth/diff', { is_git: true, truncated: false, summary: { files: 0, added: 0, removed: 0 }, files: [] });
    cards[0].click();
    await app.flush();
    expect(app.get('changes-summary').textContent).toBe('Worktree clean');
    cards[0].click();
    await app.flush();
    expect(app.get('changes-summary').textContent).toBe('Working tree clean');

    // The card goes when its subagent ends, and its worktree with it.
    cards[0].click();
    await app.flush();
    await next({ subagents: [] });
    expect(app.get('worktree-swimlanes').hidden).toBe(true);
    await app.click('changes-refresh');
    expect(app.get('changes-summary').textContent).toBe('Working tree clean');
  });

  test('the host counts changes only for worktrees, one request at a time', async () => {
    await ready({ subagents: [subagent('reader', { isolation: 'readonly' })] });
    await app.login();
    await app.open('one');
    await next({});
    expect(counted()).toBe(0);

    const slow = deferred();
    app.override(c => c.path === '/api/worktrees', () => slow.promise);
    await next({ subagents: [subagent('auth')] });
    await next({}); await next({}); await next({});
    expect(counted()).toBe(1);

    // What happened meanwhile is asked for once, and a failure keeps the last counts.
    route('/api/worktrees', { error: 'busy' }, 500);
    slow.resolve(response({ worktrees: [{ session_id: 'auth', changes: { files: 1, added: 3, removed: 0 } }] }));
    await app.flush();
    expect(counted()).toBe(2);
    expect(app.get('worktree-swimlanes').textContent).toContain('1 file · +3 -0');
  });

  test('the panel shows the slots and every subagent, with their transcript and a stop button', async () => {
    await ready({
      subagents: [
        subagent('working', { total_tokens: 12400, elapsed_ms: 11200 }),
        subagent('waiting', { status: 'waiting_for_slot', isolation: 'readonly', slot_in_use: 1, slot_limit: 1, queue_position: 1, wait_elapsed_ms: 3100 }),
      ],
      subagent_slots: slots(1, 1, 1),
    });
    route('/api/sessions/working/messages', { entries: [entry(1, 'assistant', 'Editing auth')], next_before: null });
    route('/api/sessions/one/subagents/call-waiting/stop', { stopped: true }, 200, 'POST');
    await app.login();
    await app.open('one');

    const badge = app.get('mc-worktrees-badge'), panel = app.get('agents-control-center');
    expect(app.get('mc-worktrees-count').textContent).toBe('1/1 slots · 1 waiting');
    expect(badge.getAttribute('data-waiting')).toBe('true');
    await app.click('mc-worktrees-badge');
    expect(panel.hidden).toBe(false);
    expect(app.get('agents-slot-summary').textContent).toBe('1 / 1 slots busy · 1 waiting · 12.4k tok');
    const rows = [...app.get('agents-cc-list').querySelectorAll('.agent-cc-row')];
    expect(rows.map(row => row.querySelector('.agent-cc-main').textContent)).toEqual([
      'WorkingTask workingfixture11.2s · 12.4k tok',
      'Waiting for slotTask waitingfixture1/1 slots busy · #1 · wait 3.1s',
    ]);

    // The page counts on between two statuses.
    await jest.advanceTimersByTimeAsync(1000);
    expect(rows[0].textContent).toContain('12.2s · 12.4k tok');
    expect(rows[1].textContent).toContain('wait 4.1s');

    const press = async (row, name) => { [...row.querySelectorAll('button')].find(b => b.textContent === name).click(); await app.flush(); };
    await press(rows[0], 'Inspect');
    expect(app.get('subagent-dialog').open).toBe(true);
    await app.click('subagent-close');
    await press(rows[1], 'Stop');
    expect(app.posts('/api/sessions/one/subagents/call-waiting/stop')).toHaveLength(1);

    // A refresh leaves a row where it is, so a click on its button lands.
    await next({ subagents: [subagent('working', { elapsed_ms: 12200 }), subagent('waiting', { status: 'stopped', model: '' })], subagent_slots: slots(1, 2, 0) });
    expect([...app.get('agents-cc-list').children]).toEqual(rows);
    expect(rows[1].textContent).toBe('StoppedTask waitingInspect');
    expect(app.get('mc-worktrees-count').textContent).toBe('1/2 slots');

    // Another chat's subagents can hold the slots.
    await next({ subagents: [] });
    expect(app.get('agents-cc-list').textContent).toBe('No subagents are working for this chat.');
    await app.click('agents-cc-close');
    expect(panel.hidden).toBe(true);
    expect(badge.getAttribute('aria-expanded')).toBe('false');
    await next({ subagents: [subagent('last', { status: 'failed' })], subagent_slots: [] });
    expect(app.get('mc-worktrees-count').textContent).toBe('1 subagent');
    await next({ subagents: [] });
    expect(badge.hidden).toBe(true);
  });
});
