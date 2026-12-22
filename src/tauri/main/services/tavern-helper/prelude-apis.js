// @ts-check

export const PRELUDE_APIS_BODY = `
  // ---------------- Script & Buttons Mirror ----------------
  const getScriptId = () => mirror.scriptMeta.scriptId || '';
  const getScriptName = () => mirror.scriptMeta.scriptName || '';
  const getButtonEvent = (name) => 'script_button:' + (mirror.scriptMeta.scriptId || 'global') + ':' + String(name);
  const eventOnButton = (name, fn) => eventOn(getButtonEvent(name), fn);
  const getScriptButtons = () => deepClone(mirror.scriptMeta.buttons || []);
  let confirmedButtons = null;
  let confirmedAllEnabledButtons = null;
  const pendingButtonOps = [];
  let buttonOpSeq = 0;

  function ensureConfirmedButtonsInit() {
    if (confirmedButtons === null) confirmedButtons = deepClone(mirror.scriptMeta.buttons || []);
    if (confirmedAllEnabledButtons === null) confirmedAllEnabledButtons = deepClone(mirror.scriptMeta.allEnabledButtons || {});
  }

  function applyButtonsToAllEnabledMap(baseMap, nextButtons) {
    const map = baseMap && typeof baseMap === 'object' ? deepClone(baseMap) : {};
    const sid = mirror.identity.scriptId || mirror.scriptMeta.scriptId || '';
    const skind = mirror.identity.scriptScopeKind || mirror.scriptMeta.scriptScopeKind || '';
    const sowner = mirror.identity.scriptOwnerId || mirror.scriptMeta.scriptOwnerId || '';
    if (sid) {
      const enabledNext = (Array.isArray(nextButtons) ? nextButtons : []).filter((b) => b && b.visible !== false);
      const compositeKey = encodeScriptInstanceKey(skind, sowner, sid);
      if (skind) map[compositeKey] = deepClone(enabledNext);
      const hasBareAlias = Object.prototype.hasOwnProperty.call(map, sid);
      const otherSameIdExists = Object.keys(map).some((k) => {
        if (k === compositeKey || k === sid || !k.startsWith('[')) return false;
        try { const parsed = JSON.parse(k); return Array.isArray(parsed) && parsed.length === 3 && parsed[2] === sid; } catch { return false; }
      });
      if ((hasBareAlias && !otherSameIdExists) || (!skind && !otherSameIdExists)) {
        map[sid] = deepClone(enabledNext);
      }
    }
    return map;
  }

  function recomputeButtonMirror() {
    ensureConfirmedButtonsInit();
    if (pendingButtonOps.length === 0) {
      mirror.scriptMeta.buttons = deepClone(confirmedButtons);
      mirror.scriptMeta.allEnabledButtons = deepClone(confirmedAllEnabledButtons);
      return;
    }
    const latest = pendingButtonOps[pendingButtonOps.length - 1];
    mirror.scriptMeta.buttons = deepClone(latest.nextButtons);
    mirror.scriptMeta.allEnabledButtons = applyButtonsToAllEnabledMap(confirmedAllEnabledButtons, latest.nextButtons);
  }

  mirror.onAuthoritativeButtonsSync = (sm) => {
    ensureConfirmedButtonsInit();
    if (Array.isArray(sm.buttons)) confirmedButtons = deepClone(sm.buttons);
    if (sm.allEnabledButtons && typeof sm.allEnabledButtons === 'object') confirmedAllEnabledButtons = deepClone(sm.allEnabledButtons);
    recomputeButtonMirror();
  };

  function replaceScriptButtons(buttons) {
    ensureConfirmedButtonsInit();
    const next = Array.isArray(buttons) ? deepClone(buttons) : [];
    const opId = ++buttonOpSeq;
    pendingButtonOps.push({ id: opId, nextButtons: deepClone(next) });
    recomputeButtonMirror();
    const sid = mirror.identity.scriptId || mirror.scriptMeta.scriptId || '';
    const p = callHost('replaceScriptButtons', { scriptId: sid, buttons: next }, true).then(
      (res) => {
        const idx = pendingButtonOps.findIndex((op) => op.id === opId);
        if (idx !== -1) pendingButtonOps.splice(idx, 1);
        const authoritative = Array.isArray(res)
          ? deepClone(res)
          : (res && typeof res === 'object' && Array.isArray(res.buttons) ? deepClone(res.buttons) : deepClone(next));
        confirmedButtons = authoritative;
        confirmedAllEnabledButtons = applyButtonsToAllEnabledMap(confirmedAllEnabledButtons, authoritative);
        recomputeButtonMirror();
      },
      (err) => {
        const idx = pendingButtonOps.findIndex((op) => op.id === opId);
        if (idx !== -1) pendingButtonOps.splice(idx, 1);
        recomputeButtonMirror();
        reportViolation('TAVERN_HELPER_WRITE_ROLLBACK', 'replaceScriptButtons failed: ' + String(err && err.message || err), 'replaceScriptButtons');
      },
    );
    inFlightWrites.add(p);
    p.finally(() => inFlightWrites.delete(p));
    return deepClone(next);
  }
  function updateScriptButtonsWith(updater) {
    if (typeof updater !== 'function') throw new TypeError('updateScriptButtonsWith requires an updater function');
    const draft = getScriptButtons();
    const res = updater(draft);
    if (res && typeof res.then === 'function') return res.then((next) => replaceScriptButtons(next === undefined ? draft : next));
    return replaceScriptButtons(res === undefined ? draft : res);
  }
  function appendInexistentScriptButtons(buttons) {
    const existing = getScriptButtons();
    const names = new Set(existing.map((b) => b && b.name));
    for (const btn of Array.isArray(buttons) ? buttons : []) {
      if (btn && btn.name && !names.has(btn.name)) {
        existing.push(deepClone(btn));
        names.add(btn.name);
      }
    }
    return replaceScriptButtons(existing);
  }
  const getAllEnabledScriptButtons = () => deepClone(mirror.scriptMeta.allEnabledButtons || {});

  // ---------------- Generation, Messages, Preset, Character ----------------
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

  function getLastMessageId() {
    if (mirror.lastMessageIdHydrated) return mirror.lastMessageId;
    return callHost('getLastMessageId').then((id) => {
      if (typeof id === 'number') { mirror.lastMessageId = id; mirror.lastMessageIdHydrated = true; }
      return id;
    });
  }
  const getCurrentMessageId = () => (mirror.messageIdHydrated ? mirror.messageId : mirror.lastMessageId);
  const getMessageId = getCurrentMessageId;

  const getPreset = (name) => callHost('getPreset', { presetName: name });
  const replacePreset = (preset, name) => callHost('replacePreset', { preset, presetName: name }, true, { contextEpoch: mirror.contextEpoch });
  async function updatePresetWith(updater, name) {
    const epoch = mirror.contextEpoch;
    const current = await getPreset(name);
    const draft = deepClone(current || {});
    const next = await updater(draft);
    return callHost('replacePreset', { preset: next === undefined ? draft : next, presetName: name }, true, { contextEpoch: epoch });
  }

  const getCharacter = (name) => callHost('getCharacter', { characterName: name });
  const replaceCharacter = (character, name) => callHost('replaceCharacter', { character, characterName: name }, true, { contextEpoch: mirror.contextEpoch });
  async function updateCharacterWith(updater, name) {
    const epoch = mirror.contextEpoch;
    const current = await getCharacter(name);
    const draft = deepClone(current || {});
    const next = await updater(draft);
    return callHost('replaceCharacter', { character: next === undefined ? draft : next, characterName: name }, true, { contextEpoch: epoch });
  }
  const getCharAvatarPath = (name) => {
    const target = typeof name === 'string' && name && name !== 'current'
      ? name
      : (mirror.identity.characterId || mirror.identity.characterName || ctxState.name2);
    return target ? '/characters/' + encodeURIComponent(String(target)) : '';
  };

  function resolveRegexCharacterOpt(opts) {
    const out = opts && typeof opts === 'object' ? Object.assign({}, opts) : {};
    const reqChar = typeof out.character === 'string'
      ? out.character.trim()
      : (typeof out.characterName === 'string' ? out.characterName.trim() : '');
    if (!reqChar || reqChar === 'current') {
      const stem = mirror.identity.characterId || mirror.identity.characterName || '';
      if (stem && (out.scope === 'scoped' || out.scope === 'character' || out.character === 'current' || out.characterName === 'current')) {
        out.characterId = stem;
      }
    }
    return out;
  }

  async function updateTavernRegexesWith(updater, opts) {
    const epoch = mirror.contextEpoch;
    const query = resolveRegexCharacterOpt(opts);
    const current = await callHost('getTavernRegexes', { query });
    const draft = deepClone(current || []);
    const next = await updater(draft);
    const payload = { regexes: next === undefined ? draft : next, scope: (query && query.scope) || 'global' };
    if (query.characterId) payload.characterId = query.characterId;
    return callHost('replaceTavernRegexes', payload, true, { contextEpoch: epoch });
  }

  // ---------------- Host Toast, Popup, Declarative Overlay & Audio ----------------
  const toastr = Object.freeze({
    info: (message, title, options) => { postOnPort({ type: 'toast', level: 'info', message: String(message ?? ''), title: title ? String(title) : '', options: options || {} }); },
    success: (message, title, options) => { postOnPort({ type: 'toast', level: 'success', message: String(message ?? ''), title: title ? String(title) : '', options: options || {} }); },
    warning: (message, title, options) => { postOnPort({ type: 'toast', level: 'warning', message: String(message ?? ''), title: title ? String(title) : '', options: options || {} }); },
    error: (message, title, options) => { postOnPort({ type: 'toast', level: 'error', message: String(message ?? ''), title: title ? String(title) : '', options: options || {} }); },
    clear: () => { postOnPort({ type: 'toast', level: 'clear' }); },
    remove: () => { postOnPort({ type: 'toast', level: 'clear' }); },
  });

  function callGenericPopup(content, type, inputValue, options) {
    if (CFG.trustTier === 'trusted') return window.parent.SillyTavern.getContext().callGenericPopup(...arguments);
    if (typeof content !== 'string') {
      failHostDomEscape('callGenericPopup(DOMNode)');
    }
    return callHost('callGenericPopup', {
      content,
      type: type === undefined ? 'text' : type,
      inputValue: inputValue === undefined ? '' : String(inputValue),
      options: options && typeof options === 'object' ? { okButton: options.okButton, cancelButton: options.cancelButton } : {},
    });
  }

  const requestOverlaySlot = (options) => callHost('requestOverlaySlot', { options: options && typeof options === 'object' ? options : { mode: 'floating' } });
  const closeOverlaySlot = () => callHost('closeOverlaySlot', {});
  const playAudio = (options) => callHost('playAudio', { options: typeof options === 'string' ? { url: options } : (options || {}) });
  const stopAudio = (id) => callHost('stopAudio', { id: id || null });

  function failHostDomEscape(operation) {
    const err = new TavernHelperSandboxViolationError(
      'Direct host DOM mutation via "' + operation + '" is forbidden in isolated floor sandbox.',
      operation,
    );
    reportViolation(err.code, err.message, operation);
    throw err;
  }

  const substitudeMacros = (text) => callHost('substituteParams', { text: String(text) });

  const TavernHelper = Object.freeze({
    TavernHelperSandboxViolationError,
    UnsupportedContextMemberError,
    events: CFG.events,
    tavern_events: CFG.tavernEvents,
    iframe_events: CFG.iframeEvents,
    getTavernHelperVersion: () => '4.11.3-tauritavern',
    getTavernVersion: () => '2.5.1-tauritavern',
    getIframeName: () => CFG.iframeName,
    // Variables
    getVariables,
    getAllVariables,
    replaceVariables,
    updateVariablesWith,
    insertOrAssignVariables,
    insertVariables,
    deleteVariable,
    flushVariables,
    // Worldbook (v4 + legacy v3 aliases)
    getWorldbookNames,
    getLorebookNames: getWorldbookNames,
    getLorebooks: getWorldbookNames,
    getGlobalWorldbookNames,
    rebindGlobalWorldbooks,
    getCharWorldbookNames,
    getCharLorebooks: getCharWorldbookNames,
    rebindCharWorldbooks,
    setCurrentCharLorebooks: (wb) => rebindCharWorldbooks('current', wb),
    getCurrentCharPrimaryLorebook: () => {
      if (mirror.worldbooks.hydrated) return mirror.worldbooks.charBooks.primary;
      return callHost('getCurrentCharPrimaryLorebook');
    },
    getChatWorldbookName,
    getChatLorebook: getChatWorldbookName,
    rebindChatWorldbook,
    setChatLorebook: (name) => rebindChatWorldbook('current', name),
    getOrCreateChatWorldbook,
    getOrCreateChatLorebook: (name) => getOrCreateChatWorldbook('current', name),
    createWorldbook,
    createLorebook: createWorldbook,
    createOrReplaceWorldbook,
    deleteWorldbook,
    deleteLorebook: deleteWorldbook,
    getWorldbook,
    getLorebookEntries: getWorldbook,
    replaceWorldbook,
    replaceLorebookEntries: replaceWorldbook,
    updateWorldbookWith,
    updateLorebookEntriesWith: updateWorldbookWith,
    setLorebookEntries: (book, entries) => callHost('setLorebookEntries', { book: String(book), entries }, true),
    createWorldbookEntries,
    createLorebookEntries: createWorldbookEntries,
    deleteWorldbookEntries,
    deleteLorebookEntries: deleteWorldbookEntries,
    // Scripts & Buttons
    getScriptId,
    getScriptName,
    getButtonEvent,
    eventOnButton,
    getScriptButtons,
    replaceScriptButtons,
    updateScriptButtonsWith,
    appendInexistentScriptButtons,
    getAllEnabledScriptButtons,
    getScriptTrees: (option) => callHost('getScriptTrees', { option: option || {} }),
    replaceScriptTrees: (trees, option) => callHost('replaceScriptTrees', { trees, option: option || {} }, true),
    // Chat Messages & Character
    getChatMessages: (range, opts) => callHost('getChatMessages', { range: range === undefined ? 'all' : String(range), options: opts || {} }),
    setChatMessages: (messages) => callHost('setChatMessages', { messages }, true, { contextEpoch: mirror.contextEpoch }),
    createChatMessages: (messages) => callHost('createChatMessages', { messages }, true, { contextEpoch: mirror.contextEpoch }),
    deleteChatMessages: (ids) => callHost('deleteChatMessages', { ids }, true, { contextEpoch: mirror.contextEpoch }),
    getLastMessageId,
    getMessageId,
    getCurrentMessageId,
    getCharacter,
    replaceCharacter,
    updateCharacterWith,
    getCharAvatarPath,
    // Preset & Regex
    getPreset,
    replacePreset,
    updatePresetWith,
    getTavernRegexes: (opts) => callHost('getTavernRegexes', { query: resolveRegexCharacterOpt(opts) }),
    replaceTavernRegexes: (regexes, opts) => {
      const q = resolveRegexCharacterOpt(opts);
      const payload = { regexes, scope: (q && q.scope) || 'global' };
      if (q.characterId) payload.characterId = q.characterId;
      return callHost('replaceTavernRegexes', payload, true, { contextEpoch: mirror.contextEpoch });
    },
    updateTavernRegexesWith,
    formatAsTavernRegexedString: (text, placement, opts) => callHost('formatAsTavernRegexedString', {
      request: Object.assign({ text: String(text), placement: Number(placement) }, resolveRegexCharacterOpt(opts)),
    }),
    isCharacterTavernRegexesEnabled: () => Boolean(mirror.characterRegexesEnabled),
    // Events
    eventOn,
    eventOnce,
    eventMakeFirst,
    eventMakeLast,
    eventRemoveListener,
    eventClearEvent,
    eventClearListener,
    eventClearAll,
    eventEmit,
    eventEmitAndWait,
    // Generation & Slash & Macros
    generate: (config) => runGeneration('generate', config),
    generateRaw: (config) => runGeneration('generateRaw', config),
    stopGenerationById: (generationId) => callHost('stopGenerationById', { generationId: String(generationId) }),
    stopAllGeneration: () => callHost('stopAllGeneration'),
    triggerSlash: (command) => callHost('triggerSlash', { command: String(command) }, true, { contextEpoch: mirror.contextEpoch }),
    substitudeMacros,
    substituteMacros: substitudeMacros,
    // Declarative Host Slots & Audio
    callGenericPopup,
    requestOverlaySlot,
    closeOverlaySlot,
    playAudio,
    stopAudio,
    // Explicit DOM Escape Traps
    injectDom: () => failHostDomEscape('TavernHelper.injectDom'),
    getParentDocument: () => CFG.trustTier === 'trusted' ? window.parent.document : failHostDomEscape('TavernHelper.getParentDocument'),
  });

  const eventSource = Object.freeze({
    on: eventOn,
    once: eventOnce,
    makeFirst: eventMakeFirst,
    makeLast: eventMakeLast,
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
    event_types: CFG.tavernEvents,
    substituteParams: substitudeMacros,
    saveChat: () => callHost('saveChat', {}, true),
    saveMetadata: () => callHost('saveMetadata', {}, true),
    generateQuietPrompt: (opts) => {
      const cfg = typeof opts === 'string'
        ? { userInput: opts }
        : { userInput: (opts && (opts.quietPrompt || opts.userInput)) || '' };
      return runGeneration('generate', cfg);
    },
    callGenericPopup,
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
  window.tavern_events = CFG.tavernEvents;
  window.iframe_events = CFG.iframeEvents;
  window.toastr = toastr;

  // Community card & background script convenience aliases on window.
  for (const alias of [
    'getVariables', 'getAllVariables', 'replaceVariables', 'updateVariablesWith',
    'insertOrAssignVariables', 'insertVariables', 'deleteVariable', 'flushVariables',
    'getWorldbookNames', 'getLorebookNames', 'getLorebooks',
    'getGlobalWorldbookNames', 'rebindGlobalWorldbooks',
    'getCharWorldbookNames', 'getCharLorebooks', 'rebindCharWorldbooks', 'setCurrentCharLorebooks',
    'getCurrentCharPrimaryLorebook', 'getChatWorldbookName', 'getChatLorebook',
    'rebindChatWorldbook', 'setChatLorebook', 'getOrCreateChatWorldbook', 'getOrCreateChatLorebook',
    'createWorldbook', 'createLorebook', 'createOrReplaceWorldbook', 'deleteWorldbook', 'deleteLorebook',
    'getWorldbook', 'getLorebookEntries', 'replaceWorldbook', 'replaceLorebookEntries',
    'updateWorldbookWith', 'updateLorebookEntriesWith', 'setLorebookEntries',
    'createWorldbookEntries', 'createLorebookEntries', 'deleteWorldbookEntries', 'deleteLorebookEntries',
    'getScriptId', 'getScriptName', 'getButtonEvent', 'eventOnButton',
    'getScriptButtons', 'replaceScriptButtons', 'updateScriptButtonsWith',
    'appendInexistentScriptButtons', 'getAllEnabledScriptButtons', 'getScriptTrees', 'replaceScriptTrees',
    'getChatMessages', 'setChatMessages', 'createChatMessages', 'deleteChatMessages',
    'getLastMessageId', 'getMessageId', 'getCurrentMessageId',
    'getCharacter', 'replaceCharacter', 'updateCharacterWith', 'getCharAvatarPath',
    'getPreset', 'replacePreset', 'updatePresetWith',
    'getTavernRegexes', 'replaceTavernRegexes', 'updateTavernRegexesWith',
    'formatAsTavernRegexedString', 'isCharacterTavernRegexesEnabled',
    'eventOn', 'eventOnce', 'eventMakeFirst', 'eventMakeLast', 'eventRemoveListener',
    'eventClearEvent', 'eventClearListener', 'eventClearAll', 'eventEmit', 'eventEmitAndWait',
    'generate', 'generateRaw', 'stopGenerationById', 'stopAllGeneration', 'triggerSlash',
    'substitudeMacros', 'substituteMacros',
    'callGenericPopup', 'requestOverlaySlot', 'closeOverlaySlot', 'playAudio', 'stopAudio',
    'getIframeName', 'getTavernHelperVersion', 'getTavernVersion',
  ]) {
    if (!(alias in window)) {
      window[alias] = TavernHelper[alias];
    }
  }

  // rAF-throttled ResizeObserver + MutationObserver height reporting over MessagePort.
  let resizeFrame = 0;
  let lastHeight = 0;
  function measureHeight() {
    if (typeof document === 'undefined') return 0;
    const b = document.body;
    const d = document.documentElement;
    return Math.ceil(Math.max(b ? b.scrollHeight : 0, b ? b.offsetHeight : 0, d ? d.scrollHeight : 0));
  }
  function scheduleResize() {
    if (resizeFrame || typeof requestAnimationFrame !== 'function') return;
    resizeFrame = requestAnimationFrame(() => {
      resizeFrame = 0;
      const next = measureHeight();
      if (next > 0 && next !== lastHeight) { lastHeight = next; postOnPort({ type: 'resize', height: next }); }
    });
  }
  if (typeof window.addEventListener === 'function') {
    window.addEventListener('DOMContentLoaded', () => {
      if (typeof ResizeObserver === 'function' && document.body) new ResizeObserver(scheduleResize).observe(document.body);
      if (typeof MutationObserver === 'function' && document.body) new MutationObserver(scheduleResize).observe(document.body, { childList: true, subtree: true, attributes: true });
      scheduleResize();
    });
    window.addEventListener('load', scheduleResize);
  }
`;
