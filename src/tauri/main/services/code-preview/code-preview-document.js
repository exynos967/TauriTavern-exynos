// @ts-check

import { convertFileSrc, hasRealTauriSandboxProtocol, invoke, isTauriHostRuntime } from '../../../../tauri-bridge.js';

export const CODE_PREVIEW_ISOLATED_SANDBOX_ATTR = 'allow-scripts allow-forms allow-downloads allow-popups';
export const CODE_PREVIEW_TRUSTED_SANDBOX_ATTR = 'allow-scripts allow-same-origin allow-forms allow-downloads allow-popups';
export const CODE_PREVIEW_HEIGHT_MESSAGE_TYPE = 'tt_code_preview_height';

const VALID_BASE_PROTOCOL_RE = /^(?:https?|tauri|app):$/i;
const RAW_TEXT_TAGS = new Set([
    'script', 'style', 'textarea', 'title', 'xmp', 'iframe', 'noembed', 'noframes', 'noscript',
]);

/**
 * Resolves a validated `<base>` origin for trusted frames (`http:`, `https:`, `tauri:`, `app:` only).
 * Falls back to `location.href` when `location.origin` is missing or `'null'`.
 * @param {string | undefined} trustTier
 * @param {{ origin?: unknown; href?: unknown } | null | undefined} [loc]
 * @returns {string | null}
 */
