// What the preview's script says about an element, and that a pick never reaches the page.
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const script = readFileSync(join(__dirname, '../../desktop/src/pick.js'), 'utf8');

let invoke, clicks, pointed, sheetCss;
beforeAll(() => {
  invoke = jest.fn();
  window.__TAURI_INTERNALS__ = { invoke: (...args) => invoke(...args) };
  // Absent from jsdom.
  document.adoptedStyleSheets = [];
  window.CSSStyleSheet.prototype.replaceSync = function (css) {
    this._cssText = css;
    sheetCss = css;
  };
  window.CSS ??= {};
  window.CSS.escape ??= text => text.replace(/[^\w-]/g, '\\$&');
  document.elementFromPoint = () => pointed;
  window.eval(script);
});
beforeEach(() => {
  invoke = jest.fn(); clicks = 0;
  document.body.innerHTML = '<main><ul><li><button class="add">Add</button></li><li><button class="add">Add</button></li></ul><p id="a.b">Hello</p><div data-testid="total">$3</div></main>';
  document.body.onclick = () => clicks++;
});
afterEach(() => window.__buildogPick(false));

const send = (type, target) => {
  const event = Object.assign(new Event(type, { bubbles: true, cancelable: true }), { clientX: 1, clientY: 1 });
  target.dispatchEvent(event);
  return event;
};
function pick(element) {
  pointed = element;
  window.__buildogPick(true);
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
  expect(pick(button)).toMatchObject({ tag: '<button class="add">', size: '0×0' });
  expect(invoke).toHaveBeenCalledTimes(1);
  expect(clicks).toBe(0);
  now.mockReturnValue(2000);
  send('click', button);
  expect(clicks).toBe(1);
  now.mockRestore();
});

test('Escape ends picking and removes the outline', () => {
  pointed = document.querySelector('button');
  window.__buildogPick(true);
  send('pointermove', pointed);
  const outlines = () => document.documentElement.querySelectorAll(':scope > div').length;
  expect(outlines()).toBe(2);
  window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', cancelable: true }));
  expect(outlines()).toBe(0);
  expect(invoke).toHaveBeenCalledWith('preview_pick_ended');
  expect(document.adoptedStyleSheets).toEqual([]);
});

test('frameworks say which component and file an element comes from', () => {
  const [first, second] = document.querySelectorAll('button');
  function AddButton() {}
  first.__reactFiber$x = { type: 'button', _debugSource: { fileName: '/site/Add.jsx', lineNumber: 4 }, return: { type: AddButton } };
  expect(pick(first)).toMatchObject({ component: 'AddButton', source: '/site/Add.jsx:4' });
  // One-letter names come from a production build.
  second.__reactFiber$x = { type: 'button', return: { type: { b() {} }.b } };
  expect(pick(second)).toMatchObject({ component: '', source: '' });
  document.querySelector('main').__vueParentComponent = { type: { __name: 'Shop', __file: 'src/Shop.vue' } };
  expect(pick(document.querySelector('p'))).toMatchObject({ component: 'Shop', source: 'src/Shop.vue' });
});

test('iframes are shielded while picking and clicking a shield picks the iframe', () => {
  const iframe = document.createElement('iframe');
  iframe.id = 'embedded';
  iframe.getBoundingClientRect = () => ({ left: 10, top: 20, width: 300, height: 150 });
  document.body.appendChild(iframe);

  window.__buildogPick(true);
  expect(sheetCss).toContain('iframe { pointer-events: none !important; }');

  // Shield div is mounted alongside outline and label.
  const overlays = [...document.documentElement.querySelectorAll(':scope > div')];
  expect(overlays).toHaveLength(3);
  const shield = overlays[2];
  expect(shield.style.left).toBe('10px');
  expect(shield.style.width).toBe('300px');

  pointed = shield;
  for (const type of ['pointermove', 'pointerdown', 'pointerup', 'click']) send(type, shield);
  expect(invoke).toHaveBeenCalledWith(
    'preview_picked',
    expect.objectContaining({
      element: expect.objectContaining({
        selector: '#embedded',
        tag: '<iframe id="embedded">',
        size: '300×150',
      }),
    }),
  );
  // Picking ends cleanly and removes all overlays including shields.
  expect(document.documentElement.querySelectorAll(':scope > div')).toHaveLength(0);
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
