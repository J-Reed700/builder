const { boot, response } = require('./harness.cjs');

let app;
afterEach(() => { app?.cleanup(); delete window.buildogDesktop; delete document.documentElement.dataset.desktop; });

const BUTTON = {
  selector: '#add', tag: '<button id="add" class="primary">', text: 'Add to order',
  component: 'AddButton', source: 'src/AddButton.jsx:4', size: '102×35',
};
const URL_SHOWN = 'http://localhost:3000/';

// The page inside the desktop app: `answers` holds what each command returns, or throws.
async function open(answers = {}, options = {}) {
  const asked = [];
  const invoke = jest.fn(async (command, args) => {
    asked.push([command, args]);
    const answer = answers[command];
    return typeof answer === 'function' ? answer(args) : answer;
  });
  answers.page_ready ??= { preview: null, last_preview: null };
  answers.preview_open ??= URL_SHOWN;
  app = await boot({ ...options, desktop: { token: 'desktop-token', invoke } });
  app.asked = command => asked.filter(([name]) => name === command).map(([, args]) => args);
  app.tell = async detail => { window.dispatchEvent(new CustomEvent('desktop', { detail })); await app.flush(); };
  return app;
}
const sidebarHidden = () => app.get('app').getAttribute('data-sidebar-collapsed') === 'true';

test('the app signs itself in and speaks of a window, not a tab or a host', async () => {
  await open({}, { status: { approval_mode: 'trust' } });
  expect(app.get('app').hidden).toBe(false);
  expect(app.get('login').hidden).toBe(true);
  expect(app.calls.find(c => c.path === '/api/status').init.headers['X-Buildog-Token']).toBe('desktop-token');
  expect(app.get('approval-mode').value).toBe('ask');
  expect(app.get('running-count').textContent).toContain('in this window');
  expect(app.get('approval-title').textContent).toBe('Allow this action?');
  expect(app.get('app-preview-toggle').hidden).toBe(false);
});

test('a project that cannot be loaded says why and can be tried again', async () => {
  let broken = true;
  await open({}, { overrides: [{ match: c => c.path === '/api/profiles' && broken, handle: () => response({ error: 'Invalid config' }, 500) }] });
  expect(app.get('desktop-error').hidden).toBe(false);
  expect(app.get('login').hidden).toBe(true);
  expect(app.get('error').textContent).toContain('Invalid config');
  broken = false;
  await app.click('desktop-retry');
  expect(app.get('desktop-error').hidden).toBe(true);
  expect(app.get('app').hidden).toBe(false);
});

test('in a browser there is no preview', async () => {
  app = await boot();
  await app.login();
  expect(app.get('app-preview-toggle').hidden).toBe(true);
  expect(document.documentElement.dataset.desktop).toBeUndefined();
});

test('a new version waits behind a button until the user restarts', async () => {
  await open();
  expect(app.get('app-update').hidden).toBe(true);
  await app.tell({ type: 'update', version: '1.2.3' });
  expect(app.get('app-update').hidden).toBe(false);
  expect(app.get('app-update').title).toBe('Buildog 1.2.3 is ready');
  expect(app.asked('update_install')).toHaveLength(0);
  await app.click('app-update');
  expect(app.asked('update_install')).toHaveLength(1);
});

test('a page that opens later still offers the new version', async () => {
  await open({ page_ready: { preview: null, last_preview: null, update: '1.2.3' } });
  expect(app.get('app-update').hidden).toBe(false);
});

