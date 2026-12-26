// @ts-check

export const CODE_PREVIEW_HEIGHT_MESSAGE_TYPE = 'tt_code_preview_height';

/** @param {unknown} value */
function safeInlineJson(value) {
    return JSON.stringify(value)
        .replace(/</g, '\\u003c')
        .replace(/>/g, '\\u003e')
        .replace(/&/g, '\\u0026')
        .replace(/\u2028/g, '\\u2028')
        .replace(/\u2029/g, '\\u2029');
}

/** @param {string} sessionNonce */
export function buildCodePreviewPreludeScript(sessionNonce) {
    const nonceJson = safeInlineJson(String(sessionNonce ?? ''));
    const safeSource = `(function () {
  'use strict';
  const NONCE = ${nonceJson};
  const MSG_TYPE = '${CODE_PREVIEW_HEIGHT_MESSAGE_TYPE}';
  let resizeFrame = 0;
  let lastHeight = 0;
  let observing = false;
  function measureHeight() {
    if (typeof document === 'undefined') return 0;
    const b = document.body;
    const d = document.documentElement;
    return Math.ceil(Math.max(b ? b.scrollHeight : 0, b ? b.offsetHeight : 0, d ? d.scrollHeight : 0));
  }
  function postHeight() {
    const next = measureHeight();
    if (next > 0 && next !== lastHeight) {
      lastHeight = next;
      if (window.parent && typeof window.parent.postMessage === 'function') {
        window.parent.postMessage({ type: MSG_TYPE, nonce: NONCE, height: next }, '*');
      }
    }
  }
  function scheduleResize() {
    if (!observing || resizeFrame) return;
    if (typeof requestAnimationFrame === 'function') {
      resizeFrame = requestAnimationFrame(() => { resizeFrame = 0; if (observing) postHeight(); });
    } else {
      postHeight();
    }
  }
  function attachObservers() {
    const resize = typeof ResizeObserver === 'function' ? new ResizeObserver(scheduleResize) : null;
    const mutations = typeof MutationObserver === 'function' ? new MutationObserver(scheduleResize) : null;
    let inView = true;
    function sync() {
      const active = inView && !document.hidden;
      if (observing === active) return;
      observing = active;
      if (!active) {
        resize?.disconnect();
        mutations?.disconnect();
        return;
      }
      if (document.body) {
        resize?.observe(document.body);
        mutations?.observe(document.body, { childList: true, subtree: true, attributes: true });
      }
      scheduleResize();
    }
    if (typeof IntersectionObserver === 'function') {
      new IntersectionObserver(entries => {
        inView = entries[entries.length - 1].isIntersecting;
        sync();
      }).observe(document.documentElement);
    }
    document.addEventListener('visibilitychange', sync);
    sync();
  }
  if (typeof window.addEventListener === 'function') {
    if (document.readyState === 'loading') window.addEventListener('DOMContentLoaded', attachObservers, { once: true });
    else attachObservers();
    window.addEventListener('load', scheduleResize);
  }
})();`.replace(/<\/script/gi, '<\\/script');
    return `<script id="tt-code-preview-prelude">\n${safeSource}\n</script>`;
}
