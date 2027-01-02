// Runs in every page the preview shows and in its frames.
// 1. Opens links to non-loopback sites in the user's default browser (only on user click).
// 2. Captures runtime console errors/warnings, uncaught exceptions, unhandled
//    rejections, and failed fetch/XHR requests (status >= 400 or network error)
//    in the top preview frame, rate-limited & sanitized, using the closure-scoped
//    telemetry nonce injected by `preview.rs`.
(() => {
  const TELEMETRY_NONCE = '__BUILDOG_TELEMETRY_NONCE__';

  const open = window.open;
  // Without `userActivation` the web view's own rule for popups is what is left.
  const clicked = () => navigator.userActivation?.isActive !== false;
  window.open = function (...args) {
    return clicked() ? open.apply(this, args) : null;
  };

  // Matches `is_loopback_origin` in preview.rs, validating IPv4 octets and IPv6 `[::1]`.
  function isLoopbackHost(hostname) {
    const h = String(hostname || '').toLowerCase();
    if (
      h === 'localhost' ||
      h === '::1' ||
      h === '[::1]' ||
      h === '::' ||
      h === '[::]' ||
      h === '0.0.0.0'
    ) {
      return true;
    }
    const match = /^127\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(h);
    return Boolean(
      match &&
        Number(match[1]) <= 255 &&
        Number(match[2]) <= 255 &&
        Number(match[3]) <= 255,
    );
  }

  function leaves(url) {
    return (
      url.protocol === 'mailto:' ||
      (/^https?:$/.test(url.protocol) && !isLoopbackHost(url.hostname))
    );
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
    const link = event
      .composedPath()
      .find(node => ['a', 'area'].includes(node.localName) && node.hasAttribute('href'));
    if (
      !link ||
      !replacesPage(
        link.getAttribute('target') ?? document.querySelector('base[target]')?.target ?? '',
      )
    ) {
      return;
    }
    let url;
    try {
      url = new URL(link.getAttribute('href'), document.baseURI);
    } catch {
      return;
    }
    if (!leaves(url)) return;
    event.preventDefault();
    open.call(window, url.href, '_blank', 'noopener');
  });

  // --------------------------------------------------------------------------
  // Live Console & Network Error Capture (top-level preview frame only)
  // --------------------------------------------------------------------------
  if (
    window.top !== window ||
    !window.__TAURI_INTERNALS__ ||
    !TELEMETRY_NONCE ||
    TELEMETRY_NONCE === '__BUILDOG_TELEMETRY_NONCE__'
  ) {
    return;
  }

  const { invoke } = window.__TAURI_INTERNALS__;
  const WINDOW_MS = 2000;
  const MAX_PER_WINDOW = 25;
  const DEDUPE_MS = 500;
  const SENSITIVE_PARAMS =
    /^(token|key|secret|auth|password|passwd|sig|signature|apikey|api_key|access_token|refresh_token)$/i;

  const recentTimes = [];
  let lastKey = '';
  let lastKeyTime = 0;

  function allowEmit(dedupeKey) {
    const now = performance.now();
    if (dedupeKey === lastKey && now - lastKeyTime < DEDUPE_MS) return false;
    while (recentTimes.length && now - recentTimes[0] > WINDOW_MS) {
      recentTimes.shift();
    }
    if (recentTimes.length >= MAX_PER_WINDOW) return false;
    recentTimes.push(now);
    lastKey = dedupeKey;
    lastKeyTime = now;
    return true;
  }

  function sanitizeUrl(raw) {
    try {
      const parsed = new URL(String(raw || ''), document.baseURI);
      parsed.username = '';
      parsed.password = '';
      for (const [k] of [...parsed.searchParams.entries()]) {
        if (SENSITIVE_PARAMS.test(k)) {
          parsed.searchParams.set(k, '[redacted]');
        }
      }
      return parsed.href.slice(0, 400);
    } catch {
      return String(raw || '').slice(0, 400);
    }
  }

  function formatArg(arg) {
    if (typeof arg === 'string') return arg;
    if (arg instanceof Error) return arg.message || String(arg);
    if (arg === null || arg === undefined) return String(arg);
    if (typeof arg === 'number' || typeof arg === 'boolean') return String(arg);
    try {
      const seen = new WeakSet();
      return JSON.stringify(arg, (_k, v) => {
        if (typeof v === 'object' && v !== null) {
          if (seen.has(v)) return '[Circular]';
          seen.add(v);
        }
        return v;
      }).slice(0, 300);
    } catch {
      return String(arg).slice(0, 300);
    }
  }

  function reportConsole(level, message, stack) {
    const cleanMsg = String(message || '').trim().slice(0, 600);
    if (!cleanMsg) return;
    if (!allowEmit(`c:${level}:${cleanMsg.slice(0, 120)}`)) return;
    const cleanStack = stack ? String(stack).slice(0, 1200) : '';
    const url = sanitizeUrl(window.location.href);
    invoke('preview_report_console', {
      nonce: TELEMETRY_NONCE,
      level,
      message: cleanMsg,
      stack: cleanStack || null,
      url,
    }).catch(() => {});
  }

  function reportNetwork(url, status, method, message) {
    const cleanUrl = sanitizeUrl(url);
    const cleanMethod = String(method || 'GET').toUpperCase().slice(0, 16);
    const numericStatus = Number.isFinite(Number(status)) ? Number(status) : 0;
    if (!allowEmit(`n:${cleanMethod}:${numericStatus}:${cleanUrl.slice(0, 120)}`)) return;
    invoke('preview_report_network_error', {
      nonce: TELEMETRY_NONCE,
      url: cleanUrl,
      status: numericStatus,
      method: cleanMethod,
      message: message ? String(message).slice(0, 300) : null,
    }).catch(() => {});
  }

  // Wrap console.error and console.warn without altering behavior.
  for (const level of ['error', 'warn']) {
    const original = console[level];
    if (typeof original !== 'function') continue;
    try {
      console[level] = function (...args) {
        try {
          const message = args.map(formatArg).join(' ');
          const errObj = args.find(a => a instanceof Error);
          reportConsole(level, message, errObj?.stack || '');
        } catch {
          // Never break application console logging.
        }
        return original.apply(this, args);
      };
    } catch {
      // Ignore if console is frozen.
    }
  }

  window.addEventListener('error', event => {
    try {
      const loc = event.filename
        ? `${sanitizeUrl(event.filename)}:${event.lineno || 0}:${event.colno || 0}`
        : '';
      const stack = event.error?.stack || loc;
      reportConsole('error', event.message || event.error?.message || 'Uncaught error', stack);
    } catch {}
  });

  window.addEventListener('unhandledrejection', event => {
    try {
      const reason = event.reason;
      const msg =
        reason instanceof Error
          ? reason.message || String(reason)
          : formatArg(reason || 'Unhandled promise rejection');
      reportConsole('error', `Unhandled rejection: ${msg}`, reason?.stack || '');
    } catch {}
  });

  // Wrap window.fetch for HTTP >= 400 and network failures.
  if (typeof window.fetch === 'function') {
    const originalFetch = window.fetch.bind(window);
    try {
      window.fetch = function (input, init) {
        const reqUrl =
          typeof input === 'string'
            ? input
            : input instanceof URL
              ? input.href
              : input?.url || '';
        const method =
          init?.method || (typeof input === 'object' && input && 'method' in input ? input.method : 'GET');
        return originalFetch(input, init).then(
          response => {
            try {
              if (response && response.status >= 400) {
                reportNetwork(response.url || reqUrl, response.status, method, response.statusText);
              }
            } catch {}
            return response;
          },
          error => {
            try {
              reportNetwork(reqUrl, 0, method, error?.message || 'Network request failed');
            } catch {}
            throw error;
          },
        );
      };
    } catch {}
  }

  // Wrap XMLHttpRequest for HTTP >= 400 and network errors.
  if (typeof window.XMLHttpRequest === 'function') {
    const proto = window.XMLHttpRequest.prototype;
    const origOpen = proto.open;
    const origSend = proto.send;
    if (typeof origOpen === 'function' && typeof origSend === 'function') {
      const meta = new WeakMap();
      try {
        proto.open = function (method, url, ...rest) {
          meta.set(this, { method: String(method || 'GET'), url: String(url || '') });
          return origOpen.call(this, method, url, ...rest);
        };
        proto.send = function (...args) {
          const info = meta.get(this);
          if (info) {
            let reported = false;
            const emitOnce = (status, msg) => {
              if (reported) return;
              reported = true;
              reportNetwork(this.responseURL || info.url, status, info.method, msg);
            };
            this.addEventListener(
              'loadend',
              () => {
                if (this.status >= 400) {
                  emitOnce(this.status, this.statusText || '');
                }
              },
              { once: true },
            );
            this.addEventListener(
              'error',
              () => emitOnce(this.status || 0, 'Network error'),
              { once: true },
            );
            this.addEventListener(
              'timeout',
              () => emitOnce(0, 'Request timed out'),
              { once: true },
            );
          }
          return origSend.apply(this, args);
        };
      } catch {}
    }
  }
})();
