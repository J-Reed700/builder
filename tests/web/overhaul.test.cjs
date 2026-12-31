// Tests for the Remote Web UI Overhaul: SSE streaming, syntax highlighting, unified diffs,
// paired tool step cards, incremental DOM patching, hover actions, popovers, drawer tabs,
// context meter, collapsible sidebar, date-grouped sessions, and stacked auto-dismiss toasts.
const { TextEncoder, TextDecoder } = require('node:util');
const { boot, response, deferred, chat, entry } = require('./harness.cjs');
global.TextEncoder ??= TextEncoder;
global.TextDecoder ??= TextDecoder;
let app;
afterEach(() => app?.cleanup());
async function ready(options) { app = await boot(options); await app.login(); await app.open(); return app; }
const route = (path, value, status = 200, method = 'GET') => app.override(c => c.path === path && c.method === method, () => response(value, status));
const post = path => app.posts(path).at(-1)?.body;

describe('SSE live streaming and polling fallback', () => {
  test('consumes chunked SSE frames, ignores malformed frames, falls back to polling and reconnects on drop', async () => {
    const encoder = new TextEncoder();
    const chunks = [];
    let pullResolve = null, closed = false;
    const push = str => {
      if (pullResolve) { const r = pullResolve; pullResolve = null; r({ value: encoder.encode(str), done: false }); }
      else chunks.push(encoder.encode(str));
    };
    const endStream = () => {
      closed = true;
      if (pullResolve) { const r = pullResolve; pullResolve = null; r({ value: undefined, done: true }); }
    };
    let eventFetches = 0;
    app = await boot({
      overrides: [{
        match: c => c.path === '/api/events',
        handle: () => {
          eventFetches++;
          if (eventFetches > 1) return response({ error: 'gone' }, 404);
          return {
            ok: true, status: 200,
            headers: { get: k => k.toLowerCase() === 'content-type' ? 'text/event-stream; charset=utf-8' : null },
            body: {
              getReader: () => ({
                read: () => {
                  if (chunks.length) return Promise.resolve({ value: chunks.shift(), done: false });
                  if (closed) return Promise.resolve({ value: undefined, done: true });
                  return new Promise(res => { pullResolve = res; });
                },
              }),
            },
          };
        },
      }],
    });
    await app.login();
    await app.open();
    expect(eventFetches).toBe(1);

    // Emit valid SSE status frame split across two chunks + keepalive + malformed frame.
    const statusPayload = JSON.stringify({
      workspace: '/fixture', approval_mode: 'ask',
      states: [{ session: 'one', run_id: 'sse-1', phase: 'running', preview: '```rs\nfn hi()', thinking: 'Plan', notices: ['Streaming'], transcript_version: 1 }],
    });
    push(': keepalive\n\nevent: status\ndata: not-json\n\nevent: status\ndata: ' + statusPayload.slice(0, 20));
    await app.flush();
    push(statusPayload.slice(20) + '\n\n');
    await app.flush();

    expect(app.get('live').hidden).toBe(false);
    // Unclosed code fence auto-closed cleanly into a highlighted code block with live caret.
    expect(app.get('preview').querySelector('.code-block pre .tok-kw').textContent).toBe('fn');
    expect(app.get('preview').querySelector('.stream-caret')).not.toBeNull();
    expect(app.get('thinking').textContent).toBe('Plan');

    // Dropping the SSE stream restores polling and retries SSE after 3s.
    const pollsBefore = app.calls.filter(c => c.path === '/api/status').length;
    endStream();
    await app.flush();
    await jest.advanceTimersByTimeAsync(1200);
    expect(app.calls.filter(c => c.path === '/api/status').length).toBeGreaterThan(pollsBefore);
    await jest.advanceTimersByTimeAsync(2000);
    expect(eventFetches).toBe(2);
  });

  // An event stream that stays open and says only what a test pushes.
  function stream() {
    const waiting = [];
    const pending = signal => new Promise((resolve, reject) => {
      waiting.push(value => resolve({ value: new TextEncoder().encode(value), done: false }));
      signal.addEventListener('abort', () => reject(new Error('aborted')));
    });
    return {
      push(value) { waiting.shift()(value); },
      open: call => ({
        ok: true, status: 200, headers: { get: () => 'text/event-stream' },
        body: { getReader: () => ({ read: () => pending(call.init.signal) }) },
      }),
    };
  }
  const count = path => app.calls.filter(c => c.path === path).length;

  test('a stream that goes silent is reopened, and retries slow down while the host is away', async () => {
    const live = stream();
    let up = true;
    app = await boot({
      overrides: [{ match: c => c.path === '/api/events', handle: call => { if (!up) throw new TypeError('offline'); return live.open(call); } }],
    });
    await app.login();
    expect(count('/api/events')).toBe(1);
    // A keepalive is enough to keep it open.
    await jest.advanceTimersByTimeAsync(30000);
    live.push(': keepalive\n\n');
    await jest.advanceTimersByTimeAsync(30000);
    expect(count('/api/events')).toBe(1);
    up = false;
    await jest.advanceTimersByTimeAsync(10000 + 3000);
    expect(count('/api/events')).toBe(2);
    await jest.advanceTimersByTimeAsync(3000);
    expect(count('/api/events')).toBe(2);
    await jest.advanceTimersByTimeAsync(3000);
    expect(count('/api/events')).toBe(3);
    up = true;
    await jest.advanceTimersByTimeAsync(12000);
    expect(count('/api/events')).toBe(4);
    const polls = count('/api/status');
    await jest.advanceTimersByTimeAsync(12000);
    expect(count('/api/status')).toBe(polls);
  });

  test('a pushed update that could not be shown is fetched again until it is', async () => {
    const live = stream();
    let fail = false;
    app = await boot({
      overrides: [
        { match: c => c.path === '/api/events', handle: call => live.open(call) },
      ],
    });
    app.override(c => fail && c.path === '/api/sessions/one/messages', () => response({ error: 'busy' }, 503));
    await app.login();
    await app.open();
    fail = true;
    app.state.states = [{ session: 'one', run_id: 'r1', phase: 'complete', notices: [], transcript_version: 7 }];
    app.messages.get('one').push(entry(3, 'assistant', 'The late answer'));
    live.push(`event: status\ndata: ${JSON.stringify(app.state)}\n\n`);
    await app.flush();
    expect(app.get('messages').textContent).not.toContain('The late answer');
    await jest.advanceTimersByTimeAsync(2000);
    fail = false;
    await jest.advanceTimersByTimeAsync(4000);
    expect(app.get('messages').textContent).toContain('The late answer');
    const polls = count('/api/status');
    await jest.advanceTimersByTimeAsync(20000);
    expect(count('/api/status')).toBe(polls);
  });

  test('an answer older than a pushed update does not replace it', async () => {
    const live = stream(), late = deferred();
    let hold = false;
    app = await boot({
      overrides: [{ match: c => c.path === '/api/events', handle: call => live.open(call) }],
    });
    app.override(c => hold && c.path === '/api/status', () => late.promise);
    app.override(c => c.path === '/api/approval', () => response({ accepted: true }));
    await app.login();
    await app.open();
    const run = { session: 'one', run_id: 'r1', notices: [], transcript_version: 3, approval: null, error: null };
    const push = async state => { live.push(`event: status\ndata: ${JSON.stringify({ ...app.state, states: [state] })}\n\n`); await app.flush(); };
    await push({ ...run, phase: 'awaiting_approval', approval: { id: 'a1', tool: 'write_file', description: 'Write result.txt', arguments: '{}' } });
    hold = true;
    await app.click('deny');
    expect(app.posts('/api/approval')).toHaveLength(1);
    await push({ ...run, phase: 'failed', error: 'Blocked' });
    expect(app.get('phase').textContent).toBe('Stopped · inspect history');
    late.resolve(response({ ...app.state, states: [{ ...run, phase: 'running' }] }));
    await app.flush();
    expect(app.get('phase').textContent).toBe('Stopped · inspect history');
    expect(app.get('deny').disabled).toBe(false);
  });

  test('messages that load late do not replace newer ones', async () => {
    const live = stream(), late = deferred();
    let hold = false;
    app = await boot({
      overrides: [{ match: c => c.path === '/api/events', handle: call => live.open(call) }],
    });
    const url = '/api/sessions/one/messages';
    app.override(c => hold && c.path === url, () => { hold = false; return late.promise; });
    await app.login();
    await app.open();
    const before = [...app.messages.get('one')];
    app.state.states = [{ session: 'one', run_id: 'r1', phase: 'running', notices: [], transcript_version: 3 }];
    hold = true;
    document.dispatchEvent(new Event('visibilitychange'));
    await app.flush();
    app.messages.get('one').push(entry(3, 'assistant', 'The final answer'));
    app.state.states = [{ ...app.state.states[0], phase: 'complete', transcript_version: 4 }];
    live.push(`event: status\ndata: ${JSON.stringify(app.state)}\n\n`);
    await app.flush();
    expect(app.get('messages').textContent).toContain('The final answer');
    late.resolve(response({ entries: before, next_before: null }));
    await app.flush();
    expect(app.get('messages').textContent).toContain('The final answer');
  });

  test('SSE reader abort during disconnect exits quietly without errors', async () => {
    const stuck = deferred();
    app = await boot({
      overrides: [{
        match: c => c.path === '/api/events',
        handle: () => ({
          ok: true, status: 200,
          headers: { get: () => 'text/event-stream' },
          body: { getReader: () => ({ read: () => stuck.promise }) },
        }),
      }],
    });
    await app.login();
    await app.click('disconnect');
    stuck.reject(new Error('Aborted'));
    await app.flush();
    expect(app.get('error').hidden).toBe(true);
  });

  test('SSE reader stays non-blocking behind slow sessions fetch and retries without dropping runsKey on transient failure', async () => {
    const live = stream();
    let failSessions = false;
    let slowSessions = null;
    app = await boot({
      overrides: [{ match: c => c.path === '/api/events', handle: call => live.open(call) }],
    });
    await app.login();
    await app.open();

    // 1. Slow /api/sessions fetch must not block subsequent SSE frames from updating live preview.
    slowSessions = deferred();
    app.override(c => c.path === '/api/sessions', () => slowSessions.promise);
    app.state.states = [{ session: 'one', run_id: 'r-slow', phase: 'running', preview: 'frame-1', notices: [] }];
    live.push(`event: status\ndata: ${JSON.stringify(app.state)}\n\n`);
    await app.flush();
    expect(app.get('preview').textContent).toContain('frame-1');

    // Second frame arrives while /api/sessions is still pending — UI updates immediately.
    app.state.states = [{ session: 'one', run_id: 'r-slow', phase: 'running', preview: 'frame-2', notices: [] }];
    live.push(`event: status\ndata: ${JSON.stringify(app.state)}\n\n`);
    await app.flush();
    expect(app.get('preview').textContent).toContain('frame-2');
    slowSessions.resolve(response({ sessions: app.chats, next_offset: null }));
    await app.flush();

    // 2. Transient /api/sessions failure must NOT commit runsKey so catch-up retries and succeeds.
    failSessions = true;
    app.override(c => c.path === '/api/sessions', () => failSessions
      ? response({ error: 'transient db busy' }, 503)
      : response({ sessions: [{ ...app.chats[0], title: 'Refreshed Title' }], next_offset: null }));
    app.state.states = [{ session: 'one', run_id: 'r-retry', phase: 'complete', notices: [] }];
    live.push(`event: status\ndata: ${JSON.stringify(app.state)}\n\n`);
    await app.flush();
    expect(app.get('sessions').textContent).not.toContain('Refreshed Title');

    failSessions = false;
    await jest.advanceTimersByTimeAsync(2000);
    expect(app.get('sessions').textContent).toContain('Refreshed Title');
  });

  test('max_concurrent_runs from /api/status drives running-count and planMode syncs from server refresh', async () => {
    app = await boot({ status: { max_concurrent_runs: 8 } });
    await app.login();
    await app.open('one');
    expect(app.get('running-count').textContent).toContain('0 of 8 chats running');

    // Simulate CLI / another tab enabling plan_mode on the server for the already-open chat.
    app.details.get('one').plan_mode = true;
    app.state.states = [{ session: 'one', run_id: 'r-cli', phase: 'complete', notices: [], transcript_version: 5 }];
    await app.poll();
    expect(app.get('plan-toggle').getAttribute('aria-pressed')).toBe('true');
    expect(app.get('plan-banner').hidden).toBe(false);

    // And disabling plan_mode remotely syncs back to false on refresh.
    app.details.get('one').plan_mode = false;
    app.state.states = [{ session: 'one', run_id: 'r-cli-2', phase: 'complete', notices: [], transcript_version: 6 }];
    await app.poll();
    expect(app.get('plan-toggle').getAttribute('aria-pressed')).toBe('false');
    expect(app.get('plan-banner').hidden).toBe(true);
  });

  test('rapid streaming SSE frames with the same transcript_version issue one history/metadata fetch and commit historyKey', async () => {
    const live = stream();
    const slowHistory = deferred();
    const slowMeta = deferred();
    let holdHistory = false;
    let holdMeta = false;
    app = await boot({
      overrides: [{ match: c => c.path === '/api/events', handle: call => live.open(call) }],
    });
    await app.login();
    await app.open('one');
    app.override(c => holdHistory && c.path === '/api/sessions/one/messages', () => slowHistory.promise);
    app.override(c => holdMeta && c.path === '/api/sessions/one', () => slowMeta.promise);

    const historyBefore = count('/api/sessions/one/messages');
    const metaBefore = count('/api/sessions/one');
    holdHistory = true;
    holdMeta = true;

    // Push 10 rapid streaming frames with identical run/phase/notices/transcript_version.
    for (let i = 1; i <= 10; i++) {
      app.state.states = [{
        session: 'one', run_id: 'r-stream', phase: 'running',
        preview: `token-${i}`, notices: [], transcript_version: 10,
      }];
      live.push(`event: status\ndata: ${JSON.stringify(app.state)}\n\n`);
      await app.flush();
    }

    // Must have issued ONLY ONE history and ONE metadata fetch across all 10 streaming frames.
    expect(count('/api/sessions/one/messages') - historyBefore).toBe(1);
    expect(count('/api/sessions/one') - metaBefore).toBe(1);

    // Resolve the single in-flight pair; historyKey must commit so subsequent identical frames issue 0 fetches.
    slowHistory.resolve(response({ entries: app.messages.get('one'), next_before: null }));
    slowMeta.resolve(response(app.details.get('one')));
    await app.flush();

    const { app: store } = await import('../../remote/web/js/core/state.js');
    expect(store.historyKey).toBe('r-stream|running|0|10|one');

    holdHistory = false;
    holdMeta = false;
    app.state.states = [{
      session: 'one', run_id: 'r-stream', phase: 'running',
      preview: 'token-11', notices: [], transcript_version: 10,
    }];
    live.push(`event: status\ndata: ${JSON.stringify(app.state)}\n\n`);
    await app.flush();
    expect(count('/api/sessions/one/messages') - historyBefore).toBe(1);
    expect(count('/api/sessions/one') - metaBefore).toBe(1);
  });

  test('toggling planMode on an existing chat and sending preserves planMode until server persists it', async () => {
    app = await boot();
    await app.login();
    await app.open('one');
    expect(app.get('plan-toggle').getAttribute('aria-pressed')).toBe('false');

    // Toggle plan mode on an existing chat whose server metadata still reports plan_mode: false
    // until the newly accepted run finishes persisting it.
    app.override(c => c.path === '/api/run' && c.method === 'POST', () => response({ session: 'one' }, 202));
    await app.click('plan-toggle');
    expect(app.get('plan-toggle').getAttribute('aria-pressed')).toBe('true');

    await app.type('prompt', 'plan this refactor');
    await app.submit('composer');
    expect(app.posts('/api/run').at(-1).body.plan_mode).toBe(true);

    // openSession/metadata returned pre-run plan_mode: false, so local planMode must NOT be clobbered.
    expect(app.get('plan-toggle').getAttribute('aria-pressed')).toBe('true');
    expect(app.get('plan-banner').hidden).toBe(false);
  });
});