export function resolveTrustedBaseOrigin(trustTier, loc = globalThis.location ?? globalThis.window?.location) {
    if (trustTier !== 'trusted') return null;
    const rawOrigin = typeof loc?.origin === 'string' ? loc.origin.trim() : '';
    const candidate = (rawOrigin && rawOrigin.toLowerCase() !== 'null')
        ? rawOrigin
        : (typeof loc?.href === 'string' ? loc.href.trim() : '');
    if (!candidate || candidate.toLowerCase() === 'null') return null;
    try {
        const parsed = new URL(candidate);
        if (!VALID_BASE_PROTOCOL_RE.test(parsed.protocol) || !parsed.hostname) return null;
        const resolved = `${parsed.protocol}//${parsed.host}`;
        return !resolved || /["'<>`\s]/.test(resolved) ? null : resolved;
    } catch {
        return null;
    }
}

/**
 * Reads `--SmartTheme*` computed custom properties from `:root`.
 * @param {Document | Element | null | undefined} [doc]
 * @returns {Record<string, string>}
 */
export function collectSmartThemeCssVars(doc = globalThis.document) {
    /** @type {Record<string, string>} */
    const vars = {};
    const root = doc && 'documentElement' in doc ? doc.documentElement : doc;
    const view = doc && 'defaultView' in doc && doc.defaultView ? doc.defaultView : globalThis;
    if (!root || typeof view?.getComputedStyle !== 'function') return vars;
    const computed = view.getComputedStyle(root);
    for (let i = 0; i < computed.length; i += 1) {
        const name = computed[i];
        if (typeof name === 'string' && name.startsWith('--SmartTheme')) {
            const value = computed.getPropertyValue(name).trim();
            if (value) vars[name] = value;
        }
    }
    return vars;
}

/** @param {string} html @param {number} start @returns {number} */
function findTagEnd(html, start) {
    let quote = '';
    for (let i = start + 1; i < html.length; i += 1) {
        const ch = html[i];
        if (quote) {
            if (ch === quote) quote = '';
        } else if (ch === '"' || ch === "'") {
            quote = ch;
        } else if (ch === '>') {
            return i + 1;
        }
    }
    return html.length;
}

/** @param {string} src @param {Array<[number, number]>} ranges */
function stripRangesFromString(src, ranges) {
    let out = '';
    let cursor = 0;
    for (const [s, e] of ranges) {
        out += src.slice(cursor, s);
        cursor = e;
    }
    return out + src.slice(cursor);
}

/**
 * Lossless lexical HTML scanner: preserves user HTML bytes verbatim (never re-serializing via
 * `DOMParser -> outerHTML`), respects raw-text/RCDATA blocks (including `<noscript>` since
 * `iframe.srcdoc` runs with scripting enabled), comments, CDATA, and quoted attributes, strips
 * leading `<!doctype>` and trusted-mode `<base>` tags, and identifies safe insertion points.
 * @param {string} rawHtml
 * @param {boolean} stripBaseTags
 */
function scanHtmlForInjection(rawHtml, stripBaseTags) {
    let src = rawHtml.replace(/^\uFEFF/, '');
    let pos = 0;
    let hadDoctype = false;
    /** @type {Array<[number, number]>} */
    const doctypeRanges = [];

    while (pos < src.length) {
        while (pos < src.length && /\s/.test(src.charAt(pos))) pos += 1;
        if (src.startsWith('<!--', pos)) {
            const end = src.indexOf('-->', pos + 4);
            pos = end === -1 ? src.length : end + 3;
            continue;
        }
        if (/^<!doctype\b/i.test(src.slice(pos))) {
            const end = findTagEnd(src, pos);
            doctypeRanges.push([pos, end]);
            hadDoctype = true;
            pos = end;
            continue;
        }
        break;
    }
    if (doctypeRanges.length > 0) {
        src = stripRangesFromString(src, doctypeRanges).trimStart();
    }

    /** @type {Array<[number, number]>} */
    const baseRanges = [];
    let htmlOpenEnd = -1;
    let headOpenEnd = -1;
    let bodyOpenStart = -1;
    let canInjectAfterHtml = false;
    let canInjectAfterHead = false;
    let seenBeforeHtml = false;
    let seenBeforeHead = false;

    let i = 0;
    while (i < src.length) {
        const lt = src.indexOf('<', i);
        if (lt === -1) break;
        if (/\S/.test(src.slice(i, lt))) { seenBeforeHtml = true; seenBeforeHead = true; }
        if (src.startsWith('<!--', lt)) {
            const end = src.indexOf('-->', lt + 4);
            i = end === -1 ? src.length : end + 3;
            continue;
        }
        if (src.startsWith('<![CDATA[', lt)) {
            seenBeforeHtml = true; seenBeforeHead = true;
            const end = src.indexOf(']]>', lt + 9);
            i = end === -1 ? src.length : end + 3;
            continue;
        }
        const tagMatch = /^<\s*(\/?)([a-zA-Z][a-zA-Z0-9:-]*)(?=[\s/>]|$)/.exec(src.slice(lt));
        if (!tagMatch) {
            seenBeforeHtml = true; seenBeforeHead = true;
            i = lt + 1;
            continue;
        }
        const isClosing = tagMatch[1] === '/';
        const tagName = (tagMatch[2] ?? '').toLowerCase();
        const tagEnd = findTagEnd(src, lt);

        if (!isClosing) {
            if (tagName === 'html') {
                if (htmlOpenEnd === -1) { htmlOpenEnd = tagEnd; canInjectAfterHtml = !seenBeforeHtml; }
                seenBeforeHtml = true;
            } else if (tagName === 'head') {
                if (headOpenEnd === -1) { headOpenEnd = tagEnd; canInjectAfterHead = !seenBeforeHead; }
                seenBeforeHtml = true; seenBeforeHead = true;
            } else {
                seenBeforeHtml = true; seenBeforeHead = true;
                if (tagName === 'body' && bodyOpenStart === -1) bodyOpenStart = lt;
                else if (stripBaseTags && tagName === 'base') baseRanges.push([lt, tagEnd]);
            }
            if (RAW_TEXT_TAGS.has(tagName)) {
                const closeRe = new RegExp(`<\\s*\\/\\s*${tagName}(?=[\\s/>]|$)`, 'ig');
                closeRe.lastIndex = tagEnd;
                const closeMatch = closeRe.exec(src);
                i = closeMatch ? findTagEnd(src, closeMatch.index) : src.length;
                continue;
            }
        } else {
            seenBeforeHtml = true; seenBeforeHead = true;
        }
        i = tagEnd;
    }

    if (baseRanges.length > 0) {
        let removedBeforeHtml = 0;
        let removedBeforeHead = 0;
        for (const [s, e] of baseRanges) {
            const len = e - s;
            if (htmlOpenEnd !== -1 && e <= htmlOpenEnd) removedBeforeHtml += len;
            if (headOpenEnd !== -1 && e <= headOpenEnd) removedBeforeHead += len;
        }
        src = stripRangesFromString(src, baseRanges);
        if (htmlOpenEnd !== -1) htmlOpenEnd -= removedBeforeHtml;
        if (headOpenEnd !== -1) headOpenEnd -= removedBeforeHead;
    }

    return { src, hadDoctype, htmlOpenEnd, headOpenEnd, bodyOpenStart, canInjectAfterHtml, canInjectAfterHead };
}

/** @param {unknown} value */
function safeInlineJson(value) {
    return JSON.stringify(value)
        .replace(/</g, '\\u003c')
        .replace(/>/g, '\\u003e')
        .replace(/&/g, '\\u0026')
        .replace(/\u2028/g, '\\u2028')
        .replace(/\u2029/g, '\\u2029');
}

/** @param {Record<string, string>} themeVars */
function buildThemeStyleTag(themeVars) {
    const declarations = Object.entries(themeVars)
        .filter(([k]) => /^--SmartTheme[A-Za-z0-9_-]+$/.test(k))
        .map(([k, v]) => `${k}: ${String(v).replace(/[;<>]/g, '')};`)
        .join('\n  ');
    return `<style id="tt-code-preview-theme">\n:root {\n  ${declarations}\n}\nhtml, body { margin: 0; padding: 0; background: transparent; color: var(--SmartThemeBodyColor, inherit); }\n</style>`;
}

/** @param {string} sessionNonce */
function buildCodePreviewPreludeScript(sessionNonce) {
    const nonceJson = safeInlineJson(String(sessionNonce ?? ''));
    const safeSource = `(function () {
  'use strict';
  const NONCE = ${nonceJson};
  const MSG_TYPE = '${CODE_PREVIEW_HEIGHT_MESSAGE_TYPE}';
  let resizeFrame = 0;
  let lastHeight = 0;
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
    if (resizeFrame) return;
    if (typeof requestAnimationFrame === 'function') {
      resizeFrame = requestAnimationFrame(() => { resizeFrame = 0; postHeight(); });
    } else {
      postHeight();
    }
  }
  function attachObservers() {
    if (typeof ResizeObserver === 'function' && document.body) new ResizeObserver(scheduleResize).observe(document.body);
    if (typeof MutationObserver === 'function' && document.body) new MutationObserver(scheduleResize).observe(document.body, { childList: true, subtree: true, attributes: true });
    scheduleResize();
  }
  if (typeof window.addEventListener === 'function') {
    if (document.readyState === 'loading') window.addEventListener('DOMContentLoaded', attachObservers, { once: true });
    else attachObservers();
    window.addEventListener('load', scheduleResize);
  }
})();`.replace(/<\/script/gi, '<\\/script');
    return `<script id="tt-code-preview-prelude">\n${safeSource}\n</script>`;
}

/** @param {string | undefined} trustTier @param {string | null | undefined} baseHref */
function buildTrustedBaseTag(trustTier, baseHref) {
    if (trustTier !== 'trusted') return '';
    if (typeof baseHref === 'string' && baseHref.trim()) {
        const trimmed = baseHref.trim();
        if (/["'<>`\s]/.test(trimmed)) return '';
        const origin = resolveTrustedBaseOrigin('trusted', { href: trimmed });
        if (!origin) return '';
        return `<base href="${trimmed === origin ? `${origin}/` : trimmed}">`;
    }
    const origin = resolveTrustedBaseOrigin(trustTier);
    return origin ? `<base href="${origin}/">` : '';
}

/**
 * Losslessly builds the HTML document for a code preview iframe, injecting `<base>` (trusted only),
 * SmartTheme CSS variables, and the auto-height ResizeObserver prelude without DOMParser re-serialization.
 *
 * @param {{
 *   html: string;
 *   sessionNonce: string;
 *   trustTier?: 'isolated' | 'trusted';
 *   baseHref?: string | null;
 *   cssVars?: Record<string, string> | null;
 * }} params
 */
export function buildCodePreviewSrcdoc({
    html,
    sessionNonce,
    trustTier = 'isolated',
    baseHref = null,
    cssVars = null,
}) {
    const trimmed = String(html ?? '').trim();
    const base = buildTrustedBaseTag(trustTier, baseHref);
    const themeVars = cssVars && typeof cssVars === 'object' ? cssVars : collectSmartThemeCssVars();
    const headInjection = [
        base,
        buildThemeStyleTag(themeVars),
        buildCodePreviewPreludeScript(sessionNonce),
    ].filter(Boolean).join('\n');

    const { src, hadDoctype, htmlOpenEnd, headOpenEnd, bodyOpenStart, canInjectAfterHtml, canInjectAfterHead } =
        scanHtmlForInjection(trimmed, trustTier === 'trusted');
    const isFullDoc = hadDoctype || htmlOpenEnd !== -1 || headOpenEnd !== -1 || bodyOpenStart !== -1;

    if (isFullDoc) {
        if (canInjectAfterHead && headOpenEnd !== -1) {
            return `<!DOCTYPE html>\n${src.slice(0, headOpenEnd)}\n${headInjection}\n${src.slice(headOpenEnd)}`;
        }
        if (canInjectAfterHtml && htmlOpenEnd !== -1) {
            return `<!DOCTYPE html>\n${src.slice(0, htmlOpenEnd)}\n<head>\n${headInjection}\n</head>\n${src.slice(htmlOpenEnd)}`;
        }
        return `<!DOCTYPE html>\n<html>\n<head>\n${headInjection}\n</head>\n${src}`;
    }
    return `<!DOCTYPE html>\n<html>\n<head>\n${headInjection}\n<meta charset="utf-8">\n<meta name="viewport" content="width=device-width, initial-scale=1.0">\n</head>\n<body>\n${src}\n</body>\n</html>`;
}

/**
 * Mounts isolated sandbox HTML over the native `tt-sandbox` URI protocol in a real Tauri WebView
 * (failing closed without ever falling back to `iframe.srcdoc`), or assigns `iframe.srcdoc` directly
 * for trusted previews or outside Tauri. Tracks tokens for retryable async revocation.
 *
 * @param {HTMLIFrameElement} iframe
 * @param {string} srcdocHtml
 * @param {{
 *   trustTier?: 'isolated' | 'trusted';
 *   isDisposed?: () => boolean;
 *   reportError?: (context: string, error: unknown) => void;
 *   onMountFailure?: (error: Error, operation: string) => void;
 * }} [opts]
 */
export function mountSandboxDocument(
    iframe,
    srcdocHtml,
    { trustTier = 'isolated', isDisposed = () => false, reportError = () => {}, onMountFailure } = {},
) {
    /** @type {string | null} */
    let registeredToken = null;
    /** @type {Set<string>} */
    const pendingRevokeTokens = new Set();
    /** @type {Map<string, Promise<boolean>>} */
    const inFlightRevokes = new Map();
    let assignedProtocolSrc = false;
    let assignedSrcdoc = false;
    let released = false;
    let aborted = false;
    let cleared = false;

    const isStopped = () => aborted || cleared || isDisposed();

    /** @param {string} token @returns {Promise<boolean>} */
    function requestRevoke(token) {
        const normalized = typeof token === 'string' ? token.trim() : '';
        if (!normalized) return Promise.resolve(true);
        pendingRevokeTokens.add(normalized);
        const existing = inFlightRevokes.get(normalized);
        if (existing) return existing;

        const attempt = Promise.resolve()
            .then(() => invoke('revoke_sandbox_document', { token: normalized }))
            .then(
                () => { pendingRevokeTokens.delete(normalized); return true; },
                (err) => { reportError('revokeSandboxDocument', err); return false; },
            )
            .finally(() => {
                if (inFlightRevokes.get(normalized) === attempt) inFlightRevokes.delete(normalized);
            });

        inFlightRevokes.set(normalized, attempt);
        return attempt;
    }

    function releaseDocument() {
        released = true;
        const token = registeredToken;
        if (token) {
            registeredToken = null;
            void requestRevoke(token);
        }
    }

    /** @param {unknown} rawError @param {string} operation */
    function handleProtocolFailure(rawError, operation) {
        aborted = true;
        try { iframe.removeAttribute('src'); } catch { /* ignore */ }
        try { iframe.removeAttribute('srcdoc'); } catch { /* ignore */ }
        const err = rawError instanceof Error ? rawError : new Error(String(rawError));
        reportError(operation, err);
        onMountFailure?.(err, operation);
    }

    if (trustTier === 'trusted' || !isTauriHostRuntime()) {
        if (!isStopped()) {
            iframe.srcdoc = srcdocHtml;
            assignedSrcdoc = true;
        }
    } else if (!hasRealTauriSandboxProtocol()) {
        handleProtocolFailure(
            new Error('Real Tauri host is missing required tt-sandbox protocol bridge capabilities (invoke/convertFileSrc)'),
            'checkSandboxProtocol',
        );
    } else {
        /** @type {unknown} */
        let registrationPromise;
        let syncFailed = false;
        try {
            registrationPromise = invoke('register_sandbox_document', { html: srcdocHtml });
        } catch (err) {
            syncFailed = true;
            handleProtocolFailure(err, 'registerSandboxDocument');
        }

        if (!syncFailed) {
            void Promise.resolve(registrationPromise).then(
                (rawToken) => {
                    const token = typeof rawToken === 'string' ? rawToken.trim() : '';
                    if (!token) {
                        if (!isStopped()) {
                            handleProtocolFailure(new Error('register_sandbox_document returned an empty or invalid token'), 'registerSandboxDocument');
                        }
                        return;
                    }
                    if (isStopped()) { void requestRevoke(token); return; }

                    /** @type {unknown} */
                    let sandboxUrl;
                    try {
                        sandboxUrl = convertFileSrc(token, 'tt-sandbox');
                    } catch (err) {
                        void requestRevoke(token);
                        handleProtocolFailure(err, 'convertSandboxFileSrc');
                        return;
                    }
                    if (typeof sandboxUrl !== 'string' || !sandboxUrl.trim()) {
                        void requestRevoke(token);
                        handleProtocolFailure(new Error('convertFileSrc returned an empty tt-sandbox URL'), 'convertSandboxFileSrc');
                        return;
                    }

                    try {
                        iframe.src = sandboxUrl;
                        assignedProtocolSrc = true;
                    } catch (err) {
                        void requestRevoke(token);
                        handleProtocolFailure(err, 'assignSandboxIframeSrc');
                        return;
                    }

                    if (released || isStopped()) void requestRevoke(token);
                    else registeredToken = token;
                },
                (err) => { if (!isStopped()) handleProtocolFailure(err, 'registerSandboxDocument'); },
            );
        }
    }

    return {
        releaseDocument,
        abortMount() {
            aborted = true;
            releaseDocument();
        },
        clearDocument() {
            cleared = true;
            releaseDocument();
            if (assignedProtocolSrc) {
                iframe.src = 'about:blank';
                iframe.removeAttribute('src');
                assignedProtocolSrc = false;
            }
            if (assignedSrcdoc) {
                if (trustTier === 'trusted') iframe.src = 'about:blank';
                else iframe.srcdoc = '';
                assignedSrcdoc = false;
            }
            iframe.removeAttribute('srcdoc');
        },
        hasPendingRevoke: () => pendingRevokeTokens.size > 0,
        /** @returns {Promise<boolean>} */
        retryPendingRevokes() {
            const tokens = Array.from(pendingRevokeTokens);
            if (tokens.length === 0) return Promise.resolve(true);
            return Promise.all(tokens.map((token) => requestRevoke(token))).then((results) => results.every(Boolean));
        },
    };
}
