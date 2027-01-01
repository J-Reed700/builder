// Runs in every page the preview shows. After `__buildogPick(true)`, the
// element under the pointer is outlined, and a click reports it to Buildog
// instead of reaching the page.
(() => {
  if (window.top !== window || !window.__TAURI_INTERNALS__) return;
  const { invoke } = window.__TAURI_INTERNALS__;
  // The clicks that belong to the press that picked are kept from the page too.
  const SAME_PRESS_MS = 400;
  let picking = false, quietUntil = 0, target = null, outline = null, label = null, cursor = null;
  let shields = [];
  let shieldToIframe = new WeakMap();

  function collectIframes(root, out = []) {
    for (const iframe of root.querySelectorAll('iframe')) out.push(iframe);
    for (const el of root.querySelectorAll('*')) {
      if (el.shadowRoot) collectIframes(el.shadowRoot, out);
    }
    return out;
  }

  function positionShield(shield, iframe) {
    const place = iframe.getBoundingClientRect();
    const visible = place.width > 0 && place.height > 0;
    Object.assign(shield.style, {
      display: visible ? 'block' : 'none',
      left: `${place.left}px`,
      top: `${place.top}px`,
      width: `${place.width}px`,
      height: `${place.height}px`,
    });
  }

  function clearShields() {
    for (const { shield } of shields) shield.remove();
    shields = [];
    shieldToIframe = new WeakMap();
  }

  function mountIframeShields() {
    clearShields();
    for (const iframe of collectIframes(document)) {
      const place = iframe.getBoundingClientRect();
      if (place.width <= 0 || place.height <= 0) continue;
      const shield = document.createElement('div');
      shield.style.all = 'initial';
      Object.assign(shield.style, {
        position: 'fixed',
        zIndex: 2147483646,
        pointerEvents: 'auto',
        background: 'transparent',
        cursor: 'crosshair',
      });
      positionShield(shield, iframe);
      document.documentElement.append(shield);
      shieldToIframe.set(shield, iframe);
      shields.push({ shield, iframe });
    }
  }

  function updateIframeShields() {
    for (const { shield, iframe } of shields) {
      if (!iframe.isConnected) {
        shield.style.display = 'none';
      } else {
        positionShield(shield, iframe);
      }
    }
  }

  function deepElementFromPoint(x, y) {
    let current = document.elementFromPoint(x, y);
    const seen = new Set();
    while (current && !seen.has(current)) {
      seen.add(current);
      if (shieldToIframe.has(current)) {
        return shieldToIframe.get(current);
      }
      const shadow = current.shadowRoot;
      if (!shadow || typeof shadow.elementFromPoint !== 'function') break;
      const inner = shadow.elementFromPoint(x, y);
      if (!inner || inner === current) break;
      current = inner;
    }
    return current;
  }

  function show() {
    const place = target.getBoundingClientRect();
    Object.assign(outline.style, { left: `${place.left}px`, top: `${place.top}px`, width: `${place.width}px`, height: `${place.height}px` });
    label.textContent = `${componentOf(target) || target.localName} ${Math.round(place.width)}×${Math.round(place.height)}`;
    // Above the element, or inside its top edge when there is no room.
    Object.assign(label.style, { left: `${Math.max(0, place.left)}px`, top: `${place.top >= 22 ? place.top - 22 : Math.max(0, place.top)}px` });
  }

  function start() {
    if (picking) return;
    picking = true;
    // Pull keyboard focus out of any previously focused iframe so Escape works.
    if (document.activeElement?.tagName === 'IFRAME') {
      document.activeElement.blur?.();
      window.focus?.();
    }
    outline = document.createElement('div');
    label = document.createElement('div');
    const above = { position: 'fixed', pointerEvents: 'none', zIndex: 2147483647, boxSizing: 'border-box' };
    // The page's own rules for `div` must not restyle these.
    for (const node of [outline, label]) node.style.all = 'initial';
    Object.assign(outline.style, above, { border: '2px solid #6c8cff', background: 'rgba(108, 140, 255, 0.16)', borderRadius: '3px' });
    Object.assign(label.style, above, { padding: '3px 7px', borderRadius: '4px', background: '#6c8cff', color: '#080b14', font: '600 11px ui-sans-serif, system-ui, sans-serif', whiteSpace: 'nowrap' });
    document.documentElement.append(outline, label);
    cursor = new CSSStyleSheet();
    cursor.replaceSync('* { cursor: crosshair !important; } iframe { pointer-events: none !important; }');
    document.adoptedStyleSheets = [...document.adoptedStyleSheets, cursor];
    mountIframeShields();
  }

  function stop() {
    if (!picking) return;
    picking = false;
    target = null;
    clearShields();
    outline.remove();
    label.remove();
    document.adoptedStyleSheets = document.adoptedStyleSheets.filter(sheet => sheet !== cursor);
  }

  function selectorWithinRoot(element, root) {
    const count = selector => root.querySelectorAll(selector).length;
    const parts = [];
    for (let node = element; node && node !== document.documentElement; node = node.parentElement) {
      const test = node.getAttribute('data-testid');
      const own = [node.id && `#${CSS.escape(node.id)}`, test && `[data-testid="${CSS.escape(test)}"]`].find(name => name && count(name) === 1);
      if (own) return [own, ...parts].join(' > ');
      const siblings = node.parentElement?.children || (node.parentNode === root ? root.children : []);
      const alike = [...siblings].filter(other => other.localName === node.localName);
      const name = CSS.escape(node.localName);
      parts.unshift(alike.length > 1 ? `${name}:nth-of-type(${alike.indexOf(node) + 1})` : name);
      if (count(parts.join(' > ')) === 1) break;
    }
    return parts.join(' > ') || 'html';
  }

  /** A selector that matches this element alone, crossing open shadow roots with `>>>`. */
  function selectorOf(element) {
    const segments = [];
    let current = element;
    while (current) {
      const root = current.getRootNode?.();
      const isShadow = root && root !== document && root.host;
      segments.unshift(selectorWithinRoot(current, isShadow ? root : document));
      if (!isShadow) break;
      current = root.host;
    }
    return segments.join(' >>> ');
  }

  function parentAcrossShadow(node) {
    if (node.parentElement) return node.parentElement;
    const root = node.getRootNode?.();
    return root && root !== document ? root.host || null : null;
  }

  function tagOf(element) {
    const attributes = [...element.attributes].map(({ name, value }) => (value ? ` ${name}="${value}"` : ` ${name}`));
    return `<${element.localName}${attributes.join('')}>`;
  }

  // What frameworks leave on their elements in development. A production build
  // has none of it, or one-letter names, which say nothing.
  function reactOf(element) {
    const key = Object.keys(element).find(name => /^__react(Fiber|InternalInstance)\$/.test(name));
    let name = '', source = '';
    for (let fiber = key && element[key]; fiber && !(name && source); fiber = fiber.return) {
      const type = fiber.type?.render || fiber.type?.type || fiber.type;
      const own = typeof type === 'function' ? type.displayName || type.name : '';
      if (!name && own?.length > 2) name = own;
      const at = fiber._debugSource;
      if (!source && at?.fileName) source = `${at.fileName}:${at.lineNumber}`;
    }
    return { name, source };
  }

  function sourceOf(element) {
    const marked = element.closest('[data-v-inspector], [data-astro-source-file], [data-inspector-relative-path]');
    if (marked) {
      const { vInspector, astroSourceFile, astroSourceLoc, inspectorRelativePath, inspectorLine } = marked.dataset;
      return vInspector || [astroSourceFile || inspectorRelativePath, astroSourceLoc || inspectorLine].filter(Boolean).join(':');
    }
    const svelte = element.__svelte_meta?.loc;
    if (svelte?.file) return `${svelte.file}:${svelte.line}`;
    return reactOf(element).source || vueOf(element)?.__file || '';
  }

  function vueOf(element) {
    for (let node = element; node; node = parentAcrossShadow(node)) {
      const component = node.__vueParentComponent?.type || node.__vue__?.$options;
      if (component) return component;
    }
    return null;
  }

  function componentOf(element) {
    const vue = vueOf(element);
    return reactOf(element).name || vue?.name || vue?.__name || '';
  }

  function describe(element) {
    const { width, height } = element.getBoundingClientRect();
    return {
      selector: selectorOf(element),
      tag: tagOf(element).slice(0, 1000),
      text: (element.innerText || element.getAttribute('aria-label') || element.getAttribute('alt') || '').slice(0, 1000),
      component: componentOf(element),
      source: sourceOf(element),
      size: `${Math.round(width)}×${Math.round(height)}`,
    };
  }

  const listen = (type, handle) => window.addEventListener(type, handle, { capture: true, passive: false });

  listen('pointermove', event => {
    if (!picking) return;
    // Not `event.target`: a disabled button reports no events of its own.
    target = deepElementFromPoint(event.clientX, event.clientY);
    if (target) show();
  });
  for (const type of ['scroll', 'resize']) {
    listen(type, () => {
      if (!picking) return;
      updateIframeShields();
      if (target) show();
    });
  }
  for (const type of ['pointerdown', 'mousedown', 'mouseup', 'pointerup', 'click', 'auxclick', 'dblclick', 'contextmenu', 'touchstart', 'touchend']) {
    listen(type, event => {
      if (!picking && performance.now() > quietUntil) return;
      event.preventDefault();
      event.stopImmediatePropagation();
      if (!picking || type !== 'pointerup') return;
      const picked = deepElementFromPoint(event.clientX, event.clientY);
      stop();
      quietUntil = performance.now() + SAME_PRESS_MS;
      invoke(...(picked ? ['preview_picked', { element: describe(picked) }] : ['preview_pick_ended']));
    });
  }
  listen('keydown', event => {
    if (!picking || event.key !== 'Escape') return;
    event.preventDefault();
    event.stopImmediatePropagation();
    stop();
    invoke('preview_pick_ended');
  });

  Object.defineProperty(window, '__buildogPick', { value: on => (on ? start() : stop()) });
})();
