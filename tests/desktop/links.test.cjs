// Where the preview's script sends a click on a link, and that nothing opens without one.
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const script = readFileSync(join(__dirname, '../../desktop/src/links.js'), 'utf8');

const opened = jest.fn();
let active;
beforeAll(() => {
  Object.defineProperty(navigator, 'userActivation', { configurable: true, get: () => active });
  window.open = (...args) => { opened(...args); return 'window'; };
  window.eval(script);
});
beforeEach(() => { opened.mockClear(); active = { isActive: true }; });

/** Whether the page keeps the click on this link, having opened nothing. */
function click(html) {
  document.body.innerHTML = html;
  const event = new MouseEvent('click', { bubbles: true, cancelable: true });
  document.querySelector('[data-at], a, area').dispatchEvent(event);
  return !event.defaultPrevented && !opened.mock.calls.length;
}

test('a click on a link to another site opens it outside', () => {
  for (const [html, url] of [
    ['<a href="https://example.com/docs">Docs</a>', 'https://example.com/docs'],
    ['<a href="//example.com/x" target="_top"><b data-at>x</b></a>', 'http://example.com/x'],
    ['<a href="http://localhost.example.com:3000/">x</a>', 'http://localhost.example.com:3000/'],
    ['<a href="mailto:me@example.com">Write</a>', 'mailto:me@example.com'],
  ]) {
    opened.mockClear();
    expect(click(html)).toBe(false);
    expect(opened.mock.calls).toEqual([[url, '_blank', 'noopener']]);
  }
});

test('other links stay with the page and the web view', () => {
  for (const html of [
    '<a href="/cart">Cart</a>',
    '<a href="http://localhost:5173/">x</a>',
    '<a href="http://127.0.0.1:4000/">x</a>',
    '<a href="http://[::1]:3000/">x</a>',
    '<a href="#top">x</a>',
    '<a href="https://exa mple.com/">x</a>',
    '<a href="https://example.com/" target="_blank">x</a>',
    '<a href="https://example.com/" target="video">x</a>',
    '<a>x</a>',
    '<p data-at>x</p>',
  ]) expect([html, click(html)]).toEqual([html, true]);
});

test('a click the page uses itself is the page\'s', () => {
  document.body.addEventListener('click', event => event.preventDefault(), { once: true });
  click('<a href="https://example.com/">x</a>');
  expect(opened).not.toHaveBeenCalled();
});

test('a page opens no window by itself', () => {
  active = { isActive: false };
  expect(window.open('https://example.com/')).toBeNull();
  expect(click('<a href="https://example.com/">x</a>')).toBe(true);
  active = { isActive: true };
  expect(window.open('https://example.com/')).toBe('window');
  // A web view that does not say goes by its own rule.
  active = undefined;
  expect(window.open('https://example.com/')).toBe('window');
  expect(opened).toHaveBeenCalledTimes(2);
});
