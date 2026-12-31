// Unit tests for Tauri 2 desktop bridge (web/src/lib/desktop.ts) and Studio theme hook (web/src/lib/theme.ts).
const React = require('react');
const { act } = React;
const { createRoot } = require('react-dom/client');

describe('Tauri 2 Native Desktop Bridge & Studio Theme', () => {
  let desktop;
  let themeMod;

  beforeAll(async () => {
    desktop = await import('../../web/src/lib/desktop.ts');
    themeMod = await import('../../web/src/lib/theme.ts');
  });

  afterEach(() => {
    delete window.builderDesktop;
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
    await expect(desktop.invokeDesktop('fail_str')).rejects.toThrow(
      'raw tauri error',
    );
    await expect(desktop.invokeDesktop('fail_err')).rejects.toThrow(
      'typed error',
    );
    delete window.__TAURI_INTERNALS__;

    // window.builderDesktop bridge (Main Project window)
    const pageCalls = [];
    let failPorts = false;
    window.builderDesktop = {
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

  test('useStudioTheme detects stored/attribute/system theme, toggles, and syncs with builderDesktop', async () => {
    let rejectTheme = false;
    const invoke = jest.fn(async (cmd) => {
      if (cmd === 'page_theme' && rejectTheme) {
        throw new Error('window closing');
      }
      return null;
    });
    window.builderDesktop = { token: 't', invoke };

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
    expect(localStorage.getItem('builder-remote-theme')).toBe('dark');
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
    localStorage.setItem('builder-remote-theme', 'dark');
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
});
