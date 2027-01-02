const { readFile } = require('node:fs/promises');
const { join } = require('node:path');
const { test, expect, answer, write, login, send, finished, decide, drawer, option } = require('./fixture.cjs');

test('login errors recover, remembered sessions survive reload, and disconnect clears access', async ({ page, host }) => {
  await page.goto(host.url); await page.getByLabel('Host access token').fill('invalid');
  await page.getByRole('button', { name: 'Connect to workspace' }).click();
  await expect(page.getByRole('alert')).toContainText('token');
  await page.getByLabel('Host access token').fill(host.token);
  await page.getByRole('button', { name: 'Connect to workspace' }).click();
  await expect(page.locator('#app')).toBeVisible(); await page.reload();
  await expect(page.locator('#app')).toBeVisible();
  await drawer(page); await page.getByRole('button', { name: 'Disconnect', exact: true }).click();
  await page.reload(); await expect(page.getByLabel('Host access token')).toBeVisible();
  expect(host.requests).toHaveLength(0);
});

test('a Unicode conversation is durable across page reload and exports the actual saved transcript', async ({ page, host }) => {
  await login(page, host, true); const prompt = 'Keep these exact lines: 🦀\n中文 é 👨‍👩‍👧‍👦';
  await send(page, prompt); await finished(page);
  await expect(page.locator('#messages')).toContainText(prompt);
  expect(host.requests[0].messages.at(-1).content).toBe(prompt);
  await page.reload(); await expect(page.locator('#messages')).toContainText(prompt);
  await option(page, 'Export transcript'); await expect(page.getByRole('dialog')).toBeVisible();
  await page.getByText('Text version', { exact: true }).click();
  const data = JSON.parse(await page.getByLabel('Exported transcript JSON').inputValue());
  expect(data.entries.some(e => e.message.role === 'user' && e.message.content === prompt)).toBe(true);
  expect(data.entries.some(e => e.message.content === 'Fixture answer saved.')).toBe(true);
  const downloadPromise = page.waitForEvent('download');
  await page.getByRole('link', { name: 'Download JSON' }).click(); const download = await downloadPromise;
  expect(JSON.parse(await readFile(await download.path(), 'utf8'))).toEqual(data);
  await page.getByRole('button', { name: 'Done', exact: true }).click();
  await expect(page.locator('#export-dialog')).not.toBeVisible();
});

for (const allow of [true, false]) {
  test(`an actual file write is ${allow ? 'approved once' : 'denied'} from the browser`, async ({ page, host }) => {
    host.replies.push({ message: write('result.txt', 'approved content') }, { message: answer('Tool decision saved.') });
    await login(page, host); await send(page, 'Write result.txt');
    await expect(page.locator('#approval')).toBeVisible();
    await expect(page.locator('#action')).toContainText('result.txt');
    await expect(readFile(join(host.workspace, 'result.txt'), 'utf8')).rejects.toMatchObject({ code: 'ENOENT' });
    await decide(page, allow ? 'Allow once' : 'Deny');
    if (allow) await finished(page);
    else { await expect(page.locator('#phase')).toHaveText('Stopped · inspect history'); await expect(page.locator('#chat-error')).toContainText('Blocked'); }
    await expect(page.locator('#approval')).not.toBeVisible();
    if (allow) expect(await readFile(join(host.workspace, 'result.txt'), 'utf8')).toBe('approved content');
    else await expect(readFile(join(host.workspace, 'result.txt'), 'utf8')).rejects.toMatchObject({ code: 'ENOENT' });
    expect(host.requests).toHaveLength(2);
    const sessions = await host.api('sessions'); const transcript = await host.api(`sessions/${sessions.sessions[0].id}/messages`);
    expect(transcript.entries.filter(e => e.message.role === 'tool')).toHaveLength(1);
  });
}

test('read-only permission refuses an actual file mutation without offering approval', async ({ page, host }) => {
  host.replies.push({ message: write('forbidden.txt', 'no') }, { message: answer('Mutation denied.') });
  await login(page, host); await page.getByLabel('Permissions').selectOption('read-only');
  await send(page, 'Try to write'); await expect(page.locator('#phase')).toHaveText('Stopped · inspect history');
  await expect(page.locator('#chat-error')).toContainText('Blocked');
  await expect(page.locator('#approval')).not.toBeVisible();
  await expect(readFile(join(host.workspace, 'forbidden.txt'))).rejects.toMatchObject({ code: 'ENOENT' });
});

