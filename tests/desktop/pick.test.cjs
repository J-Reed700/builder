// What the preview's script says about an element, and that a pick never reaches the page.
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const script = readFileSync(join(__dirname, '../../desktop/src/pick.js'), 'utf8');

let invoke, clicks, pointed;
beforeAll(() => {
  invoke = jest.fn(() => Promise.resolve());
  window.__TAURI_INTERNALS__ = { invoke: (...args) => invoke(...args) };
  // Absent from jsdom.
  document.adoptedStyleSheets = [];
  window.ShadowRoot.prototype.adoptedStyleSheets = [];
  window.CSSStyleSheet.prototype.replaceSync = function (css) {
    this._cssText = css;
  };
  window.CSS ??= {};
  window.CSS.escape ??= text => text.replace(/[^\w-]/g, '\\$&');
  document.elementFromPoint = () => pointed;
  window.eval(script);
});
beforeEach(() => {
  invoke = jest.fn(() => Promise.resolve());
  clicks = 0;
  document.body.innerHTML = '<main><ul><li><button class="add">Add</button></li><li><button class="add">Add</button></li></ul><p id="a.b">Hello</p><div data-testid="total">$3</div></main>';
  document.body.onclick = () => clicks++;
});
afterEach(() => window.__buildogPick(false));

const send = (type, target, extra = {}) => {
  const event = Object.assign(new Event(type, { bubbles: true, cancelable: true }), { clientX: 1, clientY: 1, ...extra });
  target.dispatchEvent(event);
  return event;
};
function pick(element, nonce = 'pick-nonce-1') {
  pointed = element;
  window.__buildogPick(true, nonce);
  for (const type of ['pointermove', 'pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click']) send(type, element);
  return invoke.mock.calls.at(-1)?.[1]?.element;
}

test('a selector matches the element alone', () => {
  for (const find of ['li:nth-of-type(2) button', 'p', '[data-testid]', 'main', 'ul']) {
    const element = document.querySelector(find);
    const { selector } = pick(element);
    expect([...document.querySelectorAll(selector)]).toEqual([element]);
  }
});

test('the press that picks is kept from the page, and later ones are not', () => {
  const now = jest.spyOn(performance, 'now').mockReturnValue(1000);
  const button = document.querySelector('button');
  expect(pick(button, 'nonce-press')).toMatchObject({ tag: '<button class="add">', size: '0×0' });
  expect(invoke).toHaveBeenCalledTimes(1);
  expect(invoke.mock.calls[0][1].nonce).toBe('nonce-press');
  expect(clicks).toBe(0);
  now.mockReturnValue(2000);
  send('click', button);
  expect(clicks).toBe(1);
  now.mockRestore();
});

test('Escape ends picking and removes the box-model overlay and HUD', () => {
  pointed = document.querySelector('button');
  window.__buildogPick(true, 'nonce-esc');
  send('pointermove', pointed);
  const outlines = () => document.documentElement.querySelectorAll(':scope > div').length;
  expect(outlines()).toBe(5);
  window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', cancelable: true }));
  expect(outlines()).toBe(0);
  expect(invoke).toHaveBeenCalledWith('preview_pick_ended', { nonce: 'nonce-esc' });
  expect(document.adoptedStyleSheets).toEqual([]);
});