describe('syntax highlighting, unified diffs, paired tool steps, and incremental patching', () => {
  test('highlights all supported languages and renders unified diffs for edit, multi_edit, write, and patch tools', async () => {
    await ready();
    const langs = [
      '```rust\n// comment\n#[derive(Debug)]\npub fn add(a: usize) -> String { "hi" }\n```',
      '```ts\n// js\nconst x: Foo = 42;\n```',
      '```py\n# py\n@dec\ndef f(): return True\n```',
      '```go\n// go\nfunc main() string { return "x" }\n```',
      '```sh\n# sh\nif [ "$HOME" ]; then echo 1; fi\n```',
      '```json\n{"key": "val", "n": 3, "ok": true}\n```',
      '```toml\n# toml\n[pkg]\nname = "a"\nok = true\n```',
      '```yaml\n# yml\nkey: "val"\nenabled: True\nnum: 5\n```',
      '```html\n<!-- c --><div id="x">hi</div>\n```',
      '```css\n/* c */.a { --v: #fff; color: 12px; }\n```',
      '```sql\n-- q\nselect id from users where id = 1\n```',
      '```diff\ndiff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n ctx\n```',
    ].join('\n\n');

    const bigOld = Array.from({ length: 210 }, (_, i) => `old ${i}`).join('\n');
    const bigNew = Array.from({ length: 210 }, (_, i) => `new ${i}`).join('\n');
    app.messages.set('one', [
      entry(1, 'user', 'First prompt'),
      entry(2, 'assistant', langs, true, {
        reasoning: 'One',
        tool_calls: [
          { id: 'c1', function: { name: 'edit_file', arguments: JSON.stringify({ path: 'src/a.rs', old: 'a\nb', new: 'a\ninserted\nb\nd' }) } },
          { id: 'c2', function: { name: 'multi_edit', arguments: JSON.stringify({ path: 'src/b.rs', edits: [{ old: 'x', new: 'y' }, { bad: true }] }) } },
          { id: 'c3', function: { name: 'write_file', arguments: JSON.stringify({ path: 'src/new.rs', content: 'line1\nline2\n' }) } },
          { id: 'c4', function: { name: 'apply_patch', arguments: JSON.stringify({ patch: '--- a/p.rs\n+++ b/p.rs\n@@ -1 +1 @@\n-old\n+new' }) } },
          { id: 'c4b', function: { name: 'apply_patch', arguments: JSON.stringify({ path: 'src/p2.rs', edits: [{ old: 'before', new: 'after' }] }) } },
          { id: 'c5', function: { name: 'edit_file', arguments: JSON.stringify({ path: 'big.txt', old_text: bigOld, new_text: bigNew }) } },
          { id: 'c6', function: { name: 'shell', arguments: JSON.stringify({ command: 'cargo test' }) } },
          { id: 'c7', function: { name: 'read_file', arguments: JSON.stringify({ path: 'empty.rs' }) } },
          { id: 'c8', function: { name: 'apply_patch', arguments: JSON.stringify({ edits: [{ invalid: 1 }] }) } },
        ],
      }),
      entry(3, 'tool', 'Edited src/a.rs', true, { tool_call_id: 'c1' }),
      entry(4, 'tool', 'Error: failed', true, { tool_call_id: 'c6' }),
      entry(5, 'tool', '', true, { tool_call_id: 'c7' }),
      entry(6, 'user', 'Second prompt'),
      entry(7, 'assistant', 'Done!'),
    ]);
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: [], transcript_version: 2 }];
    await app.poll();

    const msgs = app.get('messages');
    // Paired tool entries (3, 4, 5) are folded into assistant step cards rather than standalone articles.
    expect([...msgs.querySelectorAll('article')].map(a => a.dataset.seq)).toEqual(['1', '2', '6', '7']);
    expect(msgs.querySelectorAll('.tok-kw').length).toBeGreaterThan(5);
    const sqlKeywords = [...msgs.querySelectorAll('.tok-kw')].map(n => n.textContent);
    expect(sqlKeywords).toContain('select');
    expect(sqlKeywords).toContain('from');
    expect(sqlKeywords).toContain('True');
    expect(msgs.querySelectorAll('.diff-view').length).toBeGreaterThanOrEqual(6);
    expect(msgs.querySelector('.step-status.ok')).not.toBeNull();
    expect(msgs.querySelector('.step-status.err')).not.toBeNull();
    expect(msgs.querySelector('.step-status.pending')).not.toBeNull();
    expect(msgs.textContent).toContain('(empty output)');
    expect(msgs.textContent).toContain('Thought process · 1 word');

    // Incremental patching preserves DOM identity of unchanged articles!
    const firstArticle = msgs.querySelector('article[data-seq="1"]');
    const secondArticle = msgs.querySelector('article[data-seq="2"]');
    secondArticle.querySelector('details').open = true;
    app.messages.get('one').push(entry(8, 'assistant', 'Follow-up'));
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: [], transcript_version: 3 }];
    await app.poll();
    expect(msgs.querySelector('article[data-seq="1"]')).toBe(firstArticle);
    expect(msgs.querySelector('article[data-seq="2"]')).toBe(secondArticle);
    expect(msgs.querySelector('article[data-seq="2"] details').open).toBe(true);

    // When a paired tool result arrives later for seq 2, seq 2 updates in place while preserving its open <details>!
    app.messages.get('one').push(entry(9, 'tool', 'late result', true, { tool_call_id: 'c8' }));
    app.messages.get('one').push(entry(10, 'user', '[Builder runtime, not a new request] A subagent found it.'));
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: [], transcript_version: 4 }];
    await app.poll();
    expect(msgs.querySelector('article[data-seq="2"] details').open).toBe(true);
    expect(msgs.querySelector('article[data-seq="2"]').textContent).toContain('late result');

    // A runtime note is folded, and is no turn to rewind to.
    const note = msgs.querySelector('article[data-seq="10"]');
    expect(note.querySelector('.message-label').textContent).toContain('NOTE');
    expect(note.querySelector('details').textContent).toContain('A subagent found it.');
    expect(note.textContent).not.toContain('Rewind here');

    // Per-message hover Copy & Rewind actions.
    const firstCopy = firstArticle.querySelector('.msg-action');
    firstCopy.click(); await app.flush();
    expect(navigator.clipboard.writeText).toHaveBeenCalledWith('First prompt');
    expect(firstCopy.textContent).toBe('Copied');
    await jest.advanceTimersByTimeAsync(1500);
    expect(firstCopy.textContent).toBe('Copy');

    const rewindBtn = [...firstArticle.querySelectorAll('.msg-action')].find(b => b.textContent === 'Rewind here');
    rewindBtn.click(); await app.flush();
    expect(app.get('manage-dialog').open).toBe(true);
    expect(app.get('dialog-title').textContent).toContain('2 turns');
    route('/api/sessions/one', { undone: 2, restored: [] }, 200, 'POST');
    await app.submit('manage-form');
    expect(post('/api/sessions/one')).toEqual({ action: 'undo', expected_tip: 2, turns: 2, restore_files: true });

    // Read-only rewind single-turn wording.
    app.details.get('one').approval_locked = true;
    await app.open();
    const latestRewind = [...app.get('messages').querySelectorAll('article[data-seq="6"] .msg-action')].find(b => b.textContent === 'Rewind here');
    latestRewind.click(); await app.flush();
    expect(app.get('dialog-description').textContent).toContain('Read-only');
    await app.click('dialog-cancel');
  });
});

