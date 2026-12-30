const { boot, response, chat, entry } = require('./harness.cjs');

let app;
afterEach(() => app?.cleanup());

const route = (path, value, status = 200, method = 'GET') =>
  app.override(c => c.path === path && c.method === method, () => response(value, status));
const post = path => app.posts(path).at(-1)?.body;

describe('the turns of a chat', () => {
  test('looks back at a turn, dims what came after it, and forks from it', async () => {
    app = await boot({ chats: [chat('one', 'Auth chat')] });
    app.messages.set('one', [
      entry(1, 'user', 'First prompt'),
      entry(2, 'assistant', 'First answer'),
      entry(3, 'user', 'Second prompt'),
      entry(4, 'assistant', 'Second answer'),
    ]);
    route('/api/sessions/one/timeline', {
      session_id: 'one',
      current_turn: 2,
      turns: [
        {
          turn_index: 1,
          user_seq: 1,
          end_seq: 2,
          label: 'First prompt',
          tool_count: 1,
          checkpoint_files: [],
          snapshot_label: 'Read-only · 0 files modified',
          tokens: { system_tools: 100, file_reads: 200, reasoning: 50, output: 50, total: 400 },
        },
        {
          turn_index: 2,
          user_seq: 3,
          // It was still running when the turns were loaded.
          end_seq: 3,
          label: 'Second prompt',
          tool_count: 2,
          checkpoint_files: ['src/auth.rs'],
          snapshot_label: '1 file checkpointed',
          tokens: { system_tools: 200, file_reads: 300, reasoning: 200, output: 300, total: 1000 },
        },
      ],
    });
    await app.login();
    await app.open('one');

    expect(app.get('timeline-panel').hidden).toBe(false);
    expect(app.get('tt-slider').max).toBe('2');
    expect(app.get('tt-slider').value).toBe('2');
    expect(app.get('tt-label').textContent).toContain('Turn 2 / 2 · Second prompt (about 1.0k tok)');
    expect(app.get('tt-snapshot').textContent).toBe('1 file checkpointed');
    expect(app.get('fg-sys').style.width).toBe('20%');
    expect(app.get('fg-read').style.width).toBe('30%');
    expect(app.get('fg-reason').style.width).toBe('20%');
    expect(app.get('fg-out').style.width).toBe('30%');
    // What the last turn says as it runs is not dimmed.
    expect(app.get('messages').querySelector('article[data-seq="4"]')).not.toBeNull();
    expect(app.get('messages').querySelector('.tt-future')).toBeNull();

    // Scrub back to turn 1 -> dims messages with seq > 2 and scrolls turn 1 user article.
    const firstUserArticle = app.get('messages').querySelector('article[data-seq="1"]');
    firstUserArticle.scrollIntoView = jest.fn();
    app.get('tt-slider').value = '1';
    app.get('tt-slider').dispatchEvent(new Event('input', { bubbles: true }));
    await app.flush();

    expect(app.get('tt-label').textContent).toContain('Turn 1 / 2 · First prompt (about 400 tok)');
    expect(app.get('tt-snapshot').textContent).toBe('Read-only · 0 files modified');
    expect(firstUserArticle.scrollIntoView).toHaveBeenCalled();
    expect(app.get('messages').querySelector('article[data-seq="3"]').classList.contains('tt-future')).toBe(true);

    // Calling resetTimeline removes .tt-future from messages.
    const { resetTimeline, loadTimeline } = await import('../../remote/web/js/areas/timeline.js');
    resetTimeline();
    expect(app.get('messages').querySelector('article[data-seq="3"]').classList.contains('tt-future')).toBe(false);
    await loadTimeline();
    app.get('tt-slider').value = '1';
    app.get('tt-slider').dispatchEvent(new Event('input', { bubbles: true }));
    await app.flush();

    // Fork error surfaces to #error.
    route('/api/sessions/one/fork', { error: 'Cannot fork' }, 409, 'POST');
    await app.click('btn-tt-fork');
    expect(app.get('error').textContent).toBe('Cannot fork');

    // Successful fork creates new session, refreshes list, and opens forked session.
    app.chats.unshift(chat('fork-2', 'Fork of Auth chat'));
    app.details.set('fork-2', { ...app.details.get('one'), id: 'fork-2', title: 'Fork of Auth chat' });
    app.messages.set('fork-2', [entry(1, 'user', 'First prompt'), entry(2, 'assistant', 'First answer')]);
    route('/api/sessions/one/fork', { session_id: 'fork-2', title: 'Fork of Auth chat', forked_from: 'one', up_to_seq: 2 }, 201, 'POST');
    route('/api/sessions/fork-2/timeline', { turns: [], current_turn: 0 });
    await app.click('btn-tt-fork');

    expect(post('/api/sessions/one/fork')).toEqual({ up_to_seq: 2 });
    expect(app.get('title').textContent).toBe('Fork of Auth chat');
    expect(app.get('toast').textContent).toContain('Forked conversation: Fork of Auth chat');
    expect(app.get('timeline-panel').hidden).toBe(true);
  });

  test('handles missing timeline tokens, errors, and guards when empty', async () => {
    app = await boot({ chats: [chat('one', 'Chat')] });
    route('/api/sessions/one/timeline', {
      turns: [{ turn_index: 1, user_seq: 1, end_seq: 1, label: 'Minimal', snapshot_label: 'Clean' }],
    });
    await app.login();
    await app.open('one');
    expect(app.get('tt-label').textContent).toContain('0 tok');

    // A request that fails leaves the turns as they were.
    route('/api/sessions/one/timeline', { error: 'gone' }, 404);
    const { loadTimeline, resetTimeline } = await import('../../remote/web/js/areas/timeline.js');
    await loadTimeline();
    expect(app.get('timeline-panel').hidden).toBe(false);

    route('/api/sessions/one/timeline', { turns: [] });
    await loadTimeline();
    expect(app.get('timeline-panel').hidden).toBe(true);

    // Slider input & fork button no-op when turns are empty.
    app.get('tt-slider').dispatchEvent(new Event('input', { bubbles: true }));
    await app.click('btn-tt-fork');
    resetTimeline();
    await app.click('new');
    await loadTimeline();
    expect(app.get('timeline-panel').hidden).toBe(true);
  });

  test('keeps the turn someone looks at, and rereads the turns only when they can have changed', async () => {
    app = await boot({ chats: [chat('one', 'Chat')] });
    const turn = (index, seq) => ({ turn_index: index, user_seq: seq, end_seq: seq + 1, label: `Prompt ${index}`, snapshot_label: '' });
    const turns = [turn(1, 1), turn(2, 3)];
    app.override(c => c.path === '/api/sessions/one/timeline', () => response({ turns }));
    app.messages.set('one', [entry(1, 'user', 'a'), entry(2, 'assistant', 'b'), entry(3, 'user', 'c')]);
    const run = { session: 'one', run_id: 'r1', phase: 'running', notices: [], transcript_version: 1 };
    app.state.states = [run];
    await app.login();
    await app.open('one');
    await app.poll();
    const asked = () => app.calls.filter(c => c.path === '/api/sessions/one/timeline').length;
    const first = asked();

    app.get('tt-slider').value = '1';
    app.get('tt-slider').dispatchEvent(new Event('input', { bubbles: true }));
    for (const version of [2, 3, 4]) {
      run.transcript_version = version; run.notices.push(`step ${version}`);
      await app.poll();
    }
    // Nor does a subagent's report start a turn.
    app.messages.get('one').push(entry(4, 'user', '[Builder runtime, not a new request] A subagent finished.'));
    run.transcript_version = 5;
    await app.poll();
    expect(asked()).toBe(first);

    run.phase = 'complete';
    turns.push(turn(3, 5));
    await app.poll();
    expect(asked()).toBe(first + 1);
    expect(app.get('tt-label').textContent).toContain('Turn 1 / 3');
    expect(app.get('tt-slider').value).toBe('1');
  });
});
