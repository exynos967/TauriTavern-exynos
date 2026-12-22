// @ts-check

/** Single-use host bridge property claimed synchronously by trusted frame prelude before any card code runs. */
export const TRUSTED_CLEANUP_BRIDGE_KEY = '__ttClaimTrustedFrameCleanup';

/**
 * @typedef {{
 *   register: (fn: () => void) => () => void;
 *   setUnloadNotifier: (fn: () => void) => void;
 * }} TrustedFrameCleanupRegistrar
 */

/** @type {Map<string, () => TrustedFrameCleanupRegistrar>} */
const pendingCleanupClaimers = new Map();

/** @param {unknown} nonce */
function claimTrustedFrameCleanup(nonce) {
    if (typeof nonce !== 'string' || !nonce) return null;
    const claimer = pendingCleanupClaimers.get(nonce);
    if (!claimer) return null;
    pendingCleanupClaimers.delete(nonce);
    return claimer();
}

function ensureTrustedCleanupBridge() {
    const win = /** @type {Record<string, any> | undefined} */ (globalThis.window);
    if (!win || win[TRUSTED_CLEANUP_BRIDGE_KEY] === claimTrustedFrameCleanup) return;
    try {
        Object.defineProperty(win, TRUSTED_CLEANUP_BRIDGE_KEY, {
            value: claimTrustedFrameCleanup,
            configurable: true,
            writable: false,
            enumerable: false,
        });
    } catch {
        try { win[TRUSTED_CLEANUP_BRIDGE_KEY] = claimTrustedFrameCleanup; } catch { /* ignore */ }
    }
}

/**
 * Host-owned cleanup registry for a single trusted frame mount.
 * Holds every host `eventSource` unsubscribe and frame teardown callback directly in the host realm
 * so teardown never depends on volatile or mutable `iframe.contentWindow` properties, and succeeds
 * even if the iframe was already detached (`iframe.contentWindow === null`).
 *
 * @param {string} sessionNonce
 * @param {(context: string, error: unknown) => void} reportError
 */
export function createTrustedFrameCleanupController(sessionNonce, reportError) {
    /** @type {Set<() => void>} */
    const callbacks = new Set();
    /** @type {(() => void) | null} */
    let unloadNotifier = null;
    let disposed = false;

    /** @type {TrustedFrameCleanupRegistrar} */
    const registrar = Object.freeze({
        register(fn) {
            if (typeof fn !== 'function') return () => {};
            if (disposed) {
                try { fn(); } catch (err) { reportError('trustedFrameCleanup', err); }
                return () => {};
            }
            callbacks.add(fn);
            return () => { callbacks.delete(fn); };
        },
        setUnloadNotifier(fn) {
            if (disposed || typeof fn !== 'function') return;
            unloadNotifier = fn;
        },
    });

    ensureTrustedCleanupBridge();
    pendingCleanupClaimers.set(sessionNonce, () => registrar);

    return {
        runCleanup() {
            pendingCleanupClaimers.delete(sessionNonce);
            if (disposed) return;
            disposed = true;
            if (unloadNotifier) {
                const notify = unloadNotifier;
                unloadNotifier = null;
                try { notify(); } catch (err) { reportError('trustedFrameUnload', err); }
            }
            for (const fn of Array.from(callbacks)) {
                callbacks.delete(fn);
                try { fn(); } catch (err) { reportError('trustedFrameCleanup', err); }
            }
        },
    };
}

