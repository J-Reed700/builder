// React 19 Studio UI & Rust Wire-Contract Fixture Verification Suite (tests/web/fixtures/*.json).
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const React = require('react');
const { act } = React;
const { createRoot } = require('react-dom/client');

const fixture = (name) =>
  JSON.parse(readFileSync(join(__dirname, 'fixtures', `${name}.json`), 'utf8'));

function setInputValue(el, value) {
  const proto =
    el.tagName === 'TEXTAREA'
      ? window.HTMLTextAreaElement.prototype
      : window.HTMLInputElement.prototype;
  const setter = Object.getOwnPropertyDescriptor(proto, 'value').set;
  setter.call(el, value);
  el.dispatchEvent(new Event('input', { bubbles: true }));
}

const flush = async () => {
  await act(async () => {
    for (let i = 0; i < 6; i += 1) {
      await Promise.resolve();
    }
  });
};

describe('React 19 Studio Dialogs & Rust Wire-Contract Fixtures', () => {
  let ToastProvider;
  let ScheduleStudioModal;
  let MemoryStudioModal;
  let DoctorStudioModal;
  let SettingsStudioModal;
  let CommandPaletteModal;
  let root = null;
  let container = null;
  const originalFetch = globalThis.fetch;

  beforeAll(async () => {
    ({ ToastProvider } = await import('../../web/src/components/ui/ToastStack.tsx'));
    ({ ScheduleStudioModal } = await import(
      '../../web/src/mission-control/ScheduleStudioModal.tsx'
    ));
    ({ MemoryStudioModal } = await import(
      '../../web/src/mission-control/MemoryStudioModal.tsx'
    ));
    ({ DoctorStudioModal } = await import(
      '../../web/src/mission-control/DoctorStudioModal.tsx'
    ));
    ({ SettingsStudioModal } = await import(
      '../../web/src/mission-control/SettingsStudioModal.tsx'
    ));
    ({ CommandPaletteModal } = await import(
      '../../web/src/mission-control/CommandPaletteModal.tsx'
    ));
  }, 20_000);

  beforeEach(() => {
    container = document.createElement('div');
    document.body.appendChild(container);
  });

  afterEach(async () => {
    if (root) {
      await act(async () => {
        root.unmount();
      });
      root = null;
    }
    globalThis.fetch = originalFetch;
    document.body.innerHTML = '';
  });

  test('ScheduleStudioModal renders schedules.json fixture and blocks invalid "tortillas" cadence client-side', async () => {
    const schedulesFixture = fixture('schedules');
    const modelsFixture = fixture('models');

    globalThis.fetch = jest.fn(async (url) => {
      if (url.startsWith('/api/schedules/preview')) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            valid: true,
            formatted: 'every 1h',
            next_runs: [1800000000],
          }),
        };
      }
      if (url.startsWith('/api/schedules')) {
        return { ok: true, status: 200, json: async () => schedulesFixture };
      }
      if (url.startsWith('/api/models')) {
        return { ok: true, status: 200, json: async () => modelsFixture };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    });

    await act(async () => {
      root = createRoot(container);
      root.render(
        React.createElement(
          ToastProvider,
          null,
          React.createElement(ScheduleStudioModal, {
            open: true,
            onOpenChange: () => {},
            profiles: [
              {
                name: 'local',
                model: modelsFixture.configured_model || 'local-m',
              },
            ],
            defaultProfile: 'local',
            approvalCeiling: 'ask',
            workspace: '',
          }),
        ),
      );
    });
    await flush();

    const dialog = document.getElementById('schedules-dialog');
    expect(dialog).not.toBeNull();
    expect(document.getElementById('schedules-list').textContent).toContain(
      schedulesFixture.schedules[0].prompt,
    );

    // Editing the cron schedule offers a cadence the host accepts, unchanged.
    const button = (name) =>
      [...dialog.querySelectorAll('button')].filter(
        (b) => (b.getAttribute('aria-label') || b.textContent).trim() === name,
      );
    expect(button('Ask')).toHaveLength(0);
    await act(async () => {
      button('Edit')[1].click();
    });
    expect(document.getElementById('sched-cadence').value).toBe(
      'cron 0 9 * * 1-5 America/Chicago',
    );
    expect(dialog.textContent).not.toContain('Invalid cadence');

    const cadenceInput = document.getElementById('sched-cadence');
    await act(async () => {
      setInputValue(cadenceInput, 'tortillas');
    });
    expect(dialog.textContent).toContain('Invalid cadence "tortillas"');
  });

  test('MemoryStudioModal, DoctorStudioModal, SettingsStudioModal, and CommandPaletteModal consume Rust fixtures cleanly', async () => {
    const memoriesFixture = fixture('memories');
    const diagnosticsFixture = fixture('diagnostics');
    const commandsFixture = fixture('commands');
    const routingFixture = fixture('routing');
    const modelsFixture = fixture('models');

    globalThis.fetch = jest.fn(async (url) => {
      if (url.startsWith('/api/memories')) {
        return { ok: true, status: 200, json: async () => memoriesFixture };
      }
      if (url.startsWith('/api/diagnostics')) {
        return { ok: true, status: 200, json: async () => diagnosticsFixture };
      }
      if (url.includes('/routing')) {
        return { ok: true, status: 200, json: async () => routingFixture };
      }
      if (url.startsWith('/api/models')) {
        return { ok: true, status: 200, json: async () => modelsFixture };
      }
      return { ok: true, status: 200, json: async () => ({ fields: [] }) };
    });

    await act(async () => {
      root = createRoot(container);
      root.render(
        React.createElement(
          ToastProvider,
          null,
          React.createElement(MemoryStudioModal, {
            open: true,
            onOpenChange: () => {},
            workspace: '',
          }),
          React.createElement(DoctorStudioModal, {
            open: true,
            onOpenChange: () => {},
          }),
          React.createElement(SettingsStudioModal, {
            open: true,
            onOpenChange: () => {},
            sessionId: 'sess-1',
            profiles: [{ name: 'local', model: 'qwen' }],
            activeProfile: 'local',
            activeModel: modelsFixture.models[0]?.id || 'qwen',
            models: modelsFixture.models,
            modelSource: 'server',
            sessionOverrides: { 'completion.temperature': '0.4' },
            onSwitchProfile: async () => {},
            onSelectModel: async () => {},
            onApplyOverride: async () => {},
            onResetAllOverrides: async () => {},
          }),
          React.createElement(CommandPaletteModal, {
            open: true,
            onOpenChange: () => {},
            theme: 'dark',
            isDesktop: false,
            sessions: [],
            remoteCommands: commandsFixture.commands,
            onNewChat: () => {},
            onOpenSession: () => {},
            onToggleSidebar: () => {},
            onToggleInspector: () => {},
            onToggleTheme: () => {},
            onOpenSchedules: () => {},
            onOpenSettings: () => {},
            onOpenMemories: () => {},
            onOpenDoctor: () => {},
            onRunSlashCommand: () => {},
          }),
        ),
      );
    });
    await flush();

    expect(document.getElementById('memory-dialog')).not.toBeNull();
    expect(document.getElementById('doctor-dialog').textContent).toContain(
      diagnosticsFixture.checks[0].name,
    );
    expect(document.getElementById('settings-dialog').textContent).toContain(
      'Models & Profile',
    );
    expect(document.getElementById('palette-dialog').textContent).toContain(
      commandsFixture.commands[0].usage,
    );
  });

  test('MemoryStudioModal surfaces rich consolidate report and confirmed Remove stale notes flow', async () => {
    const memoriesFixture = fixture('memories');
    const memoriesPostFixture = fixture('memories_post');
    const posted = [];
    let currentList = { ...memoriesFixture, removable_stale: 3 };
    let nextPostResponse = {
      ok: true,
      status: 200,
      body: {
        report: {
          ...memoriesPostFixture.consolidate.report,
          scanned: 14,
          merged_duplicates: 1,
          pruned_stale: 2,
          kept_stale_changed: 4,
          kept_stale_unverifiable: 1,
          kept_stale_protected: 1,
        },
      },
    };

    globalThis.fetch = jest.fn(async (url, init) => {
      if (url.startsWith('/api/memories') && init?.method === 'POST') {
        const body = JSON.parse(init.body);
        posted.push(body);
        return {
          ok: nextPostResponse.ok,
          status: nextPostResponse.status,
          json: async () => nextPostResponse.body,
        };
      }
      if (url.startsWith('/api/memories')) {
        return { ok: true, status: 200, json: async () => currentList };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    });

    await act(async () => {
      root = createRoot(container);
      root.render(
        React.createElement(
          ToastProvider,
          null,
          React.createElement(MemoryStudioModal, {
            open: true,
            onOpenChange: () => {},
            workspace: 'pkg',
          }),
        ),
      );
    });
    await flush();

    const consolidateBtn = document.getElementById('memory-consolidate');
    const removeStaleBtn = document.getElementById('memory-remove-stale');
    expect(consolidateBtn.disabled).toBe(false);
    expect(removeStaleBtn.disabled).toBe(false);

    // 1. Rich consolidate summary explains removed notes and kept stale notes by reason
    await act(async () => {
      consolidateBtn.click();
    });
    await flush();
    expect(posted[0]).toEqual({ action: 'consolidate', workspace: 'pkg' });
    const statusAfterConsolidate = document.getElementById('memory-status');
    expect(statusAfterConsolidate.textContent).toContain(
      'Checked 14 notes. Removed 3: 1 merged into a near-duplicate, 2 expired.',
    );
    expect(statusAfterConsolidate.textContent).toContain(
      "Kept 6 stale: 4 whose source changed less than 7 days ago, 1 that can't be checked (removed after 30 days unconfirmed), 1 pinned or protected.",
    );

    // 2. Remove stale notes asks for confirmation first, allows cancel, then posts confirmed count
    await act(async () => {
      removeStaleBtn.click();
    });
    const confirmBox = document.getElementById('memory-confirm');
    expect(confirmBox).not.toBeNull();
    expect(document.getElementById('memory-confirm-text').textContent).toBe(
      "Remove 3 stale notes from this project? This can't be undone. Pinned notes and your corrections are kept.",
    );
    await act(async () => {
      document.getElementById('memory-confirm-cancel').click();
    });
    expect(document.getElementById('memory-confirm')).toBeNull();
    expect(posted).toHaveLength(1);

    // Confirm removal
    currentList = { ...memoriesFixture, removable_stale: 0 };
    nextPostResponse = {
      ok: true,
      status: 200,
      body: {
        report: {
          removed: 3,
          kept_unreadable: 1,
          kept_protected: 1,
          kept_changed: 0,
        },
      },
    };
    await act(async () => {
      removeStaleBtn.click();
    });
    await act(async () => {
      document.getElementById('memory-confirm-remove').click();
    });
    await flush();

    expect(posted[1]).toEqual({
      action: 'remove_stale',
      confirmed: 3,
      workspace: 'pkg',
    });
    expect(document.getElementById('memory-status').textContent).toContain(
      "Removed 3 stale notes.\nKept 2 stale: 1 whose source can't be read right now, which may be temporary, 1 pinned or protected. Use Forget to remove one anyway.",
    );
    expect(removeStaleBtn.disabled).toBe(true);
  });
});
