const { boot, response, deferred, chat, entry } = require('./harness.cjs');
let app;
afterEach(() => app?.cleanup());
async function ready(options) { app = await boot(options); await app.login(); }

test('switching chats preserves independent Unicode drafts and a new-chat draft', async () => {
  await ready({ chats: [chat(), chat('two', 'Second chat')] });
  await app.type('prompt', 'new 🦀'); await app.open(); await app.type('prompt', 'first 中文');
  await app.open('two'); await app.type('prompt', 'second 👨‍👩‍👧‍👦');
  await app.open(); expect(app.get('prompt').value).toBe('first 中文');
  expect(app.get('sessions').textContent).toContain('Draft');
  await app.click('new'); expect(app.get('prompt').value).toBe('new 🦀');
  await app.open('two'); expect(app.get('prompt').value).toBe('second 👨‍👩‍👧‍👦');
});

test('the 64-draft limit refuses navigation without discarding any draft', async () => {
  await ready({ chats: Array.from({ length: 65 }, (_, i) => chat(String(i), `Chat ${i}`)) });
  for (let i = 0; i < 64; i++) { await app.open(String(i)); await app.type('prompt', `draft ${i}`); }
  await app.open('64'); await app.type('prompt', 'draft 64'); await app.click('new');
  expect(app.get('title').textContent).toBe('Chat 64');
  expect(app.get('prompt').value).toBe('draft 64');
  expect(app.get('error').textContent).toContain('64 unsent chat drafts');
  await app.type('prompt', ''); await app.open('0'); expect(app.get('prompt').value).toBe('draft 0');
});

test('saved rewind drafts load only when no local draft exists', async () => {
  await ready(); app.details.get('one').draft = 'saved prompt'; await app.open();
  expect(app.get('prompt').value).toBe('saved prompt');
  await app.type('prompt', 'local edit'); await app.click('new'); await app.open();
  expect(app.get('prompt').value).toBe('local edit');
  app.details.get('one').draft_too_large = true; await app.open();
  expect(app.get('error').textContent).toContain('Recover it on the host CLI');
});

test('late metadata and history cannot replace the selected chat', async () => {
  await ready({ chats: [chat(), chat('two', 'Second chat')] });
  const metadata = deferred(), history = deferred();
  app.override(c => c.path === '/api/sessions/one', () => metadata.promise);
  app.override(c => c.path === '/api/sessions/one/messages', () => history.promise);
  await app.open(); await app.open('two');
  metadata.resolve(response({ session: chat('one', 'STALE'), draft: 'STALE' }));
  history.resolve(response({ entries: [entry(99, 'user', 'STALE')], next_before: null })); await app.flush();
  expect(app.get('title').textContent).toBe('Second chat');
  expect(app.get('messages').textContent).not.toContain('STALE');
  expect(app.get('prompt').value).toBe('');
});

test('session search is debounced, URL encoded, and ignores out-of-order responses', async () => {
  await ready(); const first = deferred();
  app.override(c => c.path === '/api/sessions' && c.query.get('search') === 'a&b?', () => first.promise);
  app.override(c => c.path === '/api/sessions' && c.query.get('search') === 'second', () => response({ sessions: [chat('two', 'Correct result')], next_offset: null }));
  const initial = app.calls.length;
  await app.type('search', 'a&b?'); expect(app.calls).toHaveLength(initial);
  await jest.advanceTimersByTimeAsync(250);
  await app.type('search', 'second'); await jest.advanceTimersByTimeAsync(250);
  first.resolve(response({ sessions: [chat('bad', 'STALE')], next_offset: null })); await app.flush();
  expect(app.get('sessions').textContent).toContain('Correct result');
  expect(app.get('sessions').textContent).not.toContain('STALE');
});

test('chat pagination, archive filter and empty search states are visible', async () => {
  await ready();
  app.override(c => c.path === '/api/sessions', c => response({ sessions: c.query.get('archived') === 'true' ? [] : [chat(c.query.get('offset') === '0' ? 'one' : 'two')], next_offset: c.query.get('offset') === '0' ? 1 : null }));
  await app.change('chat-filter', 'false'); expect(app.get('more-sessions').hidden).toBe(false);
  await app.click('more-sessions'); expect(app.get('sessions').querySelectorAll('button.session-btn')).toHaveLength(2);
  expect(app.get('more-sessions').hidden).toBe(true);
  await app.change('chat-filter', 'true'); expect(app.get('sessions').textContent).toContain('No matching chats');
  app.override(c => c.path === '/api/sessions', () => { throw new Error('list offline'); });
  await app.change('chat-filter', 'false'); expect(app.get('error').textContent).toBe('list offline');
  await app.click('more-sessions'); expect(app.get('error').textContent).toBe('list offline');
  await app.type('search', 'fail'); await jest.advanceTimersByTimeAsync(250);
  expect(app.get('error').textContent).toBe('list offline');
});