test('a lost run acknowledgement preserves the draft and never duplicates a committed user message', async ({ page, host }) => {
  await login(page, host);
  let posts = 0;
  await page.route('**/api/run', async route => { posts++; await route.fetch(); await route.abort('connectionfailed'); });
  await send(page, 'only once');
  await expect(page.getByRole('alert')).toContainText('Check this chat before sending again');
  await expect(page.getByRole('textbox', { name: 'Message Buildog' })).toHaveValue('only once');
  await expect.poll(() => host.requests.length).toBe(1);
  const sessions = await host.api('sessions'); const transcript = await host.api(`sessions/${sessions.sessions[0].id}/messages`);
  expect(transcript.entries.filter(e => e.message.role === 'user')).toHaveLength(1);
  // Observe several real polling cycles, using saved history as the UI barrier.
  await drawer(page); await page.locator('#sessions button').first().click();
  await expect(page.locator('#messages')).toContainText('only once');
  await finished(page); expect(posts).toBe(1);
});

test('rapid Enter presses during a running request cannot duplicate a turn', async ({ page, host }) => {
  host.replies.push({ hold: true }); await login(page, host); await send(page, 'single prompt');
  await expect.poll(() => host.requests.length).toBe(1);
  const prompt = page.getByRole('textbox', { name: 'Message Buildog' }); await prompt.fill('wait for the first');
  await prompt.press('Enter'); await prompt.press('Enter');
  await expect(page.locator('#send')).toHaveAttribute('data-mode', 'stop');
  await expect(page.locator('#send-label')).toHaveText('Stop');
  host.release(); await finished(page); expect(host.requests).toHaveLength(1);
});

test('pausing a held model request preserves history and retry completes it once', async ({ page, host }) => {
  host.replies.push({ hold: true }); await login(page, host); await send(page, 'pause and retry');
  await expect.poll(() => host.requests.length).toBe(1);
  await page.getByRole('button', { name: 'Pause run', exact: true }).click();
  await expect(page.locator('#phase')).toHaveText('Paused · history saved');
  await page.getByRole('button', { name: 'Retry saved turn', exact: true }).click();
  await finished(page); expect(host.requests).toHaveLength(2);
  const sessions = await host.api('sessions'); const transcript = await host.api(`sessions/${sessions.sessions[0].id}/messages`);
  expect(transcript.entries.filter(e => e.message.role === 'user')).toHaveLength(1);
});

test('provider failure exposes retry and cancel and a retry recovers the saved prompt', async ({ page, host }) => {
  host.replies.push({ status: 503 }); await login(page, host); await send(page, 'retry after failure');
  await expect(page.locator('#phase')).toHaveText('Stopped · inspect history');
  await expect(page.getByRole('button', { name: 'Cancel saved turn', exact: true })).toBeVisible();
  await page.getByRole('button', { name: 'Retry saved turn', exact: true }).click();
  await finished(page); expect(host.requests).toHaveLength(2);
});

test('rename, search, archive and restore operate on the persisted chat', async ({ page, host }) => {
  await login(page, host); await send(page, 'manage this chat'); await finished(page);
  await option(page, 'Rename'); await page.getByLabel('Chat name', { exact: true }).fill('A named conversation 🦀');
  await page.getByRole('button', { name: 'Save name', exact: true }).click();
  await expect(page.locator('#title')).toHaveText('A named conversation 🦀');
  await drawer(page); await page.getByLabel('Search chats').fill('does not exist');
  await expect(page.locator('#sessions')).toHaveText('No matching chats.');
  await page.getByLabel('Search chats').fill('named'); await page.locator('#sessions button').first().click();
  await option(page, 'Archive'); await expect(page.getByRole('textbox', { name: 'Message Buildog' })).toBeDisabled();
  await drawer(page); await page.getByLabel('Chat list').selectOption('true');
  await page.locator('#sessions button').first().click(); await option(page, 'Restore chat');
  await expect(page.getByRole('textbox', { name: 'Message Buildog' })).toBeEnabled();
  const sessions = await host.api('sessions'); expect(sessions.sessions[0].title).toBe('A named conversation 🦀');
});

test('rewind restores the prompt while retaining exportable archived history', async ({ page, host }) => {
  await login(page, host); await send(page, 'original instruction'); await finished(page);
  await option(page, 'Rewind last turn and restore files');
  await expect(page.getByRole('dialog')).toContainText('Files it changed will be restored.');
  await page.getByRole('button', { name: 'Rewind turn', exact: true }).click();
  await expect(page.getByRole('textbox', { name: 'Message Buildog' })).toHaveValue('original instruction');
  await page.getByText('Conversation options', { exact: true }).click();
  await page.getByLabel('Include rewound and cleared messages').check();
  await expect(page.locator('#messages')).toContainText('REWOUND');
  expect(host.requests).toHaveLength(1);
});

