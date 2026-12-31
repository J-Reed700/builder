// Runs in every page the preview shows and in the frames of it. What a click
// would take to another site opens as a new window, which Buildog hands to the
// user's browser, and only a click opens one.
(() => {
  const open = window.open;
  // Without `userActivation` the web view's own rule for popups is what is left.
  const clicked = () => navigator.userActivation?.isActive !== false;
  window.open = function (...args) { return clicked() ? open.apply(this, args) : null; };

  // As `is_loopback_origin` in preview.rs has it.
  const HERE = /^(localhost|127(\.\d+){3}|0\.0\.0\.0|\[::1?\])$/;
  function leaves(url) {
    return url.protocol === 'mailto:' || (/^https?:$/.test(url.protocol) && !HERE.test(url.hostname));
  }

  /** Whether a link with this target replaces the whole page. */
  function replacesPage(target) {
    if (/^_top$/i.test(target)) return true;
    if (/^_parent$/i.test(target)) return window.parent === window.top;
    return window.top === window && /^(_self)?$/i.test(target);
  }

  // After the page's own handlers, which may have used the click themselves.
  window.addEventListener('click', event => {
    if (event.defaultPrevented || !clicked()) return;
    const link = event.composedPath().find(node => ['a', 'area'].includes(node.localName) && node.hasAttribute('href'));
    if (!link || !replacesPage(link.getAttribute('target') ?? document.querySelector('base[target]')?.target ?? '')) return;
    let url;
    try { url = new URL(link.getAttribute('href'), document.baseURI); } catch { return; }
    if (!leaves(url)) return;
    event.preventDefault();
    open.call(window, url.href, '_blank', 'noopener');
  });
})();
