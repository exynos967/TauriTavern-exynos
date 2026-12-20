// @ts-check

export const PRELUDE_MIRROR_BODY = `
  // ---------------- Local Sync Mirror (Scoped Identity + Revisioned Base + Pending Queue Replay) ----------------
  let nextOpId = 1;
  let lastSnapshotRev = -1;
  let chatSwitchResetArmed = false;
  let scriptIdentityBound = false;
  const pendingScopeHydration = { presetVars: false, characterVars: false, charBooks: false };
  const scopeStates = new Map();
  const encodeScriptInstanceKey = (scopeKind, ownerId, id) => JSON.stringify([String(scopeKind || ''), String(ownerId || ''), String(id || '')]);
  const STRICT_INT_RE = /^-?\\d+$/;
  function parseStrictInt(raw) {
    if (typeof raw === 'number') return Number.isSafeInteger(raw) ? raw : NaN;
    if (typeof raw === 'string' && STRICT_INT_RE.test(raw)) { const n = Number(raw); return Number.isSafeInteger(n) ? n : NaN; }
    return NaN;
  }

  function emptyIdentity() {
    return { chatKey: '', chatId: '', chatRef: null, presetName: '', characterId: '', characterName: '', scriptScopeKind: '', scriptOwnerId: '', scriptId: '', extensionId: '', swipeId: 0, swipeIdHydrated: false, latestSwipeId: 0, latestSwipeIdHydrated: false };
  }

  const mirror = {
    contextEpoch: typeof CFG.contextEpoch === 'number' && Number.isFinite(CFG.contextEpoch) ? CFG.contextEpoch : 0,
    hydratedScopes: new Set(), identity: emptyIdentity(),
    worldbooks: { hydrated: false, names: [], globalNames: [], charBooks: { primary: null, additional: [] }, chatBookName: null },
    scriptMeta: { hydrated: false, scriptScopeKind: '', scriptOwnerId: '', scriptId: '', scriptName: '', buttons: [], allEnabledButtons: {} },
    messageIdHydrated: false, messageId: -1, lastMessageIdHydrated: false, lastMessageId: -1, latestSwipeId: 0,
    messagesHydrated: false, messages: null, characterRegexesEnabled: false, chatSummary: {},
    getScopeRevision: (scopeKey) => getScopeRevision(scopeKey),
    applyAuthoritativeScopeUpdate: (msg) => applyAuthoritativeScopeUpdate(msg),
  };

  function clearScopes(scopes) {
    for (const [k, st] of Array.from(scopeStates.entries())) if (scopes.has(st.scope)) { scopeStates.delete(k); mirror.hydratedScopes.delete(k); }
  }

  function replaceScopeIdentity(src, opts) {
    const prevPreset = mirror.identity.presetName || '', prevChar = mirror.identity.characterId || mirror.identity.characterName || '';
    const prevScriptKind = mirror.identity.scriptScopeKind, prevScriptOwner = mirror.identity.scriptOwnerId, prevScriptId = mirror.identity.scriptId;
    const incomingPreset = typeof src.presetName === 'string' ? src.presetName.trim() : '', incomingChar = deriveSandboxCharKey(src);
    const realChatChanged = isRealChatSwitch(mirror.identity, src);
    const forceReset = Boolean(opts && opts.reset) && realChatChanged;
    const isSameChat = !realChatChanged;
    const prevMsg = isSameChat ? [mirror.messageId, mirror.messageIdHydrated, mirror.identity.swipeId, mirror.identity.swipeIdHydrated, mirror.lastMessageId, mirror.lastMessageIdHydrated, mirror.identity.latestSwipeId, mirror.identity.latestSwipeIdHydrated, mirror.messages, mirror.messagesHydrated] : null;
    if (forceReset) {
      resetMirrorScopes();
      chatSwitchResetArmed = true;
      pendingScopeHydration.presetVars = Boolean(incomingPreset);
      pendingScopeHydration.characterVars = Boolean(incomingChar);
      pendingScopeHydration.charBooks = Boolean(incomingChar);
    } else {
      const stale = new Set();
      if (!isSameChat) {
        stale.add('chat'); stale.add('message'); lastSnapshotRev = -1; chatSwitchResetArmed = true; ctxState.chatId = '';
        ctxState.chat = freezeReadonlySnapshot([], 'SillyTavern.getContext().chat');
        ctxState.chatMetadata = freezeReadonlySnapshot({}, 'SillyTavern.getContext().chatMetadata');
        pendingScopeHydration.presetVars = Boolean(incomingPreset);
        pendingScopeHydration.characterVars = Boolean(incomingChar);
        pendingScopeHydration.charBooks = Boolean(incomingChar);
      }
      if (incomingPreset !== prevPreset) { stale.add('preset'); pendingScopeHydration.presetVars = Boolean(incomingPreset); }
      if (incomingChar !== prevChar) {
        stale.add('character');
        mirror.worldbooks.charBooks = { primary: null, additional: [] };
        mirror.characterRegexesEnabled = false;
        pendingScopeHydration.characterVars = Boolean(incomingChar);
        pendingScopeHydration.charBooks = Boolean(incomingChar);
      }
      if (stale.size > 0) clearScopes(stale);
    }
    mirror.identity = emptyIdentity();
    mirror.identity.scriptScopeKind = prevScriptKind; mirror.identity.scriptOwnerId = prevScriptOwner; mirror.identity.scriptId = prevScriptId;
    if (prevMsg) {
      [mirror.messageId, mirror.messageIdHydrated, mirror.identity.swipeId, mirror.identity.swipeIdHydrated, mirror.lastMessageId, mirror.lastMessageIdHydrated, mirror.identity.latestSwipeId, mirror.identity.latestSwipeIdHydrated, mirror.messages, mirror.messagesHydrated] = prevMsg;
      mirror.latestSwipeId = mirror.identity.latestSwipeId;
    } else {
      mirror.messageId = -1; mirror.messageIdHydrated = false;
      mirror.lastMessageId = -1; mirror.lastMessageIdHydrated = false; mirror.latestSwipeId = 0;
      mirror.messages = null; mirror.messagesHydrated = false;
    }
    applyScopeIdentity(src, { allowScriptIdentity: false });
    const activeChat = scopeStates.get(scopeMirrorKey({ scope: 'chat' }));
    ctxState.variables = freezeReadonlySnapshot(activeChat ? activeChat.visibleVars : {}, 'SillyTavern.getContext().variables');
  }

  function applyScopeIdentity(src, opts) {
    if (!src || typeof src !== 'object') return;
    const allowScriptIdentity = Boolean(opts && opts.allowScriptIdentity) && !scriptIdentityBound;
    const directChatKey = deriveDirectChatKey(src);
    const normRef = normalizeChatRef(src.chatRef || src.chat_ref);
    if (directChatKey) mirror.identity.chatKey = directChatKey;
    else if (!mirror.identity.chatKey && normRef && normRef.valid) mirror.identity.chatKey = normRef.chatKey;
    else if (!mirror.identity.chatKey && typeof src.chatId === 'string' && src.chatId.trim()) mirror.identity.chatKey = src.chatId.trim();
    if (normRef && normRef.valid) {
      mirror.identity.chatRef = normRef.kind === 'group'
        ? { kind: 'group', chatId: normRef.chatId }
        : { kind: 'character', characterId: normRef.characterId, fileName: normRef.chatId };
    }
    const refChatId = normRef && normRef.valid ? normRef.chatId : '';
    if (typeof src.chatId === 'string' && src.chatId.trim()) mirror.identity.chatId = src.chatId.trim();
    else if (!mirror.identity.chatId && refChatId) mirror.identity.chatId = refChatId;
    if (typeof src.presetName === 'string') mirror.identity.presetName = src.presetName.trim();
    const refCharId = normRef && normRef.valid && normRef.kind === 'character' ? normRef.characterId : '';
    if (typeof src.characterStorageId === 'string' && src.characterStorageId.trim()) mirror.identity.characterId = src.characterStorageId.trim();
    else if (typeof src.characterId === 'string' && src.characterId.trim()) mirror.identity.characterId = src.characterId.trim();
    else if (refCharId) mirror.identity.characterId = refCharId;
    if (typeof src.characterName === 'string' && src.characterName.trim()) mirror.identity.characterName = src.characterName.trim();
    else if (!mirror.identity.characterName && typeof src.name2 === 'string' && src.name2.trim()) mirror.identity.characterName = src.name2.trim();
    if (typeof src.messageId === 'number' && Number.isInteger(src.messageId)) { mirror.messageId = src.messageId; mirror.messageIdHydrated = true; }
    if (typeof src.swipeId === 'number' && Number.isInteger(src.swipeId) && src.swipeId >= 0) { mirror.identity.swipeId = src.swipeId; mirror.identity.swipeIdHydrated = true; }
    const hasEmptySrcChat = (Array.isArray(src.messages) && src.messages.length === 0) || (Array.isArray(src.chat) && src.chat.length === 0);
    const srcChat = hasEmptySrcChat ? [] : (Array.isArray(src.chat) ? src.chat : (Array.isArray(src.messages) ? src.messages : null));
    if (srcChat) { mirror.messages = srcChat; mirror.messagesHydrated = true; }
    if (hasEmptySrcChat) { mirror.lastMessageId = -1; mirror.lastMessageIdHydrated = true; }
    else if (typeof src.lastMessageId === 'number' && Number.isInteger(src.lastMessageId)) { mirror.lastMessageId = src.lastMessageId; mirror.lastMessageIdHydrated = true; }
    else if (srcChat) { mirror.lastMessageId = srcChat.length - 1; mirror.lastMessageIdHydrated = true; }
    if (typeof src.latestSwipeId === 'number' && Number.isInteger(src.latestSwipeId) && src.latestSwipeId >= 0) { mirror.identity.latestSwipeId = src.latestSwipeId; mirror.identity.latestSwipeIdHydrated = true; mirror.latestSwipeId = src.latestSwipeId; }
    if (allowScriptIdentity) {
      if (typeof src.scriptScopeKind === 'string') { mirror.identity.scriptScopeKind = src.scriptScopeKind.trim(); mirror.scriptMeta.scriptScopeKind = mirror.identity.scriptScopeKind; }
      if (typeof src.scriptOwnerId === 'string') { mirror.identity.scriptOwnerId = src.scriptOwnerId.trim(); mirror.scriptMeta.scriptOwnerId = mirror.identity.scriptOwnerId; }
      if (typeof src.scriptId === 'string' && src.scriptId.trim()) { mirror.identity.scriptId = src.scriptId.trim(); mirror.scriptMeta.scriptId = mirror.identity.scriptId; }
    }
    if (typeof src.extensionId === 'string' && src.extensionId.trim()) mirror.identity.extensionId = src.extensionId.trim();
  }

  function readMessageSwipeId(chat, idx) {
    if (!Array.isArray(chat) || idx < 0 || idx >= chat.length) return undefined;
    const msg = chat[idx]; if (!msg || typeof msg !== 'object') return undefined;
    const raw = msg.swipeId !== undefined ? msg.swipeId : msg.swipe_id;
    return typeof raw === 'number' && Number.isInteger(raw) && raw >= 0 ? raw : undefined;
  }
  function resolveMessageTarget(opt) {
    const isConfirmedEmpty = (mirror.messagesHydrated && Array.isArray(mirror.messages) && mirror.messages.length === 0)
      || (Array.isArray(mirror.messages) && mirror.messages.length === 0 && mirror.lastMessageIdHydrated) || (mirror.lastMessageIdHydrated && mirror.lastMessageId < 0);
    const chatArr = isConfirmedEmpty ? [] : (mirror.messagesHydrated && Array.isArray(mirror.messages) ? mirror.messages : (Array.isArray(ctxState.chat) && ctxState.chat.length > 0 ? ctxState.chat : null));
    const hasLastId = isConfirmedEmpty || mirror.lastMessageIdHydrated || mirror.messagesHydrated || Boolean(chatArr && chatArr.length > 0);
    const lastId = isConfirmedEmpty ? -1 : (mirror.lastMessageIdHydrated ? mirror.lastMessageId : (chatArr ? chatArr.length - 1 : -1));
    const rawMsg = opt ? (opt.messageId !== undefined ? opt.messageId : opt.message_id) : undefined;
    let resolvedMsgId;
    if (rawMsg === undefined || rawMsg === null) {
      if (!isConfirmedEmpty && mirror.messageIdHydrated && Number.isInteger(mirror.messageId) && mirror.messageId >= 0) resolvedMsgId = mirror.messageId;
      else if (hasLastId && lastId >= 0) resolvedMsgId = lastId;
      else resolvedMsgId = 'latest';
    } else if (rawMsg === 'latest') {
      resolvedMsgId = hasLastId && lastId >= 0 ? lastId : 'latest';
    } else {
      const n = parseStrictInt(rawMsg);
      if (!Number.isInteger(n) || isConfirmedEmpty) throw new RangeError('Message index out of bounds: ' + rawMsg);
      if (hasLastId) { const computed = n < 0 ? lastId + 1 + n : n; if (computed < 0 || computed > lastId) throw new RangeError('Message index out of bounds: ' + rawMsg); resolvedMsgId = computed; }
      else resolvedMsgId = n;
    }
    const msg = typeof resolvedMsgId === 'number' && chatArr && resolvedMsgId >= 0 && resolvedMsgId < chatArr.length ? chatArr[resolvedMsgId] : null;
    const msgSwipe = typeof resolvedMsgId === 'number' ? readMessageSwipeId(chatArr, resolvedMsgId) : undefined;
    const activeSwipe = msgSwipe !== undefined ? msgSwipe
      : (((hasLastId && resolvedMsgId === lastId) || resolvedMsgId === 'latest') && mirror.identity.latestSwipeIdHydrated
          ? Number(mirror.identity.latestSwipeId) : (hasLastId && resolvedMsgId === lastId ? Number(mirror.latestSwipeId || 0) : 0));
    const validSwipes = msg && Array.isArray(msg.swipes) && msg.swipes.length > 0 ? Math.max(msg.swipes.length, activeSwipe + 1) : (activeSwipe + 1);
    const rawSwipe = opt ? (opt.swipeId !== undefined ? opt.swipeId : opt.swipe_id) : undefined, hasExplicitSwipe = rawSwipe !== undefined && rawSwipe !== null;
    const sameAsCtx = !isConfirmedEmpty && mirror.messageIdHydrated && typeof resolvedMsgId === 'number' && resolvedMsgId === mirror.messageId;
    let resolvedSwipeId;
    if (hasExplicitSwipe) {
      const sw = parseStrictInt(rawSwipe);
      if (!Number.isInteger(sw) || sw < 0 || isConfirmedEmpty || (msg && sw >= validSwipes)) throw new RangeError('Swipe index out of bounds: ' + rawSwipe);
      resolvedSwipeId = sw;
    } else if (sameAsCtx && mirror.identity.swipeIdHydrated) resolvedSwipeId = Number(mirror.identity.swipeId);
    else resolvedSwipeId = activeSwipe;
    return { lastId, hasLastId, resolvedMsgId, resolvedSwipeId, activeSwipe };
  }
  function scopeMirrorKey(opt) {
    const o = opt && typeof opt === 'object' ? opt : { scope: 'chat' };
    switch (o.scope) {
      case 'global': return 'global';
      case 'preset': return 'preset:' + (mirror.identity.presetName || '');
      case 'character': return 'character:' + (mirror.identity.characterId || mirror.identity.characterName || '');
      case 'message': { const target = resolveMessageTarget(o); return 'message:' + (mirror.identity.chatKey || '') + ':' + target.resolvedMsgId + ':' + target.resolvedSwipeId; }
      case 'script': {
        const kind = o.scriptScopeKind !== undefined ? String(o.scriptScopeKind || '') : (mirror.identity.scriptScopeKind || mirror.scriptMeta.scriptScopeKind || '');
        const owner = o.scriptOwnerId !== undefined ? String(o.scriptOwnerId || '') : (mirror.identity.scriptOwnerId || mirror.scriptMeta.scriptOwnerId || '');
        const id = o.scriptId !== undefined ? String(o.scriptId || '') : (mirror.identity.scriptId || mirror.scriptMeta.scriptId || '');
        return 'script:' + encodeScriptInstanceKey(kind, owner, id);
      }
      case 'extension': return 'extension:' + (o.extensionId !== undefined ? String(o.extensionId || '') : (mirror.identity.extensionId || ''));
      default: {
        const chatKey = mirror.identity.chatKey || '', rawMsg = o.messageId !== undefined ? o.messageId : o.message_id;
        const hasExplicitMsg = rawMsg !== undefined && rawMsg !== null, hasExplicitSwipe = (o.swipeId !== undefined && o.swipeId !== null) || (o.swipe_id !== undefined && o.swipe_id !== null);
        if (hasExplicitMsg || hasExplicitSwipe || (mirror.messageIdHydrated && mirror.messageId >= 0)) {
          const t = resolveMessageTarget(o);
          const isLiveTail = t.hasLastId ? (typeof t.resolvedMsgId === 'number' && t.resolvedMsgId === t.lastId && t.resolvedSwipeId === t.activeSwipe) : ((!hasExplicitMsg || rawMsg === 'latest') && t.resolvedSwipeId === t.activeSwipe);
          if (!isLiveTail) return 'chat:' + chatKey + ':floor:' + t.resolvedMsgId + ':' + t.resolvedSwipeId;
        }
        return 'chat:' + chatKey;
      }
    }
  }
  function inferScopeFromKey(scopeKey) {
    if (scopeKey === 'global') return 'global';
    const idx = scopeKey.indexOf(':'), p = idx === -1 ? scopeKey : scopeKey.slice(0, idx);
    return (p === 'preset' || p === 'character' || p === 'chat' || p === 'message' || p === 'script' || p === 'extension') ? p : 'chat';
  }
  function getOrCreateScopeState(scope, scopeKey) {
    let state = scopeStates.get(scopeKey);
    if (!state) { state = { scope, scopeKey, baseVars: {}, baseRevision: 0, versionSeq: 0, pendingOps: [], visibleVars: {} }; scopeStates.set(scopeKey, state); }
    return state;
  }
  function recomputeScopeVisible(state) {
    let draft = deepClone(state.baseVars);
    for (let i = 0; i < state.pendingOps.length; i += 1) { const next = state.pendingOps[i].apply(draft); if (isPlainObj(next)) draft = next; }
    state.visibleVars = draft;
    if (state.scope === 'chat' && state.scopeKey === scopeMirrorKey({ scope: 'chat' })) ctxState.variables = freezeReadonlySnapshot(draft, 'SillyTavern.getContext().variables');
    return draft;
  }
  const hasHydratedScope = (scopeKey) => scopeStates.has(scopeKey);
  const getScopeRevision = (scopeKey) => { const s = scopeStates.get(scopeKey); return s ? s.baseRevision : 0; };
  const getScopeVersionSeq = (scopeKey) => { const s = scopeStates.get(scopeKey); return s ? s.versionSeq : 0; };
  const readScopeVisibleVars = (scopeKey) => { const s = scopeStates.get(scopeKey); return s ? s.visibleVars : {}; };
  const readMirrorVars = (opt) => readScopeVisibleVars(scopeMirrorKey(opt));

  function resetMirrorScopes() {
    clearScopes(new Set(['chat', 'message', 'character', 'preset']));
    lastSnapshotRev = -1; mirror.lastMessageId = -1; mirror.lastMessageIdHydrated = false; mirror.messages = null; mirror.messagesHydrated = false;
    mirror.latestSwipeId = 0; mirror.identity.latestSwipeId = 0; mirror.identity.latestSwipeIdHydrated = false; mirror.characterRegexesEnabled = false;
    mirror.worldbooks = { hydrated: false, names: [], globalNames: [], charBooks: { primary: null, additional: [] }, chatBookName: null };
    mirror.chatSummary = {};
    ctxState.chat = freezeReadonlySnapshot([], 'SillyTavern.getContext().chat'); ctxState.chatId = ''; ctxState.characterId = null; ctxState.groupId = null; ctxState.name2 = '';
    ctxState.chatMetadata = freezeReadonlySnapshot({}, 'SillyTavern.getContext().chatMetadata'); ctxState.characters = freezeReadonlySnapshot([], 'SillyTavern.getContext().characters');
    ctxState.variables = freezeReadonlySnapshot({}, 'SillyTavern.getContext().variables');
  }

  function applyAuthoritativeScopeData(scope, scopeKey, vars, revision, opts) {
    if (!scopeKey || !isPlainObj(vars)) return false;
    const isSnapshot = Boolean(opts && opts.isSnapshot);
    const existing = scopeStates.get(scopeKey);
    if (existing) {
      if (typeof revision === 'number') { if (isSnapshot ? revision <= existing.baseRevision : revision < existing.baseRevision) return false; }
      else if (existing.baseRevision > 0 || isSnapshot) return false;
    }
    const state = existing || getOrCreateScopeState(scope, scopeKey);
    if (typeof revision === 'number' && revision >= state.baseRevision) state.baseRevision = revision;
    state.baseVars = deepClone(vars); state.versionSeq += 1;
    mirror.hydratedScopes.add(scopeKey);
    recomputeScopeVisible(state);
    return true;
  }

  function enqueueOptimisticOp(scope, scopeKey, applyFn) {
    const state = getOrCreateScopeState(scope, scopeKey);
    const opId = nextOpId++; const queuedAtBaseRev = state.baseRevision;
    state.pendingOps.push({ opId, apply: applyFn }); state.versionSeq += 1;
    mirror.hydratedScopes.add(scopeKey); recomputeScopeVisible(state);
    return { opId, queuedAtBaseRev };
  }

  function updateOptimisticOp(scopeKey, opId, newApplyFn) {
    const state = scopeStates.get(scopeKey);
    const op = state && state.pendingOps.find((entry) => entry.opId === opId);
    if (!op) return;
    op.apply = newApplyFn; state.versionSeq += 1; recomputeScopeVisible(state);
  }

  function settleOptimisticOpSuccess(scope, scopeKey, opId, queuedAtBaseRev, authoritativeVars, revision) {
    const state = scopeStates.get(scopeKey);
    if (!state) return {};
    const idx = state.pendingOps.findIndex((op) => op.opId === opId);
    if (idx !== -1) state.pendingOps.splice(idx, 1);
    if (isPlainObj(authoritativeVars)) {
      if (typeof revision === 'number') { if (revision >= state.baseRevision) { state.baseVars = deepClone(authoritativeVars); state.baseRevision = revision; } }
      else if (state.baseRevision <= queuedAtBaseRev) state.baseVars = deepClone(authoritativeVars);
    }
    state.versionSeq += 1; mirror.hydratedScopes.add(scopeKey);
    return recomputeScopeVisible(state);
  }

  function settleOptimisticOpFailure(scope, scopeKey, opId) {
    const state = scopeStates.get(scopeKey);
    if (!state) return {};
    const idx = state.pendingOps.findIndex((op) => op.opId === opId);
    if (idx !== -1) state.pendingOps.splice(idx, 1);
    state.versionSeq += 1; return recomputeScopeVisible(state);
  }

  function isTrackedOrOwnedScopeKey(scopeKey) {
    if (scopeStates.has(scopeKey) || scopeKey === 'global') return true;
    if (mirror.identity.presetName && scopeKey === 'preset:' + mirror.identity.presetName) return true;
    const charKey = mirror.identity.characterId || mirror.identity.characterName;
    if (charKey && scopeKey === 'character:' + charKey) return true;
    if (mirror.identity.chatKey && (scopeKey === 'chat:' + mirror.identity.chatKey || scopeKey === scopeMirrorKey({ scope: 'chat' }))) return true;
    if (mirror.messageIdHydrated && mirror.messageId >= 0 && scopeKey === scopeMirrorKey({ scope: 'message' })) return true;
    if (mirror.lastMessageIdHydrated && mirror.lastMessageId >= 0 && scopeKey === scopeMirrorKey({ scope: 'message', messageId: 'latest' })) return true;
    const ownedScriptId = mirror.identity.scriptId || mirror.scriptMeta.scriptId;
    if (ownedScriptId && scopeKey === scopeMirrorKey({ scope: 'script' })) return true;
    if (mirror.identity.extensionId && scopeKey === scopeMirrorKey({ scope: 'extension' })) return true;
    return false;
  }

  function applyAuthoritativeScopeUpdate(msg) {
    if (!msg || typeof msg !== 'object') return false;
    if (typeof msg.contextEpoch === 'number' && Number.isFinite(msg.contextEpoch) && msg.contextEpoch < mirror.contextEpoch) return false;
    const scopeKey = typeof msg.scopeKey === 'string' ? msg.scopeKey : '';
    if (!scopeKey || !isPlainObj(msg.variables) || !isTrackedOrOwnedScopeKey(scopeKey)) return false;
    const scope = typeof msg.scope === 'string' && msg.scope ? msg.scope : inferScopeFromKey(scopeKey);
    const rev = typeof msg.revision === 'number' ? msg.revision : undefined;
    const ok = applyAuthoritativeScopeData(scope, scopeKey, msg.variables, rev, { isSnapshot: false });
    if (ok) {
      if (scope === 'chat' && typeof rev === 'number' && rev > 0) chatSwitchResetArmed = false;
      if (scope === 'preset' && scopeKey === 'preset:' + (mirror.identity.presetName || '')) pendingScopeHydration.presetVars = false;
      if (scope === 'character' && scopeKey === 'character:' + (mirror.identity.characterId || mirror.identity.characterName || '')) pendingScopeHydration.characterVars = false;
    }
    return ok;
  }

  function resolveScriptVarKey(sid) {
    if (sid.startsWith('script:')) return sid;
    if (sid.startsWith('[')) {
      try {
        const parsed = JSON.parse(sid);
        if (Array.isArray(parsed) && parsed.length === 3 && parsed.every((p) => typeof p === 'string')) return 'script:' + sid;
      } catch {}
    }
    return scopeMirrorKey({ scope: 'script', scriptId: sid });
  }

  function currentExpectedScopeCtx() {
    return {
      chatKey: mirror.identity.chatKey || '',
      chatId: mirror.identity.chatId || (typeof ctxState.chatId === 'string' ? ctxState.chatId : ''),
      ...(mirror.identity.chatRef ? { chatRef: mirror.identity.chatRef } : {}),
      presetName: mirror.identity.presetName || '',
      characterId: mirror.identity.characterId || mirror.identity.characterName || '',
      ...(mirror.identity.scriptScopeKind ? { scriptScopeKind: mirror.identity.scriptScopeKind, scriptOwnerId: mirror.identity.scriptOwnerId || '' } : {}),
      ...(mirror.identity.scriptId ? { scriptId: mirror.identity.scriptId } : {}),
    };
  }

  function applyScriptMeta(sm, allowScriptIdentity) {
    if (!sm || typeof sm !== 'object') return;
    if (allowScriptIdentity && !scriptIdentityBound) {
      if (!mirror.identity.scriptScopeKind && typeof sm.scriptScopeKind === 'string' && sm.scriptScopeKind.trim()) {
        mirror.identity.scriptScopeKind = sm.scriptScopeKind.trim(); mirror.scriptMeta.scriptScopeKind = mirror.identity.scriptScopeKind;
      }
      if (!mirror.identity.scriptOwnerId && typeof sm.scriptOwnerId === 'string' && sm.scriptOwnerId.trim()) {
        mirror.identity.scriptOwnerId = sm.scriptOwnerId.trim(); mirror.scriptMeta.scriptOwnerId = mirror.identity.scriptOwnerId;
      }
      if (!mirror.identity.scriptId && typeof sm.scriptId === 'string' && sm.scriptId.trim()) {
        mirror.identity.scriptId = sm.scriptId.trim(); mirror.scriptMeta.scriptId = mirror.identity.scriptId;
      }
    }
    if (typeof sm.scriptName === 'string') mirror.scriptMeta.scriptName = sm.scriptName;
    if (Array.isArray(sm.buttons)) mirror.scriptMeta.buttons = deepClone(sm.buttons);
    if (sm.allEnabledButtons && typeof sm.allEnabledButtons === 'object') mirror.scriptMeta.allEnabledButtons = deepClone(sm.allEnabledButtons);
    mirror.scriptMeta.hydrated = true;
    if (typeof mirror.onAuthoritativeButtonsSync === 'function') mirror.onAuthoritativeButtonsSync(sm);
  }

  function applySameRevPendingScopes(src, rev, matches, dataOpts) {
    const isRaw = isRawSnapshotDtoPayload(src, Boolean(dataOpts && dataOpts.isRawSnapshot));
    const vars = !isRaw && isPlainObj(src.variables) ? src.variables : null;
    const byScope = vars && isPlainObj(vars.byScopeKey) ? vars.byScopeKey : null;
    if (matches.presetVars) {
      const pVars = isRaw ? (isPlainObj(src.presetVariables) ? src.presetVariables : null) : ((vars && isPlainObj(vars.preset)) ? vars.preset : null);
      const pk = scopeMirrorKey({ scope: 'preset' });
      if (pVars) applyAuthoritativeScopeData('preset', pk, pVars, rev, dataOpts);
      if (!isRaw && byScope && isPlainObj(byScope[pk])) applyAuthoritativeScopeData('preset', pk, byScope[pk], rev, dataOpts);
      pendingScopeHydration.presetVars = false;
    }
    if (matches.characterVars) {
      const cVars = isRaw ? (isPlainObj(src.characterVariables) ? src.characterVariables : null) : ((vars && isPlainObj(vars.character)) ? vars.character : null);
      const ck = scopeMirrorKey({ scope: 'character' });
      if (cVars) applyAuthoritativeScopeData('character', ck, cVars, rev, dataOpts);
      if (!isRaw && byScope && isPlainObj(byScope[ck])) applyAuthoritativeScopeData('character', ck, byScope[ck], rev, dataOpts);
      if (typeof src.characterRegexesEnabled === 'boolean') mirror.characterRegexesEnabled = src.characterRegexesEnabled;
      pendingScopeHydration.characterVars = false;
    }
    if (matches.charBooks) {
      const cb = extractNonEmptyCharBooks(src, isRaw);
      if (cb) { mirror.worldbooks.charBooks = cb; mirror.worldbooks.hydrated = true; }
      pendingScopeHydration.charBooks = false;
    }
    return true;
  }

  function projectReadonlyContextFields(src) {
    if (!src || typeof src !== 'object') return;
    for (const key of SNAPSHOT_KEYS) {
      if (!Object.prototype.hasOwnProperty.call(src, key) || src[key] === undefined) continue;
      if ((key === 'chat' || key === 'characters') && !Array.isArray(src[key])) continue;
      ctxState[key] = freezeReadonlySnapshot(src[key], 'SillyTavern.getContext().' + key);
    }
    if (typeof src.characterRegexesEnabled === 'boolean') mirror.characterRegexesEnabled = src.characterRegexesEnabled;
  }

  function findExistingChatState(src) {
    const current = scopeStates.get(scopeMirrorKey({ scope: 'chat' }));
    if (current) return current;
    const previewKey = deriveSandboxChatKey(src) || mirror.identity.chatKey || '';
    return previewKey ? scopeStates.get('chat:' + previewKey) : undefined;
  }

  function applyMirrorPayload(payload, revision, opts) {
    if (!payload || typeof payload !== 'object') return false;
    let incomingEpoch = opts && typeof opts.contextEpoch === 'number' && Number.isFinite(opts.contextEpoch) ? opts.contextEpoch : undefined;
    const expScope = currentExpectedScopeCtx();
    if (!(opts && opts.validated)) {
      const v = validateMirrorIdentityAndEpoch(payload, expScope, mirror.contextEpoch, opts);
      if (!v.ok) return false;
      incomingEpoch = v.epoch;
    }
    const rawReset = Boolean((opts && opts.reset) || payload.reset);
    const rev = typeof revision === 'number' ? revision : (typeof payload.revision === 'number' ? payload.revision : undefined);
    const dataOpts = { isSnapshot: Boolean(opts && opts.isSnapshot) };
    const existingChat = findExistingChatState(payload);
    const baseRev = Math.max(existingChat ? existingChat.baseRevision : 0, lastSnapshotRev > 0 ? lastSnapshotRev : 0);
    const epochAdvances = incomingEpoch !== undefined && incomingEpoch > mirror.contextEpoch;
    const isReset = rawReset && (baseRev <= 0 || chatSwitchResetArmed);
    if (rawReset && !isReset && baseRev > 0 && rev === undefined) return false;
    if (rawReset && !isReset && !hasMirrorChatData(payload) && !isScriptMetaOnlyPayload(payload)) return false;
    const isRaw = isRawSnapshotDtoPayload(payload, false);
    const pendingMatches = getPendingScopeMatches(payload, pendingScopeHydration, expScope, { isRawSnapshot: isRaw });
    if (dataOpts.isSnapshot && isStaleMirrorSnapshot(payload, rev, baseRev, isReset, { pendingScopes: pendingScopeHydration, epochAdvances, expectedScopeCtx: expScope, isRawSnapshot: isRaw })) return false;
    if (dataOpts.isSnapshot && !isReset && baseRev > 0 && typeof rev === 'number' && rev === baseRev && pendingMatches.any) {
      return applySameRevPendingScopes(payload, rev, pendingMatches, Object.assign({ isRawSnapshot: isRaw }, dataOpts));
    }
    if (epochAdvances) mirror.contextEpoch = incomingEpoch;
    if (isReset) resetMirrorScopes();
    applyScopeIdentity(payload, { allowScriptIdentity: Boolean(opts && opts.isBoot) });
    projectReadonlyContextFields(payload);
    const isMetaOnly = isScriptMetaOnlyPayload(payload);
    if (!isMetaOnly && hasMirrorChatData(payload)) {
      if (typeof rev === 'number' && rev > lastSnapshotRev) lastSnapshotRev = rev;
      if ((typeof rev === 'number' && rev > 0) || (isReset && rev !== 0)) chatSwitchResetArmed = false;
    }
    if (payload.scriptMeta && typeof payload.scriptMeta === 'object') applyScriptMeta(payload.scriptMeta, Boolean(opts && opts.isBoot));
    if (isRaw) {
      for (const [field, scope, opt] of [
        ['globalVariables', 'global', { scope: 'global' }], ['presetVariables', 'preset', { scope: 'preset' }],
        ['characterVariables', 'character', { scope: 'character' }], ['variables', 'chat', { scope: 'chat' }],
        ['messageVariables', 'message', { scope: 'message' }], ['latestMessageVariables', 'message', { scope: 'message', messageId: 'latest' }],
        ['scriptVariables', 'script', { scope: 'script' }], ['extensionVariables', 'extension', { scope: 'extension' }],
      ]) if (isPlainObj(payload[field])) applyAuthoritativeScopeData(scope, scopeMirrorKey(opt), payload[field], rev, dataOpts);
    } else {
      const vars = payload.variables && typeof payload.variables === 'object' ? payload.variables : null;
      if (vars) {
        for (const s of ['global', 'preset', 'character', 'chat']) if (isPlainObj(vars[s])) applyAuthoritativeScopeData(s, scopeMirrorKey({ scope: s }), vars[s], rev, dataOpts);
        if (isPlainObj(vars.message)) applyAuthoritativeScopeData('message', scopeMirrorKey({ scope: 'message' }), vars.message, rev, dataOpts);
        if (isPlainObj(vars.latestMessage)) applyAuthoritativeScopeData('message', scopeMirrorKey({ scope: 'message', messageId: 'latest' }), vars.latestMessage, rev, dataOpts);
        if (isPlainObj(vars.messageById)) {
          for (const [slotStr, mVars] of Object.entries(vars.messageById)) {
            if (!isPlainObj(mVars)) continue;
            const parts = slotStr.split(':'); const msgNum = Number(parts[0]); const swipeNum = parts.length > 1 ? Number(parts[1]) : undefined;
            const opt = Number.isInteger(msgNum)
              ? (typeof swipeNum === 'number' && Number.isInteger(swipeNum) && swipeNum >= 0 ? { scope: 'message', messageId: msgNum, swipeId: swipeNum } : { scope: 'message', messageId: msgNum })
              : { scope: 'message', messageId: slotStr };
            applyAuthoritativeScopeData('message', scopeMirrorKey(opt), mVars, rev, dataOpts);
          }
        }
        if (isPlainObj(vars.script)) for (const [sid, sVars] of Object.entries(vars.script)) if (isPlainObj(sVars)) applyAuthoritativeScopeData('script', resolveScriptVarKey(sid), sVars, rev, dataOpts);
        if (isPlainObj(vars.extension)) for (const [eid, eVars] of Object.entries(vars.extension)) if (isPlainObj(eVars)) applyAuthoritativeScopeData('extension', eid.startsWith('extension:') ? eid : scopeMirrorKey({ scope: 'extension', extensionId: eid }), eVars, rev, dataOpts);
        if (isPlainObj(vars.byScopeKey)) for (const [k, v] of Object.entries(vars.byScopeKey)) if (isPlainObj(v)) applyAuthoritativeScopeData(inferScopeFromKey(k), k, v, rev, dataOpts);
      }
    }
    const rawTopCb = payload.charWorldbooks !== undefined ? payload.charWorldbooks : (payload.characterWorldbooks !== undefined ? payload.characterWorldbooks : payload.charBooks);
    if (payload.worldbooks && typeof payload.worldbooks === 'object') {
      const wb = payload.worldbooks;
      if (Array.isArray(wb.names)) mirror.worldbooks.names = wb.names.slice();
      if (Array.isArray(wb.globalNames)) mirror.worldbooks.globalNames = wb.globalNames.slice();
      const normCb = normalizeCharBooks(wb.charBooks);
      if (normCb) mirror.worldbooks.charBooks = normCb;
      if (Object.prototype.hasOwnProperty.call(wb, 'chatBookName')) mirror.worldbooks.chatBookName = wb.chatBookName ?? null;
      mirror.worldbooks.hydrated = true;
    } else if (rawTopCb !== undefined) {
      const normCb = normalizeCharBooks(rawTopCb);
      if (normCb) { mirror.worldbooks.charBooks = normCb; mirror.worldbooks.hydrated = true; }
    }
    if (payload.chatSummary && typeof payload.chatSummary === 'object') mirror.chatSummary = deepClone(payload.chatSummary);
    if (pendingMatches.presetVars) pendingScopeHydration.presetVars = false;
    if (pendingMatches.characterVars) pendingScopeHydration.characterVars = false;
    if (pendingMatches.charBooks) pendingScopeHydration.charBooks = false;
    return true;
  }
`;