test('selected subfolder scopes a real tool write and existing chats keep that folder', async ({ page, host }) => {
  host.replies.push({ message: write('scoped.txt', 'inside src') }, { message: answer('Scoped write saved.') });
  await login(page, host); await page.locator('#folder').click();
  await page.getByRole('button', { name: 'src/', exact: true }).click();
  await page.getByRole('button', { name: 'Use this folder', exact: true }).click();
  // The host's default --approval ceiling is ask, so the write is approved once.
  await send(page, 'write in src'); await decide(page, 'Allow once'); await finished(page);
  expect(await readFile(join(host.workspace, 'src', 'scoped.txt'), 'utf8')).toBe('inside src');
  await expect(readFile(join(host.workspace, 'scoped.txt'))).rejects.toMatchObject({ code: 'ENOENT' });
  await expect(page.locator('#composer-folder-wrap')).toBeHidden();
  await expect(page.locator('#chat-context')).toContainText('src');
});

test('a slow status reply does not undo a finished turn', async ({ page, host }) => {
  host.replies.push({ message: write('late.txt', 'late') }, { message: answer('Late write saved.') });
  await login(page, host); await send(page, 'write late');
  await expect(page.getByRole('button', { name: 'Allow once', exact: true })).toBeVisible();
  // Holds the reply the page asks for after the decision until the turn is over.
  let release, held = false;
  const over = new Promise(done => { release = done; });
  await page.route('**/api/status', async route => {
    const response = await route.fetch(), body = await response.json();
    for (const state of body.states) state.phase = 'running';
    held = true; await over;
    await route.fulfill({ response, json: body });
  });
  await decide(page, 'Allow once'); await finished(page);
  await expect.poll(() => held).toBe(true);
  const late = page.waitForResponse('**/api/status'); release(); await (await late).finished();
  await page.waitForTimeout(300);
  await finished(page);
});

test('a click still lands when the page refreshes between the press and the release', async ({ page, host }) => {
  await page.route('**/api/events', route => route.fulfill({ status: 501, json: { error: 'polling test' } }));
  await login(page, host); await send(page, 'press and hold'); await finished(page);
  // Answers the host's status with another phase, and waits until the page shows it.
  let phase = null;
  await page.route('**/api/status', async route => {
    const response = await route.fetch(), body = await response.json();
    if (phase) for (const state of body.states) state.phase = phase;
    await route.fulfill({ response, json: body });
  });
  const pressAcross = async (target, next) => {
    await target.hover(); await page.mouse.down();
    phase = next; await expect(page.locator('#sessions small').first()).toContainText(next === 'failed' ? 'Stopped' : 'Answer saved');
    await page.mouse.up();
  };
  await page.getByText('Conversation options', { exact: true }).click();
  await pressAcross(page.getByRole('button', { name: 'Rewind last turn and restore files', exact: true }), 'failed');
  await expect(page.locator('#manage-dialog')).toBeVisible();
  await page.locator('#dialog-cancel').click();
  await page.getByRole('button', { name: 'New conversation', exact: true }).click(); await drawer(page);
  await pressAcross(page.locator('#sessions button').first(), 'complete');
  await expect(page.locator('#messages')).toContainText('press and hold');
});

test('untrusted model HTML renders as text without executing and code stays readable', async ({ page, host }) => {
  const content = '<img src=x onerror="window.pwned=true">\n<script>window.pwned=true</script>\n```js\nconst safe = "<b>";\n```';
  host.replies.push({ message: answer(content) }); await login(page, host); await send(page, 'show text'); await finished(page);
  await expect(page.locator('#messages')).toContainText('<script>window.pwned=true</script>');
  await expect(page.locator('#messages img, #messages script')).toHaveCount(0);
  expect(await page.evaluate(() => window.pwned)).toBeUndefined();
  await expect(page.locator('.code-block pre')).toHaveText('const safe = "<b>";');
});

test('drafts remain separate across saved chats and new conversations', async ({ page, host }) => {
  await login(page, host); await send(page, 'saved chat'); await finished(page);
  await page.getByRole('textbox', { name: 'Message Buildog' }).fill('saved-chat draft');
  await page.getByRole('button', { name: 'New conversation', exact: true }).click();
  await page.getByRole('textbox', { name: 'Message Buildog' }).fill('new-chat draft');
  await drawer(page); await page.locator('#sessions button').first().click();
  await expect(page.getByRole('textbox', { name: 'Message Buildog' })).toHaveValue('saved-chat draft');
  await page.getByRole('button', { name: 'New conversation', exact: true }).click();
  await expect(page.getByRole('textbox', { name: 'Message Buildog' })).toHaveValue('new-chat draft');
  expect(host.requests).toHaveLength(1);
});

