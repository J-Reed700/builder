// Runs in every page the preview shows. After `__buildogPick(true, nonce)`,
// renders a DevTools box-model overlay + component chain + source HUD, supports
// ArrowUp/ArrowDown DOM traversal and Shift+Click multi-element selection, and
// reports picked elements to Buildog using the per-pick nonce.
(() => {
  if (window.top !== window || !window.__TAURI_INTERNALS__) return;
  const { invoke } = window.__TAURI_INTERNALS__;
  // The clicks that belong to the press that picked are kept from the page too.
  const SAME_PRESS_MS = 400;
  const MAX_MULTI_SELECT = 16;
  const SAFE_ATTRS = new Set(['id', 'class', 'role', 'type', 'name', 'data-testid']);

  let picking = false;
  let activeNonce = '';
  let quietUntil = 0;
  let target = null;
  let childTrail = [];
  let selectedElements = [];
  let selectedMarkers = [];

  // Overlay nodes (all `all: initial` fixed layers, pointer-events: none).
  let marginBox = null;
  let borderBox = null;
  let paddingBox = null;
  let contentBox = null;
  let hud = null;
  let cursor = null;

  // While picking, frames let the pointer through, or the page inside one would
  // get its events. Lifted briefly when querying `elementFromPoint`.
  let framesOff = null;
  let framesOffIn = [];

  function rootsOf(root, out = []) {
    out.push(root);
    for (const el of root.querySelectorAll('*')) {
      if (el.shadowRoot) rootsOf(el.shadowRoot, out);
    }
    return out;
  }

  function deepElementFromPoint(x, y) {
    if (framesOff) framesOff.disabled = true;
    try {
      let current = document.elementFromPoint(x, y);
      const seen = new Set();
      while (current && !seen.has(current)) {
        seen.add(current);
        const shadow = current.shadowRoot;
        if (!shadow || typeof shadow.elementFromPoint !== 'function') break;
        const inner = shadow.elementFromPoint(x, y);
        if (!inner || inner === current) break;
        current = inner;
      }
      return current;
    } finally {
      if (framesOff) framesOff.disabled = false;
    }
  }

  function px(value) {
    const n = parseFloat(value);
    return Number.isFinite(n) ? Math.max(0, n) : 0;
  }

  function boxMetrics(element) {
    const rect = element.getBoundingClientRect();
    const cs = window.getComputedStyle(element);
    const margin = [px(cs.marginTop), px(cs.marginRight), px(cs.marginBottom), px(cs.marginLeft)];
    const border = [
      px(cs.borderTopWidth),
      px(cs.borderRightWidth),
      px(cs.borderBottomWidth),
      px(cs.borderLeftWidth),
    ];
    const padding = [
      px(cs.paddingTop),
      px(cs.paddingRight),
      px(cs.paddingBottom),
      px(cs.paddingLeft),
    ];
    const contentW = Math.max(0, rect.width - border[1] - border[3] - padding[1] - padding[3]);
    const contentH = Math.max(0, rect.height - border[0] - border[2] - padding[0] - padding[2]);
    return { rect, margin, border, padding, content: [Math.round(contentW), Math.round(contentH)] };
  }

  function applyRing(node, left, top, width, height, sides, color) {
    Object.assign(node.style, {
      left: `${left}px`,
      top: `${top}px`,
      width: `${Math.max(0, width)}px`,
      height: `${Math.max(0, height)}px`,
      borderTopWidth: `${sides[0]}px`,
      borderRightWidth: `${sides[1]}px`,
      borderBottomWidth: `${sides[2]}px`,
      borderLeftWidth: `${sides[3]}px`,
      borderStyle: 'solid',
      borderColor: color,
      background: 'transparent',
    });
  }

  function refreshSelectedMarkers() {
    for (const marker of selectedMarkers) marker.remove();
    selectedMarkers = [];
    if (!picking || selectedElements.length === 0) return;
    selectedElements.forEach((el, idx) => {
      if (!el.isConnected) return;
      const rect = el.getBoundingClientRect();
      const box = document.createElement('div');
      box.style.all = 'initial';
      Object.assign(box.style, {
        position: 'fixed',
        pointerEvents: 'none',
        zIndex: 2147483646,
        boxSizing: 'border-box',
        left: `${rect.left}px`,
        top: `${rect.top}px`,
        width: `${rect.width}px`,
        height: `${rect.height}px`,
        border: '2px dashed #34d399',
        background: 'rgba(52, 211, 153, 0.12)',
        borderRadius: '3px',
      });
      const badge = document.createElement('span');
      badge.style.all = 'initial';
      Object.assign(badge.style, {
        position: 'absolute',
        top: '-10px',
        left: '-10px',
        minWidth: '18px',
        height: '18px',
        padding: '0 4px',
        borderRadius: '999px',
        background: '#10b981',
        color: '#04120c',
        font: '700 10px/18px ui-monospace, SFMono-Regular, Menlo, monospace',
        textAlign: 'center',
        boxShadow: '0 2px 6px rgba(0,0,0,0.35)',
      });
      badge.textContent = String(idx + 1);
      box.appendChild(badge);
      document.documentElement.append(box);
      selectedMarkers.push(box);
    });
  }

  function show() {
    if (!target || !target.isConnected) return;
    const { rect, margin, border, padding } = boxMetrics(target);

    // Margin ring (translucent orange)
    applyRing(
      marginBox,
      rect.left - margin[3],
      rect.top - margin[0],
      rect.width + margin[1] + margin[3],
      rect.height + margin[0] + margin[2],
      margin,
      'rgba(246, 178, 107, 0.38)',
    );
    // Border ring (translucent yellow)
    applyRing(
      borderBox,
      rect.left,
      rect.top,
      rect.width,
      rect.height,
      border,
      'rgba(255, 229, 153, 0.44)',
    );
    // Padding ring (translucent green)
    const padLeft = rect.left + border[3];
    const padTop = rect.top + border[0];
    const padW = Math.max(0, rect.width - border[1] - border[3]);
    const padH = Math.max(0, rect.height - border[0] - border[2]);
    applyRing(paddingBox, padLeft, padTop, padW, padH, padding, 'rgba(147, 196, 125, 0.38)');

    // Content box (translucent blue + crisp hairline border)
    const contentLeft = padLeft + padding[3];
    const contentTop = padTop + padding[0];
    const contentW = Math.max(0, padW - padding[1] - padding[3]);
    const contentH = Math.max(0, padH - padding[0] - padding[2]);
    Object.assign(contentBox.style, {
      left: `${contentLeft}px`,
      top: `${contentTop}px`,
      width: `${contentW}px`,
      height: `${contentH}px`,
    });

    // Build HUD pill content safely using DOM nodes (no innerHTML).
    const chain = componentChainOf(target);
    const source = sourceOf(target);
    const tagSummary = compactTagBadge(target);
    const dims = `${Math.round(rect.width)}×${Math.round(rect.height)}`;

    hud.textContent = '';
    const line1 = document.createElement('div');
    line1.style.all = 'initial';
    Object.assign(line1.style, {
      display: 'flex',
      alignItems: 'center',
      gap: '6px',
      font: '600 11px/1.35 ui-monospace, SFMono-Regular, Menlo, monospace',
      color: '#f1f5f9',
      whiteSpace: 'nowrap',
    });

    const primarySpan = document.createElement('span');
    primarySpan.style.all = 'initial';
    Object.assign(primarySpan.style, {
      font: '600 11px/1.35 ui-monospace, SFMono-Regular, Menlo, monospace',
      color: chain.length ? '#93c5fd' : '#c4b5fd',
    });
    primarySpan.textContent = chain.length ? chain.slice(-4).join(' > ') : tagSummary;
    line1.appendChild(primarySpan);

    if (chain.length) {
      const tagSpan = document.createElement('span');
      tagSpan.style.all = 'initial';
      Object.assign(tagSpan.style, {
        font: '500 10.5px/1.35 ui-monospace, SFMono-Regular, Menlo, monospace',
        color: '#cbd5e1',
      });
      tagSpan.textContent = tagSummary;
      line1.appendChild(tagSpan);
    }

    const dimSpan = document.createElement('span');
    dimSpan.style.all = 'initial';
    Object.assign(dimSpan.style, {
      font: '500 10.5px/1.35 ui-monospace, SFMono-Regular, Menlo, monospace',
      color: '#94a3b8',
    });
    dimSpan.textContent = dims;
    line1.appendChild(dimSpan);
    hud.appendChild(line1);

    if (source) {
      const line2 = document.createElement('div');
      line2.style.all = 'initial';
      Object.assign(line2.style, {
        display: 'block',
        marginTop: '2px',
        font: '500 10px/1.3 ui-monospace, SFMono-Regular, Menlo, monospace',
        color: '#7dd3fc',
        whiteSpace: 'nowrap',
      });
      line2.textContent = source;
      hud.appendChild(line2);
    }

    const line3 = document.createElement('div');
    line3.style.all = 'initial';
    Object.assign(line3.style, {
      display: 'block',
      marginTop: '2px',
      font: '500 9.5px/1.25 ui-sans-serif, system-ui, sans-serif',
      color: selectedElements.length ? '#6ee7b7' : '#94a3b8',
      whiteSpace: 'nowrap',
    });
    line3.textContent = selectedElements.length
      ? `${selectedElements.length} selected · ⇧Click add · Click finish · ↑↓ DOM · Esc cancel`
      : '↑↓ parent/child · ⇧Click multi-select · Esc cancel';
    hud.appendChild(line3);

    // Position HUD intelligently inside viewport.
    const hudRect = hud.getBoundingClientRect();
    const vw = window.innerWidth || document.documentElement.clientWidth || 1000;
    const vh = window.innerHeight || document.documentElement.clientHeight || 800;
    const outerTop = rect.top - margin[0];
    const outerBottom = rect.bottom + margin[2];
    let left = Math.max(6, Math.min(rect.left, vw - hudRect.width - 6));
    let top = outerTop >= hudRect.height + 8 ? outerTop - hudRect.height - 6 : outerBottom + 6;
    if (top + hudRect.height > vh - 6) {
      top = Math.max(6, Math.min(rect.top + 6, vh - hudRect.height - 6));
    }
    Object.assign(hud.style, { left: `${left}px`, top: `${top}px` });
    refreshSelectedMarkers();
  }

  function compactTagBadge(element) {
    const id = element.id ? `#${element.id.slice(0, 24)}` : '';
    const classes =
      typeof element.className === 'string'
        ? element.className
            .trim()
            .split(/\s+/)
            .filter(Boolean)
            .slice(0, 2)
            .map(c => `.${c.slice(0, 20)}`)
            .join('')
        : '';
    return `<${element.localName}${id}${classes}>`;
  }

  function start(nonce) {
    if (typeof nonce === 'string' && nonce.length > 0) {
      activeNonce = nonce;
    }
    if (picking) return;
    picking = true;
    selectedElements = [];
    childTrail = [];
    // Pull keyboard focus out of any previously focused iframe so Escape & Arrows work.
    if (document.activeElement?.tagName === 'IFRAME') {
      document.activeElement.blur?.();
      window.focus?.();
    }
    marginBox = document.createElement('div');
    borderBox = document.createElement('div');
    paddingBox = document.createElement('div');
    contentBox = document.createElement('div');
    hud = document.createElement('div');

    const above = {
      position: 'fixed',
      pointerEvents: 'none',
      zIndex: 2147483647,
      boxSizing: 'border-box',
    };
    for (const node of [marginBox, borderBox, paddingBox, contentBox, hud]) {
      node.style.all = 'initial';
      Object.assign(node.style, above);
    }
    Object.assign(contentBox.style, {
      border: '1.5px solid #6c8cff',
      background: 'rgba(111, 168, 220, 0.34)',
      borderRadius: '2px',
    });
    Object.assign(hud.style, {
      padding: '5px 8px',
      borderRadius: '6px',
      background: 'rgba(11, 14, 22, 0.94)',
      border: '1px solid rgba(108, 140, 255, 0.5)',
      boxShadow: '0 8px 24px rgba(0, 0, 0, 0.45)',
      maxWidth: 'calc(100vw - 12px)',
      overflow: 'hidden',
    });

    document.documentElement.append(marginBox, borderBox, paddingBox, contentBox, hud);
    cursor = new CSSStyleSheet();
    cursor.replaceSync('* { cursor: crosshair !important; }');
    document.adoptedStyleSheets = [...document.adoptedStyleSheets, cursor];
    framesOff = new CSSStyleSheet();
    framesOff.replaceSync('iframe { pointer-events: none !important; }');
    // A style sheet of the document does not reach into shadow roots.
    framesOffIn = rootsOf(document);
    for (const root of framesOffIn) {
      root.adoptedStyleSheets = [...root.adoptedStyleSheets, framesOff];
    }
  }

  function stop() {
    if (!picking) return;
    picking = false;
    target = null;
    childTrail = [];
    selectedElements = [];
    for (const marker of selectedMarkers) marker.remove();
    selectedMarkers = [];
    for (const node of [marginBox, borderBox, paddingBox, contentBox, hud]) {
      node?.remove();
    }
    marginBox = borderBox = paddingBox = contentBox = hud = null;
    document.adoptedStyleSheets = document.adoptedStyleSheets.filter(sheet => sheet !== cursor);
    for (const root of framesOffIn) {
      root.adoptedStyleSheets = root.adoptedStyleSheets.filter(sheet => sheet !== framesOff);
    }
    framesOffIn = [];
  }

  function selectorWithinRoot(element, root) {
    const count = selector => root.querySelectorAll(selector).length;
    const parts = [];
    for (let node = element; node && node !== document.documentElement; node = node.parentElement) {
      const test = node.getAttribute('data-testid');
      const own = [
        node.id && `#${CSS.escape(node.id)}`,
        test && `[data-testid="${CSS.escape(test)}"]`,
      ].find(name => name && count(name) === 1);
      if (own) return [own, ...parts].join(' > ');
      const siblings =
        node.parentElement?.children || (node.parentNode === root ? root.children : []);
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
    if (!node) return null;
    if (node.parentElement) return node.parentElement;
    const root = node.getRootNode?.();
    return root && root !== document ? root.host || null : null;
  }

  /** Allow-listed safe attributes only — NEVER leaks input values, secrets, or SVG paths. */
  function isSafeAttr(name) {
    const lower = name.toLowerCase();
    return SAFE_ATTRS.has(lower) || lower.startsWith('aria-');
  }

  function tagOf(element) {
    const attributes = [];
    for (const attr of element.attributes) {
      if (!isSafeAttr(attr.name)) continue;
      const trimmed = String(attr.value || '').replace(/\s+/g, ' ').trim().slice(0, 100);
      attributes.push(trimmed ? ` ${attr.name}="${trimmed}"` : ` ${attr.name}`);
    }
    return `<${element.localName}${attributes.join('')}>`.slice(0, 300);
  }

  /** Extract bounded visible text without forcing synchronous layout via `innerText`
   *  and without reading form input `.value`. */
  function safeTextOf(element) {
    const tag = element.localName;
    if (tag === 'input' || tag === 'textarea' || tag === 'select') {
      return (
        element.getAttribute('aria-label') ||
        element.getAttribute('placeholder') ||
        element.getAttribute('title') ||
        ''
      ).slice(0, 300);
    }
    const labelAttr = element.getAttribute('aria-label') || element.getAttribute('alt') || '';
    const pieces = [];
    let total = 0;
    let visited = 0;
    const walker = document.createTreeWalker(element, NodeFilter.SHOW_TEXT, {
      acceptNode(node) {
        const parentTag = node.parentElement?.localName;
        if (
          parentTag === 'script' ||
          parentTag === 'style' ||
          parentTag === 'noscript' ||
          parentTag === 'svg'
        ) {
          return NodeFilter.FILTER_REJECT;
        }
        return NodeFilter.FILTER_ACCEPT;
      },
    });
    while (total < 300 && visited < 40) {
      const node = walker.nextNode();
      if (!node) break;
      visited += 1;
      const chunk = (node.nodeValue || '').replace(/\s+/g, ' ').trim();
      if (!chunk) continue;
      pieces.push(chunk);
      total += chunk.length + 1;
    }
    const text = pieces.join(' ').trim();
    return (text || labelAttr || element.getAttribute('title') || '').slice(0, 300);
  }

  function normalizeStackPath(raw) {
    let cleaned = String(raw || '').trim();
    if (!cleaned) return '';
    // Strip URL scheme/host for localhost dev servers (Vite, Next, Webpack, Parcel).
    cleaned = cleaned.replace(/^https?:\/\/[^/]+/, '');
    cleaned = cleaned.replace(/^webpack-internal:\/\/\/(?:\([^)]*\)\/)?/, '');
    cleaned = cleaned.replace(/^file:\/\//, '');
    cleaned = cleaned.replace(/^\/@fs/, '');
    // Strip query strings / hashes (e.g. App.tsx?t=12345).
    cleaned = cleaned.replace(/[?#].*$/, '');
    cleaned = cleaned.replace(/^\.\//, '');
    if (cleaned.startsWith('/') && !cleaned.startsWith('/Users/') && !cleaned.startsWith('/home/') && !cleaned.startsWith('/var/')) {
      cleaned = cleaned.replace(/^\/+/, '');
    }
    return cleaned;
  }

  function isFrameworkFrame(line) {
    return (
      /node_modules|react-jsx-dev-runtime|react_jsx-dev-runtime|react-dom|scheduler\.development|chunk-[a-z0-9]+\.js|__buildogPick|fakeJSXCallSite|jsxDEV|jsxWithValidation/i.test(
        line,
      ) || /<anonymous>|\[native code\]/.test(line)
    );
  }

  /** Parse React 19 `_debugStack.stack` across Safari/WebKit (`fn@url:line:col`)
   *  and Chromium/V8 (`at fn (url:line:col)`). */
  function parseDebugStack(stack) {
    if (typeof stack !== 'string' || !stack) return '';
    const lines = stack.split('\n');
    for (const rawLine of lines) {
      const line = rawLine.trim();
      if (!line || line === 'Error' || isFrameworkFrame(line)) continue;
      // V8: `at Comp (http://localhost:5173/src/App.tsx:42:15)` or `at http://...:42:15`
      // WebKit: `Comp@http://localhost:5173/src/App.tsx:42:15` or `@http://...:42:15`
      const match =
        /\(([^()]+):(\d+):(\d+)\)$/.exec(line) ||
        /@([^\s@]+):(\d+):(\d+)$/.exec(line) ||
        /\bat\s+([^\s()]+):(\d+):(\d+)$/.exec(line);
      if (!match) continue;
      const path = normalizeStackPath(match[1]);
      const lineNum = match[2];
      if (!path || !lineNum) continue;
      return `${path}:${lineNum}`;
    }
    return '';
  }

  function fiberName(fiber) {
    if (!fiber) return '';
    const raw = fiber.type;
    const fn = raw?.render || raw?.type || raw;
    const name = typeof fn === 'function' ? fn.displayName || fn.name : '';
    if (!name || name.length <= 1) return '';
    if (/^(Fragment|Suspense|StrictMode|Profiler|Provider|Consumer|_c)$/.test(name)) return '';
    return name;
  }

  function fiberSource(fiber) {
    if (!fiber) return '';
    // React 19: `_debugStack` is an Error object (or `{ stack }`).
    const stack = fiber._debugStack?.stack;
    if (stack) {
      const parsed = parseDebugStack(stack);
      if (parsed) return parsed;
    }
    // React 18 fallback: `_debugSource`.
    const at = fiber._debugSource;
    if (at?.fileName) {
      return at.lineNumber ? `${at.fileName}:${at.lineNumber}` : String(at.fileName);
    }
    return '';
  }

  // What frameworks leave on their elements in development.
  function reactOf(element) {
    const key = Object.keys(element).find(name => /^__react(Fiber|InternalInstance)\$/.test(name));
    const startFiber = key ? element[key] : null;
    if (!startFiber) return { name: '', chain: [], source: '' };

    let source = fiberSource(startFiber);
    const chain = [];
    const seen = new Set();

    // First walk `_debugOwner` (React 19 owner hierarchy) to get accurate source & owner chain.
    for (
      let owner = startFiber._debugOwner;
      owner && !seen.has(owner) && chain.length < 8;
      owner = owner._debugOwner
    ) {
      seen.add(owner);
      const n = fiberName(owner);
      if (n && chain[0] !== n) chain.unshift(n);
      if (!source) source = fiberSource(owner);
    }

    // Also walk `fiber.return` to capture components/sources if `_debugOwner` was absent or shallow.
    for (
      let fiber = startFiber.return;
      fiber && !seen.has(fiber) && (chain.length < 8 || !source);
      fiber = fiber.return
    ) {
      seen.add(fiber);
      const n = fiberName(fiber);
      if (n && !chain.includes(n) && chain.length < 8) chain.unshift(n);
      if (!source) source = fiberSource(fiber);
    }

    const name = chain.length ? chain[chain.length - 1] : '';
    return { name, chain, source };
  }

  function vueChainOf(element) {
    const chain = [];
    let file = '';
    for (let node = element; node && chain.length < 8; node = parentAcrossShadow(node)) {
      const comp = node.__vueParentComponent?.type || node.__vue__?.$options;
      if (!comp) continue;
      const n = comp.name || comp.__name || '';
      if (n && chain[0] !== n) chain.unshift(n);
      if (!file && comp.__file) file = comp.__file;
    }
    return { name: chain.length ? chain[chain.length - 1] : '', chain, file };
  }

  function sourceOf(element) {
    const marked = element.closest(
      '[data-source], [data-loc], [data-v-inspector], [data-astro-source-file], [data-inspector-relative-path]',
    );
    if (marked) {
      const {
        source,
        loc,
        vInspector,
        astroSourceFile,
        astroSourceLoc,
        inspectorRelativePath,
        inspectorLine,
      } = marked.dataset;
      const explicit =
        source ||
        loc ||
        vInspector ||
        [astroSourceFile || inspectorRelativePath, astroSourceLoc || inspectorLine]
          .filter(Boolean)
          .join(':');
      if (explicit) return explicit;
    }
    const svelte = element.__svelte_meta?.loc;
    if (svelte?.file) return `${svelte.file}:${svelte.line}`;
    return reactOf(element).source || vueChainOf(element).file || '';
  }

  function componentChainOf(element) {
    const react = reactOf(element);
    if (react.chain.length) return react.chain;
    const vue = vueChainOf(element);
    if (vue.chain.length) return vue.chain;
    return [];
  }

  function componentOf(element) {
    const chain = componentChainOf(element);
    return chain.length ? chain[chain.length - 1] : '';
  }

  function describe(element) {
    const { rect, margin, border, padding, content } = boxMetrics(element);
    const chain = componentChainOf(element);
    return {
      selector: selectorOf(element),
      tag: tagOf(element),
      text: safeTextOf(element),
      component: chain.length ? chain[chain.length - 1] : '',
      component_chain: chain,
      source: sourceOf(element),
      size: `${Math.round(rect.width)}×${Math.round(rect.height)}`,
      box_model: {
        margin: margin.map(Math.round),
        border: border.map(Math.round),
        padding: padding.map(Math.round),
        content,
      },
    };
  }

  function finishSelection(primaryElement) {
    const nonce = activeNonce;
    const all = [...selectedElements];
    if (primaryElement && !all.includes(primaryElement)) {
      all.push(primaryElement);
    }
    const described = all.slice(0, MAX_MULTI_SELECT).map(describe);
    stop();
    activeNonce = '';
    quietUntil = performance.now() + SAME_PRESS_MS;
    if (described.length === 0) {
      invoke('preview_pick_ended', { nonce }).catch(() => {});
      return;
    }
    const primary = described[described.length - 1];
    invoke('preview_picked', {
      nonce,
      element: primary,
      elements: described.length > 1 ? described : undefined,
    }).catch(() => {});
  }

  const listen = (type, handle) =>
    window.addEventListener(type, handle, { capture: true, passive: false });

  listen('pointermove', event => {
    if (!picking) return;
    // Not `event.target`: a disabled button reports no events of its own.
    const next = deepElementFromPoint(event.clientX, event.clientY);
    if (next && next !== target) {
      target = next;
      childTrail = [];
      show();
    }
  });

  for (const type of ['scroll', 'resize']) {
    listen(type, () => {
      if (picking && target) show();
    });
  }

  for (const type of [
    'pointerdown',
    'mousedown',
    'mouseup',
    'pointerup',
    'click',
    'auxclick',
    'dblclick',
    'contextmenu',
    'touchstart',
    'touchend',
  ]) {
    listen(type, event => {
      if (!picking && performance.now() > quietUntil) return;
      event.preventDefault();
      event.stopImmediatePropagation();
      if (!picking || type !== 'pointerup') return;
      const picked = target || deepElementFromPoint(event.clientX, event.clientY);
      if (event.shiftKey && picked) {
        const existingIdx = selectedElements.indexOf(picked);
        if (existingIdx >= 0) {
          selectedElements.splice(existingIdx, 1);
        } else if (selectedElements.length < MAX_MULTI_SELECT) {
          selectedElements.push(picked);
        }
        show();
        return;
      }
      finishSelection(picked);
    });
  }

  listen('keydown', event => {
    if (!picking) return;
    if (event.key === 'Escape') {
      event.preventDefault();
      event.stopImmediatePropagation();
      const nonce = activeNonce;
      stop();
      activeNonce = '';
      invoke('preview_pick_ended', { nonce }).catch(() => {});
      return;
    }
    if (event.key === 'ArrowUp' && target) {
      event.preventDefault();
      event.stopImmediatePropagation();
      const parent = parentAcrossShadow(target);
      if (parent && parent !== document.documentElement) {
        childTrail.push(target);
        target = parent;
        show();
      }
      return;
    }
    if (event.key === 'ArrowDown' && target) {
      event.preventDefault();
      event.stopImmediatePropagation();
      const nextChild =
        childTrail.pop() ||
        [...(target.shadowRoot?.children || target.children)].find(child => {
          const r = child.getBoundingClientRect();
          return r.width > 0 || r.height > 0;
        });
      if (nextChild) {
        target = nextChild;
        show();
      }
      return;
    }
    if (event.key === 'Enter' && target) {
      event.preventDefault();
      event.stopImmediatePropagation();
      if (event.shiftKey) {
        if (!selectedElements.includes(target) && selectedElements.length < MAX_MULTI_SELECT) {
          selectedElements.push(target);
        }
        show();
      } else {
        finishSelection(target);
      }
    }
  });

  Object.defineProperty(window, '__buildogPick', {
    value: (on, nonce) => (on ? start(nonce) : stop()),
    writable: false,
    configurable: false,
  });
})();
