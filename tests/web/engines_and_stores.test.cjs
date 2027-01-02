// Unit tests for Studio v2 engines (Myers/intra-line diff, consensus extractor, uFuzzy + frecency,
// procedural soundscape) and atomic Zustand stores + rAF streaming buffer.

describe('Studio v2 Engines & Atomic Stores', () => {
  afterEach(() => {
    localStorage.clear();
  });

  test('diffEngine handles Myers line diff, intra-line word diff, path splitting, and consensus findings', async () => {
    const diff = await import('../../web/src/engine/diffEngine.ts');

    const ops = diff.myersLineDiff(
      ['a', 'b', 'c', 'd'],
      ['a', 'B', 'c', 'd', 'e'],
    );
    expect(ops).toEqual([
      [' ', 'a'],
      ['-', 'b'],
      ['+', 'B'],
      [' ', 'c'],
      [' ', 'd'],
      ['+', 'e'],
    ]);

    const intra = diff.computeIntralineDiff('const count = 1;', 'const total = 2;');
    expect(intra.oldSpans.some((s) => s.changed && s.text.includes('count'))).toBe(true);
    expect(intra.newSpans.some((s) => s.changed && s.text.includes('total'))).toBe(true);

    expect(diff.splitFilePath('web/src/components/ui/SearchableCombobox.tsx')).toEqual({
      filename: 'SearchableCombobox.tsx',
      dir: 'web/src/components/ui',
    });
    expect(diff.middleTruncatePath('web/src/components/ui/SearchableCombobox.tsx', 30)).toContain(
      'SearchableCombobox.tsx',
    );

    const findings = diff.extractConsensusFindings([
      {
        seq: 1,
        active: true,
        message: {
          role: 'assistant',
          content:
            'Multi-model review panel:\n- [CRITICAL 2/3] `src/auth.rs:42` — Missing nonce validation.\n- [PASS 3/3] `src/ok.rs` — Clean.',
        },
      },
    ]);
    expect(findings.get('src/auth.rs')).toMatchObject([
      { severity: 'critical', agreeCount: 2, totalModels: 3, line: 42 },
    ]);
    expect(findings.get('src/ok.rs')).toMatchObject([
      { severity: 'ok', agreeCount: 3, totalModels: 3 },
    ]);
  });

  test('fuzzySearch ranks slash commands without `/` bug, highlights ranges, and boosts frecency', async () => {
    const fuzzy = await import('../../web/src/engine/fuzzySearch.ts');

    const cmds = [
      { id: '/plan', text: '/plan [on|off] Toggle plan mode' },
      { id: '/review', text: '/review --panel Multi-model code review' },
      { id: '/memory', text: '/memory Project memory notes' },
    ];
    const slashRes = fuzzy.fuzzyFilterItems(cmds, '/pl', (c) => c.text, (c) => c.id);
    expect(slashRes[0].item.id).toBe('/plan');

    const segs = fuzzy.buildHighlightSegments('/plan [on|off]', '/plan');
    expect(segs.some((s) => s.match && s.text === '/plan')).toBe(true);

    fuzzy.recordFrecency('cmd:/memory');
    fuzzy.recordFrecency('cmd:/memory');
    expect(fuzzy.getFrecencyBoost('cmd:/memory')).toBeGreaterThan(0);
  });

  test('hostStatusStore merges typed SSE run_state/notice/subagents and streamBuffer coalesces deltas', async () => {
    const { useHostStatusStore } = await import('../../web/src/stores/hostStatusStore.ts');
    const stream = await import('../../web/src/stores/streamBuffer.ts');

    useHostStatusStore.getState().setHostStatus({
      workspace: '/repo',
      approval_mode: 'ask',
      states: [
        {
          session: 's1',
          run_id: 'r1',
          phase: 'running',
          preview: 'hel',
          thinking: 'hmm',
          notices: ['Connected'],
        },
      ],
    });

    useHostStatusStore.getState().mergeRunStateEvent({
      seq: 2,
      session: 's1',
      run_id: 'r1',
      state: { phase: 'running', usage: { tok_per_sec: 55.2 } },
    });
    // Must preserve preview/thinking/notices during non-terminal run_state updates
    expect(useHostStatusStore.getState().hostStatus.states[0].preview).toBe('hel');
    expect(useHostStatusStore.getState().hostStatus.states[0].usage.tok_per_sec).toBe(55.2);

    useHostStatusStore.getState().mergeNoticeEvent({
      seq: 3,
      session: 's1',
      notices: ['Running tests'],
    });
    expect(useHostStatusStore.getState().hostStatus.states[0].notices).toEqual(['Running tests']);

    stream.ingestStreamDelta({
      seq: 4,
      session: 's1',
      run_id: 'r1',
      field: 'preview',
      append: 'lo ',
    });
    stream.ingestStreamDelta({
      seq: 5,
      session: 's1',
      run_id: 'r1',
      field: 'preview',
      append: 'world',
    });
    await new Promise((r) => setTimeout(r, 40));
    expect(stream.useStreamStore.getState().bySession.s1.preview).toBe('lo world');
    stream.useStreamStore.getState().clearAll();
  });

  test('soundscape defaults to OFF and persists opt-in toggle cleanly', async () => {
    const sound = await import('../../web/src/engine/soundscape.ts');
    expect(sound.isStudioSoundEnabled()).toBe(false);
    sound.setStudioSoundEnabled(true);
    expect(sound.isStudioSoundEnabled()).toBe(true);
    expect(() => sound.playStudioSound('tick')).not.toThrow();
    sound.setStudioSoundEnabled(false);
    expect(sound.isStudioSoundEnabled()).toBe(false);
  });
});
