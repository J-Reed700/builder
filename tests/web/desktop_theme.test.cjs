// Unit tests for Tauri 2 desktop bridge (web/src/lib/desktop.ts) and Studio theme hook (web/src/lib/theme.ts).
const React = require('react');
const { act } = React;
const { createRoot } = require('react-dom/client');

describe('Tauri 2 Native Desktop Bridge & Studio Theme', () => {
  let desktop;
  let themeMod;
  let platformMod;

  beforeAll(async () => {
    desktop = await import('../../web/src/lib/desktop.ts');
    themeMod = await import('../../web/src/lib/theme.ts');
    platformMod = await import('../../web/src/lib/platform.ts');
  });

  afterEach(() => {
    delete window.buildogDesktop;
    delete window.__TAURI_INTERNALS__;
    localStorage.clear();
    document.documentElement.removeAttribute('data-theme');
  });

  test('detects bridge availability and invokes all start_*, page_*, update_*, and preview_* commands', async () => {
    expect(desktop.isDesktopPage()).toBe(false);
    expect(desktop.isTauriWindow()).toBe(false);
    expect(desktop.getDesktopToken()).toBeNull();

    // No-op guards when not inside desktop page
    await desktop.pageTheme(true, true);
    await desktop.startTheme(true, true);
    await desktop.pageActivity(1, false);
    expect(await desktop.previewDetectPorts()).toEqual({ urls: [] });
    await expect(desktop.startProjects()).rejects.toThrow(
      'Desktop bridge unavailable',
    );

    // __TAURI_INTERNALS__ bridge (Launcher window)
    const tauriCalls = [];
    window.__TAURI_INTERNALS__ = {
      invoke: jest.fn(async (cmd, args) => {
        tauriCalls.push([cmd, args]);
        if (cmd === 'fail_str') throw 'raw tauri error';
        if (cmd === 'fail_err') throw new Error('typed error');
        return [];
      }),
    };
    expect(desktop.isDesktopPage()).toBe(false);
    expect(desktop.isTauriWindow()).toBe(true);
    await desktop.startProjects();
    await desktop.startOpen('/repo');
    await desktop.startPinProject('/repo', true);
    await desktop.startRemoveProject('/repo');
    await desktop.startReveal('/repo');
    await desktop.startTheme(true, true);
    expect(tauriCalls).toContainEqual([
      'start_theme',
      { light: true, remember: true },
    ]);
    await expect(desktop.invokeDesktop('fail_str')).rejects.toThrow(
      'raw tauri error',
    );
    await expect(desktop.invokeDesktop('fail_err')).rejects.toThrow(
      'typed error',
    );
    delete window.__TAURI_INTERNALS__;

    // window.buildogDesktop bridge (Main Project window)
    const pageCalls = [];
    let failPorts = false;
    window.buildogDesktop = {
      token: 'desktop-host-token',
      invoke: jest.fn(async (cmd, args) => {
        pageCalls.push([cmd, args]);
        if (cmd === 'preview_detect_ports') {
          if (failPorts) throw new Error('probe failed');
          return { urls: ['http://localhost:5173'] };
        }
        if (cmd === 'preview_open') return 'http://localhost:5173';
        if (cmd === 'page_ready') return { light: false };
        if (cmd === 'page_projects') return { current: '/repo', projects: [] };
        return null;
      }),
    };

    expect(desktop.isDesktopPage()).toBe(true);
    expect(desktop.isTauriWindow()).toBe(true);
    expect(desktop.getDesktopToken()).toBe('desktop-host-token');

    await desktop.pageReady();
    await desktop.pageTheme(false, true);
    await desktop.pageActivity(2, true);
    await desktop.pageProjects();
    await desktop.pageOpenProject('/other');
    await desktop.pageReveal();
    await desktop.updateInstall();
    expect(await desktop.previewOpen('localhost:5173')).toBe(
      'http://localhost:5173',
    );
    await desktop.previewClose();
    await desktop.previewReload();
    await desktop.previewPick(true);
    await desktop.previewSplit(640);
    expect(await desktop.previewDetectPorts()).toEqual({
      urls: ['http://localhost:5173'],
    });
    failPorts = true;
    expect(await desktop.previewDetectPorts()).toEqual({ urls: [] });
    await desktop.previewNavigate('back');

    expect(pageCalls.map((c) => c[0])).toEqual(
      expect.arrayContaining([
        'page_ready',
        'page_theme',
        'page_activity',
        'page_projects',
        'page_open_project',
        'page_reveal',
        'update_install',
        'preview_open',
        'preview_close',
        'preview_reload',
        'preview_pick',
        'preview_split',
        'preview_detect_ports',
        'preview_navigate',
      ]),
    );
  });

  test('subscribeDesktopEvents dispatches valid desktop CustomEvents and unsubscribes cleanly', () => {
    const events = [];
    const unsub = desktop.subscribeDesktopEvents((detail) => events.push(detail));

    window.dispatchEvent(new CustomEvent('desktop', { detail: null }));
    window.dispatchEvent(
      new CustomEvent('desktop', { detail: { type: 'palette' } }),
    );
    expect(events).toEqual([{ type: 'palette' }]);

    unsub();
    window.dispatchEvent(
      new CustomEvent('desktop', { detail: { type: 'new-chat' } }),
    );
    expect(events).toHaveLength(1);
  });

  test('useStudioTheme detects stored/attribute/system theme, toggles, and syncs with buildogDesktop', async () => {
    let rejectTheme = false;
    const invoke = jest.fn(async (cmd) => {
      if (cmd === 'page_theme' && rejectTheme) {
        throw new Error('window closing');
      }
      return null;
    });
    window.buildogDesktop = { token: 't', invoke };

    let current = null;
    function Probe() {
      current = themeMod.useStudioTheme();
      return React.createElement('span', { id: 'theme-val' }, current.theme);
    }

    // 1. From data-theme attribute
    document.documentElement.setAttribute('data-theme', 'light');
    const div = document.createElement('div');
    document.body.appendChild(div);
    let root;
    await act(async () => {
      root = createRoot(div);
      root.render(React.createElement(Probe));
    });
    expect(current.theme).toBe('light');

    await act(async () => {
      current.toggleTheme();
    });
    expect(current.theme).toBe('dark');
    expect(document.documentElement.getAttribute('data-theme')).toBe('dark');
    expect(localStorage.getItem('buildog-remote-theme')).toBe('dark');
    expect(invoke).toHaveBeenCalledWith('page_theme', {
      light: false,
      chosen: true,
    });

    rejectTheme = true;
    await act(async () => {
      current.toggleTheme();
    });
    expect(current.theme).toBe('light');
    rejectTheme = false;

    await act(async () => {
      root.unmount();
    });

    // 2. From localStorage directly + matchMedia light fallback + storage error tolerance
    localStorage.setItem('buildog-remote-theme', 'dark');
    await act(async () => {
      root = createRoot(div);
      root.render(React.createElement(Probe));
    });
    expect(current.theme).toBe('dark');
    await act(async () => {
      root.unmount();
    });

    localStorage.clear();
    document.documentElement.removeAttribute('data-theme');
    const origMatch = window.matchMedia;
    window.matchMedia = () => ({ matches: true });
    const getSpy = jest.spyOn(Storage.prototype, 'getItem').mockImplementation(() => {
      throw new Error('denied');
    });
    const setSpy = jest.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
      throw new Error('denied');
    });

    await act(async () => {
      root = createRoot(div);
      root.render(React.createElement(Probe));
    });
    expect(current.theme).toBe('light');
    await act(async () => {
      current.setTheme('dark');
    });
    expect(current.theme).toBe('dark');

    await act(async () => {
      root.unmount();
    });
    getSpy.mockRestore();
    setSpy.mockRestore();
    window.matchMedia = origMatch;
    document.body.innerHTML = '';
  });

  test('useStudioTheme syncs start_theme when running in Tauri Launcher window without buildogDesktop (P1-10)', async () => {
    let rejectStartTheme = false;
    const invoke = jest.fn(async (cmd) => {
      if (cmd === 'start_theme' && rejectStartTheme) {
        throw new Error('launcher closing');
      }
      return null;
    });
    window.__TAURI_INTERNALS__ = { invoke };

    let current = null;
    function Probe() {
      current = themeMod.useStudioTheme();
      return React.createElement('span', null, current.theme);
    }

    document.documentElement.setAttribute('data-theme', 'dark');
    const div = document.createElement('div');
    document.body.appendChild(div);
    let root;
    await act(async () => {
      root = createRoot(div);
      root.render(React.createElement(Probe));
    });
    expect(invoke).toHaveBeenCalledWith('start_theme', {
      light: false,
      remember: false,
    });

    await act(async () => {
      current.toggleTheme();
    });
    expect(current.theme).toBe('light');
    expect(invoke).toHaveBeenCalledWith('start_theme', {
      light: true,
      remember: true,
    });

    rejectStartTheme = true;
    await act(async () => {
      current.toggleTheme();
    });
    expect(current.theme).toBe('dark');

    await act(async () => {
      root.unmount();
    });
    document.body.innerHTML = '';

    // Default fallback to dark when no stored theme, no data-theme attribute, and matchMedia is false
    localStorage.clear();
    document.documentElement.removeAttribute('data-theme');
    delete window.__TAURI_INTERNALS__;
    const origMatch = window.matchMedia;
    window.matchMedia = () => ({ matches: false });
    const div2 = document.createElement('div');
    document.body.appendChild(div2);
    await act(async () => {
      root = createRoot(div2);
      root.render(React.createElement(Probe));
    });
    expect(current.theme).toBe('dark');
    await act(async () => {
      root.unmount();
    });
    window.matchMedia = origMatch;
    document.body.innerHTML = '';
  });

  test('platform helpers format OS-aware reveal labels and modifier shortcuts (P2-5)', () => {
    expect(platformMod.detectClientPlatform('MacIntel', '')).toBe('mac');
    expect(platformMod.detectClientPlatform('', 'Darwin/24.0')).toBe('mac');
    expect(platformMod.detectClientPlatform('Win32', '')).toBe('windows');
    expect(platformMod.detectClientPlatform('Linux x86_64', '')).toBe('linux');
    expect(platformMod.isMacPlatform('MacIntel', '')).toBe(true);
    expect(platformMod.isMacPlatform('Linux', '')).toBe(false);

    expect(platformMod.revealInFileManagerLabel('mac')).toBe('Reveal in Finder');
    expect(platformMod.revealInFileManagerLabel('windows')).toBe(
      'Reveal in Explorer',
    );
    expect(platformMod.revealInFileManagerLabel('linux')).toBe(
      'Show in File Manager',
    );
    expect(typeof platformMod.revealInFileManagerLabel()).toBe('string');

    expect(platformMod.revealWorkspaceLabel('mac')).toBe(
      'Reveal Workspace in Finder',
    );
    expect(platformMod.revealWorkspaceLabel('windows')).toBe(
      'Reveal Workspace in Explorer',
    );
    expect(platformMod.revealWorkspaceLabel('linux')).toBe(
      'Show Workspace in File Manager',
    );
    expect(typeof platformMod.revealWorkspaceLabel()).toBe('string');

    expect(platformMod.formatShortcut('K', 'mac')).toBe('⌘K');
    expect(platformMod.formatShortcut('K', 'windows')).toBe('Ctrl+K');
    expect(platformMod.formatShortcut('K', 'linux')).toBe('Ctrl+K');
    expect(typeof platformMod.formatShortcut('K')).toBe('string');
  });

  test('desktop bridge covers new Preview 2.0, haptic, update_skip, and preference commands gracefully', async () => {
    // No-ops outside desktop page
    await desktop.pageHaptic('selection');
    await desktop.updateSkip('0.2.0');
    await desktop.previewOpenDevtools();
    expect(await desktop.previewSetViewport('tablet')).toBeNull();
    expect(await desktop.previewSnapshot()).toBeNull();

    let shouldFail = false;
    const calls = [];
    window.buildogDesktop = {
      token: 'tok',
      invoke: jest.fn(async (cmd, args) => {
        calls.push([cmd, args]);
        if (shouldFail) throw new Error('unsupported');
        if (cmd === 'preview_set_viewport') {
          return { preset: args.preset, width: 768, height: 1024 };
        }
        if (cmd === 'preview_snapshot') {
          return 'data:image/png;base64,AAAA';
        }
        return null;
      }),
    };

    await desktop.startTheme(true, true, 'system');
    await desktop.pageTheme(false, true, 'system');
    await desktop.pageActivity(1, false, { working: true, progress: 0.5 });
    await desktop.pageHaptic('impact');
    await desktop.updateSkip('0.2.0');
    await desktop.previewSplit(480, 7);
    await desktop.previewOpenDevtools();
    expect(await desktop.previewSetViewport('tablet')).toEqual({
      preset: 'tablet',
      width: 768,
      height: 1024,
    });
    expect(await desktop.previewSnapshot()).toBe('data:image/png;base64,AAAA');
    expect(calls).toContainEqual([
      'start_theme',
      { light: true, remember: true, preference: 'system' },
    ]);
    expect(calls).toContainEqual([
      'page_theme',
      { light: false, chosen: true, preference: 'system' },
    ]);
    expect(calls).toContainEqual([
      'page_activity',
      { waiting: 1, finished: false, working: true, progress: 0.5 },
    ]);
    expect(calls).toContainEqual(['preview_split', { x: 480, seq: 7 }]);

    // Graceful failure fallbacks on older desktop shells
    shouldFail = true;
    await desktop.pageHaptic('success');
    await desktop.updateSkip('0.2.1');
    await desktop.previewOpenDevtools();
    expect(await desktop.previewSetViewport('mobile')).toBeNull();
    expect(await desktop.previewSnapshot()).toBeNull();
  });

  test('useStudioTheme supports system preference listener, accent materials, and View Transitions wipe', async () => {
    localStorage.setItem('buildog-studio-accent', 'amber');
    expect(themeMod.detectInitialAccent()).toBe('amber');
    localStorage.setItem('buildog-studio-accent', 'invalid');
    expect(themeMod.detectInitialAccent()).toBe('cobalt');

    let listener = null;
    let isLight = false;
    const origMatch = window.matchMedia;
    window.matchMedia = (q) => ({
      get matches() {
        return q.includes('light') ? isLight : false;
      },
      addEventListener: (_evt, cb) => {
        if (q.includes('light')) listener = cb;
      },
      removeEventListener: () => {},
    });

    const animateSpy = jest.fn();
    document.documentElement.animate = animateSpy;
    document.startViewTransition = jest.fn((cb) => {
      cb();
      return { ready: Promise.resolve() };
    });

    let current = null;
    function Probe() {
      current = themeMod.useStudioTheme();
      return React.createElement('span', null, `${current.theme}:${current.accent}`);
    }

    const div = document.createElement('div');
    document.body.appendChild(div);
    let root;
    await act(async () => {
      root = createRoot(div);
      root.render(React.createElement(Probe));
    });

    expect(current.preference).toBe('system');
    expect(current.theme).toBe('dark');

    // Simulate OS switching to light mode
    isLight = true;
    await act(async () => {
      listener?.();
    });
    expect(current.theme).toBe('light');

    // Switch preference via View Transition + update accent
    await act(async () => {
      current.setThemePreference('dark', { x: 100, y: 50 });
      current.setAccent('cyan');
    });
    expect(current.theme).toBe('dark');
    expect(current.accent).toBe('cyan');
    expect(document.documentElement.getAttribute('data-accent')).toBe('cyan');
    expect(document.startViewTransition).toHaveBeenCalled();

    // System preference sync with desktop & tauri bridges
    window.buildogDesktop = { token: 't', invoke: jest.fn(async () => null) };
    await act(async () => {
      current.setThemePreference('system');
    });
    expect(window.buildogDesktop.invoke).toHaveBeenCalledWith('page_theme', {
      light: true,
      chosen: true,
      preference: 'system',
    });
    delete window.buildogDesktop;
    window.__TAURI_INTERNALS__ = { invoke: jest.fn(async () => null) };
    await act(async () => {
      current.setThemePreference('system');
    });
    expect(window.__TAURI_INTERNALS__.invoke).toHaveBeenCalledWith(
      'start_theme',
      { light: true, remember: true, preference: 'system' },
    );

    // Storage error tolerance for accent
    const setSpy = jest.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
      throw new Error('blocked');
    });
    const getSpy = jest.spyOn(Storage.prototype, 'getItem').mockImplementation(() => {
      throw new Error('blocked');
    });
    expect(themeMod.detectInitialAccent()).toBe('cobalt');
    await act(async () => {
      current.setAccent('violet');
    });
    setSpy.mockRestore();
    getSpy.mockRestore();

    await act(async () => {
      root.unmount();
    });
    delete document.startViewTransition;
    delete document.documentElement.animate;
    window.matchMedia = origMatch;
    document.body.innerHTML = '';
  });
});
