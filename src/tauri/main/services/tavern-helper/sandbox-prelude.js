// @ts-check

import {
    EVENT_ALIAS_MAP,
    HANDSHAKE_PORT_TYPE,
    HANDSHAKE_READY_TYPE,
    IFRAME_EVENTS,
    TAVERN_EVENTS,
    TAVERN_HELPER_EVENTS,
} from './protocol.js';
import { buildOfflineImportMapTag, buildOfflineLibsScriptTag } from './offline-libs.js';
import { PRELUDE_VALIDATION_BODY } from './prelude-validation.js';
import { PRELUDE_MIRROR_BODY } from './prelude-mirror.js';
import { PRELUDE_SNAPSHOT_BODY } from './prelude-snapshot.js';
import { PRELUDE_TRANSPORT_BODY } from './prelude-transport.js';
import { PRELUDE_VARIABLES_BODY } from './prelude-variables.js';
import { PRELUDE_APIS_BODY } from './prelude-apis.js';
import { TRUSTED_FRAME_PRELUDE } from './trusted-frame-prelude.js';

const VALID_BASE_PROTOCOL_RE = /^(?:https?|tauri|app):$/i;
const RAW_TEXT_TAGS = new Set([
    'script',
    'style',
    'textarea',
    'title',
    'xmp',
    'iframe',
    'noembed',
    'noframes',
    'noscript',
]);

/**
 * Resolves a validated `<base>` origin for trusted frames (`http:`, `https:`, `tauri:`, `app:` only).
 * Falls back to `location.href` when `location.origin` is missing or `'null'`.
 * Never emits `<base href="null/">` or opaque/invalid origins.
 * @param {string | undefined} trustTier
 * @param {{ origin?: unknown; href?: unknown } | null | undefined} [locationLike]
 * @returns {string | null}
 */
