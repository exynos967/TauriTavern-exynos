// @ts-check

export const PRELUDE_SNAPSHOT_BODY = `
  function freezeReadonlySnapshot(value, pathLabel, seen) {
    if (value === null || typeof value !== 'object') return value;
    const visited = seen || new WeakMap();
    if (visited.has(value)) return visited.get(value);
    const rejectMutation = (op, prop) => {
      const targetPath = prop === undefined ? pathLabel : pathLabel + '.' + String(prop);
      const err = new TavernHelperSandboxViolationError('Cannot mutate read-only SillyTavern.getContext() snapshot at "' + targetPath + '" (' + op + '). Use TavernHelper RPCs instead.', targetPath);
      reportViolation(err.code, err.message, targetPath); throw err;
    };
    const copy = Array.isArray(value) ? [] : {};
    const proxy = new Proxy(copy, { set(_t, p) { rejectMutation('set', p); return false; }, deleteProperty(_t, p) { rejectMutation('delete', p); return false; }, defineProperty(_t, p) { rejectMutation('defineProperty', p); return false; }, setPrototypeOf() { rejectMutation('setPrototypeOf'); return false; } });
    visited.set(value, proxy);
    if (Array.isArray(value)) for (let i = 0; i < value.length; i += 1) copy[i] = freezeReadonlySnapshot(value[i], pathLabel + '[' + i + ']', visited);
    else for (const key of Object.keys(value)) copy[key] = freezeReadonlySnapshot(value[key], pathLabel + '.' + key, visited);
    Object.freeze(copy);
    return proxy;
  }

  const SNAPSHOT_KEYS = ['chat', 'characters', 'characterId', 'groupId', 'name1', 'name2', 'chatId', 'chatMetadata'];
  const ctxState = {
    chat: freezeReadonlySnapshot([], 'SillyTavern.getContext().chat'), characters: freezeReadonlySnapshot([], 'SillyTavern.getContext().characters'),
    characterId: null, groupId: null, name1: 'User', name2: 'Assistant', chatId: null,
    chatMetadata: freezeReadonlySnapshot({}, 'SillyTavern.getContext().chatMetadata'), variables: freezeReadonlySnapshot({}, 'SillyTavern.getContext().variables'),
  };

  function applyFrozenSnapshot(snapshot, opts) {
    if (!snapshot || typeof snapshot !== 'object') return false;
    let incomingEpoch = opts && typeof opts.contextEpoch === 'number' && Number.isFinite(opts.contextEpoch) ? opts.contextEpoch : undefined;
    const expScope = currentExpectedScopeCtx();
    if (!(opts && opts.validated)) {
      const v = validateMirrorIdentityAndEpoch(snapshot, expScope, mirror.contextEpoch, opts);
      if (!v.ok) return false;
      incomingEpoch = v.epoch;
    }
    const rawReset = Boolean((opts && opts.reset) || snapshot.reset);
    const snapRev = typeof snapshot.revision === 'number' && snapshot.revision >= 0 ? snapshot.revision : undefined;
    const existingChat = findExistingChatState(snapshot);
    const baseRev = Math.max(existingChat ? existingChat.baseRevision : 0, lastSnapshotRev > 0 ? lastSnapshotRev : 0);
    const epochAdvances = incomingEpoch !== undefined && incomingEpoch > mirror.contextEpoch;
    const isReset = rawReset && (baseRev <= 0 || chatSwitchResetArmed);
    if (rawReset && !isReset && baseRev > 0 && snapRev === undefined) return false;
    const pendingMatches = getPendingScopeMatches(snapshot, pendingScopeHydration, expScope, { isRawSnapshot: true });
    if (!isReset && baseRev > 0) {
      if (snapRev === undefined || snapRev < baseRev) return false;
      if (snapRev === baseRev) {
        if (epochAdvances || !pendingMatches.any) return false;
        return applySameRevPendingScopes(snapshot, snapRev, pendingMatches, { isSnapshot: true, isRawSnapshot: true });
      }
    }
    if (epochAdvances) mirror.contextEpoch = incomingEpoch;
    if (isReset) resetMirrorScopes();
    projectReadonlyContextFields(snapshot);
    applyScopeIdentity(snapshot, { allowScriptIdentity: Boolean(opts && opts.isBoot) });
    if (snapRev !== undefined && snapRev > lastSnapshotRev) lastSnapshotRev = snapRev;
    if ((snapRev !== undefined && snapRev > 0) || (isReset && hasMirrorChatData(snapshot) && snapRev !== 0)) chatSwitchResetArmed = false;
    for (const [field, scope, opt] of [
      ['globalVariables', 'global', { scope: 'global' }], ['presetVariables', 'preset', { scope: 'preset' }],
      ['characterVariables', 'character', { scope: 'character' }], ['variables', 'chat', { scope: 'chat' }],
      ['messageVariables', 'message', { scope: 'message' }], ['latestMessageVariables', 'message', { scope: 'message', messageId: 'latest' }],
      ['scriptVariables', 'script', { scope: 'script' }], ['extensionVariables', 'extension', { scope: 'extension' }],
    ]) if (isPlainObj(snapshot[field])) applyAuthoritativeScopeData(scope, scopeMirrorKey(opt), snapshot[field], snapRev, { isSnapshot: true });
    const rawSnapCb = snapshot.charWorldbooks !== undefined ? snapshot.charWorldbooks : (snapshot.characterWorldbooks !== undefined ? snapshot.characterWorldbooks : snapshot.charBooks);
    const normSnapCb = normalizeCharBooks(rawSnapCb);
    if (Array.isArray(snapshot.worldbookNames)) {
      mirror.worldbooks = { hydrated: true, names: snapshot.worldbookNames.slice(), globalNames: Array.isArray(snapshot.globalWorldbookNames) ? snapshot.globalWorldbookNames.slice() : [], charBooks: normSnapCb || { primary: null, additional: [] }, chatBookName: snapshot.chatWorldbookName ?? null };
    } else if (normSnapCb) {
      mirror.worldbooks.charBooks = normSnapCb;
      mirror.worldbooks.hydrated = true;
    }
    if (pendingMatches.presetVars) pendingScopeHydration.presetVars = false;
    if (pendingMatches.characterVars) pendingScopeHydration.characterVars = false;
    if (pendingMatches.charBooks) pendingScopeHydration.charBooks = false;
    return true;
  }

  applyScopeIdentity(CFG.scopeContext || {}, { allowScriptIdentity: true });
  if (mirror.identity.scriptScopeKind || mirror.identity.scriptId) scriptIdentityBound = true;
  const bootOpts = !(mirror.identity.chatKey || mirror.identity.chatId || mirror.identity.presetName || mirror.identity.characterId) ? { isBoot: true } : {};
  applyFrozenSnapshot(CFG.initialContext || {}, bootOpts);
  if (CFG.initialMirror && typeof CFG.initialMirror === 'object') applyMirrorPayload(CFG.initialMirror, typeof CFG.initialMirror.revision === 'number' ? CFG.initialMirror.revision : 0, Object.assign({ isSnapshot: false }, bootOpts));
  scriptIdentityBound = true;
  const initPending = computeInitialPendingScopes(currentExpectedScopeCtx(), CFG.initialMirror, CFG.initialContext);
  pendingScopeHydration.presetVars = initPending.presetVars && !hasHydratedScope('preset:' + (mirror.identity.presetName || ''));
  pendingScopeHydration.characterVars = initPending.characterVars && !hasHydratedScope('character:' + (mirror.identity.characterId || mirror.identity.characterName || ''));
  pendingScopeHydration.charBooks = initPending.charBooks && !(mirror.worldbooks.charBooks.primary || mirror.worldbooks.charBooks.additional.length > 0);
  const postOnPort = (message) => { if (port) port.postMessage(message); else outboundQueue.push(message); };
  const reportViolation = (code, message, operation, extra) => postOnPort(Object.assign({ type: 'violation', code: code || 'TAVERN_HELPER_SANDBOX_VIOLATION', message: String(message || 'Sandbox violation'), operation: operation || '' }, extra && typeof extra === 'object' ? extra : {}));
  const callHost = (method, params, orderedWrite, meta) => new Promise((resolve, reject) => {
    const id = nextReqId++; pending.set(id, { resolve, reject });
    const req = { type: 'rpc', id, method, params: params || {}, orderedWrite: Boolean(orderedWrite) };
    const epoch = meta && typeof meta.contextEpoch === 'number' && Number.isFinite(meta.contextEpoch) ? meta.contextEpoch : (orderedWrite ? mirror.contextEpoch : undefined);
    if (epoch !== undefined) req.contextEpoch = epoch;
    postOnPort(req);
  });
`;