test('frameworks say which component and file an element comes from (React 18/19 & Vue)', () => {
  const [first, second] = document.querySelectorAll('button');
  function AddButton() {}
  first.__reactFiber$x = { type: 'button', _debugSource: { fileName: '/site/Add.jsx', lineNumber: 4 }, return: { type: AddButton } };
  expect(pick(first)).toMatchObject({ component: 'AddButton', component_chain: ['AddButton'], source: '/site/Add.jsx:4' });
  // React 19 `_debugStack` + `_debugOwner` (WebKit & V8 formats).
  function CheckoutCard() {}
  first.__reactFiber$x = {
    type: 'button',
    _debugStack: { stack: 'Error\n    at CheckoutCard (http://localhost:5173/src/Checkout.tsx:42:11)\n' },
    _debugOwner: { type: CheckoutCard },
  };
  expect(pick(first)).toMatchObject({ component: 'CheckoutCard', component_chain: ['CheckoutCard'], source: 'src/Checkout.tsx:42' });
  // One-letter names come from a production build.
  second.__reactFiber$x = { type: 'button', return: { type: { b() {} }.b } };
  expect(pick(second)).toMatchObject({ component: '', source: '' });
  document.querySelector('main').__vueParentComponent = { type: { __name: 'Shop', __file: 'src/Shop.vue' } };
  expect(pick(document.querySelector('p'))).toMatchObject({ component: 'Shop', source: 'src/Shop.vue' });
});

test('allow-listed attributes and safe text never leak input values or secret attributes', () => {
  const input = document.createElement('input');
  input.id = 'api-key';
  input.type = 'password';
  input.value = 'super-secret-token';
  input.setAttribute('data-secret', 'do-not-leak');
  input.setAttribute('aria-label', 'API key');
  input.style.margin = '4px 8px';
  input.style.padding = '2px 6px';
  input.style.borderWidth = '1px';
  document.body.appendChild(input);
  const picked = pick(input);
  expect(picked.tag).toBe('<input id="api-key" type="password" aria-label="API key">');
  expect(picked.tag).not.toContain('data-secret');
  expect(picked.text).toBe('API key');
  expect(picked.text).not.toContain('super-secret-token');
  expect(picked.box_model).toMatchObject({
    margin: [4, 8, 4, 8],
    border: [1, 1, 1, 1],
    padding: [2, 6, 2, 6],
    content: [0, 0],
  });
});

test('a frame gets no events while picking, and is found where it is on top', () => {
  const iframe = document.createElement('iframe');
  iframe.id = 'embedded';
  document.body.appendChild(iframe);
  const button = document.querySelector('button');
  const frames = () => document.adoptedStyleSheets.find(sheet => sheet._cssText.includes('iframe { pointer-events: none'));
  const realPoint = document.elementFromPoint;
  // As a browser would: the frame is there only while the rule is lifted.
  document.elementFromPoint = () => (frames().disabled ? iframe : button);

  window.__buildogPick(true, 'nonce-frame');
  expect(frames().disabled).toBeFalsy();
  send('pointermove', button);
  expect(frames().disabled).toBe(false);
  send('pointerup', button);
  document.elementFromPoint = realPoint;
  expect(invoke.mock.calls.at(-1)).toMatchObject([
    'preview_picked',
    { nonce: 'nonce-frame', element: { selector: '#embedded', tag: '<iframe id="embedded">' } },
  ]);
  expect(document.adoptedStyleSheets).toEqual([]);
});

test('picking pierces open shadow roots and builds shadow-aware selectors', () => {
  const host = document.createElement('div');
  host.id = 'card-host';
  document.body.appendChild(host);
  const shadow = host.attachShadow({ mode: 'open' });
  shadow.innerHTML = '<section><button>First</button><button class="save">Save</button></section>';
  const nestedHost = document.createElement('span');
  shadow.appendChild(nestedHost);
  const nestedShadow = nestedHost.attachShadow({ mode: 'open' });
  nestedShadow.innerHTML = '<em data-testid="badge">New</em>';

  const saveBtn = shadow.querySelector('button.save');
  shadow.elementFromPoint = () => saveBtn;
  expect(pick(host)).toMatchObject({
    selector: '#card-host >>> button:nth-of-type(2)',
    tag: '<button class="save">',
  });

  // Nested open shadow root traversal.
  const badge = nestedShadow.querySelector('em');
  shadow.elementFromPoint = () => nestedHost;
  nestedShadow.elementFromPoint = () => badge;
  expect(pick(host)).toMatchObject({
    selector: '#card-host >>> span >>> [data-testid="badge"]',
    tag: '<em data-testid="badge">',
  });
});