test('the preview opens beside the chat, takes the room of the chat list, and gives it back', async () => {
  await open();
  await app.click('app-preview-toggle');
  expect(app.get('app-preview').hidden).toBe(false);
  expect(app.asked('preview_open')).toEqual([]);
  await app.type('app-preview-address', '3000');
  await app.submit('app-preview');
  expect(app.asked('preview_open')).toEqual([{ address: '3000' }]);
  expect(app.get('app-preview-address').value).toBe('localhost:3000');
  expect(app.get('app-preview-divider').hidden).toBe(false);
  expect(app.get('app-preview-open').hidden).toBe(true);
  expect(sidebarHidden()).toBe(true);

  await app.tell({ type: 'preview', url: 'https://localhost:3000/cart' });
  expect(app.get('app-preview-address').value).toBe('https://localhost:3000/cart');
  await app.click('app-preview-reload');
  await app.tell({ type: 'preview-reload' });
  expect(app.asked('preview_reload')).toHaveLength(2);

  await app.click('app-preview-close');
  expect(app.asked('preview_close')).toHaveLength(1);
  expect(app.get('app-preview').hidden).toBe(true);
  expect(sidebarHidden()).toBe(false);
  await app.tell({ type: 'preview-reload' });
  expect(app.asked('preview_reload')).toHaveLength(2);

  // The address is still there, so the menu's command opens it at once.
  await app.tell({ type: 'preview-toggle' });
  expect(app.asked('preview_open').at(-1)).toEqual({ address: 'https://localhost:3000/cart' });
  await app.click('app-preview-toggle');
  expect(app.get('app-preview').hidden).toBe(true);
});

test('a chat list the user hid stays hidden after the preview', async () => {
  await open();
  await app.click('sidebar-toggle');
  await app.tell({ type: 'preview', url: URL_SHOWN });
  await app.click('app-preview-close');
  expect(sidebarHidden()).toBe(true);
});

test('a server that is not running is named, and the next try clears it', async () => {
  let running = false;
  await open({ preview_open: () => { if (!running) throw 'Nothing is running at localhost:3000.'; return URL_SHOWN; } });
  await app.click('app-preview-toggle');
  await app.type('app-preview-address', '3000');
  await app.submit('app-preview');
  expect(app.get('error').textContent).toContain('Nothing is running at localhost:3000.');
  expect(app.get('app-preview').hidden).toBe(false);
  running = true;
  await app.submit('app-preview');
  expect(app.get('error').hidden).toBe(true);
});

test('a page reloaded beside an open preview finds it again', async () => {
  await open({ page_ready: { preview: URL_SHOWN, last_preview: URL_SHOWN } });
  expect(app.get('app-preview').hidden).toBe(false);
  expect(app.get('app-preview-address').value).toBe('localhost:3000');
});

test('the address of a closed preview is remembered', async () => {
  await open({ page_ready: { preview: null, last_preview: URL_SHOWN } });
  expect(app.get('app-preview').hidden).toBe(true);
  expect(app.get('app-preview-address').value).toBe('localhost:3000');
});

test('picked elements go out after the message, once each, and can be removed', async () => {
  await open();
  await app.open();
  await app.tell({ type: 'preview', url: URL_SHOWN });
  await app.click('app-preview-pick');
  expect(app.asked('preview_pick')).toEqual([{ on: true }]);
  expect(app.get('app-preview-pick').getAttribute('aria-pressed')).toBe('true');
  await app.tell({ type: 'picked', element: BUTTON, url: URL_SHOWN });
  expect(app.get('app-preview-pick').getAttribute('aria-pressed')).toBe('false');
  await app.tell({ type: 'picked', element: BUTTON, url: URL_SHOWN });
  await app.tell({ type: 'picked', element: { ...BUTTON, selector: 'main', tag: '<main class="page">', text: '', component: '', source: '' }, url: URL_SHOWN });
  await app.tell({ type: 'picked', element: { ...BUTTON, selector: 'nav' }, url: URL_SHOWN });
  const chips = () => [...document.querySelectorAll('.comment-chip')];
  expect(chips().map(chip => chip.textContent)).toEqual(['AddButton “Add to order”', '<main>', 'AddButton “Add to order”']);
  chips()[2].querySelector('button').click();

  app.override(c => c.path === '/api/run', () => response({ run_id: 'r' }));
  await app.type('prompt', 'Make it say Order now.');
  await app.submit('composer');
  expect(app.posts()[0].body.operation.prompt).toBe([
    'Make it say Order now.', '',
    'Elements picked in the preview of the running app:',
    '- `<button id="add" class="primary">`: text "Add to order", component AddButton, written in src/AddButton.jsx:4, selector `#add`, 102×35 px, on http://localhost:3000/',
    '- `<main class="page">`: selector `main`, 102×35 px, on http://localhost:3000/',
  ].join('\n'));
  expect(chips()).toHaveLength(0);
});