test('history pagination deduplicates, orders messages and preserves expanded sections', async () => {
  await ready(); let older = false;
  app.override(c => c.path.endsWith('/messages'), c => {
    if (c.query.has('before')) { older = true; return response({ entries: [entry(1), entry(2)], next_before: null }); }
    return response({ entries: [entry(2), entry(3, 'assistant', 'Explanation', true, { reasoning: 'reason', tool_calls: [{ function: { name: 'read_file', arguments: '{}' } }] }), entry(4, 'tool', 'output')], next_before: 2 });
  });
  await app.open(); expect(app.get('older').hidden).toBe(false);
  const details = app.get('messages').querySelector('details'); details.open = true;
  await app.click('older'); expect(older).toBe(true);
  expect([...app.get('messages').querySelectorAll('article')].map(n => n.dataset.seq)).toEqual(['1', '2', '3', '4']);
  expect(app.get('messages').querySelector('details').open).toBe(true);
  expect(app.get('older').hidden).toBe(true);
});

test('including rewound messages refreshes active status without dropping the transcript', async () => {
  await ready(); await app.open();
  app.override(c => c.path.endsWith('/messages'), () => response({ entries: [entry(1, 'user', 'old', false), entry(2, 'system', 'instructions')], next_before: null }));
  app.get('archived').checked = true; await app.change('archived', 'on');
  expect(app.get('messages').querySelector('article').getAttribute('aria-disabled')).toBe('true');
  expect(app.get('messages').textContent).toContain('REWOUND');
  expect(app.get('messages').textContent).toContain('Workspace instructions');
  expect(app.calls.at(-1).query.get('include_archived')).toBe('true');
});

test.each(['count', 'size'])('transcript %s limit preserves the previously rendered history', async kind => {
  await ready(); await app.open();
  const entries = kind === 'count' ? Array.from({ length: 501 }, (_, i) => entry(i)) : [entry(3, 'user', 'x'.repeat(8 * 1024 * 1024))];
  app.override(c => c.path.endsWith('/messages'), () => response({ entries, next_before: 1 }));
  app.state.states = [{ session: 'one', run_id: 'new', phase: 'running', notices: [] }]; await app.poll();
  expect(app.get('error').textContent).toContain('Transcript display limit');
  expect(app.get('messages').textContent).toContain('Saved answer');
  expect(app.get('older').hidden).toBe(true);
});

test('model and user HTML are text, code fences are copyable, and clipboard failure is recoverable', async () => {
  await ready();
  app.messages.set('one', [entry(1, 'user', '<img src=x onerror=alert(1)>'), entry(2, 'assistant', '<script>attack()</script>\n\n```js\nconst x = "<b>";\n```\n\n```\nplain\n```')]);
  await app.open();
  expect(app.get('messages').querySelector('img, script, b')).toBeNull();
  expect(app.get('messages').textContent).toContain('<script>attack()</script>');
  const buttons = app.get('messages').querySelectorAll('.code-block button');
  buttons[0].click(); await app.flush();
  expect(navigator.clipboard.writeText).toHaveBeenCalledWith('const x = "<b>";');
  expect(buttons[0].textContent).toBe('Copied');
  await jest.advanceTimersByTimeAsync(1500);
  expect(buttons[0].textContent).toBe('Copy');
  navigator.clipboard.writeText.mockRejectedValue(new Error('denied'));
  buttons[1].click(); await app.flush(); expect(app.get('error').textContent).toContain('Select the code');
});

test('history failures can be retried from the visible earlier-messages control', async () => {
  await ready(); app.override(c => c.path.endsWith('/messages'), () => { throw new Error('history offline'); });
  await app.open(); expect(app.get('error').textContent).toBe('history offline');
  await app.click('older'); expect(app.get('error').textContent).toBe('history offline');
  await app.change('archived', 'on'); expect(app.get('error').textContent).toBe('history offline');
});

