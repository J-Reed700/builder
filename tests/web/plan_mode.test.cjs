// Saving plan mode with the chat (web/src/lib/planMode.ts) and what an MCP app
// is told about an approval (web/src/lib/mcpApps.ts).

describe('saving plan mode', () => {
  let PlanModeSaver, host, saver, epoch, working;
  const busy = Object.assign(new Error('Pause this chat'), { status: 409 });

  beforeAll(async () => {
    ({ PlanModeSaver } = await import('../../web/src/lib/planMode.ts'));
  });
  beforeEach(() => {
    jest.useFakeTimers();
    epoch = 1;
    working = false;
    host = {
      save: jest.fn(async (id, on) => ({ id, plan_mode: on })),
      working: () => working,
      saved: jest.fn(),
      failed: jest.fn(),
      isBusy: (error) => error.status === 409,
      epoch: () => epoch,
    };
    saver = new PlanModeSaver(host);
  });
  afterEach(() => jest.useRealTimers());

  test('the last choice is saved last, and nothing is saved twice', async () => {
    saver.choose('one', true);
    saver.choose('one', false);
    saver.choose('one', true);
    expect(saver.pending('one')).toBe(true);
    await saver.flush();
    expect(host.save.mock.calls.at(-1)).toEqual(['one', true]);
    expect(host.saved).toHaveBeenLastCalledWith('one', { id: 'one', plan_mode: true });
    expect(saver.pending('one')).toBeUndefined();
    const saves = host.save.mock.calls.length;
    await saver.flush();
    expect(host.save).toHaveBeenCalledTimes(saves);
  });

  test('a choice made while an earlier one is saved follows it', async () => {
    let answer;
    host.save.mockImplementationOnce(() => new Promise((resolve) => { answer = resolve; }));
    saver.choose('one', true);
    await jest.advanceTimersByTimeAsync(0);
    saver.choose('one', false);
    answer({});
    await saver.flush();
    expect(host.save.mock.calls).toEqual([['one', true], ['one', false]]);
  });

  test('a choice while the chat works is saved once it is done', async () => {
    working = true;
    saver.choose('one', true);
    await saver.flush();
    expect(host.save).not.toHaveBeenCalled();
    working = false;
    await saver.flush();
    expect(host.save.mock.calls).toEqual([['one', true]]);
  });

  test('a run that carries the mode, or a disconnect, leaves nothing to save', async () => {
    working = true;
    saver.choose('one', true);
    saver.sent('one');
    saver.choose('two', true);
    saver.clear();
    working = false;
    await saver.flush();
    expect(host.save).not.toHaveBeenCalled();
  });

  test('a busy chat is tried again, then it is said', async () => {
    host.save.mockRejectedValue(busy);
    saver.choose('one', true);
    await jest.advanceTimersByTimeAsync(10_000);
    expect(host.save).toHaveBeenCalledTimes(5);
    expect(host.failed.mock.calls).toEqual([['Plan mode was not saved: Pause this chat']]);
    expect(saver.pending('one')).toBeUndefined();
  });

  test('another refusal is said at once', async () => {
    host.save.mockRejectedValueOnce('gone');
    saver.choose('one', true);
    await saver.flush();
    expect(host.failed).toHaveBeenCalledWith('Plan mode was not saved: gone');
  });

  test('an answer for an earlier connection says nothing', async () => {
    for (const settle of [() => Promise.resolve({}), () => Promise.reject(busy)]) {
      host.save.mockImplementationOnce(() => { epoch += 1; return settle(); });
      saver.choose('one', true);
      await jest.advanceTimersByTimeAsync(0);
      saver.clear();
    }
    expect(host.save).toHaveBeenCalledTimes(2);
    expect(host.saved).not.toHaveBeenCalled();
    expect(host.failed).not.toHaveBeenCalled();
  });
});

test('an MCP app is told how its approval ended', async () => {
  const { approvalResult } = await import('../../web/src/lib/mcpApps.ts');
  const message = (ok, text) => ({ type: 'mcp_app_result', ok, text });
  expect(approvalResult(true, null, 'Denied by a rule')).toEqual(message(false, 'Denied by a rule'));
  expect(approvalResult(false, {})).toEqual(message(false, 'Denied'));
  expect(approvalResult(true, { status: 'denied' })).toEqual(message(false, 'Denied'));
  expect(approvalResult(true, { result: { is_error: true, text: 'Broke' } })).toEqual(message(false, 'Broke'));
  expect(approvalResult(true, { result: { text: '3 passed' } })).toEqual(message(true, '3 passed'));
  expect(approvalResult(true, {})).toEqual(message(true, 'Done'));
});
