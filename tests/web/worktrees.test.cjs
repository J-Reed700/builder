const { boot, response, chat, entry } = require('./harness.cjs');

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

describe('multi-agent worktree swimlanes', () => {
  test('renders swimlane cards, switches to worktree diff on click, and toggles back to workspace', async () => {
    app = await boot({ chats: [chat('one', 'Auth chat')] });
    route('/api/worktrees', {
      worktrees: [
        {
          id: 'wt-auth',
          label: 'wt/auth-retry',
          status: 'review',
          files_changed: 2,
          added: 38,
          removed: 12,
          total_tokens: 14200,
          activity: 'awaiting approval',
        },
        {
          id: 'wt-index',
          label: 'wt/code-index',
          status: 'running',
          files_changed: 1,
          added: 0,
          removed: 0,
          total_tokens: 0,
          activity: 'cargo test',
        },
        {
          id: 'wt-ui',
          label: 'wt/ui-polish',
          status: 'ready',
          files_changed: 0,
          added: 0,
          removed: 0,
          total_tokens: 0,
          activity: '',
        },
        {
          id: 'wt-other',
          label: 'wt/other',
          status: 'custom',
          files_changed: 0,
          added: 0,
          removed: 0,
          total_tokens: 0,
          activity: '',
        },
      ],
    });
    await app.login();
    await app.open();

    expect(app.get('mc-worktrees-badge').hidden).toBe(false);
    expect(app.get('mc-worktrees-count').textContent).toBe('4 Worktrees Live');
    const cards = app.get('worktree-swimlanes').querySelectorAll('.wt-card');
    expect(cards).toHaveLength(4);
    expect(cards[0].textContent).toContain('Review');
    expect(cards[0].textContent).toContain('2 files · +38 -12 · 14.2k tok');
    expect(cards[1].textContent).toContain('Running');
    expect(cards[1].textContent).toContain('1 file · cargo test');
    expect(cards[2].textContent).toContain('✓ Ready');

    route('/api/worktrees/wt-auth/diff', {
      id: 'wt-auth',
      available: true,
      is_git: true,
      truncated: false,
      summary: { files: 1, added: 2, removed: 1 },
      files: [{ path: 'src/auth.rs', status: 'M', added: 2, removed: 1, diff: '@@ -1,2 +1,3 @@\n-old\n+new\n+more\n' }],
    });
    cards[0].click();
    await app.flush();

    expect(app.get('inspector').hidden).toBe(false);
    expect(app.get('changes-worktree-back').hidden).toBe(false);
    expect(app.get('changes-summary').textContent).toContain('Worktree · 1 file · +2 -1');
    expect(cards[0].classList.contains('selected')).toBe(true);

    // Clicking the Back button returns to workspace diff.
    await app.click('changes-worktree-back');
    expect(app.get('changes-worktree-back').hidden).toBe(true);
    expect(cards[0].classList.contains('selected')).toBe(false);

    // Clicking card again toggles worktree selection on, then clicking same card toggles off, plus clean worktree state.
    route('/api/worktrees/wt-auth/diff', {
      id: 'wt-auth',
      available: true,
      is_git: true,
      truncated: false,
      summary: { files: 0, added: 0, removed: 0 },
      files: [],
    });
    cards[0].click();
    await app.flush();
    expect(app.get('changes-summary').textContent).toBe('Worktree clean');
    cards[0].click();
    await app.flush();
    expect(app.get('changes-worktree-back').hidden).toBe(true);

    // Status update with new subagent_version refreshes worktrees; error resets gracefully.
    route('/api/worktrees', { error: 'boom' }, 500);
    app.state.subagent_version = 9;
    await app.poll();
    expect(app.get('worktree-swimlanes').hidden).toBe(true);
    expect(app.get('mc-worktrees-badge').hidden).toBe(true);
  });

  test('ignores stale worktree responses after disconnect and overlapping loads', async () => {
    const { deferred } = require('./harness.cjs');
    await ready();
    const slow = deferred();
    app.override(c => c.path === '/api/worktrees', () => slow.promise);
    const { loadWorktrees } = await import('../../remote/web/js/areas/worktrees.js');
    const first = loadWorktrees();
    route('/api/worktrees', { worktrees: [{ id: 'w-fast', label: 'fast', status: 'ready', files_changed: 0, added: 0, removed: 0, total_tokens: 0, activity: '' }] });
    await loadWorktrees();
    slow.resolve(response({ worktrees: [{ id: 'w-slow', label: 'slow', status: 'running', files_changed: 0, added: 0, removed: 0, total_tokens: 0, activity: '' }] }));
    await first;
    expect(app.get('worktree-swimlanes').textContent).toContain('fast');

    await app.click('disconnect');
    await loadWorktrees();
    expect(app.get('worktree-swimlanes').hidden).toBe(true);
  });

  test('Active Agents Control Center displays slot utilization, waiting_for_slot vs working, inspect, and stop', async () => {
    app = await boot({ chats: [chat('one', 'Agents chat')] });
    route('/api/worktrees', {
      worktrees: [
        {
          id: 'child-working',
          call_id: 'call-work',
          label: 'Refactor auth',
          session_id: 'child-working',
          parent_id: 'one',
          isolation: 'worktree',
          status: 'running',
          model: 'qwen3-32b',
          activity: 'edit_file src/auth.rs',
          files_changed: 1,
          added: 5,
          removed: 2,
          total_tokens: 12400,
          actions: 4,
          elapsed_ms: 11200,
          wait_elapsed_ms: 0,
        },
        {
          id: 'child-waiting',
          call_id: 'call-wait',
          label: 'Write regression tests',
          session_id: 'child-waiting',
          parent_id: 'one',
          isolation: 'readonly',
          status: 'waiting_for_slot',
          model: 'qwen3-32b',
          activity: 'waiting for slot (1/1 busy)',
          files_changed: 0,
          added: 0,
          removed: 0,
          total_tokens: 0,
          actions: 0,
          elapsed_ms: 0,
          wait_elapsed_ms: 3100,
          slot_in_use: 1,
          slot_limit: 1,
          queue_position: 1,
        },
        {
          id: 'wt-disk',
          call_id: null,
          label: 'wt/disk-lane',
          session_id: null,
          parent_id: null,
          isolation: 'worktree',
          status: 'review',
          model: '',
          activity: '1 files modified',
          files_changed: 1,
          added: 2,
          removed: 0,
          total_tokens: 0,
          actions: 0,
          elapsed_ms: 0,
          wait_elapsed_ms: 0,
        },
      ],
      slot_summary: [{ endpoint_key: 'http://127.0.0.1:8080/v1', in_use: 1, limit: 1, queued: 1 }],
    });
    route('/api/status', {
      workspace: '/tmp/ws',
      root: '/tmp/ws',
      approval_mode: 'ask',
      approval_ceiling: 'ask',
      approval_locked: false,
      state: { phase: 'idle', session: 'one' },
      states: [{ phase: 'idle', session: 'one' }],
      subagents: [
        {
          call_id: 'call-wait',
          session_id: 'child-waiting',
          parent_id: 'one',
          description: 'Write regression tests',
          model: 'qwen3-32b',
          isolation: 'readonly',
          mode: 'background',
          status: 'waiting_for_slot',
          activity: 'waiting for slot (1/1 busy)',
          actions: 0,
          round: 0,
          reporting: false,
          context_used: 0,
          context_window: null,
          total_tokens: 0,
          elapsed_ms: 0,
          slot_in_use: 1,
          slot_limit: 1,
          queue_position: 1,
          wait_elapsed_ms: 3100,
        },
        {
          call_id: 'call-live-only',
          session_id: 'child-live-only',
          parent_id: 'one',
          description: 'Inspect schema',
          model: 'qwen3-coder',
          isolation: 'readonly',
          mode: 'background',
          status: 'completed',
          activity: '',
          summary: 'Checked schema',
          actions: 2,
          round: 1,
          reporting: false,
          context_used: 1200,
          context_window: 32000,
          total_tokens: 800,
          elapsed_ms: 65000,
          wait_elapsed_ms: 0,
        },
      ],
      subagent_version: 3,
      subagent_approvals: [],
    });

    await app.login();
    await app.open('one');

    const badge = app.get('mc-worktrees-badge');
    expect(badge.hidden).toBe(false);
    expect(badge.getAttribute('data-waiting')).toBe('true');
    expect(app.get('mc-worktrees-count').textContent).toBe('1/1 slots · 1 waiting');

    // Expand Active Agents Control Center
    await app.click('mc-worktrees-badge');
    expect(badge.getAttribute('aria-expanded')).toBe('true');
    const panel = app.get('agents-control-center');
    expect(panel.hidden).toBe(false);
    expect(app.get('agents-slot-summary').textContent).toBe('1 / 1 slots busy · 1 waiting · 13.2k tok');

    const rows = app.get('agents-cc-list').querySelectorAll('.agent-cc-row');
    expect(rows).toHaveLength(4);
    expect(rows[0].textContent).toContain('Working');
    expect(rows[0].textContent).toContain('11.2s · 12.4k tok · edit_file src/auth.rs');
    expect(rows[0].textContent).toContain('qwen3-32b');
    expect(rows[1].textContent).toContain('Waiting for slot');
    expect(rows[1].textContent).toContain('1/1 slots busy · #1 · wait 3.1s');
    expect(rows[3].textContent).toContain('✓ Ready');
    expect(rows[3].textContent).toContain('Checked schema');

    // Inspect opens subagent transcript for child session and worktree diff for disk checkout
    route('/api/sessions/child-working/messages', { entries: [entry(1, 'assistant', 'Editing auth')], next_before: null });
    const inspectWorking = [...rows[0].querySelectorAll('button')].find(b => b.textContent === 'Inspect');
    inspectWorking.click();
    await app.flush();
    expect(app.get('subagent-dialog').open).toBe(true);
    await app.click('subagent-close');

    route('/api/worktrees/wt-disk/diff', {
      id: 'wt-disk',
      available: true,
      is_git: true,
      truncated: false,
      summary: { files: 1, added: 2, removed: 0 },
      files: [{ path: 'src/lib.rs', status: 'M', added: 2, removed: 0, diff: '@@ -1 +1 @@\n+x\n' }],
    });
    const inspectDisk = [...rows[2].querySelectorAll('button')].find(b => b.textContent === 'Inspect');
    inspectDisk.click();
    await app.flush();
    expect(app.get('inspector').hidden).toBe(false);
    expect(app.get('changes-worktree-back').hidden).toBe(false);

    // Stop works for both running and waiting_for_slot agents
    route('/api/sessions/one/subagents/call-work/stop', { stopped: true }, 200, 'POST');
    route('/api/sessions/one/subagents/call-wait/stop', { stopped: true }, 200, 'POST');
    const stopWorking = [...rows[0].querySelectorAll('button')].find(b => b.textContent === 'Stop');
    stopWorking.click();
    await app.flush();
    expect(app.posts('/api/sessions/one/subagents/call-work/stop')).toHaveLength(1);
    const stopWaiting = [...app.get('agents-cc-list').querySelectorAll('.agent-cc-row')[1].querySelectorAll('button')].find(b => b.textContent === 'Stop');
    stopWaiting.click();
    await app.flush();
    expect(app.posts('/api/sessions/one/subagents/call-wait/stop')).toHaveLength(1);

    // Active slots without queued count omits "waiting" suffix on badge, and empty rows render fallback.
    route('/api/status', {
      workspace: '/tmp/ws',
      approval_mode: 'ask',
      states: [{ phase: 'idle', session: 'one' }],
      subagents: [],
      subagent_version: 4,
      subagent_approvals: [],
    });
    route('/api/worktrees', {
      worktrees: [],
      slot_summary: [{ endpoint_key: 'ep', in_use: 1, limit: 2, queued: 0 }],
    });
    await app.poll();
    await app.flush();
    expect(app.get('mc-worktrees-count').textContent).toBe('1/2 slots');
    expect(app.get('agents-cc-list').textContent).toContain('No active agents right now.');

    // Close button closes Control Center
    await app.click('agents-cc-close');
    expect(panel.hidden).toBe(true);
    expect(badge.getAttribute('aria-expanded')).toBe('false');
  });
});