test('a message with pictures lists each by name, size and dimensions', async () => {
  await ready();
  const user = entry(5, 'user', 'What is this?');
  user.message.images = [{ name: 'shots/ui.png', media_type: 'image/png', bytes: 2048, hash: 'x', width: 4, height: 3 }];
  app.messages.get('one').push(user);
  await app.open();
  const text = app.get('messages').textContent;
  expect(text).toContain('shots/ui.png · 2.0 KB · 4×3');
  expect(text).toContain('What is this?');
});

test('one picture sent under two names shows each name\'s marker', async () => {
  await ready();
  const user = entry(5, 'user', 'Two?');
  user.message.images = [
    { name: 'a.png', media_type: 'image/png', bytes: 2048, hash: 'same' },
    { name: 'b.png', media_type: 'image/png', bytes: 2048, hash: 'same' },
  ];
  user.image_markers = { 0: '[image no longer stored: a.png]', 1: '[image no longer stored: b.png]' };
  app.messages.get('one').push(user);
  await app.open();
  const items = [...app.get('messages').querySelectorAll('.message-images li')].map(li => li.textContent);
  expect(items).toEqual(['[image no longer stored: a.png]', '[image no longer stored: b.png]']);
});

test('a picture whose bytes expired shows the marker the server sent instead of its details', async () => {
  await ready();
  const user = entry(5, 'user', 'What is this?');
  user.message.images = [
    { name: 'gone.png', media_type: 'image/png', bytes: 2048, hash: 'old', width: 4, height: 3 },
    { name: 'kept.png', media_type: 'image/png', bytes: 1024, hash: 'new' },
  ];
  user.image_markers = { 0: '[image no longer stored: gone.png]' };
  app.messages.get('one').push(user);
  await app.open();
  const items = [...app.get('messages').querySelectorAll('.message-images li')].map(li => li.textContent);
  expect(items).toEqual(['[image no longer stored: gone.png]', 'kept.png · 1.0 KB']);
});

test('override warnings are said together once when a chat opens, not on later refreshes', async () => {
  await ready({ chats: [chat(), chat('two', 'Second chat')] });
  app.details.get('one').override_warnings = ['temperature is ignored by this model', 'stream=false slows replies'];
  await app.open();
  expect(app.get('toast').textContent).toBe('temperature is ignored by this model · stream=false slows replies');
  app.get('toast').click();
  const reads = () => app.calls.filter(c => c.path === '/api/sessions/one' && c.method === 'GET').length, before = reads();
  app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: [], transcript_version: 2 }]; await app.poll();
  expect(reads()).toBe(before + 1);
  expect(app.get('toast').hidden).toBe(true);
  delete app.details.get('two').override_warnings; await app.open('two');
  expect(app.get('toast').hidden).toBe(true);
});

test('on a phone the page itself scrolls: a new message leaves a reader scrolled up in place, and jumping scrolls the page', async () => {
  await ready(); await app.open();
  const page = { scrollHeight: 2000, scrollTop: 0, clientHeight: 500 };
  Object.defineProperty(document, 'scrollingElement', { configurable: true, get: () => page });
  document.dispatchEvent(new Event('scroll'));
  try {
    app.messages.get('one').push(entry(3, 'assistant', 'New answer'));
    app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: [], transcript_version: 3 }]; await app.poll();
    expect(app.get('messages').textContent).toContain('New answer');
    expect(page.scrollTop).toBe(0);
    expect(app.get('jump-latest').hidden).toBe(false);
    await app.click('jump-latest');
    expect(page.scrollTop).toBe(2000);
    document.querySelector('.conversation').dispatchEvent(new Event('scroll'));
    expect(app.get('jump-latest').hidden).toBe(true);
  } finally { delete document.scrollingElement; }
});

test('a refresh after reading back to the first message does not offer earlier messages again', async () => {
  await ready(); let latest = [entry(2), entry(3, 'assistant', 'Three')];
  app.override(c => c.path.endsWith('/messages'), c => c.query.has('before')
    ? response({ entries: [entry(1), entry(2)], next_before: null })
    : response({ entries: latest, next_before: 2 }));
  await app.open(); expect(app.get('older').hidden).toBe(false);
  await app.click('older'); expect(app.get('older').hidden).toBe(true);
  latest = [entry(2), entry(3, 'assistant', 'Three'), entry(4, 'user', 'Four')];
  app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: [], transcript_version: 4 }]; await app.poll();
  expect([...app.get('messages').querySelectorAll('article')].map(n => n.dataset.seq)).toEqual(['1', '2', '3', '4']);
  expect(app.get('older').hidden).toBe(true);
});

