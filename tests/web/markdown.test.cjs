// Unit & React rendering tests for pure-React XSS-safe Markdown and Unified/Split Diff views.
const React = require('react');
const { act } = React;
const { createRoot } = require('react-dom/client');

describe('XSS-Safe Markdown & Diff Engine (web/src/lib/markdown.tsx)', () => {
  let md;
  let root = null;
  let container = null;

  beforeAll(async () => {
    md = await import('../../web/src/lib/markdown.tsx');
  });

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
    document.body.innerHTML = '';
  });

  test('classifyDiffLines, countDiffStats, buildLineDiff, diffFromToolCall, and describeToolCall cover all branches', () => {
    const multiFile = [
      'diff --git a/a.rs b/a.rs',
      '--- a/a.rs',
      '+++ b/a.rs',
      '@@ -1 +1 @@',
      '-old',
      '+new',
      '\\ No newline at end of file',
      '--- a/b.rs',
      '+++ b/b.rs',
      '@@ -1,2 +1,2 @@',
      ' ctx',
      '-del2',
      '+add2',
    ];
    const kinds = md.classifyDiffLines(multiFile);
    expect(kinds[0]).toBe('meta');
    expect(kinds[3]).toBe('hunk');
    expect(kinds[4]).toBe('del');
    expect(kinds[5]).toBe('add');
    expect(kinds[6]).toBe('ctx');
    expect(kinds[7]).toBe('meta');

    // Lines outside a hunk
    expect(md.classifyDiffLines(['+rawAdd', '-rawDel', 'rawCtx', '@@ malformed'])).toEqual([
      'add',
      'del',
      'ctx',
      'hunk',
    ]);

    expect(md.countDiffStats(multiFile.join('\n'))).toEqual({
      added: 2,
      removed: 2,
    });
    expect(md.countDiffStats('')).toEqual({ added: 0, removed: 0 });

    // Small LCS diff (both additions and trailing deletions) & large (>36000 cells) fallback diff
    const small = md.buildLineDiff('a.txt', 'one\r\ntwo\nthree', 'one\nTWO\nthree\nfour');
    expect(small).toContain('-two');
    expect(small).toContain('+TWO');
    expect(small).toContain('+four');
    const trailingDeletes = md.buildLineDiff('b.txt', 'keep\ndrop1\ndrop2', 'keep');
    expect(trailingDeletes).toContain('-drop1');
    expect(trailingDeletes).toContain('-drop2');

    const bigOld = Array.from({ length: 200 }, (_, i) => `old-${i}`).join('\n');
    const bigNew = Array.from({ length: 200 }, (_, i) => `new-${i}`).join('\n');
    const large = md.buildLineDiff('big.txt', bigOld, bigNew);
    expect(large).toContain('@@ -1,200 +1,200 @@');

    // diffFromToolCall across all parameter aliases
    expect(
      md.diffFromToolCall('write_file', { path: 'x.ts', content: 'a\nb\n' }),
    ).toMatchObject({ path: 'x.ts', added: 2, removed: 0 });
    expect(
      md.diffFromToolCall('write_file', { content: 'only' }),
    ).toMatchObject({ path: 'file', added: 1, removed: 0 });
    expect(
      md.diffFromToolCall('edit_file', {
        file_path: 'y.ts',
        old_text: 'foo',
        new_text: 'bar',
      }),
    ).toMatchObject({ path: 'y.ts', added: 1, removed: 1 });
    expect(
      md.diffFromToolCall('edit_file', { old: 'a', new: 'b' }),
    ).toMatchObject({ path: 'file', added: 1, removed: 1 });
    expect(
      md.diffFromToolCall('edit_file', { old_string: 'a', new_string: 'b' }),
    ).toMatchObject({ path: 'file', added: 1, removed: 1 });
    expect(
      md.diffFromToolCall('edit_file', { search: 'a', replace: 'b' }),
    ).toMatchObject({ path: 'file', added: 1, removed: 1 });
    expect(md.diffFromToolCall('edit_file', {})).toBeNull();
    expect(
      md.diffFromToolCall('apply_patch', { patch: '@@ -1,1 +1,1 @@\n-a\n+b' }),
    ).toMatchObject({ path: 'patch', added: 1, removed: 1 });
    expect(
      md.diffFromToolCall('apply_patch', { path: 'p.rs', diff: '+line' }),
    ).toMatchObject({ path: 'p.rs', added: 1, removed: 0 });
    expect(md.diffFromToolCall('apply_patch', {})).toBeNull();
    expect(md.diffFromToolCall('read_file', { path: 'z.ts' })).toBeNull();

    // describeToolCall across all tool families & argument fallbacks
    expect(md.describeToolCall({})).toMatchObject({
      name: 'tool',
      kind: 'read',
      verb: 'tool',
      target: '',
    });
    expect(
      md.describeToolCall({
        name: 'shell',
        arguments: { command: 'cargo test' },
      }),
    ).toMatchObject({ kind: 'shell', verb: 'shell', target: 'cargo test' });
    expect(
      md.describeToolCall({
        function: { name: 'code_search', arguments: '' },
      }),
    ).toMatchObject({ kind: 'read', verb: 'code', target: '' });
    expect(
      md.describeToolCall({
        function: {
          name: 'read_file',
          arguments: JSON.stringify({
            path: 'src/main.rs',
            start_line: 10,
            end_line: 25,
          }),
        },
      }),
    ).toMatchObject({
      kind: 'read',
      verb: 'read',
      target: 'src/main.rs:10-25',
    });

    expect(
      md.describeToolCall({
        name: 'write_file',
        arguments: { path: 'out.txt', start_line: 3 },
      }),
    ).toMatchObject({ kind: 'write', verb: 'write', target: 'out.txt:3' });

    expect(
      md.describeToolCall({
        function: { name: 'mcp__github__search', arguments: '{bad json' },
      }),
    ).toMatchObject({ kind: 'shell', verb: 'mcp:github__search', target: '' });

    expect(
      md.describeToolCall({
        function: { name: 'subagent', arguments: '{"description":"audit"}' },
      }),
    ).toMatchObject({ kind: 'agent', verb: 'agent', target: 'audit' });
  });

  test('UnifiedDiffView and SplitDiffView render hunks, pairs, and fire onLineClick callbacks', async () => {
    const sampleDiff = [
      'diff --git a/src/app.ts b/src/app.ts',
      '--- a/src/app.ts',
      '+++ b/src/app.ts',
      '@@ -10,3 +10,4 @@',
      ' const keep = true;',
      '-const oldVal = 1;',
      '+const newVal = 2;',
      '+const extraLine = 3;',
      '',
    ].join('\n');

    const clicks = [];
    await act(async () => {
      root = createRoot(container);
      root.render(
        React.createElement(
          'div',
          null,
          React.createElement(md.UnifiedDiffView, {
            diffText: sampleDiff,
            path: 'src/app.ts',
            onLineClick: (p) => clicks.push(['unified', p]),
          }),
          React.createElement(md.UnifiedDiffView, {
            diffText: sampleDiff,
          }),
          React.createElement(md.SplitDiffView, {
            diffText: sampleDiff,
            path: 'src/app.ts',
            onLineClick: (p) => clicks.push(['split', p]),
          }),
          React.createElement(md.UnifiedDiffView, {
            diffText: '',
          }),
          React.createElement(md.SplitDiffView, {
            diffText: '@@ malformed\nrawCtxNoSpace',
          }),
          React.createElement(md.MarkdownProse, {
            content: '',
          }),
        ),
      );
    });

    const unifiedDel = container.querySelector('.diff-lines .diff-del');
    const unifiedAdd = container.querySelector('.diff-lines .diff-add');
    await act(async () => {
      unifiedDel.click();
      unifiedAdd.click();
    });

    const splitButtons = container.querySelectorAll('button.diff-split-cell');
    expect(splitButtons.length).toBeGreaterThanOrEqual(4);
    await act(async () => {
      splitButtons[0].click();
      splitButtons[2].click();
      splitButtons[3].click();
    });

    expect(clicks).toContainEqual([
      'unified',
      { path: 'src/app.ts', line: 11, side: 'old', text: 'const oldVal = 1;' },
    ]);
    expect(clicks).toContainEqual([
      'split',
      { path: 'src/app.ts', line: 11, side: 'new', text: 'const newVal = 2;' },
    ]);
  });

  test('MarkdownProse renders headings, lists, code/diff fences, safe links, and blocks unsafe/spoofed links', async () => {
    let failClipboardOnce = true;
    const writeText = jest.fn(async () => {
      if (failClipboardOnce) {
        failClipboardOnce = false;
        throw new Error('clipboard denied');
      }
    });
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText },
    });

    const doc = [
      '# Heading One',
      '## Heading Two',
      '### Heading Three',
      '',
      'Inline `code`, **bold**, ~~strike~~, *italic*, [Buildog Docs](https://docs.example.com/guide),',
      '[example.com](https://evil.org/phish), [Example](https://example.com/ok), [Malformed](http://[::1), and [Creds](https://user:pass@example.com/).',
      '',
      '---',
      '',
      '- Bullet A',
      '- Bullet B',
      '',
      '1. Step 1',
      '2. Step 2',
      '',
      '```',
      'plain block',
      '```',
      '',
      '```diff',
      '@@ -1,1 +1,1 @@',
      '-before',
      '+after',
      '```',
      '',
      '```rust',
      'fn main() {}',
    ].join('\n'); // Note intentionally unclosed rust fence to test closeOpenFence!

    await act(async () => {
      root = createRoot(container);
      root.render(React.createElement(md.MarkdownProse, { content: doc }));
    });

    expect(container.querySelector('h1').textContent).toBe('Heading One');
    expect(container.querySelector('h2').textContent).toBe('Heading Two');
    expect(container.querySelector('h3').textContent).toBe('Heading Three');
    expect(container.querySelector('hr')).not.toBeNull();
    expect(container.querySelectorAll('ul li')).toHaveLength(2);
    expect(container.querySelectorAll('ol li')).toHaveLength(2);
    expect(container.querySelector('.diff-view')).not.toBeNull();

    // Safe link rendered, spoofed & credentialed links neutralized!
    const anchors = [...container.querySelectorAll('a')];
    expect(anchors.map((a) => a.getAttribute('href'))).toEqual([
      'https://docs.example.com/guide',
      'https://example.com/ok',
    ]);
    expect(container.textContent).toContain('(docs.example.com)');
    expect(container.textContent).toContain('not linked, it points to https://evil.org/phish');
    expect(container.textContent).toContain('link removed: https://user:pass@example.com/');

    // Copy button on plain block (rejects once gracefully) and rust code block
    const copyBtns = container.querySelectorAll('.code-heading button');
    await act(async () => {
      copyBtns[0].click();
      copyBtns[2].click();
    });
    expect(writeText).toHaveBeenLastCalledWith('fn main() {}');
  });

  test('MarkdownProse renders GFM tables, blockquotes, task lists, and DiffViews render inline comments below lines', async () => {
    const gfm = [
      '| Engine | Status |',
      '| --- | --- |',
      '| Shiki JS | Ready |',
      '',
      '> Zero innerHTML guarantee.',
      '',
      '- [x] Completed task',
      '- [ ] Pending task',
    ].join('\n');

    const diff = [
      '@@ -1,2 +1,2 @@',
      '-const oldName = 1;',
      '+const newName = 2;',
      ' const keep = true;',
    ].join('\n');

    await act(async () => {
      root = createRoot(container);
      root.render(
        React.createElement(
          'div',
          null,
          React.createElement(md.MarkdownProse, { content: gfm }),
          React.createElement(md.UnifiedDiffView, {
            diffText: diff,
            path: 'src/demo.ts',
            activeCommentTarget: {
              path: 'src/demo.ts',
              line: 1,
              side: 'new',
              text: 'const newName = 2;',
            },
            renderInlineComment: () =>
              React.createElement('div', { className: 'test-inline-unified' }, 'Unified note'),
          }),
          React.createElement(md.SplitDiffView, {
            diffText: diff,
            path: 'src/demo.ts',
            activeCommentTarget: {
              path: 'src/demo.ts',
              line: 1,
              side: 'old',
              text: 'const oldName = 1;',
            },
            renderInlineComment: () =>
              React.createElement('div', { className: 'test-inline-split' }, 'Split note'),
          }),
        ),
      );
    });

    expect(container.querySelector('table thead th').textContent).toBe('Engine');
    expect(container.querySelector('table tbody td').textContent).toBe('Shiki JS');
    expect(container.querySelector('blockquote').textContent).toContain('Zero innerHTML');
    expect(container.textContent).toContain('Completed task');
    expect(container.textContent).toContain('Pending task');
    expect(container.querySelector('.test-inline-unified').textContent).toBe('Unified note');
    expect(container.querySelector('.test-inline-split').textContent).toBe('Split note');
    expect(container.querySelector('.diff-word-add')).not.toBeNull();
    expect(container.querySelector('.diff-word-del')).not.toBeNull();
  });
});
