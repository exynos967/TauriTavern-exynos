// @ts-check

import {
    HANDSHAKE_PORT_TYPE,
    HANDSHAKE_READY_TYPE,
    TAVERN_HELPER_EVENTS,
} from './protocol.js';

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
 * Generates the isolated prelude script injected before user card scripts.
 *
 * @param {{
 *   sessionNonce: string;
 *   initialContext: Record<string, unknown>;
 * }} config
 */
function buildPreludeScript({ sessionNonce, initialContext }) {
    const cfg = safeInlineJson({
        nonce: sessionNonce,
        readyType: HANDSHAKE_READY_TYPE,
        portType: HANDSHAKE_PORT_TYPE,
        events: TAVERN_HELPER_EVENTS,
        initialContext,
    });
    return `<script>
(function () {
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
  let port = null;
  let nextReqId = 1;
  let lastContextRevision = 0;
  const pending = new Map();
  const outboundQueue = [];
  const listeners = new Map();
  const streamHandlers = new Map();
  function freezeReadonlySnapshot(value, pathLabel, seen) {
    if (value === null || typeof value !== 'object') return value;
    const visited = seen || new WeakMap();
    if (visited.has(value)) return visited.get(value);
    const rejectMutation = (op, prop) => {
      const targetPath = prop === undefined ? pathLabel : pathLabel + '.' + String(prop);
      const err = new TavernHelperSandboxViolationError(
        'Cannot mutate read-only SillyTavern.getContext() snapshot at "' + targetPath + '" (' + op + '). Use TavernHelper RPCs instead.',
        targetPath,
      );
      reportViolation(err.code, err.message, targetPath);
      throw err;
    };
    const copy = Array.isArray(value) ? [] : {};
    const proxy = new Proxy(copy, {
      set(_t, prop) { rejectMutation('set', prop); return false; },
      deleteProperty(_t, prop) { rejectMutation('delete', prop); return false; },
      defineProperty(_t, prop) { rejectMutation('defineProperty', prop); return false; },
      setPrototypeOf() { rejectMutation('setPrototypeOf'); return false; },
    });
    visited.set(value, proxy);
    if (Array.isArray(value)) {
      for (let i = 0; i < value.length; i += 1) copy[i] = freezeReadonlySnapshot(value[i], pathLabel + '[' + i + ']', visited);
    } else {
      for (const key of Object.keys(value)) copy[key] = freezeReadonlySnapshot(value[key], pathLabel + '.' + key, visited);
    }
    Object.freeze(copy);
    return proxy;
  }
  const SNAPSHOT_KEYS = ['chat', 'characters', 'characterId', 'groupId', 'name1', 'name2', 'chatId', 'chatMetadata', 'variables'];
  const ctxState = {
    chat: freezeReadonlySnapshot([], 'SillyTavern.getContext().chat'),
    characters: freezeReadonlySnapshot([], 'SillyTavern.getContext().characters'),
    characterId: null, groupId: null, name1: 'User', name2: 'Assistant', chatId: null,
    chatMetadata: freezeReadonlySnapshot({}, 'SillyTavern.getContext().chatMetadata'),
    variables: freezeReadonlySnapshot({}, 'SillyTavern.getContext().variables'),
  };
  function applyFrozenSnapshot(snapshot) {
    if (!snapshot || typeof snapshot !== 'object') return;
    for (const key of SNAPSHOT_KEYS) {
      if (Object.prototype.hasOwnProperty.call(snapshot, key) && snapshot[key] !== undefined) {
        ctxState[key] = freezeReadonlySnapshot(snapshot[key], 'SillyTavern.getContext().' + key);
      }
    }
  }
  applyFrozenSnapshot(CFG.initialContext || {});
  const postOnPort = (message) => { if (port) port.postMessage(message); else outboundQueue.push(message); };
  const reportViolation = (code, message, operation) => postOnPort({
    type: 'violation', code: code || 'TAVERN_HELPER_SANDBOX_VIOLATION',
    message: String(message || 'Sandbox violation'), operation: operation || '',
  });
  const callHost = (method, params) => new Promise((resolve, reject) => {
    const id = nextReqId++;
    pending.set(id, { resolve, reject });
    postOnPort({ type: 'rpc', id, method, params: params || {} });
  });
  function dispatchLocalEvent(type, args) {
    const set = listeners.get(type);
    if (!set || set.size === 0) return;
    for (const entry of Array.from(set)) {
      if (entry.once) set.delete(entry);
      try { entry.fn.apply(null, args); } catch (err) { console.error('[TavernHelper] event listener error:', err); }
    }
  }
  function applyThemeVars(vars) {
    if (!vars || typeof vars !== 'object') return;
    const root = document.documentElement;
    for (const [k, v] of Object.entries(vars)) {
      if (k.startsWith('--SmartTheme')) root.style.setProperty(k, String(v));
    }
  }

  function bindPort(transferredPort) {
    port = transferredPort;
    port.onmessage = (event) => {
      const msg = event.data;
      if (!msg || typeof msg !== 'object') return;
      if (msg.type === 'rpc_res') {
        const slot = pending.get(msg.id);
        if (!slot) return;
        pending.delete(msg.id);
        if (msg.ok) {
          slot.resolve(msg.result);
        } else {
          const err = new Error(msg.error || 'TavernHelper RPC failed');
          if (msg.errorName) err.name = msg.errorName;
          if (msg.errorCode) err.code = msg.errorCode;
          slot.reject(err);
        }
        return;
      }
      if (msg.type === 'event') {
        const varScope = msg.args && msg.args[1];
        if (
          msg.eventType === CFG.events.VARIABLES_UPDATED
          && msg.args && msg.args[0] && typeof msg.args[0] === 'object'
          && (!varScope || varScope === 'chat')
        ) {
          ctxState.variables = freezeReadonlySnapshot(msg.args[0], 'SillyTavern.getContext().variables');
        }
        dispatchLocalEvent(msg.eventType, Array.isArray(msg.args) ? msg.args : []);
        return;
      }
      if (msg.type === 'stream_chunk') {
        const handler = streamHandlers.get(msg.generationId);
        if (typeof handler === 'function') {
          try {
            handler(msg.token, msg.fullText, msg.generationId);
          } catch (err) {
            console.error('[TavernHelper] stream callback error:', err);
          }
        }
        dispatchLocalEvent(CFG.events.STREAM_TOKEN_RECEIVED, [msg.fullText, msg.generationId, msg.token]);
        return;
      }
      if (msg.type === 'theme') {
        applyThemeVars(msg.vars);
        return;
      }
      if (msg.type === 'context_sync' && msg.snapshot && typeof msg.snapshot === 'object') {
        if (typeof msg.revision === 'number') {
          if (msg.revision < lastContextRevision) return;
          lastContextRevision = msg.revision;
        }
        applyFrozenSnapshot(msg.snapshot);
      }
    };
    port.start();
    while (outboundQueue.length > 0) {
      port.postMessage(outboundQueue.shift());
    }
  }

  window.addEventListener('message', function onHandshake(event) {
    const data = event.data;
    if (!data || data.type !== CFG.portType || data.nonce !== CFG.nonce) return;
    if (!event.ports || !event.ports[0]) return;
    window.removeEventListener('message', onHandshake);
    bindPort(event.ports[0]);
  });
  window.parent.postMessage({ type: CFG.readyType, nonce: CFG.nonce }, '*');

  function isCrossOriginDomEscape(err) {
    if (!err) return false;
    const name = String(err.name || '');
    const msg = String(err.message || err || '');
    return name === 'SecurityError'
      || /Blocked a frame with origin|cross-origin frame|Permission denied to access property/i.test(msg);
  }

  window.addEventListener('error', (event) => {
    const err = event.error || new Error(event.message || 'Script error');
    if (err instanceof TavernHelperSandboxViolationError || err instanceof UnsupportedContextMemberError) {
      reportViolation(err.code, err.message, err.operation || err.member || '');
    } else if (isCrossOriginDomEscape(err)) {
      const wrapped = new TavernHelperSandboxViolationError(
        'Blocked unauthorized host window/DOM access from sandboxed floor iframe: ' + String(err.message || err),
        'window.parent.document',
      );
      reportViolation(wrapped.code, wrapped.message, wrapped.operation);
    }
  });

  window.addEventListener('unhandledrejection', (event) => {
    const err = event.reason;
    if (err instanceof TavernHelperSandboxViolationError || err instanceof UnsupportedContextMemberError) {
      reportViolation(err.code, err.message, err.operation || err.member || '');
    } else if (isCrossOriginDomEscape(err)) {
      const wrapped = new TavernHelperSandboxViolationError(
        'Blocked unauthorized host window/DOM access from sandboxed floor iframe: ' + String(err.message || err),
        'window.parent.document',
      );
      reportViolation(wrapped.code, wrapped.message, wrapped.operation);
    }
  });

  function registerListener(type, fn, once) {
    if (typeof fn !== 'function') throw new TypeError('TavernHelper event listener must be a function');
    let set = listeners.get(type);
    if (!set) { set = new Set(); listeners.set(type, set); }
    const entry = { fn, once };
    set.add(entry);
    return () => set.delete(entry);
  }
  const eventOn = (type, fn) => registerListener(type, fn, false);
  const eventOnce = (type, fn) => registerListener(type, fn, true);
  function eventRemoveListener(type, fn) {
    const set = listeners.get(type);
    if (!set) return;
    for (const entry of Array.from(set)) { if (entry.fn === fn) set.delete(entry); }
  }
  const eventEmit = (type, ...args) => { dispatchLocalEvent(type, args); return callHost('eventEmit', { type, args }); };

  function normalizeVarOption(option) {
    if (!option || typeof option !== 'object') return { scope: 'chat' };
    const scope = option.type === 'global' || option.scope === 'global'
      ? 'global'
      : (option.type === 'message' || option.scope === 'message' ? 'message' : 'chat');
    return {
      scope,
      messageId: typeof option.message_id === 'number' ? option.message_id : option.messageId,
      swipeId: typeof option.swipe_id === 'number' ? option.swipe_id : option.swipeId,
    };
  }

  async function runGeneration(method, config) {
    const cfg = Object.assign({}, config || {});
    const onStream = typeof cfg.onStream === 'function' ? cfg.onStream : null;
    delete cfg.onStream;
    const genId = typeof cfg.generation_id === 'string' && cfg.generation_id
      ? cfg.generation_id
      : (typeof cfg.generationId === 'string' && cfg.generationId
        ? cfg.generationId
        : 'gen_' + Date.now() + '_' + Math.random().toString(16).slice(2, 10));
    delete cfg.generation_id;
    cfg.generationId = genId;
    if (onStream) streamHandlers.set(genId, onStream);
    try {
      const res = await callHost(method, { config: cfg });
      return res && typeof res.text === 'string' ? res.text : '';
    } finally {
      streamHandlers.delete(genId);
    }
  }

  function failHostDomEscape(operation) {
    const err = new TavernHelperSandboxViolationError(
      'Direct host DOM mutation via "' + operation + '" is forbidden in isolated floor sandbox.',
      operation,
    );
    reportViolation(err.code, err.message, operation);
    throw err;
  }

  const TavernHelper = Object.freeze({
    TavernHelperSandboxViolationError,
    UnsupportedContextMemberError,
    events: CFG.events,
    getVariables: (option) => callHost('getVariables', { option: normalizeVarOption(option) }),
    replaceVariables: (variables, option) => callHost('replaceVariables', { variables, option: normalizeVarOption(option) }),
    insertOrAssignVariables: (variables, option) => callHost('insertOrAssignVariables', { variables, option: normalizeVarOption(option) }),
    deleteVariable: (path, option) => callHost('deleteVariable', { path: String(path), option: normalizeVarOption(option) }),
    getLorebookNames: () => callHost('getLorebookNames'),
    getCharLorebooks: (opts) => callHost('getCharLorebooks', { options: opts || {} }),
    getCurrentCharPrimaryLorebook: () => callHost('getCurrentCharPrimaryLorebook'),
    getLorebookEntries: (book, filter) => callHost('getLorebookEntries', { book: String(book), filter: filter || null }),
    setLorebookEntries: (book, entries) => callHost('setLorebookEntries', { book: String(book), entries }),
    createLorebookEntries: (book, entries) => callHost('createLorebookEntries', { book: String(book), entries }),
    deleteLorebookEntries: (book, uids) => callHost('deleteLorebookEntries', { book: String(book), uids }),
    getChatMessages: (range, opts) => callHost('getChatMessages', { range: range === undefined ? 'all' : String(range), options: opts || {} }),
    setChatMessages: (messages) => callHost('setChatMessages', { messages }),
    createChatMessages: (messages) => callHost('createChatMessages', { messages }),
    deleteChatMessages: (ids) => callHost('deleteChatMessages', { ids }),
    getLastMessageId: () => callHost('getLastMessageId'),
    getTavernRegexes: (opts) => callHost('getTavernRegexes', { query: opts || {} }),
    replaceTavernRegexes: (regexes, opts) => callHost('replaceTavernRegexes', { regexes, scope: (opts && opts.scope) || 'global' }),
    formatAsTavernRegexedString: (text, placement, opts) => callHost('formatAsTavernRegexedString', {
      request: Object.assign({ text: String(text), placement: Number(placement) }, opts || {}),
    }),
    eventOn,
    eventOnce,
    eventRemoveListener,
    eventEmit,
    generate: (config) => runGeneration('generate', config),
    generateRaw: (config) => runGeneration('generateRaw', config),
    stopGenerationById: (generationId) => callHost('stopGenerationById', { generationId: String(generationId) }),
    stopAllGeneration: () => callHost('stopAllGeneration'),
    triggerSlash: (command) => callHost('triggerSlash', { command: String(command) }),
    injectDom: () => failHostDomEscape('TavernHelper.injectDom'),
    getParentDocument: () => failHostDomEscape('TavernHelper.getParentDocument'),
  });

  const eventSource = Object.freeze({
    on: eventOn,
    once: eventOnce,
    removeListener: eventRemoveListener,
    emit: eventEmit,
  });

  const supportedContext = {
    get chat() { return ctxState.chat; },
    get characters() { return ctxState.characters; },
    get characterId() { return ctxState.characterId; },
    get groupId() { return ctxState.groupId; },
    get name1() { return ctxState.name1; },
    get name2() { return ctxState.name2; },
    get chatId() { return ctxState.chatId; },
    get chatMetadata() { return ctxState.chatMetadata; },
    get variables() { return ctxState.variables; },
    eventSource,
    event_types: CFG.events,
    substituteParams: (text) => callHost('substituteParams', { text: String(text) }),
    saveChat: () => callHost('saveChat'),
    saveMetadata: () => callHost('saveMetadata'),
    generateQuietPrompt: (opts) => {
      const cfg = typeof opts === 'string'
        ? { userInput: opts }
        : { userInput: (opts && (opts.quietPrompt || opts.userInput)) || '' };
      return runGeneration('generate', cfg);
    },
    callGenericPopup: (content, type, inputValue, options) => {
      if (typeof content !== 'string') {
        failHostDomEscape('SillyTavern.getContext().callGenericPopup(DOMNode)');
      }
      return callHost('callGenericPopup', {
        content,
        type: type === undefined ? 'text' : type,
        inputValue: inputValue === undefined ? '' : String(inputValue),
        options: options && typeof options === 'object' ? { okButton: options.okButton, cancelButton: options.cancelButton } : {},
      });
    },
  };

  Object.freeze(supportedContext);
  const rejectContextMutation = (op, prop) => {
    const targetPath = prop === undefined ? 'SillyTavern.getContext()' : 'SillyTavern.getContext().' + String(prop);
    const err = new TavernHelperSandboxViolationError(
      'Cannot mutate read-only SillyTavern.getContext() at "' + targetPath + '" (' + op + '). Use TavernHelper RPCs instead.',
      targetPath,
    );
    reportViolation(err.code, err.message, targetPath);
    throw err;
  };
  const contextProxy = new Proxy(supportedContext, {
    get(target, prop, receiver) {
      if (typeof prop === 'symbol' || prop === 'then' || prop === 'toJSON') {
        return undefined;
      }
      if (Object.prototype.hasOwnProperty.call(target, prop)) {
        return Reflect.get(target, prop, receiver);
      }
      const err = new UnsupportedContextMemberError(String(prop));
      reportViolation(err.code, err.message, 'SillyTavern.getContext().' + String(prop));
      throw err;
    },
    set(_t, prop) { rejectContextMutation('set', prop); return false; },
    deleteProperty(_t, prop) { rejectContextMutation('deleteProperty', prop); return false; },
    defineProperty(_t, prop) { rejectContextMutation('defineProperty', prop); return false; },
    setPrototypeOf() { rejectContextMutation('setPrototypeOf'); return false; },
  });

  window.TavernHelper = TavernHelper;
  window.TavernHelperSandboxViolationError = TavernHelperSandboxViolationError;
  window.UnsupportedContextMemberError = UnsupportedContextMemberError;
  window.SillyTavern = Object.freeze({ getContext: () => contextProxy });

  // Community card convenience aliases on window (same single TavernHelper bridge).
  for (const alias of [
    'getVariables', 'replaceVariables', 'insertOrAssignVariables', 'deleteVariable',
    'getLorebookNames', 'getCharLorebooks', 'getCurrentCharPrimaryLorebook',
    'getLorebookEntries', 'setLorebookEntries', 'createLorebookEntries', 'deleteLorebookEntries',
    'getChatMessages', 'setChatMessages', 'createChatMessages', 'deleteChatMessages', 'getLastMessageId',
    'getTavernRegexes', 'replaceTavernRegexes', 'formatAsTavernRegexedString',
    'eventOn', 'eventOnce', 'eventRemoveListener', 'eventEmit',
    'generate', 'generateRaw', 'stopGenerationById', 'stopAllGeneration', 'triggerSlash',
  ]) {
    if (!(alias in window)) {
      window[alias] = TavernHelper[alias];
    }
  }

  // rAF-throttled ResizeObserver + MutationObserver height reporting over MessagePort.
  let resizeFrame = 0;
  let lastHeight = 0;
  function measureHeight() {
    const b = document.body;
    const d = document.documentElement;
    return Math.ceil(Math.max(b ? b.scrollHeight : 0, b ? b.offsetHeight : 0, d ? d.scrollHeight : 0));
  }
  function scheduleResize() {
    if (resizeFrame) return;
    resizeFrame = requestAnimationFrame(() => {
      resizeFrame = 0;
      const next = measureHeight();
      if (next > 0 && next !== lastHeight) { lastHeight = next; postOnPort({ type: 'resize', height: next }); }
    });
  }
  window.addEventListener('DOMContentLoaded', () => {
    if (typeof ResizeObserver === 'function' && document.body) new ResizeObserver(scheduleResize).observe(document.body);
    if (typeof MutationObserver === 'function' && document.body) new MutationObserver(scheduleResize).observe(document.body, { childList: true, subtree: true, attributes: true });
    scheduleResize();
  });
  window.addEventListener('load', scheduleResize);
})();
</script>`;
}