test('a chat with no saved messages shows the empty state, and a picture sent without text shows only its line', async () => {
  await ready({ chats: [chat(), chat('two', 'Second chat')] });
  app.messages.set('two', []); await app.open('two');
  expect(app.get('messages').querySelectorAll('article')).toHaveLength(0);
  expect(app.get('empty').hidden).toBe(false);
  const user = entry(1, 'user', null);
  user.message.images = [{ name: 'ui.png', media_type: 'image/png', bytes: 512, hash: 'x' }];
  app.messages.set('one', [user]); await app.open();
  expect(app.get('messages').querySelector('article').textContent).toBe('USERui.png · 512 B');
});

test('a chat emptied elsewhere shows no messages once its newest page comes back empty', async () => {
  await ready(); await app.open();
  expect(app.get('messages').querySelectorAll('article').length).toBeGreaterThan(0);
  app.messages.set('one', []);
  app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: [], transcript_version: 9 }]; await app.poll();
  expect(app.get('messages').querySelectorAll('article')).toHaveLength(0);
  expect(app.get('empty').hidden).toBe(false);
});

test('the rewound-messages switch with no chat open loads no history', async () => {
  await ready(); const before = app.calls.length;
  app.get('archived').checked = true; await app.change('archived', 'on');
  expect(app.calls.slice(before).some(c => c.path.endsWith('/messages'))).toBe(false);
  expect(app.get('error').hidden).toBe(true);
});

test('DENIED tool calls render as errors (never green checkmarks) via backend tool_outcome or fallback regex', async () => {
  await ready();
  app.messages.set('one', [
    entry(1, 'user', 'Run commands', true),
    {
      ...entry(2, 'assistant', '', true, {
        tool_calls: [
          { id: 'c-denied-backend', function: { name: 'shell', arguments: JSON.stringify({ command: 'rm -rf /tmp/x' }) } },
          { id: 'c-denied-fallback', function: { name: 'shell', arguments: JSON.stringify({ command: 'touch secret' }) } },
          { id: 'c-ok', function: { name: 'shell', arguments: JSON.stringify({ command: 'echo ok' }) } },
        ],
      }),
      is_from_user: false,
      call_summaries: ['shell · rm -rf /tmp/x', 'shell · touch secret', 'shell · echo ok'],
    },
    {
      ...entry(3, 'tool', 'User refused this action', true, { tool_call_id: 'c-denied-backend' }),
      is_from_user: false,
      tool_outcome: 'denied',
    },
    {
      ...entry(4, 'tool', 'DENIED: user refused shell command', true, { tool_call_id: 'c-denied-fallback' }),
    },
    {
      ...entry(5, 'tool', 'ok', true, { tool_call_id: 'c-ok' }),
      is_from_user: false,
      tool_outcome: 'ok',
    },
  ]);
  await app.open('one');

  const steps = [...app.get('messages').querySelectorAll('details.tool-step')];
  expect(steps).toHaveLength(3);

  // Backend tool_outcome: 'denied'
  expect(steps[0].classList.contains('result-err')).toBe(true);
  expect(steps[0].dataset.outcome).toBe('denied');
  expect(steps[0].querySelector('.step-status').classList.contains('err')).toBe(true);
  expect(steps[0].querySelector('.step-status').classList.contains('ok')).toBe(false);
  expect(steps[0].querySelector('summary').title).toBe('shell · rm -rf /tmp/x');

  // Legacy fallback regex matching DENIED:
  expect(steps[1].classList.contains('result-err')).toBe(true);
  expect(steps[1].dataset.outcome).toBe('denied');
  expect(steps[1].querySelector('.step-status').classList.contains('err')).toBe(true);
  expect(steps[1].querySelector('.step-status').classList.contains('ok')).toBe(false);

  // Succeeded tool call still renders ok checkmark
  expect(steps[2].classList.contains('result-err')).toBe(false);
  expect(steps[2].dataset.outcome).toBe('ok');
  expect(steps[2].querySelector('.step-status').classList.contains('ok')).toBe(true);
});
