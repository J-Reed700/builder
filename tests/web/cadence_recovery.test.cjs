// Unit tests for Schedule Studio cadence builder/validator and run recovery semantics.

describe('Schedule Cadence Builder & Client Validator (web/src/lib/cadence.ts)', () => {
  let cadence;

  beforeAll(async () => {
    cadence = await import('../../web/src/lib/cadence.ts');
  });

  test('presets, weekdays, timezone detection, and defaultOnceDatetimeLocal work deterministically', () => {
    expect(cadence.WEEKDAYS).toHaveLength(7);
    for (const preset of cadence.QUICK_PRESETS) {
      const applied = preset.apply();
      expect(applied.mode).toBe(preset.mode);
    }

    expect(typeof cadence.detectLocalTimezone()).toBe('string');
    const origDTF = Intl.DateTimeFormat;
    Intl.DateTimeFormat = () => ({ resolvedOptions: () => ({ timeZone: '' }) });
    expect(cadence.detectLocalTimezone()).toBe('UTC');
    Intl.DateTimeFormat = () => {
      throw new Error('no intl');
    };
    expect(cadence.detectLocalTimezone()).toBe('UTC');
    Intl.DateTimeFormat = origDTF;

    const fixed = Date.UTC(2027, 0, 15, 10, 25, 0);
    expect(cadence.defaultOnceDatetimeLocal(fixed)).toMatch(
      /^\d{4}-\d{2}-\d{2}T\d{2}:00$/,
    );
  });

  test('buildCadenceExpression formats interval, daily, weekly, once, and custom cron', () => {
    const base = {
      intervalValue: 15,
      intervalUnit: 'm',
      timeOfDay: '09:30',
      weekdays: [5, 1, 3],
      onceLocal: '2027-05-01T14:00:00Z',
      cronText: 'cron 0 */4 * * * UTC',
      timezone: 'America/Chicago',
    };

    expect(
      cadence.buildCadenceExpression({ ...base, mode: 'interval', intervalValue: 0 }),
    ).toBe('every 1m');
    expect(
      cadence.buildCadenceExpression({ ...base, mode: 'daily', timeOfDay: '08' }),
    ).toBe('cron 0 8 * * * America/Chicago');
    expect(
      cadence.buildCadenceExpression({ ...base, mode: 'weekly', timeOfDay: '08' }),
    ).toBe('cron 0 8 * * 1,3,5 America/Chicago');
    expect(cadence.buildCadenceExpression({ ...base, mode: 'weekly' })).toBe(
      'cron 30 9 * * 1,3,5 America/Chicago',
    );
    expect(
      cadence.buildCadenceExpression({ ...base, mode: 'weekly', weekdays: [] }),
    ).toBe('cron 30 9 * * 1 America/Chicago');
    expect(cadence.buildCadenceExpression({ ...base, mode: 'once' })).toBe(
      'at 2027-05-01T14:00:00.000Z',
    );
    expect(
      cadence.buildCadenceExpression({
        ...base,
        mode: 'once',
        onceLocal: 'not-a-timestamp',
      }),
    ).toBe('at not-a-timestamp');
    expect(cadence.buildCadenceExpression({ ...base, mode: 'cron' })).toBe(
      'cron 0 */4 * * * UTC',
    );
  });

  test('cadenceToForm fills the builder with a cadence that builds the same schedule', () => {
    const base = {
      intervalValue: 1,
      intervalUnit: 'm',
      timeOfDay: '09:00',
      weekdays: [1],
      onceLocal: '',
      cronText: '',
      timezone: 'UTC',
    };
    const now = Date.parse('2027-01-10T12:00:00Z');
    for (const [saved, mode, built] of [
      ['every 15m', 'interval', 'every 15m'],
      ['Every 2h', 'interval', 'every 2h'],
      ['every 90s', 'cron', 'every 90s'],
      ['Every 90s', 'cron', 'every 90s'],
      ['at 2027-01-15T09:00:00Z', 'once', 'at 2027-01-15T09:00:00.000Z'],
      ['Once · 2027-01-15 09:00:30 UTC', 'once', 'at 2027-01-15T09:00:30.000Z'],
      ['cron 0 9 * * 1-5 America/Chicago', 'cron', 'cron 0 9 * * 1-5 America/Chicago'],
      ['0 9 * * MON-FRI · UTC', 'cron', 'cron 0 9 * * MON-FRI UTC'],
      ['cron 0-30/5,45 9 1 jan * UTC', 'cron', 'cron 0-30/5,45 9 1 jan * UTC'],
    ]) {
      const form = cadence.cadenceToForm(saved);
      expect(form.mode).toBe(mode);
      const text = cadence.buildCadenceExpression({ ...base, ...form });
      expect(text).toBe(built);
      expect(cadence.validateCadenceClientSide(text, now).valid).toBe(true);
    }
  });

  test('validateCadenceClientSide blocks invalid strings like "tortillas" and computes next runs', () => {
    const now = Date.parse('2027-01-10T12:00:00Z');

    expect(cadence.validateCadenceClientSide('   ', now)).toEqual({
      valid: false,
      error: 'Enter a schedule cadence.',
    });

    const tortillas = cadence.validateCadenceClientSide('tortillas', now);
    expect(tortillas.valid).toBe(false);
    expect(tortillas.error).toContain('Invalid cadence "tortillas"');

    expect(cadence.validateCadenceClientSide('every 0m', now).valid).toBe(false);
    expect(cadence.validateCadenceClientSide('every 30s', now)).toEqual({
      valid: false,
      error: 'Minimum schedule interval is 1 minute (every 1m).',
    });

    for (const expr of ['every 60s', 'every 15m', 'every 2h', 'every 1d', 'every 1w']) {
      const ok = cadence.validateCadenceClientSide(expr, now);
      expect(ok.valid).toBe(true);
      expect(ok.next_runs).toHaveLength(3);
    }

    // Relative delay `in <delay>` matching Rust parse_cadence_text (P1-4)
    const nowSec = Math.floor(now / 1000);
    expect(cadence.validateCadenceClientSide('in 30s', now)).toEqual({
      valid: true,
      formatted: 'in 30s',
      next_runs: [nowSec + 30],
    });
    expect(cadence.validateCadenceClientSide('in 20m', now)).toEqual({
      valid: true,
      formatted: 'in 20m',
      next_runs: [nowSec + 20 * 60],
    });
    expect(cadence.validateCadenceClientSide('in 2h', now)).toEqual({
      valid: true,
      formatted: 'in 2h',
      next_runs: [nowSec + 2 * 3600],
    });
    expect(cadence.validateCadenceClientSide('in 1d', now)).toEqual({
      valid: true,
      formatted: 'in 1d',
      next_runs: [nowSec + 86400],
    });
    expect(cadence.validateCadenceClientSide('in 0m', now)).toEqual({
      valid: false,
      error: 'Delay must be positive (e.g. in 20m).',
    });
    expect(cadence.validateCadenceClientSide('in 20w', now).valid).toBe(false);

    expect(cadence.validateCadenceClientSide('at bad-date', now).valid).toBe(false);
    expect(
      cadence.validateCadenceClientSide('at 2027-01-10T11:00:00Z', now),
    ).toEqual({
      valid: false,
      error: 'One-time run timestamp must be in the future.',
    });
    const futureOnce = cadence.validateCadenceClientSide(
      'at 2027-01-10T15:00:00Z',
      now,
    );
    expect(futureOnce.valid).toBe(true);
    expect(futureOnce.next_runs).toHaveLength(1);

    // Cron validation: out-of-range hour/min, fixed hour (past today -> tomorrow), and wildcard hour
    expect(
      cadence.validateCadenceClientSide('cron 0 25 * * * UTC', now).valid,
    ).toBe(false);
    expect(
      cadence.validateCadenceClientSide('cron 65 9 * * * UTC', now).valid,
    ).toBe(false);

    const pastHourToday = cadence.validateCadenceClientSide('0 1 * * 1-5', now);
    expect(pastHourToday.valid).toBe(true);
    expect(pastHourToday.formatted).toBe('cron 0 1 * * 1-5');
    expect(pastHourToday.next_runs).toHaveLength(3);

    const wildcardHour = cadence.validateCadenceClientSide(
      'cron 0 */2 * * * UTC',
      now,
    );
    expect(wildcardHour.valid).toBe(true);
    expect(wildcardHour.next_runs).toHaveLength(3);

    const laterTodayWildcardMin = cadence.validateCadenceClientSide(
      'cron * 23 * * 1-5/2 UTC',
      now,
    );
    expect(laterTodayWildcardMin.valid).toBe(true);
    expect(laterTodayWildcardMin.next_runs).toHaveLength(3);
  });
});

