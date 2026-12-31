// Behavioral failure test for the compiled Mission Control React bundle's uncertain POST recovery
// and compaction draft queueing. Executes the real production `remote/web/js/app.js` bundle inside JSDOM.
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const { JSDOM } = require('jsdom');

const htmlSource = readFileSync(join(__dirname, '../../remote/web/index.html'), 'utf8');
const bundleSource = readFileSync(join(__dirname, '../../remote/web/js/app.js'), 'utf8');

const settle = async (dom, turns = 8) => {
  for (let i = 0; i < turns; i += 1) {
    await new Promise((resolve) => setTimeout(resolve, 15));
  }
  assert.ok(dom.window.document);
};

function setControlValue(win, el, value) {
  const proto =
    el.tagName === 'TEXTAREA'
      ? win.HTMLTextAreaElement.prototype
      : win.HTMLInputElement.prototype;
  const setter = Object.getOwnPropertyDescriptor(proto, 'value').set;
  setter.call(el, value);
  el.dispatchEvent(new win.Event('input', { bubbles: true }));
}

function createStudioDom(fetchHandler) {
  const dom = new JSDOM(htmlSource, {
    url: 'http://127.0.0.1:4173/',
    runScripts: 'outside-only',
    pretendToBeVisual: true,
  });
  const { window } = dom;
  window.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  };
  window.Element.prototype.scrollIntoView = function scrollIntoView() {};
  window.matchMedia = () => ({
    matches: false,
    addEventListener() {},
    removeEventListener() {},
  });
  window.localStorage.setItem('builder-remote-token', 'fixture-token');
  window.fetch = async (input, init = {}) => {
    const path = typeof input === 'string' ? input : input.url;
    return fetchHandler(path, init);
  };
  window.eval(bundleSource);
  return dom;
}

async function uncertainReply(kind) {
  let runPosts = 0;
  let acceptedId = null;

  const dom = createStudioDom(async (path, options) => {
    if (path === '/api/gateway/status') {
      return { ok: false, status: 404, json: async () => null };
    }
    if (path === '/api/events') {
      return {
        ok: false,
        status: 404,
        headers: { get: () => 'application/json' },
        json: async () => ({}),
      };
    }
    if (path === '/api/profiles') {
      return {
        ok: true,
        status: 200,
        json: async () => ({
          default_profile: 'local',
          profiles: [{ name: 'local', model: 'qwen' }],
        }),
      };
    }
    if (path.startsWith('/api/models')) {
      return {
        ok: true,
        status: 200,
        json: async () => ({
          source: 'server',
          configured_model: 'qwen',
          models: [{ id: 'qwen' }],
        }),
      };
    }
    if (path === '/api/commands') {
      return { ok: true, status: 200, json: async () => ({ commands: [] }) };
    }
    if (path.startsWith('/api/sessions')) {
      return {
        ok: true,
        status: 200,
        json: async () => ({ sessions: [], next_offset: null }),
      };
    }
    if (path === '/api/run' && options.method === 'POST') {
      runPosts += 1;
      acceptedId = JSON.parse(options.body).request_id;
      if (kind === 'lost-acknowledgement') {
        throw new Error('Connection lost after acceptance');
      }
      return {
        ok: false,
        status: 409,
        json: async () => ({
          error: 'Worker failed before the prompt was committed',
        }),
      };
    }
    return {
      ok: true,
      status: 200,
      json: async () => ({
        states: acceptedId
          ? [
              {
                session: 'host-created-chat',
                run_id: acceptedId,
                phase: kind === 'lost-acknowledgement' ? 'complete' : 'failed',
                notices: [],
              },
            ]
          : [],
        workspace: '/fixture',
        approval_mode: 'ask',
      }),
    };
  });

  try {
    await settle(dom);
    const { document } = dom.window;
    const promptText =
      'Keep this instruction until its saved history is inspected';
    const prompt = document.getElementById('prompt');
    assert.ok(prompt, 'Connected studio composer #prompt must render');
    setControlValue(dom.window, prompt, promptText);
    document.getElementById('send').click();
    await settle(dom);

    assert.equal(
      runPosts,
      1,
      'Uncertain requests must never replay automatically',
    );
    assert.equal(prompt.value, promptText);
    assert.equal(
      document.getElementById('title').textContent,
      'New conversation',
      'A failed start must not select a potentially empty session and hide the draft',
    );
    assert.match(
      document.getElementById('error').textContent,
      /Check this chat before sending again/,
    );
  } finally {
    dom.window.close();
  }
}

