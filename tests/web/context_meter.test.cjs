// The inspector's context meter (web/src/lib/context.ts).

describe('context meter', () => {
  let contextMeter, formatTokens;
  const counted = (over = {}) => ({
    conversation: 24000,
    images: 0,
    overhead: 4000,
    reserved_output: 8000,
    window: 32000,
    compact_at_percent: 80,
    calibrated: true,
    ...over,
  });
  const meter = (over = {}) => contextMeter({ model: 'm', models: [], ...over });

  beforeAll(async () => {
    ({ contextMeter, formatTokens } = await import('../../web/src/lib/context.ts'));
  });

  test('shows the server’s count, and a live run’s over the saved one', () => {
    const saved = counted({ conversation: 50000, images: 4000, overhead: 10000, window: 100000 });
    expect(meter({ saved })).toEqual({ used: 72000, window: 100000, percent: 72, level: 'warn' });
    const context = counted({ conversation: 62000, images: 4000, overhead: 8000, window: 100000 });
    for (const phase of ['running', 'awaiting_approval', 'maintaining']) {
      expect(meter({ saved, run: { phase, context } })).toEqual({
        used: 82000, window: 100000, percent: 82, level: 'crit',
      });
    }
    // The first moments of a run have no count of their own.
    expect(meter({ saved, run: { phase: 'running' } }).percent).toBe(72);
    expect(meter({ run: { phase: 'complete', context } }).percent).toBe(82);
  });

  test('between runs uses the window the model really has', () => {
    const saved = counted({ conversation: 10000, overhead: 2000, reserved_output: 16000, window: 131072, window_known: false });
    // The list says 32k, not the assumed 131k, and the reserve shrinks with it.
    expect(meter({ saved, models: [{ id: 'm', context_window: 32000 }] })).toMatchObject({
      used: 20000, window: 32000, percent: 62,
    });
    const run = { phase: 'complete', context: counted({ window: 64000 }) };
    expect(meter({ saved, run })).toMatchObject({ used: 28000, window: 64000, percent: 43 });
    // An assumed window alone is not shown as a fact.
    expect(meter({ saved })).toBeNull();
  });

  test('between runs the smaller of the configured and reported windows counts', () => {
    const saved = counted({ conversation: 10000, overhead: 2000, window_known: true });
    const at = (window, reported, reserved_output) => meter({
      saved: { ...saved, window, reserved_output },
      models: [{ id: 'm', context_window: reported }],
    });
    const expected = { used: 20000, window: 32000, percent: 62 };
    expect(at(32000, 131072, 8000)).toMatchObject(expected);
    // The reserve shrinks with the server's smaller window.
    expect(at(131072, 32000, 16000)).toMatchObject(expected);
    expect(at(0, 32000, 16000)).toMatchObject(expected);
  });

  test('a model switch after a run replaces that run’s count, which may be over 100%', () => {
    const run = { phase: 'complete', context: counted() };
    expect(meter({ saved: counted(), run })).toMatchObject({ percent: 112, level: 'crit' });
    expect(meter({ saved: counted({ window: 200000 }), run })).toMatchObject({
      window: 200000, percent: 18, level: 'ok',
    });
  });

  test('a host without the count falls back to the last request’s tokens', () => {
    const models = [{ id: 'm', context_window: 1000 }];
    const levels = [[500, 'ok'], [700, 'warn'], [900, 'crit']];
    for (const [prompt_tokens, level] of levels) {
      expect(meter({ models, run: { phase: 'running', usage: { prompt_tokens } } })).toEqual({
        used: prompt_tokens, window: 1000, percent: prompt_tokens / 10, level,
      });
    }
    expect(meter({ run: { phase: 'running', usage: { prompt_tokens: 5 } } })).toBeNull();
    expect(meter({ models, run: { phase: 'running' } })).toBeNull();
    expect(meter()).toBeNull();
  });

  test('formats token counts', () => {
    expect(formatTokens(999)).toBe('999');
    expect(formatTokens(72000)).toBe('72.0k');
  });
});