/**
 * Builds the complete `srcdoc` HTML for a controlled floor iframe, injecting theme vars
 * and the `TavernHelper` + thin `SillyTavern.getContext()` prelude before any card scripts run.
 *
 * @param {{ html: string; sessionNonce: string; themeVars?: Record<string, string>; initialContext?: Record<string, unknown> }} params
 */
export function buildTavernHelperSrcdoc({ html, sessionNonce, themeVars = {}, initialContext = {} }) {
    const trimmed = String(html ?? '').trim();
    const headInjection = `${buildThemeStyleTag(themeVars)}\n${buildPreludeScript({ sessionNonce, initialContext })}`;
    if (DOCTYPE_RE.test(trimmed) || HTML_ROOT_RE.test(trimmed)) {
        if (HEAD_OPEN_RE.test(trimmed)) return trimmed.replace(HEAD_OPEN_RE, (m) => `${m}\n${headInjection}`);
        if (BODY_OPEN_RE.test(trimmed)) return trimmed.replace(BODY_OPEN_RE, (m) => `<head>${headInjection}</head>\n${m}`);
        return `${headInjection}\n${trimmed}`;
    }
    return `<!DOCTYPE html>\n<html>\n<head>\n<meta charset="utf-8">\n<meta name="viewport" content="width=device-width, initial-scale=1.0">\n${headInjection}\n</head>\n<body>\n${trimmed}\n</body>\n</html>`;
}