export function resolveTrustedBaseOrigin(trustTier, locationLike = globalThis.window?.location) {
    if (trustTier !== 'trusted') return null;
    const rawOrigin = typeof locationLike?.origin === 'string' ? locationLike.origin.trim() : '';
    const candidate = (rawOrigin && rawOrigin.toLowerCase() !== 'null')
        ? rawOrigin
        : (typeof locationLike?.href === 'string' ? locationLike.href.trim() : '');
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
 * Finds the end index (exclusive) of an HTML tag starting at `<` while respecting quoted attribute values.
 * @param {string} html
 * @param {number} start
 * @returns {number}
 */
function findTagEnd(html, start) {
    let quote = '';
    for (let i = start + 1; i < html.length; i += 1) {
        const ch = html[i];
        if (quote) {
            if (ch === quote) quote = '';
            continue;
        }
        if (ch === '"' || ch === "'") quote = ch;
        else if (ch === '>') return i + 1;
    }
    return html.length;
}

/**
 * Lossless lexical HTML scanner shared by both browser and Node environments.
 * Preserves user HTML bytes verbatim (never re-serializing via `DOMParser -> outerHTML`),
 * respects raw-text/RCDATA blocks (including `<noscript>` since `iframe.srcdoc` runs with
 * scripting enabled), comments, CDATA, and quoted attributes, strips leading `<!doctype>`
 * and trusted-mode `<base>` tags, and identifies safe insertion points.
 * @param {string} rawHtml
 * @param {boolean} stripBaseTags
 */
function scanHtmlForInjection(rawHtml, stripBaseTags) {
    let src = rawHtml.replace(/^\uFEFF/, '');
    let pos = 0;
    let hadDoctype = false;
    /** @type {Array<[number, number]>} */
    const stripRanges = [];

    // Skip leading whitespace/comments and strip any leading <!doctype ...> so output always starts with <!DOCTYPE html>.
    while (pos < src.length) {
        while (pos < src.length && /\s/.test(src.charAt(pos))) pos += 1;
        if (src.startsWith('<!--', pos)) {
            const end = src.indexOf('-->', pos + 4);
            pos = end === -1 ? src.length : end + 3;
            continue;
        }
        if (/^<!doctype\b/i.test(src.slice(pos))) {
            const end = findTagEnd(src, pos);
            stripRanges.push([pos, end]);
            hadDoctype = true;
            pos = end;
            continue;
        }
        break;
    }

    if (stripRanges.length > 0) {
        let out = '';
        let cursor = 0;
        for (const [s, e] of stripRanges) {
            out += src.slice(cursor, s);
            cursor = e;
        }
        src = (out + src.slice(cursor)).trimStart();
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
        if (/\S/.test(src.slice(i, lt))) {
            seenBeforeHtml = true;
            seenBeforeHead = true;
        }
        if (src.startsWith('<!--', lt)) {
            const end = src.indexOf('-->', lt + 4);
            i = end === -1 ? src.length : end + 3;
            continue;
        }
        if (src.startsWith('<![CDATA[', lt)) {
            seenBeforeHtml = true;
            seenBeforeHead = true;
            const end = src.indexOf(']]>', lt + 9);
            i = end === -1 ? src.length : end + 3;
            continue;
        }
        const tagMatch = /^<\s*(\/?)([a-zA-Z][a-zA-Z0-9:-]*)(?=[\s/>]|$)/.exec(src.slice(lt));
        if (!tagMatch) {
            seenBeforeHtml = true;
            seenBeforeHead = true;
            i = lt + 1;
            continue;
        }
        const isClosing = tagMatch[1] === '/';
        const tagName = (tagMatch[2] ?? '').toLowerCase();
        const tagEnd = findTagEnd(src, lt);

        if (!isClosing) {
            if (tagName === 'html') {
                if (htmlOpenEnd === -1) {
                    htmlOpenEnd = tagEnd;
                    canInjectAfterHtml = !seenBeforeHtml;
                }
                seenBeforeHtml = true;
            } else if (tagName === 'head') {
                if (headOpenEnd === -1) {
                    headOpenEnd = tagEnd;
                    canInjectAfterHead = !seenBeforeHead;
                }
                seenBeforeHtml = true;
                seenBeforeHead = true;
            } else {
                seenBeforeHtml = true;
                seenBeforeHead = true;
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
            seenBeforeHtml = true;
            seenBeforeHead = true;
        }
        i = tagEnd;
    }

    if (baseRanges.length > 0) {
        let out = '';
        let cursor = 0;
        let removedBeforeHtml = 0;
        let removedBeforeHead = 0;
        for (const [s, e] of baseRanges) {
            const len = e - s;
            if (htmlOpenEnd !== -1 && e <= htmlOpenEnd) removedBeforeHtml += len;
            if (headOpenEnd !== -1 && e <= headOpenEnd) removedBeforeHead += len;
            out += src.slice(cursor, s);
            cursor = e;
        }
        src = out + src.slice(cursor);
        if (htmlOpenEnd !== -1) htmlOpenEnd -= removedBeforeHtml;
        if (headOpenEnd !== -1) headOpenEnd -= removedBeforeHead;
    }

    return {
        src,
        hadDoctype,
        htmlOpenEnd,
        headOpenEnd,
        bodyOpenStart,
        canInjectAfterHtml,
        canInjectAfterHead,
    };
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
    return `<style id="tt-th-theme">\n:root {\n  ${declarations}\n}\nhtml, body { margin: 0; padding: 0; background: transparent; color: var(--SmartThemeBodyColor, inherit); }\n</style>`;
}

/**
 * Generates the raw JS prelude source injected before card or background script code.
 * Exported for deterministic unit/contract verification as well as `srcdoc` assembly.
 *
 * @param {{
 *   trustTier?: 'isolated' | 'trusted';
 *   sessionNonce: string;
 *   initialContext?: Record<string, unknown>;
 *   initialMirror?: Record<string, unknown> | null;
 *   scopeContext?: Record<string, unknown>;
 *   iframeName?: string;
 *   contextEpoch?: number;
 * }} config
 */
export function buildTavernHelperPreludeSource({
    sessionNonce,
    trustTier = 'isolated',
    initialContext = {},
    initialMirror = null,
    scopeContext = {},
    iframeName = '',
    contextEpoch = 0,
}) {
    const cfg = safeInlineJson({
        nonce: sessionNonce, trustTier,
        readyType: HANDSHAKE_READY_TYPE,
        portType: HANDSHAKE_PORT_TYPE,
        events: TAVERN_HELPER_EVENTS,
        tavernEvents: TAVERN_EVENTS,
        iframeEvents: IFRAME_EVENTS,
        eventAliases: EVENT_ALIAS_MAP,
        initialContext,
        initialMirror,
        scopeContext,
        iframeName: iframeName || `tt-sandbox-${String(sessionNonce).slice(0, 8)}`,
        contextEpoch: Number.isFinite(contextEpoch) ? contextEpoch : 0,
    });
    return `(function () {
  'use strict';
  const CFG = ${cfg};

  class TavernHelperSandboxViolationError extends Error {
    constructor(message, operation) {
      super(message);
      this.name = 'TavernHelperSandboxViolationError';
      this.code = 'TAVERN_HELPER_SANDBOX_VIOLATION';
      this.operation = operation || '';
    }
  }
  class UnsupportedContextMemberError extends Error {
    constructor(member) {
      super('SillyTavern.getContext().' + member + ' is not supported in TauriTavern isolated TavernHelper sandbox.');
      this.name = 'UnsupportedContextMemberError';
      this.code = 'UNSUPPORTED_CONTEXT_MEMBER';
      this.member = member;
    }
  }

  const deepClone = (v) => (globalThis._ && typeof globalThis._.cloneDeep === 'function'
    ? globalThis._.cloneDeep(v)
    : (v === undefined ? undefined : JSON.parse(JSON.stringify(v))));
  const isPlainObj = (v) => v !== null && typeof v === 'object' && !Array.isArray(v);
  function deepEqual(a, b) {
    if (globalThis._ && typeof globalThis._.isEqual === 'function') return globalThis._.isEqual(a, b);
    if (Object.is(a, b)) return true;
    if (typeof a !== typeof b || a === null || b === null || typeof a !== 'object') return false;
    if (Array.isArray(a) !== Array.isArray(b)) return false;
    if (Array.isArray(a)) {
      if (a.length !== b.length) return false;
      for (let i = 0; i < a.length; i += 1) if (!deepEqual(a[i], b[i])) return false;
      return true;
    }
    const ka = Object.keys(a);
    const kb = Object.keys(b);
    if (ka.length !== kb.length) return false;
    for (const k of ka) {
      if (!Object.prototype.hasOwnProperty.call(b, k) || !deepEqual(a[k], b[k])) return false;
    }
    return true;
  }
  function deepMerge(dst, src) {
    if (!isPlainObj(dst) || !isPlainObj(src)) return dst;
    for (const k of Object.keys(src)) {
      if (k === '__proto__' || k === 'constructor' || k === 'prototype') continue;
      if (isPlainObj(dst[k]) && isPlainObj(src[k])) deepMerge(dst[k], src[k]);
      else dst[k] = deepClone(src[k]);
    }
    return dst;
  }
  function deepInsertMissing(dst, src) {
    if (!isPlainObj(dst) || !isPlainObj(src)) return dst;
    for (const k of Object.keys(src)) {
      if (k === '__proto__' || k === 'constructor' || k === 'prototype') continue;
      if (!Object.prototype.hasOwnProperty.call(dst, k)) dst[k] = deepClone(src[k]);
      else if (isPlainObj(dst[k]) && isPlainObj(src[k])) deepInsertMissing(dst[k], src[k]);
    }
    return dst;
  }
  function unsetPath(root, path) {
    if (globalThis._ && typeof globalThis._.unset === 'function') {
      return globalThis._.unset(root, path);
    }
    if (!isPlainObj(root)) return false;
    if (Object.prototype.hasOwnProperty.call(root, path)) {
      delete root[path];
      return true;
    }
    const parts = String(path).split('.').filter(Boolean);
    if (parts.length <= 1) return false;
    let cur = root;
    for (let i = 0; i < parts.length - 1; i += 1) {
      if (!cur || typeof cur !== 'object' || !(parts[i] in cur)) return false;
      cur = cur[parts[i]];
    }
    const last = parts[parts.length - 1];
    if (!cur || typeof cur !== 'object' || !Object.prototype.hasOwnProperty.call(cur, last)) return false;
    delete cur[last];
    return true;
  }

  let port = null;
  let nextReqId = 1;
  let lastContextTransportSeq = 0;
  let lastMirrorTransportSeq = 0;
  const pending = new Map();
  const outboundQueue = [];
  const listeners = new Map();
  const streamHandlers = new Map();
  const inFlightWrites = new Set();

${PRELUDE_VALIDATION_BODY}
${PRELUDE_MIRROR_BODY}
${PRELUDE_SNAPSHOT_BODY}
${PRELUDE_TRANSPORT_BODY}
${PRELUDE_VARIABLES_BODY}
${PRELUDE_APIS_BODY}
${trustTier === 'trusted' ? TRUSTED_FRAME_PRELUDE : ''}
})();`;
}

/**
 * Generates the prelude `<script>` tag injected before user card scripts.
 *
 * @param {{
 *   trustTier?: 'isolated' | 'trusted';
 *   sessionNonce: string;
 *   initialContext?: Record<string, unknown>;
 *   initialMirror?: Record<string, unknown> | null;
 *   scopeContext?: Record<string, unknown>;
 *   iframeName?: string;
 *   contextEpoch?: number;
 * }} config
 */
function buildPreludeScript(config) {
    const safeSource = buildTavernHelperPreludeSource(config).replace(/<\/script/gi, '<\\/script');
    return `<script id="tt-th-prelude">\n${safeSource}\n</script>`;
}

/**
 * Builds the complete `srcdoc` HTML for a controlled floor iframe, injecting the offline
 * `<script type="importmap">`, theme vars, offline libraries (`_`, `YAML`, `z`, `$`, `DOMPurify`),
 * and the `TavernHelper` + Local Sync Mirror prelude before any card scripts run.
 *
 * @param {{
 *   html: string;
 *   trustTier?: 'isolated' | 'trusted';
 *   sessionNonce: string;
 *   themeVars?: Record<string, string>;
 *   initialContext?: Record<string, unknown>;
 *   initialMirror?: Record<string, unknown> | null;
 *   scopeContext?: Record<string, unknown>;
 *   iframeName?: string;
 *   contextEpoch?: number;
 * }} params
 */
export function buildTavernHelperSrcdoc({
    html,
    sessionNonce,
    trustTier = 'isolated',
    themeVars = {},
    initialContext = {},
    initialMirror = null,
    scopeContext = {},
    iframeName = '',
    contextEpoch = 0,
}) {
    const trimmed = String(html ?? '').trim();
    const origin = resolveTrustedBaseOrigin(trustTier);
    const base = origin ? `<base href="${origin}/">` : '';
    const headInjection = [
        base,
        buildOfflineImportMapTag(),
        buildThemeStyleTag(themeVars),
        buildOfflineLibsScriptTag(),
        buildPreludeScript({ sessionNonce, trustTier, initialContext, initialMirror, scopeContext, iframeName, contextEpoch }),
    ].filter(Boolean).join('\n');

    const scanned = scanHtmlForInjection(trimmed, trustTier === 'trusted');
    const {
        src,
        hadDoctype,
        htmlOpenEnd,
        headOpenEnd,
        bodyOpenStart,
        canInjectAfterHtml,
        canInjectAfterHead,
    } = scanned;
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

