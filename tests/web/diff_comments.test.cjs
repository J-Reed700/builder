const { boot, response, chat } = require('./harness.cjs');

let app;
afterEach(() => app?.cleanup());

const route = (path, value, status = 200, method = 'GET') =>
  app.override(c => c.path === path && c.method === method, () => response(value, status));
const post = path => app.posts(path).at(-1)?.body;

describe('split diff renderer, unified/split toggle, and inline line comments', () => {
  test('renders split diff, toggles unified/split, attaches inline line comments to #attached-comments and delivers with next message', async () => {
    app = await boot({ chats: [chat('one', 'Diff chat')] });
    route('/api/changes', {
      is_git: true,
      truncated: false,
      summary: { files: 1, added: 2, removed: 1 },
      files: [{
        path: 'src/auth.rs',
        status: 'M',
        added: 2,
        removed: 1,
        diff: 'diff --git a/src/auth.rs b/src/auth.rs\n--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -42,2 +42,3 @@\n context line\n-let res = old();\n+let res = retry();\n+cache.store();\n',
      }],
    });

    await app.login();
    await app.open('one');
    await app.click('inspector-toggle');
    await app.click('tab-changes');

    const changesList = app.get('changes-list');
    expect(changesList.querySelector('.diff-split')).not.toBeNull();
    expect(changesList.querySelectorAll('.diff-split-row').length).toBeGreaterThanOrEqual(3);

    // Click line L44 (+cache.store()) to open inline comment box.
    const addedBtns = [...changesList.querySelectorAll('.diff-split-cell.diff-add')];
    expect(addedBtns).toHaveLength(2);
    addedBtns[1].click();
    await app.flush();

    const card = changesList.querySelector('.change-card');
    const commentBox = card.querySelector('.inline-comment-box');
    const lineTag = card.querySelector('.comment-line-tag');
    const input = card.querySelector('.inline-comment-input');
    expect(commentBox.hidden).toBe(false);
    expect(lineTag.textContent).toBe('L44');

    // Empty submit is ignored; Cancel closes box.
    card.querySelector('.inline-comment-attach').click();
    expect(app.get('attached-comments').hidden).toBe(true);
    card.querySelector('.inline-comment-cancel').click();
    expect(commentBox.hidden).toBe(true);

    // Reopen on del line L43 and attach via Enter key.
    changesList.querySelector('.diff-split-cell.diff-del').click();
    expect(lineTag.textContent).toBe('L43 (removed)');
    input.value = 'Keep timeout guard';
    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
    await app.flush();

    expect(commentBox.hidden).toBe(true);
    expect(app.get('attached-comments').hidden).toBe(false);
    expect(app.get('attached-comments').textContent).toContain('src/auth.rs:43 (removed line, was `let res = old();`): Keep timeout guard');

    // Add a second comment and remove the first via its chip close button.
    addedBtns[0].click();
    input.value = 'Verify 401 retry limit';
    card.querySelector('.inline-comment-attach').click();
    await app.flush();
    expect(app.get('attached-comments').querySelectorAll('.comment-chip')).toHaveLength(2);
    app.get('attached-comments').querySelector('.comment-chip button').click();
    await app.flush();
    expect(app.get('attached-comments').querySelectorAll('.comment-chip')).toHaveLength(1);
    expect(app.get('attached-comments').textContent).toContain('src/auth.rs:43: Verify 401 retry limit');

    // Toggle Unified <-> Split mode.
    await app.click('changes-diff-mode');
    expect(app.get('changes-diff-mode').textContent).toBe('Unified');
    expect(changesList.querySelector('.diff-lines')).not.toBeNull();
    await app.click('changes-diff-mode');
    expect(app.get('changes-diff-mode').textContent).toBe('Split');
    expect(changesList.querySelector('.diff-split')).not.toBeNull();

    // Sending message with empty prompt still sends attached review comments and clears chips.
    route('/api/run', { session: 'one' }, 202, 'POST');
    await app.submit('composer');
    expect(post('/api/run').operation.prompt).toContain('src/auth.rs:43: Verify 401 retry limit');
    expect(app.get('attached-comments').hidden).toBe(true);

    // Sending with both a new inline comment and prompt text combines both.
    changesList.querySelector('.diff-split-cell.diff-add').click();
    const freshInput = changesList.querySelector('.inline-comment-input');
    freshInput.value = 'Check error path';
    changesList.querySelector('.inline-comment-attach').click();
    await app.type('prompt', 'Apply this feedback');
    await app.submit('composer');
    const combinedPrompt = post('/api/run').operation.prompt;
    expect(combinedPrompt).toContain('src/auth.rs:43: Check error path');
    expect(combinedPrompt).toContain('Apply this feedback');
  });

  test('a comment stays with the chat it was made in', async () => {
    app = await boot({ chats: [chat('one', 'First'), chat('two', 'Second')] });
    route('/api/changes', {
      is_git: true, truncated: false, summary: { files: 1, added: 2, removed: 0 },
      files: [{ path: 'a.rs', status: 'M', added: 2, removed: 0, diff: '@@ -1,1 +1,3 @@\n+one\n+two\n kept\n' }],
    });
    route('/api/run', { session: 'two' }, 202, 'POST');
    await app.login();
    await app.open('one');
    await app.click('inspector-toggle');
    await app.click('tab-changes');
    const list = app.get('changes-list');
    // An unchanged line has its number in the file as it is now, on both sides.
    const [before, after] = [...list.querySelectorAll('.diff-split-cell')].filter(cell => cell.textContent.includes('kept'));
    before.click();
    expect(list.querySelector('.comment-line-tag').textContent).toBe('L3');
    after.click();
    expect(list.querySelector('.comment-line-tag').textContent).toBe('L3');
    list.querySelector('.inline-comment-input').value = 'For the first chat';
    list.querySelector('.inline-comment-attach').click();

    await app.open('two');
    expect(app.get('attached-comments').hidden).toBe(true);
    await app.type('prompt', 'Hello');
    await app.submit('composer');
    expect(post('/api/run').operation.prompt).toBe('Hello');

    await app.open('one');
    expect(app.get('attached-comments').textContent).toContain('a.rs:3: For the first chat');
    await app.click('disconnect');
    expect(app.get('attached-comments').hidden).toBe(true);
  });

  test('renderSplitDiff renders optional header, pure deletes, malformed hunk, and non-clickable cells cleanly', async () => {
    app = await boot();
    const { renderSplitDiff } = await import('../../remote/web/js/core/diff.js');
    const elWithHeader = renderSplitDiff('+++ b/demo.rs\n@@ -1,2 +1,1 @@\n-a\n-b\n+c\nplain\n');
    expect(elWithHeader.querySelector('.diff-file-head').textContent).toContain('demo.rs');
    expect(elWithHeader.querySelector('.diff-split-cell.clickable')).toBeNull();
    expect(elWithHeader.querySelector('.diff-split-cell.diff-empty')).not.toBeNull();

    const emptyDiff = renderSplitDiff('', { path: 'empty.rs' });
    expect(emptyDiff.querySelector('.diff-stat-add')).toBeNull();
    expect(emptyDiff.querySelector('.diff-stat-del')).toBeNull();

    const badHunk = renderSplitDiff('@@ bad @@\n-x\n', { header: false });
    expect(badHunk.querySelector('.diff-split-hunk').textContent).toBe('@@ bad @@');

    // Toggling diff mode before changes load re-renders nothing without error.
    await app.login();
    await app.click('changes-diff-mode');
    expect(app.get('changes-diff-mode').textContent).toBe('Unified');
  });
});
