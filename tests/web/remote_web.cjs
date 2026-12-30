// Behavioral failure test for the browser adapter's uncertain POST recovery.
// No browser dependencies: the minimal DOM stands in for the visible composer.
const assert = require('node:assert/strict');
const { pathToFileURL } = require('node:url');
const { join } = require('node:path');

// The production modules, loaded once against a stand-in `document` that each
// scenario replaces, as the page would have loaded them.
const web = name => import(pathToFileURL(join(__dirname, '../../remote/web', name)).href);
const realTimeout = setTimeout;
const element = () => ({
  value: '', textContent: '', hidden: false, disabled: false, checked: false, dataset: {}, append() {}, replaceChildren() {},
  setAttribute() {}, addEventListener() {}, querySelectorAll: () => [], querySelector: () => null, contains: () => false, focus() {}, select() {},
});
async function load() {
  globalThis.setInterval = () => {};
  globalThis.setTimeout = () => {};
  globalThis.clearTimeout = () => {};
  globalThis.ResizeObserver = class { observe() {} };
  globalThis.document = { documentElement: { dataset: {} }, getElementById: element, createElement: element, createDocumentFragment: element, querySelector: element, querySelectorAll: () => [], addEventListener() {} };
  Object.defineProperty(globalThis, 'localStorage', { configurable: true, value: { getItem: () => null, setItem() {}, removeItem() {} } });
  globalThis.fetch = async () => ({ ok: false, status: 404, json: async () => ({}) });
  await web('js/app.js');
  const { app } = await web('js/core/state.js');
  const { run, maybeSendQueued } = await web('js/areas/chat.js');
  const { drafts, queued, posting } = await web('js/core/composer.js');
  const reset = () => {
    Object.assign(app, { token: '', selected: null, states: [], info: null });
    drafts.clear(); queued.clear(); posting.clear();
  };
  return { app, run, drafts, queued, maybeSendQueued, reset };
}

async function uncertainReply(kind) {
  const { app, run, drafts, reset } = await load();
  reset();
  const elements = new Map();
  const get = id => { if (!elements.has(id)) elements.set(id, element()); return elements.get(id); };
  let posts = 0, acceptedId;
  globalThis.document = { ...globalThis.document, getElementById: get, createElement: element, createDocumentFragment: element };
  globalThis.fetch = async (path, options) => {
    if (options.method === 'POST') {
      posts++;
      acceptedId = JSON.parse(options.body).request_id;
      if (kind === 'lost-acknowledgement') throw new Error('Connection lost after acceptance');
      return { ok: false, status: 409, json: async () => ({ error: 'Worker failed before the prompt was committed' }) };
    }
    const payload = path.startsWith('/api/sessions?') ? { sessions: [], next_offset: null } : {
      states: [{ session: 'host-created-chat', run_id: acceptedId, phase: kind === 'lost-acknowledgement' ? 'complete' : 'failed', notices: [] }],
      workspace: '/fixture', approval_mode: 'ask',
    };
    return { ok: true, json: async () => payload };
  };
  get('prompt').value = 'Keep this instruction until its saved history is inspected';
  get('profile').value = 'local';
  get('chat-filter').value = 'false';
  app.token = 'fixture';
  await run({ action: 'message', prompt: get('prompt').value });
  assert.equal(posts, 1, 'Uncertain requests must never replay automatically');
  assert.equal(get('prompt').value, 'Keep this instruction until its saved history is inspected');
  assert.equal(drafts.get('new'), get('prompt').value);
  assert.equal(app.selected, null, 'A failed start must not select a potentially empty session and hide the draft');
  assert.match(get('error').textContent, /Check this chat before sending again/);
}
async function queuesMessageDuringCompaction() {
  const { app, run, queued, maybeSendQueued, reset } = await load();
  reset();
  const elements = new Map();
  const get = id => { if (!elements.has(id)) elements.set(id, element()); return elements.get(id); };
  let posts = 0;
  globalThis.document = { ...globalThis.document, getElementById: get, scrollingElement: { scrollHeight: 0, scrollTop: 0, clientHeight: 0 } };
  globalThis.fetch = async (path, options) => {
    if (options.method === 'POST') { posts++; return { ok: true, status: 202, json: async () => ({ session: 'chat' }) }; }
    return { ok: true, json: async () => ({ states: [], sessions: [], entries: [], next_before: null, next_offset: null, workspace: '/fixture', approval_mode: 'ask' }) };
  };
  get('prompt').value = 'send this after compaction';
  get('profile').value = 'local';
  app.token = 'fixture'; app.selected = 'chat'; app.info = { archived: false };
  app.states = [{ session: 'chat', phase: 'running', operation: 'compact', compacting: true }];
  await run({ action: 'message', prompt: get('prompt').value });
  assert.equal(posts, 0, 'a compacting chat must not reject or send the queued message');
  assert.equal(queued.get('chat'), 'send this after compaction');
  app.states = [{ session: 'chat', phase: 'complete', operation: 'compact', compacting: false }];
  maybeSendQueued();
  await new Promise(resolve => realTimeout(resolve, 0));
  assert.equal(posts, 1, 'the queued message must send after compaction completes');
  assert.equal(queued.has('chat'), false);
}
(async () => {
  await uncertainReply('lost-acknowledgement');
  await uncertainReply('failed-before-commit');
  await queuesMessageDuringCompaction();
  console.log('Browser recovery passed: lost acknowledgements, rejected starts, and compaction queues preserve message safety.');
})().catch(error => { console.error(error); process.exitCode = 1; });
