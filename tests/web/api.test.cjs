// Comprehensive unit & SSE stream tests for web/src/lib/api.ts
const { TextEncoder, TextDecoder } = require('node:util');

if (typeof globalThis.TextEncoder === 'undefined') globalThis.TextEncoder = TextEncoder;
if (typeof globalThis.TextDecoder === 'undefined') globalThis.TextDecoder = TextDecoder;

describe('Typed Host API & Server-First Model Discovery (web/src/lib/api.ts)', () => {
  let api;
  const originalFetch = globalThis.fetch;

  beforeAll(async () => {
    api = await import('../../web/src/lib/api.ts');
  });

  afterEach(() => {
    globalThis.fetch = originalFetch;
    localStorage.clear();
    api.setAuthToken('');
  });

  test('ApiError exposes status, body, needsConfirmation, and confirmationFiles', () => {
    const plain = new api.ApiError('Bad request', 400);
    expect(plain.status).toBe(400);
    expect(plain.needsConfirmation).toBe(false);
    expect(plain.confirmationFiles).toEqual([]);

    const confirm = new api.ApiError('Needs confirmation', 409, {
      needs_confirmation: true,
      files: ['src/main.rs', 42, 'README.md'],
    });
    expect(confirm.needsConfirmation).toBe(true);
    expect(confirm.confirmationFiles).toEqual(['src/main.rs', 'README.md']);
  });

  test('auth token epoch, savedToken, rememberToken, and createRequestId handle fallbacks cleanly', () => {
    const e1 = api.setAuthToken('secret-1');
    expect(api.getAuthToken()).toBe('secret-1');
    expect(api.getConnectionEpoch()).toBe(e1);

    api.rememberToken('persisted-token');
    expect(api.savedToken()).toBe('persisted-token');
    api.rememberToken('');
    expect(api.savedToken()).toBe('');

    // Storage failure fallback
    const getSpy = jest.spyOn(Storage.prototype, 'getItem').mockImplementation(() => {
      throw new Error('blocked');
    });
    const setSpy = jest.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
      throw new Error('blocked');
    });
    expect(api.savedToken()).toBe('');
    expect(() => api.rememberToken('abc')).not.toThrow();
    getSpy.mockRestore();
    setSpy.mockRestore();

    expect(api.createRequestId()).toMatch(/^[0-9a-f-]{36}$/i);
    const origCrypto = globalThis.crypto;
    Object.defineProperty(globalThis, 'crypto', {
      configurable: true,
      value: {},
    });
    expect(api.createRequestId()).toMatch(
      /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i,
    );
    Object.defineProperty(globalThis, 'crypto', {
      configurable: true,
      value: origCrypto,
    });
  });

  test('apiRequest handles GET/POST, AbortSignal combinations, non-JSON errors, and epoch changes', async () => {
    api.setAuthToken('tok-123');
    const seen = [];
    globalThis.fetch = jest.fn(async (url, init) => {
      seen.push([url, init]);
      return {
        ok: true,
        status: 200,
        json: async () => ({ workspace: '/repo', states: [] }),
      };
    });

    const controller = new AbortController();
    const res = await api.apiRequest('status', undefined, {
      timeoutMs: 5000,
      signal: controller.signal,
    });
    expect(res.workspace).toBe('/repo');
    expect(seen[0][0]).toBe('/api/status');
    expect(seen[0][1].headers['X-Buildog-Token']).toBe('tok-123');

    // Without AbortSignal.timeout
    const origTimeout = AbortSignal.timeout;
    AbortSignal.timeout = undefined;
    await api.apiRequest('profiles');
    AbortSignal.timeout = origTimeout;

    // Without AbortSignal.any
    const origAny = AbortSignal.any;
    AbortSignal.any = undefined;
    await api.apiRequest('profiles', undefined, { signal: controller.signal });
    AbortSignal.any = origAny;

    // Non-JSON 502 error
    globalThis.fetch = jest.fn(async () => ({
      ok: false,
      status: 502,
      json: async () => {
        throw new Error('not json');
      },
    }));
    await expect(api.getStatus()).rejects.toThrow('Host returned HTTP 502');

    // A reply cut off after its 200 is not an answer
    globalThis.fetch = jest.fn(async () => ({
      ok: true,
      status: 200,
      json: async () => {
        throw new Error('cut off');
      },
    }));
    await expect(api.getStatus()).rejects.toThrow("The host's reply was cut off");

    // Empty JSON error body fallback
    globalThis.fetch = jest.fn(async () => ({
      ok: false,
      status: 500,
      json: async () => ({}),
    }));
    await expect(api.getStatus()).rejects.toThrow('Request failed (HTTP 500)');

    // Epoch changed mid-flight
    globalThis.fetch = jest.fn(async () => {
      api.setAuthToken('changed-mid-flight');
      return { ok: true, status: 200, json: async () => ({}) };
    });
    await expect(api.getStatus()).rejects.toMatchObject({
      status: 499,
      message: 'Connection changed',
    });
  });

  test('getGatewayStatus and createGatewayInvitation cover all gateway states', async () => {
    globalThis.fetch = jest.fn(async () => ({
      ok: false,
      status: 404,
      json: async () => null,
    }));
    expect(await api.getGatewayStatus()).toBeNull();

    globalThis.fetch = jest.fn(async () => ({
      ok: true,
      status: 200,
      json: async () => ({ mode: 'local' }),
    }));
    expect(await api.getGatewayStatus()).toBeNull();

    globalThis.fetch = jest.fn(async () => ({
      ok: true,
      status: 200,
      json: async () => ({ mode: 'gateway', connected: true }),
    }));
    expect(await api.getGatewayStatus()).toEqual({
      mode: 'gateway',
      connected: true,
    });

    globalThis.fetch = jest.fn(async () => ({
      ok: false,
      status: 503,
      json: async () => {
        throw new Error('bad');
      },
    }));
    await expect(api.getGatewayStatus()).rejects.toMatchObject({
      message: 'Gateway is unavailable',
      body: { gateway: true },
    });

    globalThis.fetch = jest.fn(async () => ({
      ok: true,
      status: 200,
      json: async () => ({ command: 'buildog pair abc' }),
    }));
    expect(await api.createGatewayInvitation()).toEqual({
      command: 'buildog pair abc',
    });

    globalThis.fetch = jest.fn(async () => ({
      ok: false,
      status: 429,
      json: async () => {
        throw new Error('bad');
      },
    }));
    await expect(api.createGatewayInvitation()).rejects.toThrow(
      'Could not create a pairing command',
    );
  });

  test('resolveServerFirstModels prioritizes live server discovery and graceful fallback', () => {
    // 1. Live server discovery + pinned session model not in catalog
    const serverRes = api.resolveServerFirstModels({
      response: {
        source: 'server',
        configured_model: 'qwen-coder',
        models: [
          { id: 'qwen-32b', context_window: 131072 },
          { id: 'qwen-coder', context_window: 65536 },
        ],
      },
      pinnedSessionModel: 'pinned-custom',
    });
    expect(serverRes.source).toBe('server');
    expect(serverRes.models[0].id).toBe('pinned-custom');
    expect(serverRes.selectedModel).toBe('pinned-custom');

    // 2. Server list selecting currentSelection, then fallbackId, then first entry
    const currentSel = api.resolveServerFirstModels({
      response: {
        source: 'server',
        configured_model: 'qwen-coder',
        models: [
          { id: 'qwen-32b', context_window: 131072 },
          { id: 'qwen-coder', context_window: 65536 },
        ],
      },
      currentSelection: 'qwen-32b',
    });
    expect(currentSel.selectedModel).toBe('qwen-32b');

    const fallbackSel = api.resolveServerFirstModels({
      response: {
        source: 'server',
        configured_model: 'qwen-coder',
        models: [
          { id: 'qwen-32b', context_window: 131072 },
          { id: 'qwen-coder', context_window: 65536 },
        ],
      },
      currentSelection: 'missing',
    });
    expect(fallbackSel.selectedModel).toBe('qwen-coder');

    const firstSel = api.resolveServerFirstModels({
      response: {
        source: 'server',
        models: [{ id: 'only-server-model', context_window: 32768 }],
      },
    });
    expect(firstSel.selectedModel).toBe('only-server-model');

    // A configured model the server does not list stays offered and selected.
    const unlisted = api.resolveServerFirstModels({
      response: {
        source: 'server',
        configured_model: 'my-alias',
        models: [{ id: 'other-model', context_window: 32768 }],
      },
    });
    expect(unlisted.models.map((m) => m.id)).toEqual(['my-alias', 'other-model']);
    expect(unlisted.selectedModel).toBe('my-alias');

    // 3. Config fallback with response models vs configuredFallback vs empty
    const cfgWithModels = api.resolveServerFirstModels({
      response: {
        source: 'config_fallback',
        models: [{ id: 'cfg-m1' }],
        discovery_error: 'offline',
      },
    });
    expect(cfgWithModels.source).toBe('config_fallback');
    expect(cfgWithModels.discoveryError).toBe('offline');
    expect(cfgWithModels.selectedModel).toBe('cfg-m1');

    const cfgFromProp = api.resolveServerFirstModels({
      response: null,
      configuredFallback: 'local-default',
      error: 'timeout',
    });
    expect(cfgFromProp.source).toBe('config_fallback');
    expect(cfgFromProp.models).toEqual([
      { id: 'local-default', context_window: null },
    ]);
    expect(cfgFromProp.selectedModel).toBe('local-default');
    expect(cfgFromProp.discoveryError).toBe('timeout');

    const completelyEmpty = api.resolveServerFirstModels({ response: null });
    expect(completelyEmpty.models).toEqual([]);
    expect(completelyEmpty.selectedModel).toBe('');
  });

  test('getOverrideSchema returns remote schema or DEFAULT_OVERRIDE_SCHEMA fallback', async () => {
    const customField = {
      key: 'completion.temperature',
      label: 'Temp',
      group: 'Sampling',
      kind: 'slider',
    };
    globalThis.fetch = jest.fn(async () => ({
      ok: true,
      status: 200,
      json: async () => ({ fields: [customField] }),
    }));
    expect(await api.getOverrideSchema()).toEqual({ fields: [customField] });

    globalThis.fetch = jest.fn(async () => ({
      ok: true,
      status: 200,
      json: async () => ({ fields: [] }),
    }));
    expect((await api.getOverrideSchema()).fields).toEqual(
      api.DEFAULT_OVERRIDE_SCHEMA,
    );

    globalThis.fetch = jest.fn(async () => ({
      ok: false,
      status: 404,
      json: async () => ({ error: 'Not found' }),
    }));
    expect((await api.getOverrideSchema()).fields).toEqual(
      api.DEFAULT_OVERRIDE_SCHEMA,
    );
  });

  test('all typed REST endpoint wrappers format paths, query parameters, and payloads accurately', async () => {
    const calls = [];
    globalThis.fetch = jest.fn(async (url, init) => {
      calls.push([url, init?.method, init?.body ? JSON.parse(init.body) : null]);
      if (url.startsWith('/api/files/search')) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            files: ['src/a.rs', { path: 'src/b.rs', size: 120 }],
            truncated: true,
          }),
        };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    });

    await api.getProfiles();
    await api.getModels({ session: 's1', profile: 'local' });
    await api.getModels();
    await api.getSessionRouting('s/1');
    await api.getSessions();
    await api.getSessions({ offset: 20, archived: true, search: 'bug fix' });
    await api.getSessionInfo('s1');
    await api.getSessionHistory('s1');
    await api.getSessionHistory('s1', { before: 15, includeArchived: true });
    await api.manageSession('s1', { action: 'rename', title: 'Renamed' });
    await api.startRun({
      request_id: 'r1',
      approval: 'ask',
      operation: { action: 'message', prompt: 'hi' },
      plan_mode: false,
    });
    await api.pauseRun({ run_id: 'r1' });
    await api.answerApproval({
      run_id: 'r1',
      approval_id: 'a1',
      allow: true,
      scope: 'once',
    });
    await api.getTimeline('s1');
    await api.forkSession('s1', { turn_index: 2 });
    await api.getFolders();
    await api.getFolders('crates');
    await api.getSchedules('sub');
    await api.previewScheduleCadence('every 1h');
    await api.createSchedule({ cadence: 'every 1h', prompt: 'test' });
    await api.manageSchedule('sc1', { action: 'pause' });
    await api.getMemories({ workspace: 'sub', query: 'rust' });
    await api.getMemories();
    await api.mutateMemory({ action: 'consolidate' });
    await api.mutateMemory({
      action: 'remove_stale',
      confirmed: 2,
      workspace: 'sub',
    });
    await api.listFiles();
    await api.listFiles({ path: 'src', workspace: 'sub' });
    const searchRes = await api.searchFiles({ q: 'rs', limit: 5 });
    expect(searchRes).toEqual({
      files: [
        { path: 'src/a.rs', size: 0 },
        { path: 'src/b.rs', size: 120 },
      ],
      truncated: true,
    });
    await api.readFile({ path: 'src/lib.rs', full: true, workspace: 'sub' });
    await api.readFile({ path: 'src/lib.rs' });
    await api.getChanges('sub');
    await api.discardChange({ path: 'src/lib.rs' });
    await api.getWorktrees('s1');
    await api.getWorktreeDiff('child-1');
    await api.getSubagents('s1');
    await api.recoverSubagents('s1');
    await api.stopSubagent('s1', 'call-1');
    await api.messageSubagent('s1', 'child-1', 'continue');
    await api.getMcpApps();
    await api.getMcpAppResource('srv', 'mcp://widget');
    await api.callMcpAppTool({
      server: 'srv',
      tool: 'ping',
      arguments: {},
      session: 's1',
      approval: 'ask',
      plan_mode: false,
    });
    await api.getDiagnostics();
    await api.getCommands();

    const urls = calls.map((c) => c[0]);
    expect(urls).toContain('/api/models?session=s1&profile=local');
    expect(urls).toContain('/api/sessions/s%2F1/routing');
    expect(urls).toContain(
      '/api/sessions/s1/messages?include_archived=true&before=15',
    );
    expect(urls).toContain('/api/schedules/preview?cadence=every+1h');
    expect(urls).toContain('/api/file?path=src%2Flib.rs&full=true&workspace=sub');
    expect(urls).toContain('/api/changes/discard');
  });

  test('connectEventStream parses SSE frames, tolerates malformed data, reconnects on drop, and closes cleanly', async () => {
    jest.useFakeTimers();

    // Unauthenticated or gateway token is a no-op
    api.setAuthToken('');
    const noopSub = api.connectEventStream({ onStatus: () => {} });
    noopSub.close();

    // Non-SSE response does not schedule infinite retries
    api.setAuthToken('live-token');
    const states = [];
    globalThis.fetch = jest.fn(async () => ({
      ok: false,
      status: 404,
      headers: { get: () => 'application/json' },
    }));
    const nonSseSub = api.connectEventStream({
      onStatus: () => {},
      onStreamStateChange: (live) => states.push(live),
    });
    for (let i = 0; i < 6; i += 1) {
      await Promise.resolve();
    }
    expect(states).toContain(false);
    nonSseSub.close();

    // Watchdog abort & close while active watchdogTimer is set
    let abortedByWatchdog = false;
    globalThis.fetch = jest.fn(async (_url, init) => ({
      ok: true,
      status: 200,
      headers: { get: () => 'text/event-stream' },
      body: {
        getReader: () => ({
          read: () =>
            new Promise((_resolve, reject) => {
              init.signal.addEventListener('abort', () => {
                abortedByWatchdog = true;
                reject(new Error('aborted'));
              });
            }),
        }),
      },
    }));
    const watchdogSub = api.connectEventStream({ onStatus: () => {} });
    for (let i = 0; i < 4; i += 1) {
      await Promise.resolve();
    }
    jest.advanceTimersByTime(41_000);
    for (let i = 0; i < 4; i += 1) {
      await Promise.resolve();
    }
    expect(abortedByWatchdog).toBe(true);
    // Let reconnect open a fresh stream with active watchdogTimer, then close() immediately
    jest.advanceTimersByTime(3500);
    for (let i = 0; i < 4; i += 1) {
      await Promise.resolve();
    }
    watchdogSub.close();

    // Real streaming response with valid frame, comment, malformed frame, then drop -> reconnect
    const received = [];
    const liveChanges = [];
    let connectionCount = 0;
    const encoder = new TextEncoder();

    globalThis.fetch = jest.fn(async () => {
      connectionCount += 1;
      const chunks =
        connectionCount === 1
          ? [
              encoder.encode(': keepalive\n\ndata: {"workspace":"/w1","states":[]}\n\n'),
              encoder.encode('data: {bad-json}\n\n'),
            ]
          : [];
      let idx = 0;
      return {
        ok: true,
        status: 200,
        headers: { get: () => 'text/event-stream' },
        body: {
          getReader: () => ({
            read: async () => {
              if (idx < chunks.length) {
                return { value: chunks[idx++], done: false };
              }
              return { value: undefined, done: true };
            },
          }),
        },
      };
    });

    const sub = api.connectEventStream({
      onStatus: (s) => received.push(s),
      onStreamStateChange: (live) => liveChanges.push(live),
    });

    for (let i = 0; i < 10; i += 1) {
      await Promise.resolve();
    }
    expect(received).toEqual([{ workspace: '/w1', states: [] }]);
    expect(liveChanges[0]).toBe(true);

    // Advance timer to trigger reconnect backoff (150ms jittered min)
    jest.advanceTimersByTime(3500);
    for (let i = 0; i < 6; i += 1) {
      await Promise.resolve();
    }
    expect(connectionCount).toBe(2);

    sub.close();

    // Typed delta SSE frames (`delta`, `run_state`, `transcript_dirty`, `notice`, `subagents`) + Last-Event-ID resume
    const typedEvents = [];
    const seenHeaders = [];
    let typedConn = 0;
    globalThis.fetch = jest.fn(async (_url, init) => {
      typedConn += 1;
      seenHeaders.push(init?.headers ?? {});
      const frames =
        typedConn === 1
          ? [
              encoder.encode(
                'id: 41\nevent: delta\ndata: {"seq":41,"session":"s1","run_id":"r1","field":"preview","append":"hi"}\n\n' +
                  'id: 42\nevent: run_state\ndata: {"seq":42,"session":"s1","run_id":"r1","state":{"phase":"running"}}\n\n' +
                  'id: 43\nevent: transcript_dirty\ndata: {"seq":43,"session":"s1","transcript_version":3}\n\n' +
                  'id: 44\nevent: notice\ndata: {"seq":44,"session":"s1","notices":["Running"]}\n\n' +
                  'id: 45\nevent: subagents\ndata: {"seq":45,"subagents":[]}\n\n',
              ),
            ]
          : [];
      let i = 0;
      return {
        ok: true,
        status: 200,
        headers: { get: () => 'text/event-stream' },
        body: {
          getReader: () => ({
            read: async () =>
              i < frames.length
                ? { value: frames[i++], done: false }
                : { value: undefined, done: true },
          }),
        },
      };
    });

    const typedSub = api.connectEventStream({
      onStatus: (s) => typedEvents.push(['status', s]),
      onDelta: (d) => typedEvents.push(['delta', d]),
      onRunState: (r) => typedEvents.push(['run_state', r]),
      onTranscriptDirty: (t) => typedEvents.push(['transcript_dirty', t]),
      onNotice: (n) => typedEvents.push(['notice', n]),
      onSubagents: (sa) => typedEvents.push(['subagents', sa]),
    });
    for (let i = 0; i < 10; i += 1) {
      await Promise.resolve();
    }
    expect(typedEvents.map((e) => e[0])).toEqual([
      'delta',
      'run_state',
      'transcript_dirty',
      'notice',
      'subagents',
    ]);
    // Reconnect must send Last-Event-ID: 45
    jest.advanceTimersByTime(500);
    for (let i = 0; i < 6; i += 1) {
      await Promise.resolve();
    }
    expect(seenHeaders[1]['Last-Event-ID']).toBe('45');
    typedSub.close();

    jest.useRealTimers();
  });
});