describe('composer UX: Stop button, Esc to pause, / and @file popovers, sidebar collapse, prefers-color-scheme, stacked toasts', () => {
  test('Stop button and Esc pause running jobs; Cmd+B toggles sidebar; prefers-color-scheme light works', async () => {
    app = await boot({ prefersLight: true });
    expect(document.documentElement.dataset.theme).toBe('light');
    expect(app.get('theme-toggle').getAttribute('aria-label')).toBe('Switch to dark theme');
    await app.login(); await app.open();

    // Locked profile/folder hidden in composer, shown in topbar context pill.
    expect(app.get('composer-profile-wrap').hidden).toBe(true);
    expect(app.get('composer-folder-wrap').hidden).toBe(true);
    expect(app.get('chat-context').hidden).toBe(false);
    expect(app.get('chat-context').textContent).toContain('local');

    // Cmd/Ctrl+B collapses and restores sidebar.
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'b', metaKey: true, cancelable: true }));
    await app.flush();
    expect(app.get('app').getAttribute('data-sidebar-collapsed')).toBe('true');
    expect(localStorage.getItem('builder-remote-sidebar')).toBe('collapsed');
    await app.click('sidebar-toggle');
    expect(app.get('app').getAttribute('data-sidebar-collapsed')).toBe('false');

    // Running chat turns #send into Stop button; clicking it and pressing Esc both call /api/pause.
    app.state.states = [{ session: 'one', run_id: 'r-stop', phase: 'running', notices: [] }];
    await app.poll();
    route('/api/pause', { pausing: true }, 200, 'POST');
    await app.click('send');
    expect(post('/api/pause')).toEqual({ run_id: 'r-stop' });
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }));
    await app.flush();
    expect(app.posts('/api/pause')).toHaveLength(2);
  });

  test('inline / command popover and @file fuzzy mention popover navigate, pick, attach, and handle errors', async () => {
    await ready();
    await app.type('prompt', '/pl');
    expect(app.get('composer-popover').hidden).toBe(false);
    const key = k => { app.get('prompt').dispatchEvent(new KeyboardEvent('keydown', { key: k, bubbles: true, cancelable: true })); return app.flush(); };
    await key('ArrowDown');
    await key('ArrowUp');
    await key('Escape');
    expect(app.get('composer-popover').hidden).toBe(true);

    // Pick /plan with Enter.
    await app.type('prompt', '/plan');
    await key('Enter');
    expect(app.get('plan-toggle').getAttribute('aria-pressed')).toBe('true');
    expect(app.get('prompt').value).toBe('');

    // @file search popover + mousedown pick attaches file.
    route('/api/files/search', { query: 'auth', files: [{ path: 'src/auth.rs', size: 512 }, { path: 'src/main.rs', size: 120 }], truncated: false });
    await app.type('prompt', 'inspect @auth');
    await jest.advanceTimersByTimeAsync(150);
    expect(app.get('composer-popover').hidden).toBe(false);
    expect(app.get('composer-popover').textContent).toContain('@src/auth.rs');
    app.get('composer-popover').querySelector('button').dispatchEvent(new MouseEvent('mousedown', { bubbles: true, cancelable: true }));
    await app.flush();
    expect(app.get('prompt').value).toBe('inspect @src/auth.rs ');
    expect(app.get('attachments').textContent).toContain('src/auth.rs');

    // Picking already-attached file via Tab does not duplicate attachment; error closes popover.
    await app.type('prompt', '@auth');
    await jest.advanceTimersByTimeAsync(150);
    await key('Tab');
    expect(app.get('attachments').querySelectorAll('.chip')).toHaveLength(1);

    route('/api/files/search', { error: 'boom' }, 500);
    await app.type('prompt', '@bad');
    await jest.advanceTimersByTimeAsync(150);
    expect(app.get('composer-popover').hidden).toBe(true);
  });

  test('stacked toasts cap at 4, dismiss individually on click, and auto-dismiss after 4s', async () => {
    await ready();
    const { notice } = await import('../../remote/web/js/core/dom.js');
    for (let i = 1; i <= 5; i++) notice(`Toast ${i}`);
    expect(app.get('toast').querySelectorAll('.toast-item')).toHaveLength(4);
    expect(app.get('toast').textContent).not.toContain('Toast 1');
    app.get('toast').firstElementChild.click();
    expect(app.get('toast').querySelectorAll('.toast-item')).toHaveLength(3);
    await jest.advanceTimersByTimeAsync(4000);
    expect(app.get('toast').hidden).toBe(true);
  });
});

