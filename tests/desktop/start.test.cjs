// Studio Project Launcher UI tests (React 19 + TypeScript): search, keyboard navigation,
// pin/reveal/remove quick actions, drag-and-drop, and inline errors.
const React = require('react');
const { act } = React;
const { createRoot } = require('react-dom/client');

let root = null;
let container = null;

function setInputValue(input, value) {
  const setter = Object.getOwnPropertyDescriptor(
    window.HTMLInputElement.prototype,
    'value',
  ).set;
  setter.call(input, value);
  input.dispatchEvent(new Event('input', { bubbles: true }));
}

const flush = async () => {
  await act(async () => {
    for (let i = 0; i < 6; i += 1) {
      await Promise.resolve();
    }
  });
};

async function mountLauncher(initialProjects, customHandler = null) {
  const { LauncherApp } = await import('../../web/src/launcher/LauncherApp.tsx');
  let projects = initialProjects.map((item) => ({ ...item }));

  const calls = [];
  const invoke = jest.fn(async (command, args) => {
    calls.push([command, args]);
    if (customHandler) {
      const handled = await customHandler(command, args, projects);
      if (handled !== undefined) return handled;
    }
    if (command === 'start_projects') {
      return projects.map((item) => ({ ...item }));
    }
    if (command === 'start_pin_project') {
      const found = projects.find((p) => p.path === args.path);
      if (found) found.pinned = args.pinned;
      return null;
    }
    if (command === 'start_remove_project') {
      projects = projects.filter((p) => p.path !== args.path);
      return null;
    }
    if (command === 'start_reveal' || command === 'start_open') {
      return null;
    }
    return null;
  });

  window.__TAURI_INTERNALS__ = { invoke };
  container = document.createElement('div');
  document.body.innerHTML = '';
  document.body.appendChild(container);

  await act(async () => {
    root = createRoot(container);
    root.render(React.createElement(LauncherApp));
  });
  await flush();
  return { invoke, calls };
}

afterEach(async () => {
  if (root) {
    await act(async () => {
      root.unmount();
    });
    root = null;
  }
  delete window.__TAURI_INTERNALS__;
  document.body.innerHTML = '';
});