test('switching chats shows only the opened chat and keeps a pasted image with its own', async ({ page, host }) => {
  await login(page, host);
  await send(page, 'Message in the first chat'); await finished(page);
  await expect(page.locator('#messages')).toContainText('Message in the first chat');
  await page.getByRole('button', { name: 'New conversation', exact: true }).click();
  await send(page, 'Message in the second chat'); await finished(page);
  await expect(page.locator('#messages')).toContainText('Message in the second chat');
  await expect(page.locator('#messages')).not.toContainText('Message in the first chat');

  const image = page.locator('#attachments img');
  await page.locator('#prompt').evaluate(prompt => {
    const png = Uint8Array.from(atob('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=='), c => c.charCodeAt(0));
    const data = new DataTransfer(); data.items.add(new File([png], 'shot.png', { type: 'image/png' }));
    prompt.closest('.composer-wrap').dispatchEvent(new DragEvent('drop', { bubbles: true, dataTransfer: data }));
  });
  await expect(image).toHaveCount(1);

  await drawer(page); await page.locator('#sessions button', { hasText: 'Message in the first chat' }).first().click();
  await expect(page.locator('#messages')).toContainText('Message in the first chat');
  await expect(page.locator('#messages')).not.toContainText('Message in the second chat');
  await expect(image).toHaveCount(0);
  await drawer(page); await page.locator('#sessions button', { hasText: 'Message in the second chat' }).first().click();
  await expect(page.locator('#messages')).not.toContainText('Message in the first chat');
  await expect(image).toHaveCount(1);
});

test('canceling a paused turn saves the cancellation without another model request', async ({ page, host }) => {
  host.replies.push({ hold: true }); await login(page, host); await send(page, 'cancel this unfinished turn');
  await expect.poll(() => host.requests.length).toBe(1);
  await page.getByRole('button', { name: 'Pause run', exact: true }).click();
  await expect(page.locator('#phase')).toHaveText('Paused · history saved');
  await page.getByRole('button', { name: 'Cancel saved turn', exact: true }).click();
  await page.getByRole('button', { name: 'Cancel turn', exact: true }).click();
  // By id: an open dialog hides the page from role queries, so a role check
  // would pass before the host has saved the cancellation.
  await expect(page.locator('#retry')).toHaveCount(0);
  const { sessions } = await host.api('sessions');
  await expect.poll(async () => (await host.api(`sessions/${sessions[0].id}`)).pending).toBe(false);
  expect(host.requests).toHaveLength(1);
});

test('compaction queues the latest edited draft and preserves the original transcript', async ({ page, host }) => {
  await login(page, host);
  for (let turn = 0; turn < 4; turn++) {
    host.replies.push({ message: answer(`Evidence from turn ${turn}. `.repeat(100)) });
    await send(page, `Original instruction ${turn}`); await finished(page);
  }
  host.replies.push({ hold: true, message: answer('Earlier source evidence has been reviewed; continue with the latest instruction.') });
  await option(page, 'Compact context'); await page.getByRole('button', { name: 'Compact', exact: true }).click();
  await expect.poll(() => host.requests.length).toBe(5);
  await send(page, 'queued while compacting'); await expect(page.locator('#phase')).toHaveText('Queued · sends after compaction');
  await page.getByRole('textbox', { name: 'Message Buildog' }).fill('edited queued instruction');
  expect(host.requests).toHaveLength(5); host.release();
  await expect.poll(() => host.requests.length).toBe(6); await finished(page);
  expect(host.requests[5].messages.at(-1).content).toBe('edited queued instruction');
  const sessions = await host.api('sessions'); const history = await host.api(`sessions/${sessions.sessions[0].id}/messages`);
  for (let turn = 0; turn < 4; turn++) {
    expect(history.entries.some(e => e.message.content === `Original instruction ${turn}`)).toBe(true);
  }
  expect(history.entries.filter(e => e.message.content === 'edited queued instruction')).toHaveLength(1);
});

test('long unbroken output fits the viewport and drawer keyboard focus stays contained', async ({ page, host }) => {
  host.replies.push({ message: answer('x'.repeat(500) + '\n```text\n' + 'y'.repeat(500) + '\n```') });
  await login(page, host); await send(page, 'long output'); await finished(page);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1)).toBe(true);
  const menu = page.getByRole('button', { name: 'Chats', exact: true });
  if (await menu.isVisible()) {
    await menu.click(); await expect(page.getByLabel('Search chats')).toBeFocused();
    await page.getByRole('button', { name: 'Disconnect', exact: true }).focus(); await page.keyboard.press('Tab');
    await expect(page.getByRole('button', { name: 'Close', exact: true })).toBeFocused();
    await page.keyboard.press('Shift+Tab'); await expect(page.getByRole('button', { name: 'Disconnect', exact: true })).toBeFocused();
    await page.keyboard.press('Escape'); await expect(menu).toBeFocused();
    await expect(menu).toHaveAttribute('aria-expanded', 'false');
  }
});