describe('tabbed developer drawer: Context Meter, Files viewer, Changes git diff, and Subagents', () => {
  test('context-window progress bar transitions across ok, warn, and crit thresholds', async () => {
    await ready();
    route('/api/models', { profile: 'local', models: [{ id: 'qwen-remote', context_window: 1000 }] });
    await app.open();
    await app.click('inspector-toggle');
    for (const [tokens, level] of [[400, 'ok'], [750, 'warn'], [950, 'crit']]) {
      app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: [], usage: { prompt_tokens: tokens } }];
      await app.poll();
      expect(app.get('context-meter').hidden).toBe(false);
      expect(app.get('context-fill').getAttribute('data-level')).toBe(level);
    }
  });

  test('Files tab browses directories, opens highlighted files, attaches, copies, and handles errors', async () => {
    await ready();
    route('/api/files', { path: '', entries: [{ name: 'src', kind: 'dir', size: null }, { name: 'README.md', kind: 'file', size: 256 }], truncated: false });
    await app.click('inspector-toggle');
    await app.click('tab-files');
    expect(app.get('drawer-file-list').textContent).toContain('src/');
    expect(app.get('drawer-file-list').textContent).toContain('README.md');

    route('/api/files', { path: 'src', entries: [{ name: 'lib.rs', kind: 'file', size: 120 }], truncated: false });
    app.get('drawer-file-list').querySelector('button').click(); await app.flush();
    expect(app.get('drawer-file-path').textContent).toBe('src');
    expect(app.get('drawer-file-up').disabled).toBe(false);

    route('/api/file', { path: 'src/lib.rs', content: 'pub fn hi() {}\n', truncated: true });
    app.get('drawer-file-list').querySelector('button').click(); await app.flush();
    expect(app.get('drawer-file-viewer').hidden).toBe(false);
    expect(app.get('drawer-file-truncated').hidden).toBe(false);
    expect(app.get('drawer-file-code').querySelector('.tok-kw').textContent).toBe('pub');

    await app.click('drawer-file-copy');
    expect(navigator.clipboard.writeText).toHaveBeenCalledWith('pub fn hi() {}\n');
    await app.click('drawer-file-attach');
    expect(app.get('attachments').textContent).toContain('src/lib.rs');
    await app.click('drawer-file-attach'); // idempotent
    expect(app.get('attachments').querySelectorAll('.chip')).toHaveLength(1);
    await app.click('drawer-file-back');
    expect(app.get('drawer-file-viewer').hidden).toBe(true);

    // Refresh, Up, empty folder, and errors.
    await app.click('drawer-file-refresh');
    route('/api/files', { path: '', entries: [], truncated: false });
    await app.click('drawer-file-up');
    expect(app.get('drawer-file-list').textContent).toContain('No files');
    route('/api/files', { error: 'files denied' }, 403);
    await app.click('drawer-file-refresh');
    expect(app.get('error').textContent).toBe('files denied');
    route('/api/files', { path: '', entries: [{ name: 'bad.bin', kind: 'file', size: null }], truncated: false });
    await app.click('drawer-file-refresh');
    route('/api/file', { error: 'binary file' }, 413);
    app.get('drawer-file-list').querySelector('button').click(); await app.flush();
    expect(app.get('error').textContent).toBe('binary file');
  });

  test('Changes tab renders git diffs, clean tree, non-git workspace, and error state', async () => {
    await ready();
    await app.click('inspector-toggle');
    route('/api/changes', {
      is_git: true, truncated: true,
      summary: { files: 2, added: 3, removed: 1 },
      files: [
        { path: 'src/a.rs', status: 'M', added: 2, removed: 1, diff: '@@ -1,2 +1,3 @@\n-old\n+new\n+more\n' },
        { path: 'src/b.rs', status: '?', added: 1, removed: 0, diff: '@@ -0,0 +1,1 @@\n+hi\n' },
      ],
    });
    await app.click('tab-changes');
    expect(app.get('changes-count').textContent).toBe('2');
    expect(app.get('changes-summary').textContent).toContain('2 files · +3 -1 (truncated)');
    expect(app.get('changes-list').querySelectorAll('.change-card')).toHaveLength(2);
    expect(app.get('changes-list').querySelector('.diff-add')).not.toBeNull();

    // A removed SQL comment or an added `++` line is a change, not a file header.
    route('/api/changes', {
      is_git: true, truncated: false, summary: { files: 1, added: 1, removed: 1 },
      files: [{ path: 'q.sql', status: 'M', added: 1, removed: 1, diff: '--- a/q.sql\n+++ b/q.sql\n@@ -1,2 +1,2 @@\n--- drop the table\n+++ counter\n select 1;\n' }],
    });
    await app.click('changes-refresh');
    const changed = app.get('changes-list');
    expect(changed.querySelector('.diff-del').textContent).toContain('-- drop the table');
    expect(changed.querySelector('.diff-add').textContent).toContain('++ counter');

    route('/api/changes', { is_git: true, truncated: false, summary: { files: 0, added: 0, removed: 0 }, files: [] });
    await app.click('changes-refresh');
    expect(app.get('changes-list').textContent).toContain('No uncommitted changes');

    route('/api/changes', { is_git: false, truncated: false, summary: { files: 0, added: 0, removed: 0 }, files: [] });
    await app.click('changes-refresh');
    expect(app.get('changes-list').textContent).toContain('not a git repository');

    route('/api/changes', { error: 'git failed' }, 500);
    await app.click('changes-refresh');
    expect(app.get('error').textContent).toBe('git failed');

    // Switch to Subagents tab and verify empty state + invalid tab no-op.
    await app.click('tab-subagents');
    expect(app.get('subagents-list').textContent).toContain('No subagents running');
    const { setInspectorTab } = await import('../../remote/web/js/core/inspector.js');
    setInspectorTab('unknown-tab');
  });

  test('switching chats resets open Files/Changes drawer state and reloads for the new chat folder', async () => {
    app = await boot({ chats: [chat('one', 'Pkg chat', { folder: 'pkg' }), chat('two', 'Lib chat', { folder: 'lib' })] });
    await app.login();
    await app.open('one');
    route('/api/files', { path: '', entries: [{ name: 'pkg.rs', kind: 'file', size: 42 }], truncated: false });
    route('/api/file', { path: 'pkg.rs', content: 'fn pkg() {}\n', truncated: false });
    await app.click('inspector-toggle');
    await app.click('tab-files');
    app.get('drawer-file-list').querySelector('button').click(); await app.flush();
    expect(app.get('drawer-file-viewer').hidden).toBe(false);

    // Switch to chat two (in folder `lib`) while Files tab is open: viewer resets and /api/files reloads for `lib`.
    route('/api/files', { path: '', entries: [{ name: 'lib.rs', kind: 'file', size: 64 }], truncated: false });
    await app.open('two');
    expect(app.get('drawer-file-viewer').hidden).toBe(true);
    expect(app.get('drawer-file-list').textContent).toContain('lib.rs');
    expect(app.calls.findLast(c => c.path === '/api/files').query.get('workspace')).toBe('lib');

    // Switch back to chat one while Changes tab is open: reloads /api/changes for `pkg`.
    await app.click('tab-changes');
    await app.open('one');
    expect(app.calls.findLast(c => c.path === '/api/changes').query.get('workspace')).toBe('pkg');
  });
});

