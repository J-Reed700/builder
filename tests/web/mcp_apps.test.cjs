const { boot, response, chat } = require('./harness.cjs');

let app;
afterEach(() => app?.cleanup());

const route = (path, value, status = 200, method = 'GET') =>
  app.override(c => c.path === path && c.method === method, () => response(value, status));
const post = path => app.posts(path).at(-1)?.body;

describe('sandboxed MCP App widgets', () => {
  test('mounts sandboxed iframe without allow-same-origin, handles postMessage ready/action, and gates Ask approval', async () => {
    app = await boot({ chats: [chat('one', 'MCP chat')] });
    route('/api/mcp/apps', {
      apps: [
        {
          server: 'tests',
          uri: 'ui://tests/matrix',
          name: 'Test Matrix',
          kind: 'json',
          tools: ['run_suite'],
        },
        {
          server: 'docs',
          uri: 'ui://docs/card',
          name: 'Docs Card',
          kind: 'html',
          tools: [],
        },
        {
          server: 'badjson',
          uri: 'ui://badjson/card',
          name: 'Broken JSON',
          kind: 'json',
          tools: ['ping'],
        },
      ],
    });
    app.override(
      c => c.path === '/api/mcp/apps/resource' && c.query.get('server') === 'tests',
      () => response({ contents: [{ uri: 'ui://tests/matrix', mime_type: 'application/vnd.builder.mcp-app+json', text: '{"title":"Matrix","items":[]}' }] }),
    );
    app.override(
      c => c.path === '/api/mcp/apps/resource' && c.query.get('server') === 'docs',
      () => response({ contents: [{ uri: 'ui://docs/card', mime_type: 'text/html', text: '<p>Docs</p>' }] }),
    );
    app.override(
      c => c.path === '/api/mcp/apps/resource' && c.query.get('server') === 'badjson',
      () => response({ contents: [{ uri: 'ui://badjson/card', mime_type: 'application/vnd.builder.mcp-app+json', text: '{not-json' }] }),
    );

    await app.login();
    await app.open('one');

    const panel = app.get('mcp-apps-panel');
    expect(panel.hidden).toBe(false);
    const frames = panel.querySelectorAll('iframe.mcp-app-frame');
    expect(frames).toHaveLength(3);
    for (const frame of frames) {
      expect(frame.getAttribute('sandbox')).toBe('allow-scripts');
      expect(frame.getAttribute('sandbox')).not.toContain('allow-same-origin');
      expect(frame.getAttribute('src')).toBe('/api/mcp/apps/frame');
    }

    const fakeWin = { postMessage: jest.fn() };
    Object.defineProperty(frames[0], 'contentWindow', { value: fakeWin, configurable: true });
    const fakeDocsWin = { postMessage: jest.fn() };
    Object.defineProperty(frames[1], 'contentWindow', { value: fakeDocsWin, configurable: true });

    // Unrelated source or non-object payload is ignored.
    window.dispatchEvent(new MessageEvent('message', { source: window, data: { type: 'mcp_app_ready' } }));
    window.dispatchEvent(new MessageEvent('message', { source: fakeWin, data: null }));
    expect(fakeWin.postMessage).not.toHaveBeenCalled();

    // mcp_app_ready sends mcp_app_render with parsed JSON / HTML payload.
    window.dispatchEvent(new MessageEvent('message', { source: fakeWin, data: { type: 'mcp_app_ready' } }));
    expect(fakeWin.postMessage).toHaveBeenCalledWith(
      expect.objectContaining({
        type: 'mcp_app_render',
        server: 'tests',
        kind: 'json',
        data: { title: 'Matrix', items: [] },
      }),
      '*',
    );
    window.dispatchEvent(new MessageEvent('message', { source: fakeDocsWin, data: { type: 'mcp_app_ready' } }));
    expect(fakeDocsWin.postMessage).toHaveBeenCalledWith(
      expect.objectContaining({ type: 'mcp_app_render', kind: 'html', html: '<p>Docs</p>' }),
      '*',
    );

    // Empty tool name on docs card (no defaultTool) is ignored cleanly.
    window.dispatchEvent(new MessageEvent('message', { source: fakeDocsWin, data: { type: 'mcp_app_action' } }));
    expect(app.posts('/api/mcp/apps/call')).toHaveLength(0);

    // Completed tool call posts mcp_app_result back into iframe; array arguments are rejected to {}.
    route('/api/mcp/apps/call', { status: 'completed', text: 'PASS 29ms', is_error: false }, 200, 'POST');
    window.dispatchEvent(new MessageEvent('message', { source: fakeWin, data: { type: 'mcp_app_action', arguments: { filter: 'auth' } } }));
    await app.flush();
    expect(post('/api/mcp/apps/call')).toEqual({
      server: 'tests',
      tool: 'run_suite',
      arguments: { filter: 'auth' },
      session: 'one',
      approval: 'ask',
      plan_mode: false,
    });
    expect(fakeWin.postMessage).toHaveBeenLastCalledWith({ type: 'mcp_app_result', ok: true, text: 'PASS 29ms' }, '*');

    window.dispatchEvent(new MessageEvent('message', { source: fakeWin, data: { type: 'mcp_app_action', arguments: ['not-an-object'] } }));
    await app.flush();
    expect(post('/api/mcp/apps/call')).toEqual({
      server: 'tests',
      tool: 'run_suite',
      arguments: {},
      session: 'one',
      approval: 'ask',
      plan_mode: false,
    });

    // The composer's mode goes with the call, as it does with a run.
    await app.change('approval-mode', 'read-only');
    await app.click('plan-toggle');
    window.dispatchEvent(new MessageEvent('message', { source: fakeWin, data: { type: 'mcp_app_action' } }));
    await app.flush();
    expect(post('/api/mcp/apps/call')).toMatchObject({ approval: 'read-only', plan_mode: true });
    // The host goes by the saved mode too, so the change is there before the call.
    const sent = app.calls.filter(c => c.method === 'POST').map(c => c.path);
    expect(sent.slice(-2)).toEqual(['/api/sessions/one', '/api/mcp/apps/call']);
    expect(post('/api/sessions/one')).toEqual({ action: 'plan_mode', on: true });
    await app.change('approval-mode', 'ask');
    await app.click('plan-toggle');

    // 202 awaiting_approval surfaces approval card, allows completion to update iframe, and denial notifies iframe.
    route('/api/mcp/apps/call', {
      status: 'awaiting_approval',
      approval_id: 'mcp-app-1',
      server: 'tests',
      tool: 'run_suite',
      description: 'mcp · mcp__tests__run_suite',
    }, 202, 'POST');
    window.dispatchEvent(new MessageEvent('message', { source: fakeWin, data: { type: 'mcp_app_action', tool: 'run_suite' } }));
    await app.flush();
    expect(fakeWin.postMessage).toHaveBeenLastCalledWith({ type: 'mcp_app_result', ok: true, text: 'Awaiting approval…' }, '*');
    // Duplicate awaiting_approval refreshes existing entry cleanly.
    window.dispatchEvent(new MessageEvent('message', { source: fakeWin, data: { type: 'mcp_app_action', tool: 'run_suite' } }));
    await app.flush();
    expect(app.get('approval').hidden).toBe(false);
    expect(app.get('approval-source').textContent).toBe('MCP App: tests');
    expect(app.get('action').textContent).toBe('mcp · mcp__tests__run_suite');

    route('/api/approval', {
      accepted: true,
      status: 'completed',
      result: { server: 'tests', tool: 'run_suite', text: 'Approved suite ok', is_error: false },
    }, 200, 'POST');
    await app.click('allow');
    expect(post('/api/approval')).toEqual({ run_id: '', approval_id: 'mcp-app-1', allow: true });
    expect(fakeWin.postMessage).toHaveBeenLastCalledWith({ type: 'mcp_app_result', ok: true, text: 'Approved suite ok' }, '*');

    // Approval without inline result payload and denial both notify the mounted widget.
    route('/api/mcp/apps/call', {
      status: 'awaiting_approval',
      approval_id: 'mcp-app-2',
      server: 'tests',
      tool: 'run_suite',
      description: 'mcp · mcp__tests__run_suite',
    }, 202, 'POST');
    window.dispatchEvent(new MessageEvent('message', { source: fakeWin, data: { type: 'mcp_app_action', tool: 'run_suite' } }));
    await app.flush();
    route('/api/approval', { accepted: true, status: 'completed' }, 200, 'POST');
    await app.click('allow');
    expect(fakeWin.postMessage).toHaveBeenLastCalledWith({ type: 'mcp_app_result', ok: true, text: 'Done' }, '*');

    route('/api/mcp/apps/call', {
      status: 'awaiting_approval',
      approval_id: 'mcp-app-3',
      server: 'tests',
      tool: 'run_suite',
      description: 'mcp · mcp__tests__run_suite',
    }, 202, 'POST');
    window.dispatchEvent(new MessageEvent('message', { source: fakeWin, data: { type: 'mcp_app_action', tool: 'run_suite' } }));
    await app.flush();
    route('/api/approval', { accepted: true, status: 'denied' }, 200, 'POST');
    await app.click('deny');
    expect(fakeWin.postMessage).toHaveBeenLastCalledWith({ type: 'mcp_app_result', ok: false, text: 'Denied' }, '*');

    // A call that is no longer allowed once it is approved says so in the widget.
    route('/api/mcp/apps/call', {
      status: 'awaiting_approval',
      approval_id: 'mcp-app-4',
      server: 'tests',
      tool: 'run_suite',
      description: 'mcp · mcp__tests__run_suite',
    }, 202, 'POST');
    window.dispatchEvent(new MessageEvent('message', { source: fakeWin, data: { type: 'mcp_app_action', tool: 'run_suite' } }));
    await app.flush();
    route('/api/approval', { error: 'Denied by a rule' }, 403, 'POST');
    await app.click('allow');
    expect(fakeWin.postMessage).toHaveBeenLastCalledWith({ type: 'mcp_app_result', ok: false, text: 'Denied by a rule' }, '*');

    // Error from POST /api/mcp/apps/call surfaces error banner and notifies frame.
    route('/api/mcp/apps/call', { error: 'Read-only forbidden' }, 403, 'POST');
    window.dispatchEvent(new MessageEvent('message', { source: fakeWin, data: { type: 'mcp_app_action', tool: 'run_suite' } }));
    await app.flush();
    expect(app.get('error').textContent).toBe('Read-only forbidden');
    expect(fakeWin.postMessage).toHaveBeenLastCalledWith({ type: 'mcp_app_result', ok: false, text: 'Read-only forbidden' }, '*');
  });

  test('handles missing /api/mcp/apps route and resource fetch errors cleanly', async () => {
    app = await boot({ chats: [chat('one', 'Chat')] });
    route('/api/mcp/apps', { error: 'Not found' }, 404);
    await app.login();
    expect(app.get('mcp-apps-panel').hidden).toBe(true);

    // Resource read failure still mounts fallback safely.
    route('/api/mcp/apps', { apps: [{ server: 's', uri: 'ui://s/w', name: 'Widget', tools: [] }] });
    route('/api/mcp/apps/resource', { error: 'read err' }, 409);
    await app.open('one');
    expect(app.get('mcp-apps-panel').hidden).toBe(false);

    await app.click('disconnect');
    expect(app.get('mcp-apps-panel').hidden).toBe(true);
    const { loadMcpApps } = await import('../../remote/web/js/areas/mcp_apps.js');
    await loadMcpApps();
    expect(app.get('mcp-apps-panel').hidden).toBe(true);
  });
});
