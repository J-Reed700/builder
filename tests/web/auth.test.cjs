const { boot, response, deferred, chat, entry } = require('./harness.cjs');
let app;
afterEach(() => app?.cleanup());

test('local login is explicit, trims and clears the credential, and authenticates requests', async () => {
  app = await boot();
  expect(app.get('login').hidden).toBe(false);
  await app.login();
  expect(app.get('app').hidden).toBe(false);
  expect(app.get('token').value).toBe('');
  expect(app.get('workspace').textContent).toBe('/fixture');
  expect(localStorage.length).toBe(0);
  const status = app.calls.find(c => c.path === '/api/status');
  expect(status.init.headers['X-Builder-Token']).toBe('fixture-token');
  expect(status.init.cache).toBe('no-store');
  expect(status.init.signal).toBeDefined();
});

test('remembering a token is opt-in and disconnect clears credentials, chats and drafts', async () => {
  app = await boot();
  await app.login(true);
  expect(localStorage.getItem('builder-remote-token')).toBe('fixture-token');
  await app.type('prompt', 'private draft');
  await app.click('disconnect');
  expect(localStorage.length).toBe(0);
  expect(app.get('prompt').value).toBe('');
  expect(app.get('sessions').childElementCount).toBe(0);
  expect(app.get('messages').childElementCount).toBe(0);
  expect(app.get('login').hidden).toBe(false);
  await app.poll();
  expect(app.posts()).toHaveLength(0);
});

test('a saved credential reconnects automatically', async () => {
  app = await boot({ remembered: 'saved-token' });
  expect(app.get('app').hidden).toBe(false);
  expect(app.calls.find(c => c.path === '/api/status').init.headers['X-Builder-Token']).toBe('saved-token');
});

test.each([['invalid token', true], ['Host is busy', false]])('login error %s only discards an invalid remembered token', async (message, discarded) => {
  app = await boot();
  localStorage.setItem('builder-remote-token', 'previous');
  app.override(c => c.path === '/api/status', () => response({ error: message }, 401));
  await app.login(true);
  expect(app.get('app').hidden).toBe(true);
  expect(app.get('error').textContent).toBe(message);
  expect(localStorage.getItem('builder-remote-token')).toBe(discarded ? null : 'previous');
  await app.click('error');
  expect(app.get('error').hidden).toBe(true);
});

test('local storage restrictions do not block an authenticated tab', async () => {
  jest.spyOn(Storage.prototype, 'getItem').mockImplementation(() => { throw new Error('blocked'); });
  jest.spyOn(Storage.prototype, 'setItem').mockImplementation(() => { throw new Error('blocked'); });
  app = await boot();
  await app.login(true);
  expect(app.get('app').hidden).toBe(false);
});

test('non-JSON and empty errors remain readable', async () => {
  app = await boot();
  app.override(c => c.path === '/api/status', () => ({ ok: false, status: 502, json: async () => { throw new Error('HTML'); } }));
  await app.login();
  expect(app.get('error').textContent).toBe('Host returned HTTP 502');
  app.override(c => c.path === '/api/status', () => response({}, 500));
  await app.login();
  expect(app.get('error').textContent).toBe('Request failed');
});

test('a login response arriving after disconnect cannot reopen the app', async () => {
  app = await boot();
  const pending = deferred();
  app.override(c => c.path === '/api/status', () => pending.promise);
  await app.login();
  await app.click('disconnect');
  pending.resolve(response(app.state)); await app.flush();
  expect(app.get('app').hidden).toBe(true);
  expect(app.get('login').hidden).toBe(false);
  expect(app.get('error').hidden).toBe(true);
});

test('host read-only policy locks the permission selector', async () => {
  app = await boot({ status: { approval_locked: true } });
  await app.login();
  expect(app.get('approval-mode').value).toBe('read-only');
  expect(app.get('approval-mode').disabled).toBe(true);
  expect(app.get('permission').textContent).toBe('Read only');
});

test.each([
  [{ mode: 'gateway', connected: false, paired: false }, 'waiting for a computer'],
  [{ mode: 'gateway', connected: false, paired: true, device: { name: 'Workstation' } }, 'Workstation is offline'],
  [{ mode: 'gateway', connected: false, paired: true }, 'Your computer is offline'],
])('gateway setup shows pairing state %#', async (gateway, text) => {
  app = await boot({ gateway });
  expect(app.get('gateway-setup').hidden).toBe(false);
  expect(app.get('login').hidden).toBe(true);
  expect(app.get('gateway-state').textContent).toContain(text);
});

test('gateway reconnects on polling and never stores its placeholder credential', async () => {
  app = await boot({ gateway: { mode: 'gateway', connected: false } });
  app.gateway.status.connected = true;
  await jest.advanceTimersByTimeAsync(1500);
  expect(app.get('app').hidden).toBe(false);
  expect(localStorage.length).toBe(0);
  await app.click('disconnect');
  expect(app.get('gateway-setup').hidden).toBe(false);
});

test('connected gateway goes straight to the workspace', async () => {
  app = await boot({ gateway: { mode: 'gateway', connected: true } });
  expect(app.get('app').hidden).toBe(false);
});

