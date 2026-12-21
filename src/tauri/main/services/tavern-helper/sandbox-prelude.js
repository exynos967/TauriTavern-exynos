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

const DOCTYPE_RE = /<!doctype\b/i;
const HTML_ROOT_RE = /<\s*html[\s>]/i;
const HEAD_OPEN_RE = /<\s*head(?:\s[^>]*)?>/i;
const BODY_OPEN_RE = /<\s*body(?:\s[^>]*)?>/i;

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
    initialContext = {},
    initialMirror = null,
    scopeContext = {},
    iframeName = '',
    contextEpoch = 0,
}) {
    const cfg = safeInlineJson({
        nonce: sessionNonce,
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
})();`;
}

/**
 * Generates the isolated `<script>` tag injected before user card scripts.
 *
 * @param {{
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
    themeVars = {},
    initialContext = {},
    initialMirror = null,
    scopeContext = {},
    iframeName = '',
    contextEpoch = 0,
}) {
    const trimmed = String(html ?? '').trim();
    const headInjection = [
        buildOfflineImportMapTag(),
        buildThemeStyleTag(themeVars),
        buildOfflineLibsScriptTag(),
        buildPreludeScript({ sessionNonce, initialContext, initialMirror, scopeContext, iframeName, contextEpoch }),
    ].join('\n');
    if (DOCTYPE_RE.test(trimmed) || HTML_ROOT_RE.test(trimmed)) {
        if (HEAD_OPEN_RE.test(trimmed)) return trimmed.replace(HEAD_OPEN_RE, (m) => `${m}\n${headInjection}`);
        if (BODY_OPEN_RE.test(trimmed)) return trimmed.replace(BODY_OPEN_RE, (m) => `<head>${headInjection}</head>\n${m}`);
        return `${headInjection}\n${trimmed}`;
    }
    return `<!DOCTYPE html>\n<html>\n<head>\n<meta charset="utf-8">\n<meta name="viewport" content="width=device-width, initial-scale=1.0">\n${headInjection}\n</head>\n<body>\n${trimmed}\n</body>\n</html>`;
}

