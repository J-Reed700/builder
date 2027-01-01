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

  test('SettingsStudioModal renders real numeric inputs for small-range overrides, not 4k/8k/16k/32k chips (P0-2 & P2-3)', async () => {
    const schemaFields = [
      {
        key: 'reasoning_effort',
        label: 'Reasoning effort',
        group: 'reasoning',
        kind: 'enum',
        min: null,
        max: null,
        step: null,
        options: ['none', 'low', 'medium', 'high'],
        description: 'Hidden reasoning effort level',
      },
      {
        key: 'max_output_tokens',
        label: 'Max output tokens',
        group: 'context',
        kind: 'number',
        min: 256,
        max: 131072,
        step: 256,
        options: null,
        description: 'Maximum tokens reserved for each model reply',
      },
      {
        key: 'compact_at_percent',
        label: 'Compact threshold (%)',
        group: 'context',
        kind: 'number',
        min: 50,
        max: 90,
        step: 5,
        options: null,
        description: 'Context fullness percentage (50–90)',
      },
      {
        key: 'max_attempts',
        label: 'Max retry attempts',
        group: 'runtime',
        kind: 'number',
        min: 1,
        max: 20,
        step: 1,
        options: null,
        description: 'Maximum retry attempts (1–20)',
      },
      {
        key: 'pipeline.subagent_parallel',
        label: 'Parallel subagents',
        group: 'runtime',
        kind: 'number',
        min: 0,
        max: 8,
        step: 1,
        options: null,
        description: 'Maximum parallel subagents (0–8)',
      },
      {
        key: 'pipeline.parallel_tools',
        label: 'Parallel tool calls',
        group: 'runtime',
        kind: 'number',
        min: 1,
        max: 32,
        step: 1,
        options: null,
        description: 'Maximum parallel tool calls (1–32)',
      },
      {
        key: 'stream',
        label: 'Stream responses',
        group: 'runtime',
        kind: 'boolean',
        min: null,
        max: null,
        step: null,
        options: null,
        description: 'Stream tokens live',
      },
    ];

    globalThis.fetch = jest.fn(async (url) => {
      if (url.startsWith('/api/override-schema')) {
        return { ok: true, status: 200, json: async () => ({ fields: schemaFields }) };
      }
      if (url.includes('/routing')) {
        return { ok: true, status: 200, json: async () => ({ roles: [], targets: [] }) };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    });

    const applied = [];
    await act(async () => {
      root = createRoot(container);
      root.render(
        React.createElement(
          ToastProvider,
          null,
          React.createElement(SettingsStudioModal, {
            open: true,
            onOpenChange: () => {},
            sessionId: 'sess-1',
            profiles: [{ name: 'local', model: 'qwen' }],
            activeProfile: 'local',
            activeModel: 'qwen',
            models: [{ id: 'qwen', context_window: 32768 }],
            modelSource: 'server',
            sessionOverrides: {},
            onSwitchProfile: async () => {},
            onSelectModel: async () => {},
            onApplyOverride: async (k, v) => {
              applied.push([k, v]);
              return true;
            },
            onResetAllOverrides: async () => true,
          }),
        ),
      );
    });
    await flush();

    const dialog = document.getElementById('settings-dialog');
    const genTab = [...dialog.querySelectorAll('[role="tab"]')].find((t) =>
      t.textContent.includes('Generation Controls'),
    );
    await act(async () => {
      genTab.dispatchEvent(new MouseEvent('mousedown', { bubbles: true }));
      genTab.click();
    });
    await flush();

    // All 4 non-token numeric fields must render real <input type="number"> with proper min/max/step
    for (const [key, min, max, step] of [
      ['compact_at_percent', '50', '90', '5'],
      ['max_attempts', '1', '20', '1'],
      ['pipeline.subagent_parallel', '0', '8', '1'],
      ['pipeline.parallel_tools', '1', '32', '1'],
    ]) {
      const input = document.getElementById(`override-num-${key}`);
      expect(input).not.toBeNull();
      expect(input.type).toBe('number');
      expect(input.min).toBe(min);
      expect(input.max).toBe(max);
      expect(input.step).toBe(step);
      // Must NOT have 4k/8k/16k/32k preset buttons inside its card
      const card = input.closest('.rounded-xl');
      expect(card.textContent).not.toContain('4k');
      expect(card.textContent).not.toContain('8k');
    }

    // Token field max_output_tokens DOES render 4k/8k/16k/32k preset chips
    const tokenCard = [...dialog.querySelectorAll('.rounded-xl')].find((el) =>
      el.textContent.includes('Max output tokens'),
    );
    expect(tokenCard.textContent).toContain('4k');
    expect(tokenCard.textContent).toContain('32k');

    // Valid numeric entry commits cleanly; out-of-range value (4096) is rejected client-side
    const compactInput = document.getElementById('override-num-compact_at_percent');
    await act(async () => {
      setInputValue(compactInput, '4096');
      compactInput.dispatchEvent(
        new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }),
      );
    });
    expect(applied).toEqual([]);

    await act(async () => {
      setInputValue(compactInput, '75');
      compactInput.dispatchEvent(
        new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }),
      );
    });
    expect(applied).toEqual([['compact_at_percent', '75']]);

    // Unset enum & boolean display Default clearly
    const effortCard = [...dialog.querySelectorAll('.rounded-xl')].find((el) =>
      el.textContent.includes('Reasoning effort'),
    );
    const defaultEffortBtn = [...effortCard.querySelectorAll('button')].find(
      (b) => b.textContent.trim() === 'Default',
    );
    expect(defaultEffortBtn.getAttribute('data-state')).toBe('active');

    const streamCard = [...dialog.querySelectorAll('.rounded-xl')].find((el) =>
      el.textContent.includes('Stream responses'),
    );
    const defaultStreamBtn = [...streamCard.querySelectorAll('button')].find(
      (b) => b.textContent.trim() === 'Default',
    );
    expect(defaultStreamBtn.getAttribute('data-state')).toBe('active');
  });

  test('SettingsStudioModal disables session-only routing/escalate on New Conversation and invokes onEscalated (P0-3 & P1-1)', async () => {
    const calls = [];
    globalThis.fetch = jest.fn(async (url, init) => {
      calls.push([url, init?.method || 'GET', init?.body ? JSON.parse(init.body) : null]);
      if (url.startsWith('/api/override-schema')) {
        return { ok: true, status: 200, json: async () => ({ fields: [] }) };
      }
      if (url.includes('/routing')) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            roles: [],
            targets: [],
            escalate_on_stall: false,
            max_review_cycles: 3,
          }),
        };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    });

    // 1. New conversation (sessionId === null): Escalate & Role Routing are disabled with hints
    await act(async () => {
      root = createRoot(container);
      root.render(
        React.createElement(
          ToastProvider,
          null,
          React.createElement(SettingsStudioModal, {
            open: true,
            onOpenChange: () => {},
            sessionId: null,
            profiles: [{ name: 'local', model: 'qwen' }],
            activeProfile: 'local',
            activeModel: 'qwen',
            models: [{ id: 'qwen', context_window: 32768 }],
            modelSource: 'server',
            sessionOverrides: {},
            onSwitchProfile: async () => {},
            onSelectModel: async () => {},
            onApplyOverride: async () => true,
            onResetAllOverrides: async () => true,
          }),
        ),
      );
    });
    await flush();

    const dialog = document.getElementById('settings-dialog');
    const escalateBtn = [...dialog.querySelectorAll('button')].find((b) =>
      b.textContent.includes('Escalate to Reviewer'),
    );
    expect(escalateBtn.disabled).toBe(true);
    expect(dialog.textContent).toContain('Start a conversation first');

    const routingTab = [...dialog.querySelectorAll('[role="tab"]')].find((t) =>
      t.textContent.includes('Role Routing'),
    );
    await act(async () => {
      routingTab.dispatchEvent(new MouseEvent('mousedown', { bubbles: true }));
      routingTab.click();
    });
    await flush();
    expect(document.getElementById('routing-session-hint')).not.toBeNull();
    const stallSwitch = dialog.querySelector('[role="switch"]');
    expect(stallSwitch.disabled).toBe(true);

    // 2. Existing session: clicking Escalate invokes onEscalated and refreshes routing; failed override does NOT mutate switch
    let escalatedCount = 0;
    await act(async () => {
      root.render(
        React.createElement(
          ToastProvider,
          null,
          React.createElement(SettingsStudioModal, {
            open: true,
            onOpenChange: () => {},
            sessionId: 'sess-42',
            profiles: [{ name: 'local', model: 'qwen' }],
            activeProfile: 'local',
            activeModel: 'qwen',
            models: [{ id: 'qwen', context_window: 32768 }],
            modelSource: 'server',
            sessionOverrides: {},
            onSwitchProfile: async () => {},
            onSelectModel: async () => {},
            onApplyOverride: async () => false,
            onResetAllOverrides: async () => true,
            onEscalated: async () => {
              escalatedCount += 1;
            },
          }),
        ),
      );
    });
    await flush();

    const liveSwitch = dialog.querySelector('[role="switch"]');
    expect(liveSwitch.disabled).toBe(false);
    expect(liveSwitch.getAttribute('data-state')).toBe('unchecked');
    await act(async () => {
      liveSwitch.click();
    });
    await flush();
    // Persistence returned false -> switch MUST remain unchecked
    expect(liveSwitch.getAttribute('data-state')).toBe('unchecked');

    const modelsTab = [...dialog.querySelectorAll('[role="tab"]')].find((t) =>
      t.textContent.includes('Models & Profile'),
    );
    await act(async () => {
      modelsTab.dispatchEvent(new MouseEvent('mousedown', { bubbles: true }));
      modelsTab.click();
    });
    await flush();
    const liveEscalateBtn = [...dialog.querySelectorAll('button')].find((b) =>
      b.textContent.includes('Escalate to Reviewer'),
    );
    expect(liveEscalateBtn.disabled).toBe(false);
    await act(async () => {
      liveEscalateBtn.click();
    });
    await flush();
    expect(escalatedCount).toBe(1);
    expect(calls).toContainEqual([
      '/api/sessions/sess-42',
      'POST',
      { action: 'escalate' },
    ]);
  });

  test('ScheduleStudioModal warns when scheduler_running is false (P1-17) and disables card buttons on read-only host (P1-5)', async () => {
    const schedulesFixture = {
      ...fixture('schedules'),
      scheduler_running: false,
    };
    const modelsFixture = fixture('models');

    globalThis.fetch = jest.fn(async (url, init) => {
      if (url.startsWith('/api/schedules/') && init?.method === 'POST') {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ...schedulesFixture.schedules[0],
            scheduler_running: false,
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
            profiles: [{ name: 'local', model: 'local-m' }],
            defaultProfile: 'local',
            approvalCeiling: 'ask',
            workspace: '',
          }),
        ),
      );
    });
    await flush();

    // P1-17 warning banner shown when scheduler_running === false
    const warning = document.getElementById('schedules-daemon-warning');
    expect(warning).not.toBeNull();
    expect(warning.textContent).toContain('No scheduler daemon is running');

    // Run now shows warning toast rather than claiming immediate execution
    const dialog = document.getElementById('schedules-dialog');
    const runNowBtn = [...dialog.querySelectorAll('button')].find(
      (b) => b.textContent.trim() === 'Run now',
    );
    await act(async () => {
      runNowBtn.click();
    });
    await flush();
    expect(document.body.textContent).toContain(
      'Run queued — scheduler daemon is not running',
    );

    // P1-5 read-only host disables Run now, Edit, Pause/Resume, and Delete
    await act(async () => {
      root.render(
        React.createElement(
          ToastProvider,
          null,
          React.createElement(ScheduleStudioModal, {
            open: true,
            onOpenChange: () => {},
            profiles: [{ name: 'local', model: 'local-m' }],
            defaultProfile: 'local',
            approvalCeiling: 'read-only',
            workspace: '',
          }),
        ),
      );
    });
    await flush();

    for (const label of ['Run now', 'Edit', 'Pause', 'Delete']) {
      const btn = [...dialog.querySelectorAll('button')].find(
        (b) => b.textContent.trim() === label,
      );
      expect(btn).toBeDefined();
      expect(btn.disabled).toBe(true);
    }
  });
});