test('pairing commands can be generated and copied, with clipboard fallback', async () => {
  app = await boot({ gateway: { mode: 'gateway', connected: false } });
  app.override(c => c.path.endsWith('/invitations'), () => response({ command: 'buildog remote connect https://example.test --code fixture' }));
  await app.click('create-invitation');
  expect(app.get('invitation').hidden).toBe(false);
  expect(app.get('create-invitation').disabled).toBe(false);
  await app.click('copy-connect');
  expect(navigator.clipboard.writeText).toHaveBeenCalledWith(expect.stringContaining('--code fixture'));
  navigator.clipboard.writeText.mockRejectedValue(new Error('denied'));
  await app.click('copy-connect');
  expect(app.get('error').textContent).toContain('Select the command');
});

test('gateway and invitation errors can recover on a later poll', async () => {
  app = await boot({ gateway: { mode: 'gateway', connected: false } });
  app.override(c => c.path.endsWith('/invitations'), () => response({ error: 'Too many invitations' }, 429));
  await app.click('create-invitation');
  expect(app.get('error').textContent).toBe('Too many invitations');
  expect(app.get('create-invitation').disabled).toBe(false);
  app.override(c => c.path.endsWith('/invitations'), () => ({ ok: false, json: async () => { throw new Error('bad JSON'); } }));
  await app.click('create-invitation');
  expect(app.get('error').textContent).toBe('Could not create a pairing command');
  app.override(c => c.path === '/api/gateway/status', () => response({}, 503));
  await jest.advanceTimersByTimeAsync(1500);
  expect(app.get('error').textContent).toBe('Gateway is unavailable');
});

test('poll failures never submit a write and do not log the user out', async () => {
  app = await boot(); await app.login();
  app.override(c => c.path === '/api/status', () => { throw new Error('offline'); });
  await app.poll();
  expect(app.get('error').textContent).toContain('No action is automatically resubmitted');
  expect(app.get('app').hidden).toBe(false);
  expect(app.posts()).toHaveLength(0);
});

test.each(['unavailable', 'offline', 'invalid JSON', 'different mode'])('initial gateway detection handles %s', async kind => {
  app = await boot({ overrides: [{ match: c => c.path === '/api/gateway/status', handle: () => {
    if (kind === 'offline') throw new Error('Network offline');
    if (kind === 'invalid JSON') return { ok: true, status: 200, json: async () => { throw new Error('bad JSON'); } };
    return response(kind === 'different mode' ? { mode: 'local' } : { error: 'Sign in to gateway' }, kind === 'unavailable' ? 401 : 200);
  } }] });
  expect(app.get(kind === 'unavailable' ? 'gateway-setup' : 'login').hidden).toBe(false);
});

test('gateway host failure returns to setup and polling reports the disconnected host', async () => {
  app = await boot({ gateway: { mode: 'gateway', connected: true }, overrides: [{ match: c => c.path === '/api/status', handle: () => response({ error: 'Host offline' }, 503) }] });
  expect(app.get('gateway-setup').hidden).toBe(false);
  app.gateway.status.connected = false; await jest.advanceTimersByTimeAsync(1500);
  expect(app.get('gateway-state').textContent).toContain('waiting for a computer');
});

test('reconnection opens the latest running chat', async () => {
  app = await boot({ status: { states: [{ session: 'one', run_id: 'run', phase: 'running', notices: [] }] } });
  await app.login(); expect(app.get('title').textContent).toBe('First chat');
});

test('the permission choices follow the host ceiling as it changes, and the badge names the mode in effect', async () => {
  app = await boot({ status: { approval_mode: 'trust', approval_ceiling: 'trust' } });
  await app.login(); await app.open();
  const poll = () => jest.advanceTimersByTimeAsync(10000);
  const select = app.get('approval-mode'), trust = select.querySelector('option[value="trust"]');
  expect([select.value, select.disabled, trust.disabled, select.title]).toEqual(['trust', false, false, '']);
  expect(app.get('permission').textContent).toBe('Auto · all tools approved');
  app.state.approval_ceiling = 'ask'; await poll();
  expect([select.value, trust.disabled]).toEqual(['ask', true]);
  expect(select.title).toContain('caps permissions at ask');
  expect(app.get('permission').textContent).toBe('Changes need approval');
  app.state.states = [{ session: 'one', run_id: 'r', phase: 'running', approval_mode: 'read-only', notices: [] }]; await poll();
  expect([app.get('permission').textContent, app.get('permission').getAttribute('data-mode')]).toEqual(['Read only', 'read-only']);
  // A ceiling this page does not know, or none at all, caps at ask.
  for (const ceiling of ['auto', undefined]) {
    app.state.approval_ceiling = 'trust'; await poll(); expect(trust.disabled).toBe(false);
    app.state.approval_ceiling = ceiling; delete app.state.approval_mode; await poll();
    expect([select.value, select.disabled, trust.disabled]).toEqual(['ask', false, true]);
  }
});