describe('Run Phase & Attached Comment Formatting (web/src/lib/recovery.ts)', () => {
  let recovery;

  beforeAll(async () => {
    recovery = await import('../../web/src/lib/recovery.ts');
  });

  test('formats diff review comments and picked preview elements cleanly', () => {
    const diffAdded = {
      id: 'c1',
      path: 'src/lib.rs',
      line: 42,
      text: 'let x = 1;',
      comment: 'Use a constant here',
    };
    const diffRemoved = {
      id: 'c2',
      path: 'src/old.rs',
      line: 10,
      removed: true,
      worktree: 'worker-1',
      text: '  unsafe_call();  ',
      comment: 'Glad this was removed',
    };
    const picked = {
      id: 'e1',
      url: 'http://127.0.0.1:5173/',
      element: {
        tag: '<button class="primary">',
        text: 'Deploy',
        component: 'DeployButton',
        source: 'src/DeployButton.tsx:18',
        selector: 'button.primary',
        size: '120×36',
      },
    };
    const pickedFallback = {
      id: 'e2',
      url: 'http://127.0.0.1:5173/',
      element: {
        selector: '#hero',
      },
    };

    expect(recovery.isElementAttachment(picked)).toBe(true);
    expect(recovery.isElementAttachment(diffAdded)).toBe(false);
    expect(recovery.formatPickedElementChipLabel(picked)).toBe(
      'DeployButton “Deploy”',
    );
    expect(recovery.formatPickedElementChipLabel(pickedFallback)).toBe('<div>');
    expect(recovery.formatAttachedCommentsBlock([])).toBe('');
    expect(recovery.formatAttachedCommentsBlock([diffAdded])).toContain(
      'Inline diff review comments:',
    );
    expect(recovery.formatAttachedCommentsBlock([picked])).toContain(
      'Elements picked in the preview',
    );

    const combined = recovery.formatAttachedCommentsBlock([
      diffAdded,
      diffRemoved,
      picked,
      pickedFallback,
    ]);
    expect(combined).toContain('Inline diff review comments:');
    expect(combined).toContain('src/lib.rs:42: Use a constant here');
    expect(combined).toContain(
      'removed line, was `unsafe_call();`',
    );
    expect(combined).toContain('in the worktree of subagent "worker-1"');
    expect(combined).toContain(
      'Elements picked in the preview of the running app:',
    );
    expect(combined).toContain('component DeployButton');
  });

  test('computes run activity, compaction detection, and phase labels across web & desktop', () => {
    expect(recovery.isRunActive(null)).toBe(false);
    expect(recovery.isRunActive({ phase: 'running' })).toBe(true);
    expect(recovery.isRunActive({ phase: 'awaiting_approval' })).toBe(true);
    expect(recovery.isRunActive({ phase: 'complete' })).toBe(false);

    expect(recovery.isRunCompacting(null)).toBe(false);
    expect(
      recovery.isRunCompacting({ phase: 'running', compacting: true }),
    ).toBe(true);
    expect(
      recovery.isRunCompacting({ phase: 'maintaining', operation: 'compact' }),
    ).toBe(true);
    expect(
      recovery.isRunCompacting({ phase: 'complete', operation: 'compact' }),
    ).toBe(false);

    expect(recovery.formatPhaseLabel('idle', false)).toBe('Ready');
    expect(recovery.formatPhaseLabel('running', false)).toBe(
      'Working on your host',
    );
    expect(recovery.formatPhaseLabel('running', true)).toBe('Working');
    expect(recovery.formatPhaseLabel('awaiting_approval', false)).toBe(
      'Waiting for approval',
    );
    expect(recovery.formatPhaseLabel('maintaining', false)).toBe(
      'Answer saved · updating memory',
    );
    expect(recovery.formatPhaseLabel('complete', false)).toBe('Answer saved');
    expect(recovery.formatPhaseLabel('paused', false)).toBe(
      'Paused · history saved',
    );
    expect(recovery.formatPhaseLabel('failed', false)).toBe(
      'Stopped · inspect history',
    );
    expect(recovery.formatPhaseLabel(undefined, false)).toBe('Ready');

    expect(
      recovery.computeEffectivePhaseText({ archived: true, desktop: false }),
    ).toBe('Archived · restore this chat to continue');
    expect(
      recovery.computeEffectivePhaseText({
        queuedPrompt: 'next',
        desktop: false,
      }),
    ).toBe('Queued · sends after compaction');
    expect(
      recovery.computeEffectivePhaseText({ posting: true, desktop: false }),
    ).toBe('Saving your request…');
    expect(
      recovery.computeEffectivePhaseText({ phase: 'complete', desktop: true }),
    ).toBe('Answer saved');
    expect(
      recovery.computeEffectivePhaseText({
        phase: 'paused',
        pending: false,
        desktop: false,
      }),
    ).toBe('Ready');
  });
});