// The dialogs below sit on routes other parts of the remote API provide. A host
// that lacks a route skips its journey, so each one starts running as soon as
// the route exists (see docs/TESTING.md).
async function needsRoute(test, host, path) {
  const res = await fetch(`${host.url}/api/${path}`, { headers: { 'X-Buildog-Token': host.token } });
  test.skip(res.status === 404, `this host has no /api/${path}`);
}
async function tool(page, name) {
  await drawer(page); await page.getByRole('button', { name, exact: true }).click();
}

test('the palette lists the host\'s remote commands and runs one', async ({ page, host }) => {
  const { commands } = await host.api('commands');
  await login(page, host);
  await page.keyboard.press('Control+k');
  const palette = page.getByRole('dialog', { name: 'Commands and chats' });
  await expect(palette).toBeVisible();
  for (const command of commands) await expect(palette.getByText(command.usage, { exact: true })).toBeVisible();
  await page.getByLabel('Filter commands and chats').fill('/plan');
  await palette.getByRole('option').first().click();
  await expect(page.getByRole('button', { name: 'Plan', exact: true })).toHaveAttribute('aria-pressed', 'true');
  await expect(page.locator('#plan-banner')).toBeVisible();
});

test('the activity inspector shows the tool calls of a saved turn', async ({ page, host }) => {
  const read = { role: 'assistant', tool_calls: [{ id: 'fixture-read', type: 'function', function: { name: 'read_file', arguments: JSON.stringify({ path: 'src/example.txt' }) } }] };
  host.replies.push({ message: read }, { message: answer('Read it.') });
  await login(page, host); await send(page, 'Read the example'); await finished(page);
  await page.getByRole('button', { name: /^Activity/ }).click();
  await expect(page.locator('#inspector-activity')).toContainText('src/example.txt');
});

test('a file can be attached from the browser and reaches the model as context', async ({ page, host }) => {
  await needsRoute(test, host, 'files');
  await login(page, host);
  await page.getByRole('button', { name: 'Attach', exact: true }).click();
  await page.getByRole('button', { name: 'src/' }).click();
  await page.getByRole('button', { name: /example\.txt/ }).click();
  await page.getByRole('button', { name: 'Done', exact: true }).click();
  await expect(page.locator('#attachments')).toContainText('src/example.txt');
  await send(page, 'Read the attachment'); await finished(page);
  expect(JSON.stringify(host.requests[0].messages)).toContain('fixture source');
  const sessions = await host.api('sessions'); const history = await host.api(`sessions/${sessions.sessions[0].id}/messages`);
  expect(history.entries.find(e => e.message.role === 'user').message.content).toBe('Read the attachment');
});

test('the memory dialog opens, searches and closes', async ({ page, host }) => {
  await needsRoute(test, host, 'memories');
  await login(page, host); await tool(page, 'Memory');
  const dialog = page.getByRole('dialog', { name: 'Project memory' });
  await expect(dialog).toBeVisible(); await expect(dialog.locator('#memory-meta')).toContainText('project memor');
  await dialog.getByLabel('Search memories').fill('nothing matches this');
  await expect(dialog.locator('#memory-list')).toContainText('No memories match');
  await dialog.getByRole('button', { name: 'Close' }).click(); await expect(dialog).not.toBeVisible();
});

test('a one-time schedule keeps its date when the model list arrives late', async ({ page, host }) => {
  await needsRoute(test, host, 'schedules');
  let arrive; const held = new Promise(resolve => { arrive = resolve; });
  await page.route('**/api/models*', async route => { await held; await route.continue(); });
  await login(page, host); await tool(page, 'Schedules');
  const dialog = page.getByRole('dialog', { name: 'Schedules' });
  await dialog.getByText('One-time', { exact: true }).click();
  const when = dialog.getByLabel('One-time run timestamp');
  await when.fill('2031-05-09T14:00');
  const models = page.waitForResponse('**/api/models*');
  // The form asks for the schedules again once it has the new models.
  const reloaded = page.waitForResponse('**/api/schedules*');
  arrive(); await models; await reloaded;
  await expect(when).toHaveValue('2031-05-09T14:00');
});