test('Escape stops picking without pausing the run, from either side', async () => {
  await open();
  await app.tell({ type: 'preview', url: URL_SHOWN });
  const escape = () => { const event = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }); document.dispatchEvent(event); return event.defaultPrevented; };
  expect(escape()).toBe(false);
  await app.click('app-preview-pick');
  expect(escape()).toBe(true);
  await app.flush();
  expect(app.asked('preview_pick')).toEqual([{ on: true }, { on: false }]);
  await app.click('app-preview-pick');
  await app.tell({ type: 'pick-ended' });
  expect(app.get('app-preview-pick').getAttribute('aria-pressed')).toBe('false');
});

test('dragging the divider sends the latest position, one at a time', async () => {
  let release;
  await open({ preview_split: ({ x }) => { if (x === 500) return new Promise(resolve => { release = resolve; }); if (x === 1) throw 'The preview is closed'; } });
  const divider = app.get('app-preview-divider');
  let held = false;
  divider.setPointerCapture = () => { held = true; };
  divider.hasPointerCapture = () => held;
  const drag = async (type, clientX) => { divider[`on${type}`]({ clientX, pointerId: 1, preventDefault() {} }); await app.flush(); };
  await drag('pointermove', 400);
  await drag('pointerdown', 500);
  for (const x of [500, 510, 520]) await drag('pointermove', x);
  expect(app.asked('preview_split')).toEqual([{ x: 500 }]);
  release(); await app.flush();
  expect(app.asked('preview_split')).toEqual([{ x: 500 }, { x: 520 }]);
  await drag('pointermove', 1);
  expect(app.get('error').textContent).toContain('The preview is closed');
});

test('the app hears how many requests wait and when a run ends, and nothing in between', async () => {
  await open();
  expect(app.asked('page_activity')).toEqual([{ waiting: 0, finished: false }]);
  const run = { session: 'one', run_id: 'r', phase: 'running', notices: [], transcript_version: 1 };
  app.state.states = [run]; await app.poll(); await app.poll();
  expect(app.asked('page_activity')).toHaveLength(1);
  app.state.states = [{ ...run, phase: 'awaiting_approval', approval: { id: 'a', description: 'edit' } }]; await app.poll();
  expect(app.asked('page_activity').at(-1)).toEqual({ waiting: 1, finished: false });
  app.state.states = [{ ...run, phase: 'complete' }]; await app.poll();
  expect(app.asked('page_activity').at(-1)).toEqual({ waiting: 0, finished: true });
  expect(app.asked('page_ready')).toHaveLength(1);
});

test('the title bar follows the theme, and a theme the user chose is kept', async () => {
  await open({}, { theme: 'light' });
  expect(app.asked('page_theme')).toEqual([{ light: true, chosen: false }]);
  await app.click('theme-toggle');
  expect(app.asked('page_theme').at(-1)).toEqual({ light: false, chosen: true });
});

test('the menu starts a chat, the app can leave a notice, and unknown messages are ignored', async () => {
  await open();
  await app.open();
  await app.tell({ type: 'new-chat' });
  expect(app.get('title').textContent).toBe('New conversation');
  await app.tell({ type: 'notice', text: 'Saved to your Downloads folder.' });
  expect(document.body.textContent).toContain('Saved to your Downloads folder.');
  await app.tell({ type: 'later' });
  expect(app.get('error').hidden).toBe(true);
});