async function queuesMessageDuringCompaction() {
  let runPosts = 0;
  let compacting = true;

  const dom = createStudioDom(async (path, options) => {
    if (path === '/api/gateway/status') {
      return { ok: false, status: 404, json: async () => null };
    }
    if (path === '/api/events') {
      return {
        ok: false,
        status: 404,
        headers: { get: () => 'application/json' },
        json: async () => ({}),
      };
    }
    if (path === '/api/profiles') {
      return {
        ok: true,
        status: 200,
        json: async () => ({
          default_profile: 'local',
          profiles: [{ name: 'local', model: 'qwen' }],
        }),
      };
    }
    if (path.startsWith('/api/models')) {
      return {
        ok: true,
        status: 200,
        json: async () => ({
          source: 'server',
          configured_model: 'qwen',
          models: [{ id: 'qwen' }],
        }),
      };
    }
    if (path === '/api/commands') {
      return { ok: true, status: 200, json: async () => ({ commands: [] }) };
    }
    if (path.startsWith('/api/sessions?')) {
      return {
        ok: true,
        status: 200,
        json: async () => ({
          sessions: [{ id: 'chat', title: 'Compacting chat', profile: 'local' }],
          next_offset: null,
        }),
      };
    }
    if (path === '/api/sessions/chat') {
      return {
        ok: true,
        status: 200,
        json: async () => ({
          id: 'chat',
          title: 'Compacting chat',
          profile: 'local',
          archived: false,
        }),
      };
    }
    if (path.startsWith('/api/sessions/chat/messages')) {
      return {
        ok: true,
        status: 200,
        json: async () => ({ entries: [], next_before: null }),
      };
    }
    if (path.startsWith('/api/sessions/chat/timeline')) {
      return {
        ok: true,
        status: 200,
        json: async () => ({ turns: [] }),
      };
    }
    if (path === '/api/mcp/apps') {
      return { ok: true, status: 200, json: async () => ({ apps: [] }) };
    }
    if (path === '/api/run' && options.method === 'POST') {
      runPosts += 1;
      return {
        ok: true,
        status: 202,
        json: async () => ({ session: 'chat' }),
      };
    }
    return {
      ok: true,
      status: 200,
      json: async () => ({
        states: [
          {
            session: 'chat',
            run_id: 'compact-1',
            phase: compacting ? 'running' : 'complete',
            operation: 'compact',
            compacting,
            notices: [],
          },
        ],
        workspace: '/fixture',
        approval_mode: 'ask',
      }),
    };
  });

  try {
    await settle(dom);
    const { document } = dom.window;
    const prompt = document.getElementById('prompt');
    setControlValue(dom.window, prompt, 'send this after compaction');
    document.getElementById('send').click();
    await settle(dom, 4);

    assert.equal(
      runPosts,
      0,
      'A compacting chat must not reject or immediately send the queued message',
    );
    assert.equal(
      document.getElementById('phase').textContent,
      'Queued · sends after compaction',
    );

    // Finish compaction; poll cycle will observe phase === 'complete' and auto-dispatch!
    compacting = false;
    await new Promise((resolve) => setTimeout(resolve, 1400));
    await settle(dom, 6);

    assert.equal(
      runPosts,
      1,
      'The queued message must send automatically after compaction completes',
    );
  } finally {
    dom.window.close();
  }
}

(async () => {
  await uncertainReply('lost-acknowledgement');
  await uncertainReply('failed-before-commit');
  await queuesMessageDuringCompaction();
  console.log(
    'Browser recovery passed: lost acknowledgements, rejected starts, and compaction queues preserve message safety.',
  );
})().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