// Injected only into explicitly approved, same-origin frames.
export const TRUSTED_FRAME_PRELUDE = `
  const host = window.parent;
  const hostCleanup = typeof host?.${TRUSTED_CLEANUP_BRIDGE_KEY} === 'function'
    ? host.${TRUSTED_CLEANUP_BRIDGE_KEY}(CFG.nonce)
    : null;
  const subscriptions = new Set();
  const sources = new WeakMap();
  let cleaned = false;
  let unloading = false;
  let pagehideDelivered = false;
  let dispatchingSyntheticPagehide = false;

  function detach(entry) {
    if (!subscriptions.has(entry)) return;
    subscriptions.delete(entry);
    if (typeof entry.unregisterHost === 'function') {
      const unregister = entry.unregisterHost;
      entry.unregisterHost = null;
      unregister();
    }
    entry.source.removeListener(entry.type, entry.handler);
  }

  function trackSource(source) {
    if (!source || sources.has(source)) return sources.get(source);
    const proxy = new Proxy(source, {
      get(target, key) {
        if (['on', 'once', 'makeFirst', 'makeLast', 'removeListener'].includes(key)) {
          return (type, fn) => {
            if (key === 'removeListener') {
              if (cleaned) return;
              const existing = Array.from(subscriptions).find(e =>
                e.source === target && e.type === type && e.fn === fn);
              if (existing) detach(existing);
              return;
            }
            if (cleaned || unloading) return;
            if (key === 'makeFirst' || key === 'makeLast') {
              const existingPersistent = Array.from(subscriptions).find(e =>
                !e.once && e.source === target && e.type === type && e.fn === fn);
              if (existingPersistent) {
                return target[key](type, existingPersistent.handler);
              }
            }
            // Host once() hides its wrapper; own the wrapper so teardown can remove it.
            const isOnce = key === 'once';
            const entry = {
              source: target,
              type,
              fn,
              once: isOnce,
              unregisterHost: null,
              handler(...args) {
                if (cleaned || !subscriptions.has(entry)) return;
                if (entry.once) detach(entry);
                return fn.apply(this, args);
              },
            };
            subscriptions.add(entry);
            target[isOnce ? 'on' : key](type, entry.handler);
            if (hostCleanup) {
              entry.unregisterHost = hostCleanup.register(() => detach(entry));
            }
          };
        }
        const value = target[key];
        return typeof value === 'function' ? value.bind(target) : value;
      },
    });
    sources.set(source, proxy);
    return proxy;
  }

  window.SillyTavern = Object.freeze({
    get libs() { return host.SillyTavern?.libs; },
    get i18n() { return host.SillyTavern?.i18n; },
    getContext() {
      return new Proxy(host.SillyTavern.getContext(), {
        get(ctx, key) {
          if (key === 'eventSource') return trackSource(ctx.eventSource);
          if (key === 'eventTypes' || key === 'event_types') return ctx[key] ?? ctx.eventTypes ?? ctx.event_types;
          return ctx[key];
        },
      });
    },
  });

  const frameFetch = window.fetch?.bind(window);
  window.fetch = async (input, init) => {
    const rawTarget = (input && typeof input === 'object' && 'url' in input) ? input.url : input;
    const url = new URL(rawTarget, document.baseURI);
    if (url.origin === host.location.origin && (url.pathname.startsWith('/api/')
      || url.pathname.startsWith('/proxy/') || url.pathname === '/csrf-token' || url.pathname === '/version')) {
      return host.fetch((input && typeof input === 'object' && 'url' in input) ? input : url.href, init);
    }
    return frameFetch(input, init);
  };

  // Keep frame-local window.$ / window.jQuery bound strictly to this iframe's document and $.fn
  // (never proxying host.jQuery DOM methods or mutating host $.fn / $.ajaxSetup).
  // Cards explicitly targeting host DOM can still use window.parent.$ / window.parent.jQuery.
  const localJq = window.jQuery || window.$;
  if (localJq) {
    const localAjaxDefaults = {};
    localJq.ajaxSetup = (settings) => {
      if (settings && typeof settings === 'object') Object.assign(localAjaxDefaults, settings);
      return Object.assign({}, localAjaxDefaults);
    };
    localJq.param = (...args) => (host.jQuery && typeof host.jQuery.param === 'function'
      ? host.jQuery.param(...args)
      : new URLSearchParams(args[0] && typeof args[0] === 'object' ? args[0] : {}).toString());
    if (host.jQuery && typeof host.jQuery.Deferred === 'function') {
      localJq.Deferred = (...args) => host.jQuery.Deferred(...args);
    }
    localJq.ajax = function (urlOrOptions, maybeOptions) {
      if (arguments.length === 0) {
        if (host.jQuery && typeof host.jQuery.ajax === 'function') {
          return Object.keys(localAjaxDefaults).length > 0
            ? host.jQuery.ajax(Object.assign({}, localAjaxDefaults))
            : host.jQuery.ajax();
        }
        return window.fetch(document.baseURI);
      }
      const opts = typeof urlOrOptions === 'string'
        ? Object.assign({}, localAjaxDefaults, maybeOptions || {}, { url: urlOrOptions })
        : Object.assign({}, localAjaxDefaults, urlOrOptions || {});
      if (localAjaxDefaults.headers && (maybeOptions?.headers || (typeof urlOrOptions === 'object' && urlOrOptions?.headers))) {
        opts.headers = Object.assign({}, localAjaxDefaults.headers, typeof urlOrOptions === 'string' ? maybeOptions.headers : urlOrOptions.headers);
      }
      if (typeof opts.url === 'string' && opts.url.trim()) {
        try { opts.url = new URL(opts.url, document.baseURI).href; } catch { /* let ajax handle */ }
      }
      if (host.jQuery && typeof host.jQuery.ajax === 'function') {
        return host.jQuery.ajax(opts);
      }
      const method = String(opts.method || opts.type || 'GET').toUpperCase();
      let requestUrl = opts.url || document.baseURI;
      const fetchInit = { method, headers: opts.headers };
      if (method === 'GET' || method === 'HEAD') {
        if (opts.data !== undefined && opts.data !== null) {
          const qs = typeof opts.data === 'string' ? opts.data : localJq.param(opts.data);
          if (qs) {
            try {
              const parsedUrl = new URL(requestUrl, document.baseURI);
              for (const [k, v] of new URLSearchParams(qs).entries()) {
                parsedUrl.searchParams.append(k, v);
              }
              requestUrl = parsedUrl.href;
            } catch {
              requestUrl += (requestUrl.includes('?') ? '&' : '?') + qs;
            }
          }
        }
      } else if (opts.data !== undefined) {
        fetchInit.body = opts.data;
      }
      return window.fetch(requestUrl, fetchInit).then(async (res) => {
        if (!res.ok) {
          const err = new Error('HTTP ' + res.status);
          if (typeof opts.error === 'function') opts.error(res, 'error', err.message);
          throw err;
        }
        let parsed;
        try {
          const dataType = typeof opts.dataType === 'string' ? opts.dataType.toLowerCase() : '';
          parsed = dataType === 'json' ? await res.json() : await res.text();
        } catch (parseErr) {
          if (typeof opts.error === 'function') opts.error(res, 'parsererror', parseErr);
          throw parseErr;
        }
        if (typeof opts.success === 'function') opts.success(parsed, 'success', res);
        return parsed;
      }, (err) => {
        if (typeof opts.error === 'function') opts.error(null, 'error', err);
        throw err;
      });
    };
    localJq.get = (url, data, success, dataType) => {
      if (typeof data === 'function') { dataType = success; success = data; data = undefined; }
      return localJq.ajax({ url, type: 'GET', data, success, dataType });
    };
    localJq.post = (url, data, success, dataType) => {
      if (typeof data === 'function') { dataType = success; success = data; data = undefined; }
      return localJq.ajax({ url, type: 'POST', data, success, dataType });
    };
    localJq.getJSON = (url, data, success) => localJq.get(url, data, success, 'json');
    window.$ = window.jQuery = localJq;
  }
  if (host.toastr) window.toastr = host.toastr;

  function cleanup() {
    if (cleaned) return;
    cleaned = true;
    for (const entry of Array.from(subscriptions)) {
      try { detach(entry); } catch (error) { console.warn('[TavernHelper] listener cleanup failed', error); }
    }
    try { eventClearAll(); } catch (error) { console.warn('[TavernHelper] eventClearAll failed', error); }
  }

  // Capture-phase guard ensures card pagehide listeners run at most once even if dispose()
  // dispatches a synthetic pagehide before clearDocument() navigates to about:blank.
  window.addEventListener('pagehide', (event) => {
    unloading = true;
    if (dispatchingSyntheticPagehide) {
      pagehideDelivered = true;
      return;
    }
    if (pagehideDelivered) {
      event.stopImmediatePropagation();
      return;
    }
    pagehideDelivered = true;
    cleanup();
  }, true);

  if (hostCleanup) {
    hostCleanup.setUnloadNotifier(() => {
      if (pagehideDelivered) return;
      unloading = true;
      dispatchingSyntheticPagehide = true;
      try {
        window.dispatchEvent(new Event('pagehide'));
      } finally {
        dispatchingSyntheticPagehide = false;
        pagehideDelivered = true;
      }
    });
    hostCleanup.register(() => cleanup());
  }
`;