describe('Buildog Studio Project Launcher', () => {
  const nowSec = Math.floor(Date.now() / 1000);
  const sampleProjects = () => [
    {
      name: 'buildog',
      path: '/Users/alice/Code/buildog',
      short_path: '~/Code/buildog',
      pinned: true,
      last_opened: nowSec - 20,
      git_branch: 'main',
      git_dirty: true,
      open: true,
    },
    {
      name: 'design-system',
      path: '/Users/alice/Code/design-system',
      short_path: '~/Code/design-system',
      pinned: false,
      last_opened: nowSec - 7200,
      git_branch: 'feat/tokens',
      git_dirty: false,
      open: false,
    },
    {
      name: 'api-gateway',
      path: '/Users/alice/Work/api-gateway',
      short_path: '~/Work/api-gateway',
      pinned: false,
      last_opened: nowSec - 86400,
      git_branch: null,
      git_dirty: false,
      open: false,
    },
  ];

  test('renders Pinned and Recent sections with open badge, git branch, dirty dot, and relative time', async () => {
    await mountLauncher(sampleProjects());

    expect(document.getElementById('pinned').hidden).toBe(false);
    expect(document.getElementById('recent').hidden).toBe(false);
    expect(document.getElementById('empty-state').hidden).toBe(true);
    expect(document.activeElement).toBe(document.getElementById('search'));

    const pinnedRows = document.querySelectorAll('#pinned-projects .project-row');
    const recentRows = document.querySelectorAll('#projects .project-row');
    expect(pinnedRows).toHaveLength(1);
    expect(recentRows).toHaveLength(2);

    expect(pinnedRows[0].querySelector('.project-name').textContent).toBe('buildog');
    expect(pinnedRows[0].querySelector('.badge-open').textContent).toContain('open');
    expect(pinnedRows[0].querySelector('.branch-name').textContent).toBe('main');
    expect(pinnedRows[0].querySelector('.git-dirty-dot')).not.toBeNull();
    expect(pinnedRows[0].querySelector('.project-path').textContent).toBe('~/Code/buildog');
    expect(pinnedRows[0].querySelector('.project-time').textContent).toBe('Just now');

    expect(recentRows[0].querySelector('.project-time').textContent).toBe('2h ago');
    expect(recentRows[0].querySelector('.git-dirty-dot')).toBeNull();
    expect(recentRows[1].querySelector('.project-time').textContent).toBe('Yesterday');
  });

  test('filters instantaneously by name, path, or branch and navigates with ArrowDown/ArrowUp/Enter/Escape', async () => {
    const { calls } = await mountLauncher(sampleProjects());
    const search = document.getElementById('search');

    await act(async () => {
      setInputValue(search, 'tokens');
    });
    expect(document.getElementById('pinned').hidden).toBe(true);
    const matching = document.querySelectorAll('.project-row');
    expect(matching).toHaveLength(1);
    expect(matching[0].dataset.path).toBe('/Users/alice/Code/design-system');

    // Escape clears filter
    await act(async () => {
      document.dispatchEvent(
        new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }),
      );
    });
    expect(search.value).toBe('');
    expect(document.querySelectorAll('.project-row')).toHaveLength(3);

    // ArrowDown moves selection to second project (design-system), Enter opens it
    await act(async () => {
      document.dispatchEvent(
        new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true, cancelable: true }),
      );
    });
    const rows = document.querySelectorAll('.project-row');
    expect(rows[1].classList.contains('is-selected')).toBe(true);

    await act(async () => {
      document.dispatchEvent(
        new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }),
      );
    });
    await flush();
    expect(calls.at(-1)).toEqual(['start_open', { path: '/Users/alice/Code/design-system' }]);
  });

  test('quick actions pin/unpin, reveal, and remove without opening the project', async () => {
    const { calls } = await mountLauncher(sampleProjects());

    const firstRecent = document.querySelector('#projects .project-row');
    await act(async () => {
      firstRecent.querySelector('.action-pin').click();
    });
    await flush();
    expect(calls).toContainEqual([
      'start_pin_project',
      { path: '/Users/alice/Code/design-system', pinned: true },
    ]);
    expect(document.querySelectorAll('#pinned-projects .project-row')).toHaveLength(2);

    const pinnedFirst = document.querySelector('#pinned-projects .project-row');
    await act(async () => {
      pinnedFirst.querySelector('.action-reveal').click();
    });
    await flush();
    expect(calls).toContainEqual(['start_reveal', { path: '/Users/alice/Code/buildog' }]);

    const remainingRecent = document.querySelector('#projects .project-row');
    await act(async () => {
      remainingRecent.querySelector('.action-remove').click();
    });
    await flush();
    expect(calls).toContainEqual([
      'start_remove_project',
      { path: '/Users/alice/Work/api-gateway' },
    ]);
    expect(document.getElementById('recent').hidden).toBe(true);
    expect(calls.some(([cmd]) => cmd === 'start_open')).toBe(false);
  });

  test('displays crisp inline error banner when start_open rejects and supports drag-and-drop', async () => {
    const { calls } = await mountLauncher(sampleProjects(), async (command, args) => {
      if (command === 'start_open' && args.path === '/Users/alice/Code/buildog') {
        throw '/Users/alice/Code/buildog does not exist';
      }
      return undefined;
    });

    await act(async () => {
      document.querySelector('.project-main').click();
    });
    await flush();

    const banner = document.getElementById('error-banner');
    expect(banner.hidden).toBe(false);
    expect(document.getElementById('error-text').textContent).toContain('does not exist');

    await act(async () => {
      document.getElementById('error-dismiss').click();
    });
    expect(banner.hidden).toBe(true);

    // Native start-drag enter + drop
    await act(async () => {
      window.dispatchEvent(
        new CustomEvent('start-drag', { detail: { type: 'enter', paths: ['/tmp/dropped'] } }),
      );
    });
    expect(document.getElementById('drop-overlay').hidden).toBe(false);

    await act(async () => {
      window.dispatchEvent(
        new CustomEvent('start-drag', { detail: { type: 'drop', paths: ['/tmp/dropped'] } }),
      );
    });
    await flush();
    expect(document.getElementById('drop-overlay').hidden).toBe(true);
    expect(calls.at(-1)).toEqual(['start_open', { path: '/tmp/dropped' }]);
  });
});