test('the schedules dialog creates, pauses and deletes a schedule', async ({ page, host }) => {
  await needsRoute(test, host, 'schedules');
  await login(page, host); await tool(page, 'Schedules');
  const dialog = page.getByRole('dialog', { name: 'Schedules' });
  await dialog.getByLabel('Cadence').fill('every 1h'); await dialog.getByLabel('Prompt').fill('Check the build');
  await dialog.getByRole('button', { name: 'Create schedule' }).click();
  await expect(dialog.locator('#schedules-list')).toContainText('Check the build');
  await dialog.getByRole('button', { name: 'Pause' }).click();
  await expect(dialog.getByRole('button', { name: 'Resume' })).toBeVisible();
  await dialog.getByRole('button', { name: 'Delete' }).click();
  await dialog.getByRole('button', { name: 'Confirm delete' }).click();
  await expect(dialog.locator('#schedules-list')).toContainText('No schedules');
});

test('the doctor dialog reports the host checks', async ({ page, host }) => {
  await needsRoute(test, host, 'diagnostics');
  await login(page, host); await tool(page, 'Doctor');
  const dialog = page.getByRole('dialog', { name: 'Host diagnostics' });
  await expect(dialog.locator('.card').first()).toBeVisible();
  await dialog.getByRole('button', { name: 'Refresh' }).click();
  await expect(dialog.locator('.card').first()).toBeVisible();
});

test('the model dialog lists the profile catalog for the open chat', async ({ page, host }) => {
  await needsRoute(test, host, 'models');
  await login(page, host); await send(page, 'hello'); await finished(page);
  await tool(page, 'Settings');
  await expect(page.locator('#models-list .card').first()).toBeVisible();
  await expect(page.locator('#models-meta')).toContainText('active model');
});

test('developer drawer opens syntax-highlighted files, shows changes, and inline @file popover attaches', async ({ page, host }) => {
  await login(page, host);
  // Inline @file fuzzy mention popover backed by GET /api/files/search
  const prompt = page.getByRole('textbox', { name: 'Message Buildog' });
  await prompt.fill('Inspect @example');
  await expect(page.locator('#composer-popover')).toBeVisible();
  await expect(page.locator('#composer-popover')).toContainText('@src/example.txt');
  await page.locator('#composer-popover button').first().dispatchEvent('mousedown');
  await expect(page.locator('#attachments')).toContainText('src/example.txt');

  // Tabbed developer drawer: Files tab reads via GET /api/file, Changes tab reads via GET /api/changes
  await page.getByRole('button', { name: /^Activity/ }).click();
  await page.getByRole('tab', { name: 'Files' }).click();
  await page.locator('#drawer-file-list').getByRole('button', { name: 'src/' }).click();
  await page.locator('#drawer-file-list').getByRole('button', { name: /example\.txt/ }).click();
  await expect(page.locator('#drawer-file-viewer')).toBeVisible();
  await expect(page.locator('#drawer-file-code')).toContainText('fixture source');
  await page.getByRole('tab', { name: /^Changes/ }).click();
  await expect(page.locator('#changes-list')).toContainText('not a git repository');
});

test('time-travel scrubber forks from an earlier turn and split diff comments reach the next message', async ({ page, host }) => {
  const { execFileSync } = require('node:child_process');
  execFileSync('git', ['-C', host.workspace, 'init', '-q']);
  execFileSync('git', ['-C', host.workspace, 'config', 'user.email', 'test@example.com']);
  execFileSync('git', ['-C', host.workspace, 'config', 'user.name', 'Test']);
  execFileSync('git', ['-C', host.workspace, 'add', '.']);
  execFileSync('git', ['-C', host.workspace, 'commit', '-q', '-m', 'init']);
  const { writeFileSync } = require('node:fs');
  writeFileSync(join(host.workspace, 'src', 'example.txt'), 'updated fixture source\n');

  await login(page, host);
  await send(page, 'Turn one instruction'); await finished(page);
  await send(page, 'Turn two instruction'); await finished(page);

  await expect(page.locator('#timeline-panel')).toBeVisible();
  await expect(page.locator('#tt-label')).toContainText('Turn 2 / 2');

  // Scrub back to turn 1 and fork.
  await page.locator('#tt-slider').fill('1');
  await expect(page.locator('#tt-label')).toContainText('Turn 1 / 2');
  await page.getByRole('button', { name: 'Fork from this turn' }).click();
  await expect(page.locator('#title')).toContainText('Fork of');
  await expect(page.locator('#tt-label')).toContainText('Turn 1 / 1');

  // Open Changes tab in Split mode, click added line, attach inline comment, and send.
  await page.getByRole('button', { name: /^Activity/ }).click();
  await page.getByRole('tab', { name: /^Changes/ }).click();
  await expect(page.locator('#changes-list .diff-split')).toBeVisible();
  await page.locator('#changes-list .diff-split-cell.diff-add').first().click();
  await page.locator('#changes-list .inline-comment-input').fill('Keep original comment');
  await page.locator('#changes-list .inline-comment-attach').click();
  await page.getByRole('button', { name: 'Close activity panel' }).click();
  await expect(page.locator('#attached-comments')).toContainText('src/example.txt:1: Keep original comment');
  await send(page, 'Review feedback applied'); await finished(page);
  expect(host.requests.at(-1).messages.at(-1).content).toContain('src/example.txt:1: Keep original comment');
});