test('a poll answered after disconnect shows no error and keeps the login', async () => {
  app = await boot(); await app.login();
  const pending = deferred(); app.override(c => c.path === '/api/status', () => pending.promise);
  await app.poll(); await app.click('disconnect');
  pending.resolve(response(app.state)); await app.flush();
  expect(app.get('error').hidden).toBe(true);
  expect(app.get('login').hidden).toBe(false);
});

test('a refresh whose history arrives after another chat opened does not show it there', async () => {
  app = await boot({ chats: [chat(), chat('two', 'Second chat')] }); await app.login(); await app.open();
  const late = deferred(); app.override(c => c.path === '/api/sessions/one/messages', () => late.promise);
  app.state.states = [{ session: 'one', run_id: 'r', phase: 'complete', notices: [], transcript_version: 3 }]; await app.poll();
  await app.open('two');
  late.resolve(response({ entries: [entry(9, 'assistant', 'STALE')], next_before: null })); await app.flush();
  expect(app.get('title').textContent).toBe('Second chat');
  expect(app.get('messages').textContent).not.toContain('STALE');
});

test('a gateway that stops answering as a gateway leaves the setup screen as it was', async () => {
  app = await boot({ gateway: { mode: 'gateway', connected: false, paired: true, device: { name: 'Workstation' } } });
  app.gateway.status = null; await jest.advanceTimersByTimeAsync(1500);
  expect(app.get('gateway-setup').hidden).toBe(false);
  expect(app.get('gateway-state').textContent).toContain('Workstation is offline');
  expect(app.get('error').hidden).toBe(true);
});

test('disconnect clears the poll timer and logged-out visibility changes do not schedule polling', async () => {
  app = await boot();
  await app.login();
  await app.click('disconnect');
  const before = app.calls.filter(c => c.path === '/api/status').length;

  // Advancing timers after disconnect must not fire any /api/status polls.
  await jest.advanceTimersByTimeAsync(15000);
  expect(app.calls.filter(c => c.path === '/api/status')).toHaveLength(before);

  // Triggering visibilitychange and wake events while logged out must not schedule polling.
  Object.defineProperty(document, 'hidden', { configurable: true, value: false });
  document.dispatchEvent(new Event('visibilitychange'));
  document.dispatchEvent(new Event('pointerdown'));
  await jest.advanceTimersByTimeAsync(15000);
  expect(app.calls.filter(c => c.path === '/api/status')).toHaveLength(before);
});

test('a changed chat keeps its button, and its text node, so a click across a refresh lands', async () => {
  app = await boot(); await app.login(); await app.open();
  const nodes = () => [app.get('sessions').querySelector('button'), ...[...app.get('sessions').querySelectorAll('button:first-child *')].map(n => n.firstChild),
    ...['archive-chat', 'undo', 'rewind', 'folder'].map(id => app.get(id).firstChild)];
  const before = nodes(), detail = before[2].data;
  app.state.states = [{ run_id: 'r1', session: 'one', phase: 'working', notices: [], todos: [] }];
  await app.poll();
  expect(before[2].data).not.toBe(detail);
  nodes().forEach((node, index) => expect(node).toBe(before[index]));
});

test('unchanged polls preserve session button nodes and disconnect clears pending search timers', async () => {
  app = await boot();
  await app.login();
  const buttonBefore = app.get('sessions').querySelector('button');
  expect(buttonBefore).not.toBeNull();
  await app.poll();
  expect(app.get('sessions').querySelector('button')).toBe(buttonBefore);

  // Typing in sidebar search then disconnecting cancels the debounced /api/sessions fetch.
  const callsBefore = app.calls.filter(c => c.path === '/api/sessions').length;
  await app.type('search', 'abc');
  await app.click('disconnect');
  await jest.advanceTimersByTimeAsync(500);
  expect(app.calls.filter(c => c.path === '/api/sessions')).toHaveLength(callsBefore);
});

test('disconnect resets all store fields via resetStore including host ceiling and history keys', async () => {
  app = await boot({ status: { approval_locked: true, approval_ceiling: 'read-only', max_concurrent_runs: 7 } });
  await app.login();
  await app.open('one');
  const { app: store } = await import('../../remote/web/js/core/state.js');
  store.viewLimited = true;
  store.nextBefore = 42;
  store.unlockedApproval = 'ask';
  store.sidebarCollapsed = true;
  store.modelContextWindows.set('m1', 32768);
  expect(store.readOnlyHost).toBe(true);
  expect(store.maxConcurrentRuns).toBe(7);

  await app.click('disconnect');
  expect(store.readOnlyHost).toBe(false);
  expect(store.approvalTitle).toBe('');
  expect(store.unlockedApproval).toBeUndefined();
  expect(store.approvalCeiling).toBeUndefined();
  expect(store.historyKey).toBe('');
  expect(store.metaKey).toBe('');
  expect(store.nextBefore).toBeNull();
  expect(store.viewLimited).toBe(false);
  expect(store.maxConcurrentRuns).toBe(4);
  expect(store.modelContextWindows.size).toBe(0);
  // Browser-local layout preference must not be desynced from DOM on disconnect.
  expect(store.sidebarCollapsed).toBe(true);
});