describe('date-grouped sessions, hover quick actions, and sidebar persistence', () => {
  test('groups sessions into Today, Yesterday, and Older and runs hover Rename/Archive quick actions', async () => {
    const now = Date.now();
    const today = new Date(now).toISOString();
    const yesterday = new Date(now - 86400000).toISOString().replace('T', ' ').slice(0, 19);
    const olderEpoch = Math.floor((now - 5 * 86400000) / 1000);
    localStorage.setItem('builder-remote-sidebar', 'collapsed');
    app = await boot({
      chats: [
        chat('c1', 'Today chat', { updated_at: today }),
        chat('c2', 'Yesterday chat', { updated_at: yesterday }),
        chat('c3', 'Old chat', { updated_at: olderEpoch }),
        chat('c4', 'Undated chat', { updated_at: 'not-a-date' }),
      ],
    });
    localStorage.setItem('builder-remote-sidebar', 'collapsed');
    await app.login();
    const labels = [...app.get('sessions').querySelectorAll('.session-group-label')].map(n => n.textContent);
    expect(labels).toEqual(['Today', 'Yesterday', 'Older']);

    // Hover Rename quick action.
    const firstRow = app.get('sessions').querySelector('.session-row');
    firstRow.querySelector('[aria-label="Rename chat"]').click();
    await app.flush();
    expect(app.get('manage-dialog').open).toBe(true);
    expect(app.get('chat-name').value).toBe('Today chat');
    await app.click('dialog-cancel');

    // Hover Archive quick action.
    route('/api/sessions/c1', {}, 200, 'POST');
    firstRow.querySelector('[aria-label="Archive chat"]').click();
    await app.flush();
    expect(post('/api/sessions/c1')).toEqual({ action: 'archive', archived: true });
  });

  test('icons fallback works for unknown name and environments without createElementNS', async () => {
    app = await boot();
    const { icon } = await import('../../remote/web/js/core/icons.js');
    expect(icon('nonexistent').querySelectorAll('path')).toHaveLength(1);
    const orig = document.createElementNS;
    document.createElementNS = undefined;
    try {
      expect(icon('check', 'extra').getAttribute('class')).toBe('icon extra');
    } finally {
      document.createElementNS = orig;
    }
  });

  test('inspector context meter renders authoritative server ContextAccounting without modelContextWindows', async () => {
    app = await boot({
      chats: [chat('ctx1', 'Context chat')],
    });
    app.details.set('ctx1', {
      id: 'ctx1',
      title: 'Context chat',
      profile: 'local',
      model: 'unknown-local-model',
      overrides: [],
      override_warnings: [],
      archived: false,
      tip: 1,
      context: {
        conversation: 50000,
        images: 4000,
        overhead: 10000,
        reserved_output: 8000,
        window: 100000,
        compact_at_percent: 80,
        calibrated: true,
      },
    });
    await app.login();
    await app.open('ctx1');
    await app.click('inspector-toggle');

    expect(app.get('context-meter').hidden).toBe(false);
    expect(app.get('context-label').textContent).toBe('72.0k / 100.0k (72%)');
    expect(app.get('context-fill').getAttribute('data-level')).toBe('warn');

    // Live SSE Snapshot context supersedes session info and updates to critical at >= compact_at_percent.
    app.state.states = [{
      session: 'ctx1',
      run_id: 'r1',
      phase: 'running',
      notices: [],
      transcript_version: 1,
      context: {
        conversation: 62000,
        images: 4000,
        overhead: 8000,
        reserved_output: 8000,
        window: 100000,
        compact_at_percent: 80,
        calibrated: true,
      },
    }];
    await app.poll();
    expect(app.get('context-label').textContent).toBe('82.0k / 100.0k (82%)');
    expect(app.get('context-fill').getAttribute('data-level')).toBe('crit');
  });

  test('switching model after a completed run updates inspector from app.info.context instead of stale run context', async () => {
    app = await boot({
      chats: [chat('ctx2', 'Switched chat')],
      models: [
        { id: 'small-model', context_window: 32000 },
        { id: 'large-model', context_window: 200000 },
      ],
    });
    app.details.set('ctx2', {
      id: 'ctx2',
      title: 'Switched chat',
      profile: 'local',
      model: 'small-model',
      overrides: [],
      override_warnings: [],
      archived: false,
      tip: 1,
      context: {
        conversation: 24000,
        images: 0,
        overhead: 4000,
        reserved_output: 8000,
        window: 32000,
        compact_at_percent: 80,
        calibrated: true,
      },
    });
    await app.login();
    await app.open('ctx2');
    await app.click('inspector-toggle');

    // Completed run carries stale 32k context (>100% label must stay unclamped while bar fill clamps to 100%).
    app.state.states = [{
      session: 'ctx2',
      run_id: 'r1',
      phase: 'complete',
      notices: [],
      transcript_version: 1,
      context: {
        conversation: 24000,
        images: 0,
        overhead: 4000,
        reserved_output: 8000,
        window: 32000,
        compact_at_percent: 80,
        calibrated: true,
      },
    }];
    await app.poll();
    expect(app.get('context-label').textContent).toBe('36.0k / 32.0k (112%)');
    expect(app.get('context-fill').style.width).toBe('100%');
    expect(app.get('context-fill').getAttribute('data-level')).toBe('crit');

    // Switch model via composer select; server returns updated session info with 200k window.
    route('/api/sessions/ctx2', {
      id: 'ctx2',
      title: 'Switched chat',
      profile: 'local',
      model: 'large-model',
      overrides: [{ key: 'model', value: 'large-model' }],
      override_warnings: [],
      archived: false,
      tip: 1,
      context: {
        conversation: 24000,
        images: 0,
        overhead: 4000,
        reserved_output: 8000,
        window: 200000,
        compact_at_percent: 80,
        calibrated: true,
      },
    }, 200, 'POST');
    app.get('model').value = 'large-model';
    app.get('model').dispatchEvent(new Event('change'));
    await app.flush();

    expect(app.get('context-label').textContent).toBe('36.0k / 200.0k (18%)');
    expect(app.get('context-fill').style.width).toBe('18%');
    expect(app.get('context-fill').getAttribute('data-level')).toBe('ok');
  });
});