// What the desktop app gives its page, with the commands that it would answer.
async function asDesktop(page, host) {
  await page.addInitScript(token => {
    const answers = {
      page_ready: { preview: null, last_preview: null, update: null },
      page_projects: { current: '/project', projects: [] },
      preview_detect_ports: { urls: [] },
    };
    Object.defineProperty(window, 'buildogDesktop', {
      value: { token, invoke: async command => answers[command] ?? null },
    });
  }, host.token);
}

test('a browser sees the model servers and is refused changes to them', async ({ page, host }) => {
  await login(page, host); await drawer(page);
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  const settings = page.locator('#settings-dialog');
  await settings.getByRole('tab', { name: 'Servers' }).click();
  await expect(settings).toContainText('local');
  await expect(settings).toContainText('buildog config');
  await expect(settings.getByRole('button', { name: 'Add a server' })).toHaveCount(0);
  await expect(host.api('servers')).rejects.toThrow('403');
  await expect(host.api('servers', { action: 'remove', name: 'local' })).rejects.toThrow('403');
});

test('the desktop app opens its project without a token, has no way to sign out, and opens settings from its menu', async ({ page, host }) => {
  await asDesktop(page, host); await page.goto(host.url);
  await expect(page.locator('#app')).toBeVisible();
  await drawer(page);
  await expect(page.getByRole('button', { name: 'Settings', exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Disconnect', exact: true })).toHaveCount(0);
  await page.evaluate(() => window.dispatchEvent(new CustomEvent('desktop', { detail: { type: 'settings' } })));
  await expect(page.locator('#settings-dialog')).toBeVisible();
});

test('a desktop project that fails to open can be tried again and never asks for a token', async ({ page, host }) => {
  await asDesktop(page, host);
  await page.route('**/api/**', route => route.fulfill({ status: 500, json: { error: 'The disk is full' } }));
  await page.goto(host.url);
  await expect(page.getByRole('heading', { name: 'This project could not be opened' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Open another project…' })).toBeVisible();
  await expect(page.getByLabel('Host access token')).toHaveCount(0);
  await page.unroute('**/api/**');
  await page.getByRole('button', { name: 'Try again' }).click();
  await expect(page.locator('#app')).toBeVisible();
});

test('a model server that is down is named, with a way to its settings', async ({ page, host }) => {
  await asDesktop(page, host);
  await page.route('**/api/models**', async route => {
    const response = await route.fetch();
    await route.fulfill({ response, json: { ...(await response.json()), discovery_error: 'tcp connect error: Connection refused' } });
  });
  await page.goto(host.url);
  const notice = page.locator('#server-notice');
  await expect(notice).toContainText('The model server “local” is not answering.');
  await notice.getByRole('button', { name: 'Server settings' }).click();
  await expect(page.locator('#settings-dialog').getByRole('tab', { name: 'Servers' })).toHaveAttribute('aria-selected', 'true');
  await page.keyboard.press('Escape');
  await page.unroute('**/api/models**');
  await notice.getByRole('button', { name: 'Try again' }).click();
  await expect(notice).toHaveCount(0);
});

test('a server is added from settings, and a page that cannot refresh does not call it refused', async ({ page, host }) => {
  const saved = [], tested = [];
  const entry = name => ({ name, api: 'openai', base_url: 'https://models.example.com/v1', model: 'qwen', sign_in: { kind: 'none' }, headers: [], default: name === 'local', chat: true, managed: false });
  let offline = false;
  await asDesktop(page, host);
  await page.route('**/api/profiles', async route => {
    if (offline) return route.fulfill({ status: 500, json: { error: 'The host is busy' } });
    const response = await route.fetch();
    return route.fulfill({ response, json: { ...(await response.json()), edits_servers: true } });
  });
  await page.route('**/api/servers/test', route => {
    tested.push(route.request().postDataJSON());
    return route.fulfill({ json: { ok: true, base_url: 'https://models.example.com/v1', models: [{ id: 'qwen' }] } });
  });
  await page.route('**/api/servers', route => {
    if (route.request().method() === 'POST') { saved.push(route.request().postDataJSON()); offline = true; }
    return route.fulfill({ json: { servers: ['local', ...saved.map(change => change.server.name)].map(entry), presets: [] } });
  });
  await page.goto(host.url); await expect(page.locator('#app')).toBeVisible(); await drawer(page);
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  const settings = page.locator('#settings-dialog');
  await settings.getByRole('tab', { name: 'Servers' }).click();
  await settings.getByRole('button', { name: 'Add a server' }).click();
  await settings.getByLabel('Address').fill('models.example.com');
  await settings.getByRole('tab', { name: 'API key' }).click();
  await settings.getByLabel('API key', { exact: true }).last().fill('secret');
  await settings.getByRole('button', { name: 'Test connection' }).click();
  await expect(settings).toContainText('1 model found');
  await settings.getByRole('button', { name: 'Save', exact: true }).click();
  await expect(settings.locator('#servers-list')).toContainText('example');
  await expect(page.getByText('The change is saved, but the page could not refresh')).toBeVisible();
  expect(tested[0].base_url).toBe('models.example.com');
  expect(saved).toHaveLength(1);
  expect(saved[0]).toMatchObject({ action: 'save', default: true, server: { name: 'example', model: 'qwen', sign_in: { kind: 'key', key: 'secret' } } });
});

test('a late answer to a connection test leaves the server opened meanwhile alone', async ({ page, host }) => {
  const entry = name => ({ name, api: 'openai', base_url: `https://${name}.example/v1`, model: 'qwen', sign_in: { kind: 'none' }, headers: [], default: name === 'local', chat: true, managed: false });
  let answerTest;
  const held = new Promise(resolve => { answerTest = resolve; });
  await asDesktop(page, host);
  await page.route('**/api/profiles', async route => {
    const response = await route.fetch();
    await route.fulfill({ response, json: { ...(await response.json()), edits_servers: true } });
  });
  await page.route('**/api/servers', route => route.fulfill({ json: { servers: ['local', 'other'].map(entry), presets: [] } }));
  await page.route('**/api/servers/test', async route => {
    await held;
    await route.fulfill({ json: { ok: true, base_url: 'https://slow.example/v1', models: [{ id: 'slow' }] } });
  });
  await page.goto(host.url); await expect(page.locator('#app')).toBeVisible(); await drawer(page);
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  const settings = page.locator('#settings-dialog');
  await settings.getByRole('tab', { name: 'Servers' }).click();
  await settings.getByRole('button', { name: 'Add a server' }).click();
  await settings.getByLabel('Address').fill('slow.example');
  const answered = page.waitForResponse('**/api/servers/test');
  await settings.getByRole('button', { name: 'Test connection' }).click();
  await settings.getByRole('button', { name: 'Back to servers' }).click();
  await settings.getByRole('button', { name: 'Edit other' }).click();
  await expect(settings.getByLabel('Address')).toHaveValue('https://other.example/v1');
  answerTest(); await (await answered).finished();
  await page.evaluate(() => new Promise(done => setTimeout(done, 100)));
  await expect(settings.getByLabel('Address')).toHaveValue('https://other.example/v1');
});

test('a model that the server does not list stays chosen, and a server without a list is not called down', async ({ page, host }) => {
  let asked = 0;
  await asDesktop(page, host);
  await page.route('**/api/models**', async route => {
    const response = await route.fetch(); asked += 1;
    await route.fulfill({ response, json: { profile: 'local', source: 'config_fallback', configured_model: 'browser-fixture', models: [{ id: 'browser-fixture' }], discovery_error: 'HTTP status client error (404 Not Found)' } });
  });
  await page.goto(host.url); await expect(page.locator('#app')).toBeVisible();
  await send(page, '/model unlisted-model');
  const before = asked;
  await page.evaluate(() => window.dispatchEvent(new CustomEvent('desktop', { detail: { type: 'settings' } })));
  const settings = page.locator('#settings-dialog');
  await expect(settings.getByRole('tab', { name: 'Models' })).toHaveAttribute('aria-selected', 'true');
  await expect.poll(() => asked).toBeGreaterThan(before);
  await page.keyboard.press('Escape'); await expect(settings).toHaveCount(0);
  await expect(page.locator('#server-notice')).toHaveCount(0);
  await send(page, 'hello'); await finished(page);
  expect(host.requests.at(-1).model).toBe('unlisted-model');
});
