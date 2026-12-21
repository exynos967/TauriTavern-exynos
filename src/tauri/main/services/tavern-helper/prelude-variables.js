// @ts-check

export const PRELUDE_VARIABLES_BODY = `
  // ---------------- 6+1 Scope Variables (Sync Mirror + Optimistic Queue Replay + Honest Rollback) ----------------
  const VALID_SCOPES = new Set(['global', 'preset', 'character', 'chat', 'message', 'script', 'extension']);
  function normalizeVarOption(option) {
    if (!option || typeof option !== 'object') return { scope: 'chat' };
    const rawScope = String(option.type || option.scope || 'chat').trim().toLowerCase();
    const scope = VALID_SCOPES.has(rawScope) ? rawScope : 'chat';
    const out = { scope };
    const rawMsgId = option.message_id !== undefined ? option.message_id : option.messageId;
    if (rawMsgId !== undefined && rawMsgId !== null) {
      if (rawMsgId === 'latest') out.messageId = 'latest';
      else {
        const m = parseStrictInt(rawMsgId);
        if (!Number.isInteger(m)) throw new RangeError('Message index out of bounds: ' + rawMsgId);
        out.messageId = m;
      }
    }
    const rawSwipeId = option.swipe_id !== undefined ? option.swipe_id : option.swipeId;
    if (rawSwipeId !== undefined && rawSwipeId !== null) {
      const sw = parseStrictInt(rawSwipeId);
      if (!Number.isInteger(sw) || sw < 0) throw new RangeError('Swipe index out of bounds: ' + rawSwipeId);
      out.swipeId = sw;
    }
    const rawScriptKind = option.script_scope_kind !== undefined ? option.script_scope_kind : option.scriptScopeKind;
    if (typeof rawScriptKind === 'string' && rawScriptKind) out.scriptScopeKind = rawScriptKind;
    else if (scope === 'script' && mirror.identity.scriptScopeKind) out.scriptScopeKind = mirror.identity.scriptScopeKind;
    const rawScriptOwner = option.script_owner_id !== undefined ? option.script_owner_id : option.scriptOwnerId;
    if (typeof rawScriptOwner === 'string' && rawScriptOwner) out.scriptOwnerId = rawScriptOwner;
    else if (scope === 'script' && mirror.identity.scriptOwnerId) out.scriptOwnerId = mirror.identity.scriptOwnerId;
    const rawScriptId = option.script_id !== undefined ? option.script_id : option.scriptId;
    if (typeof rawScriptId === 'string' && rawScriptId) out.scriptId = rawScriptId;
    else if (scope === 'script' && (mirror.identity.scriptId || mirror.scriptMeta.scriptId)) {
      out.scriptId = mirror.identity.scriptId || mirror.scriptMeta.scriptId;
    }
    const rawExtId = option.extension_id !== undefined ? option.extension_id : option.extensionId;
    if (typeof rawExtId === 'string' && rawExtId) out.extensionId = rawExtId;
    else if (scope === 'extension' && mirror.identity.extensionId) out.extensionId = mirror.identity.extensionId;
    const rawExpectedRev = option.expectedRevision !== undefined ? option.expectedRevision : option.expected_revision;
    if (typeof rawExpectedRev === 'number' && Number.isInteger(rawExpectedRev) && rawExpectedRev >= 0) {
      out.expectedRevision = rawExpectedRev;
    }
    return out;
  }

  function unwrapVarRpcResult(rawRes) {
    if (rawRes && typeof rawRes === 'object' && !Array.isArray(rawRes)) {
      const isEnvelope = rawRes.__ttVarResult === true
        || (isPlainObj(rawRes.variables) && (
          typeof rawRes.revision === 'number'
          || typeof rawRes.scopeKey === 'string'
          || 'deleteOccurred' in rawRes
          || 'delete_occurred' in rawRes
        ));
      if (isEnvelope) {
        return {
          variables: isPlainObj(rawRes.variables) ? rawRes.variables : {},
          revision: typeof rawRes.revision === 'number' ? rawRes.revision : undefined,
          scopeKey: typeof rawRes.scopeKey === 'string' ? rawRes.scopeKey : '',
          deleteOccurred: rawRes.deleteOccurred !== undefined
            ? Boolean(rawRes.deleteOccurred)
            : (rawRes.delete_occurred !== undefined ? Boolean(rawRes.delete_occurred) : false),
        };
      }
      return {
        variables: rawRes,
        revision: undefined,
        scopeKey: '',
        deleteOccurred: false,
      };
    }
    return { variables: {}, revision: undefined, scopeKey: '', deleteOccurred: false };
  }

  function applyStructuralDiff(target, before, after) {
    if (!isPlainObj(target) || !isPlainObj(before) || !isPlainObj(after)) {
      return deepClone(after);
    }
    const out = deepClone(target);
    const keys = new Set([...Object.keys(before), ...Object.keys(after)]);
    for (const k of keys) {
      if (k === '__proto__' || k === 'constructor' || k === 'prototype') continue;
      const hadBefore = Object.prototype.hasOwnProperty.call(before, k);
      const hasAfter = Object.prototype.hasOwnProperty.call(after, k);
      if (!hasAfter && hadBefore) {
        delete out[k];
      } else if (hasAfter && !hadBefore) {
        out[k] = deepClone(after[k]);
      } else if (hasAfter && hadBefore && !deepEqual(before[k], after[k])) {
        if (isPlainObj(out[k]) && isPlainObj(before[k]) && isPlainObj(after[k])) {
          out[k] = applyStructuralDiff(out[k], before[k], after[k]);
        } else {
          out[k] = deepClone(after[k]);
        }
      }
    }
    return out;
  }

  const isContextBoundScope = (scope) => scope === 'chat' || scope === 'message' || scope === 'character' || scope === 'preset';
  function captureWriteContext(opt) {
    const key = scopeMirrorKey(opt);
    return { capturedEpoch: mirror.contextEpoch, capturedScopeKey: key, capturedBaseRev: mirror.getScopeRevision(key) };
  }
  function assertWriteContextStillValid(opt, capturedEpoch, capturedScopeKey) {
    if (!isContextBoundScope(opt.scope)) return;
    let currentKey = '';
    try { currentKey = scopeMirrorKey(opt); } catch { currentKey = ''; }
    if (mirror.contextEpoch !== capturedEpoch || currentKey !== capturedScopeKey) {
      throw new Error('Context changed while variable update was in flight');
    }
  }
  function scheduleOptimisticVarWrite(opt, applyFn, rpcMethod, rpcParams, capturedEpoch) {
    const key = scopeMirrorKey(opt);
    const queued = enqueueOptimisticOp(opt.scope, key, applyFn);
    const rpcPromise = callHost(rpcMethod, rpcParams, true, { contextEpoch: capturedEpoch }).then(
      (rawRes) => {
        if (isContextBoundScope(opt.scope) && mirror.contextEpoch !== capturedEpoch) {
          settleOptimisticOpFailure(opt.scope, key, queued.opId);
          return null;
        }
        const res = unwrapVarRpcResult(rawRes);
        const authoritativeKey = res.scopeKey || key;
        if (authoritativeKey !== key) {
          settleOptimisticOpFailure(opt.scope, key, queued.opId);
          applyAuthoritativeScopeData(inferScopeFromKey(authoritativeKey), authoritativeKey, res.variables, res.revision, { isSnapshot: false });
        } else {
          settleOptimisticOpSuccess(opt.scope, key, queued.opId, queued.queuedAtBaseRev, res.variables, res.revision);
        }
        return res.variables;
      },
      (err) => {
        const currentVisible = settleOptimisticOpFailure(opt.scope, key, queued.opId);
        if (!isContextBoundScope(opt.scope) || mirror.contextEpoch === capturedEpoch) {
          emitVarWriteRollback(opt, key, rpcMethod, currentVisible, err);
        }
        return null;
      },
    );
    inFlightWrites.add(rpcPromise);
    rpcPromise.finally(() => inFlightWrites.delete(rpcPromise));
    return rpcPromise;
  }

  function getVariables(option) {
    const opt = normalizeVarOption(option);
    const key = scopeMirrorKey(opt);
    if (hasHydratedScope(key)) return deepClone(readMirrorVars(opt));
    const capturedEpoch = mirror.contextEpoch;
    return callHost('getVariables', { option: opt }).then((rawRes) => {
      const res = unwrapVarRpcResult(rawRes);
      if (!isContextBoundScope(opt.scope) || mirror.contextEpoch === capturedEpoch) {
        applyAuthoritativeScopeData(opt.scope, res.scopeKey || key, res.variables, res.revision);
      }
      return deepClone(res.variables || {});
    });
  }

  function getAllVariables() {
    const ownedScriptId = mirror.identity.scriptId || mirror.scriptMeta.scriptId;
    return {
      global: deepClone(readMirrorVars({ scope: 'global' })), preset: deepClone(readMirrorVars({ scope: 'preset' })),
      character: deepClone(readMirrorVars({ scope: 'character' })), chat: deepClone(readMirrorVars({ scope: 'chat' })),
      message: deepClone(readMirrorVars({ scope: 'message' })), script: ownedScriptId ? deepClone(readMirrorVars({ scope: 'script' })) : {},
    };
  }

  function replaceVariables(variables, option) {
    const opt = normalizeVarOption(option);
    const next = isPlainObj(variables) ? deepClone(variables) : {};
    const { capturedEpoch, capturedScopeKey: key } = captureWriteContext(opt);
    if (hasHydratedScope(key)) {
      const snapshot = deepClone(next);
      scheduleOptimisticVarWrite(opt, () => deepClone(snapshot), 'replaceVariables', { variables: next, option: opt }, capturedEpoch);
      return deepClone(readMirrorVars(opt));
    }
    return callHost('replaceVariables', { variables: next, option: opt }, true, { contextEpoch: capturedEpoch }).then((rawRes) => {
      const res = unwrapVarRpcResult(rawRes);
      if (!isContextBoundScope(opt.scope) || mirror.contextEpoch === capturedEpoch) {
        applyAuthoritativeScopeData(opt.scope, res.scopeKey || key, res.variables, res.revision);
      }
      return deepClone(res.variables || next);
    });
  }

  function insertOrAssignVariables(variables, option) {
    const opt = normalizeVarOption(option);
    const patch = isPlainObj(variables) ? deepClone(variables) : {};
    const { capturedEpoch, capturedScopeKey: key } = captureWriteContext(opt);
    if (hasHydratedScope(key)) {
      const patchCopy = deepClone(patch);
      scheduleOptimisticVarWrite(opt, (draft) => deepMerge(draft, patchCopy), 'insertOrAssignVariables', { variables: patch, option: opt }, capturedEpoch);
      return deepClone(readMirrorVars(opt));
    }
    return callHost('insertOrAssignVariables', { variables: patch, option: opt }, true, { contextEpoch: capturedEpoch }).then((rawRes) => {
      const res = unwrapVarRpcResult(rawRes);
      if (!isContextBoundScope(opt.scope) || mirror.contextEpoch === capturedEpoch) {
        applyAuthoritativeScopeData(opt.scope, res.scopeKey || key, res.variables, res.revision);
      }
      return deepClone(res.variables || {});
    });
  }

  function insertVariables(variables, option) {
    const opt = normalizeVarOption(option);
    const patch = isPlainObj(variables) ? deepClone(variables) : {};
    const { capturedEpoch, capturedScopeKey: key } = captureWriteContext(opt);
    if (hasHydratedScope(key)) {
      const patchCopy = deepClone(patch);
      scheduleOptimisticVarWrite(opt, (draft) => deepInsertMissing(draft, patchCopy), 'insertVariables', { variables: patch, option: opt }, capturedEpoch);
      return deepClone(readMirrorVars(opt));
    }
    return callHost('insertVariables', { variables: patch, option: opt }, true, { contextEpoch: capturedEpoch }).then((rawRes) => {
      const res = unwrapVarRpcResult(rawRes);
      if (!isContextBoundScope(opt.scope) || mirror.contextEpoch === capturedEpoch) {
        applyAuthoritativeScopeData(opt.scope, res.scopeKey || key, res.variables, res.revision);
      }
      return deepClone(res.variables || {});
    });
  }

  function deleteVariable(path, option) {
    const opt = normalizeVarOption(option);
    const { capturedEpoch, capturedScopeKey: key } = captureWriteContext(opt);
    const varPath = String(path);
    if (hasHydratedScope(key)) {
      const probe = deepClone(readMirrorVars(opt));
      const deleted = unsetPath(probe, varPath);
      scheduleOptimisticVarWrite(opt, (draft) => { unsetPath(draft, varPath); return draft; }, 'deleteVariable', { path: varPath, option: opt }, capturedEpoch);
      return { variables: deepClone(readMirrorVars(opt)), delete_occurred: Boolean(deleted) };
    }
    return callHost('deleteVariable', { path: varPath, option: opt }, true, { contextEpoch: capturedEpoch }).then((rawRes) => {
      const res = unwrapVarRpcResult(rawRes);
      if (!isContextBoundScope(opt.scope) || mirror.contextEpoch === capturedEpoch) {
        applyAuthoritativeScopeData(opt.scope, res.scopeKey || key, res.variables, res.revision);
      }
      return { variables: deepClone(res.variables || {}), delete_occurred: Boolean(res.deleteOccurred) };
    });
  }

  function isRevisionConflictError(err) {
    if (!err) return false;
    const code = String(err.code || '').toLowerCase();
    const msg = String(err.message || err);
    return code === 'conflict' || code === 'revision_mismatch' || /revision mismatch|conflict/i.test(msg);
  }

  function emitVarWriteRollback(opt, key, rpcMethod, currentVisible, err) {
    const errMsg = String((err && err.message) || err);
    const rollbackPayload = { scope: opt.scope, scopeKey: key, variables: deepClone(currentVisible), error: errMsg };
    dispatchLocalEventSync('TAVERN_HELPER_WRITE_ROLLBACK', [rollbackPayload]);
    reportViolation('TAVERN_HELPER_WRITE_ROLLBACK', 'Variable write "' + rpcMethod + '" failed and rolled back mirror: ' + errMsg, rpcMethod, rollbackPayload);
  }

  function runCasReplaceWithRetry(opt, key, updater, initialNext, initialBaseRev, queued, suppressReject, capturedEpoch, capturedScopeKey) {
    const baseOpt = Object.assign({}, opt);
    delete baseOpt.expectedRevision;
    let nextVars = isPlainObj(initialNext) ? deepClone(initialNext) : {};
    let expectedRev = typeof initialBaseRev === 'number' && initialBaseRev > 0 ? initialBaseRev : undefined;
    let activeKey = key;
    let activeScope = opt.scope;
    let activeOp = queued ? { opId: queued.opId, queuedAtBaseRev: queued.queuedAtBaseRev } : null;
    const exec = (async () => {
      try {
        for (let attempt = 0; attempt <= 3; attempt += 1) {
          assertWriteContextStillValid(baseOpt, capturedEpoch, capturedScopeKey);
          const rpcOpt = expectedRev !== undefined ? Object.assign({}, baseOpt, { expectedRevision: expectedRev }) : baseOpt;
          try {
            const rawRes = await callHost('replaceVariables', { variables: nextVars, option: rpcOpt }, true, { contextEpoch: capturedEpoch });
            assertWriteContextStillValid(baseOpt, capturedEpoch, capturedScopeKey);
            const res = unwrapVarRpcResult(rawRes);
            const resolvedKey = res.scopeKey || activeKey;
            if (activeOp && resolvedKey === activeKey) {
              settleOptimisticOpSuccess(activeScope, activeKey, activeOp.opId, activeOp.queuedAtBaseRev, res.variables, res.revision);
            } else {
              if (activeOp) settleOptimisticOpFailure(activeScope, activeKey, activeOp.opId);
              applyAuthoritativeScopeData(inferScopeFromKey(resolvedKey), resolvedKey, res.variables, res.revision, { isSnapshot: false });
            }
            return deepClone(res.variables || nextVars);
          } catch (err) {
            if (attempt < 3 && isRevisionConflictError(err)) {
              assertWriteContextStillValid(baseOpt, capturedEpoch, capturedScopeKey);
              const rawFresh = await callHost('getVariables', { option: baseOpt });
              assertWriteContextStillValid(baseOpt, capturedEpoch, capturedScopeKey);
              const fresh = unwrapVarRpcResult(rawFresh);
              const freshKey = fresh.scopeKey || activeKey;
              const freshScope = inferScopeFromKey(freshKey);
              applyAuthoritativeScopeData(freshScope, freshKey, fresh.variables, fresh.revision, { isSnapshot: false });
              if (freshKey !== activeKey) {
                if (activeOp) { settleOptimisticOpFailure(activeScope, activeKey, activeOp.opId); activeOp = null; }
                activeKey = freshKey;
                activeScope = freshScope;
              }
              const freshDraft = deepClone(fresh.variables || {});
              const retryRes = await updater(freshDraft);
              assertWriteContextStillValid(baseOpt, capturedEpoch, capturedScopeKey);
              const candidate = retryRes === undefined ? freshDraft : retryRes;
              nextVars = isPlainObj(candidate) ? deepClone(candidate) : {};
              if (queued) {
                const snapshot = deepClone(nextVars);
                if (activeOp) updateOptimisticOp(activeKey, activeOp.opId, () => deepClone(snapshot));
                else activeOp = enqueueOptimisticOp(activeScope, activeKey, () => deepClone(snapshot));
              }
              const nextRev = typeof fresh.revision === 'number' && fresh.revision > 0 ? fresh.revision : mirror.getScopeRevision(activeKey);
              expectedRev = nextRev > 0 ? nextRev : undefined;
              continue;
            }
            throw err;
          }
        }
        throw new Error('Variable update failed after maximum CAS retries');
      } catch (err) {
        if (queued) {
          const currentVisible = activeOp ? settleOptimisticOpFailure(activeScope, activeKey, activeOp.opId) : readScopeVisibleVars(activeKey);
          if (!isContextBoundScope(opt.scope) || mirror.contextEpoch === capturedEpoch) {
            emitVarWriteRollback({ scope: activeScope }, activeKey, 'replaceVariables', currentVisible, err);
          }
          if (suppressReject) return null;
        }
        throw err;
      }
    })();
    const tracked = exec.then(() => undefined, () => undefined);
    inFlightWrites.add(tracked);
    tracked.finally(() => inFlightWrites.delete(tracked));
    return exec;
  }

  async function finishAsyncUpdate(updater, opt, key, firstRev, firstSeq, firstInitial, firstDraft, firstPromise, capturedEpoch, capturedScopeKey) {
    let baseRev = firstRev;
    let baseSeq = firstSeq;
    let initialDraft = firstInitial;
    let draft = firstDraft;
    let resolved = await firstPromise;
    assertWriteContextStillValid(opt, capturedEpoch, capturedScopeKey);
    let next = resolved === undefined ? draft : resolved;
    let retries = 0;
    while ((mirror.getScopeRevision(key) !== baseRev || getScopeVersionSeq(key) !== baseSeq) && retries < 3) {
      retries += 1;
      baseRev = mirror.getScopeRevision(key);
      baseSeq = getScopeVersionSeq(key);
      initialDraft = deepClone(readScopeVisibleVars(key));
      draft = deepClone(initialDraft);
      const retryRes = await updater(draft);
      assertWriteContextStillValid(opt, capturedEpoch, capturedScopeKey);
      next = retryRes === undefined ? draft : retryRes;
    }
    if (mirror.getScopeRevision(key) !== baseRev || getScopeVersionSeq(key) !== baseSeq) {
      next = applyStructuralDiff(readScopeVisibleVars(key), initialDraft, next);
      baseRev = mirror.getScopeRevision(key);
    }
    assertWriteContextStillValid(opt, capturedEpoch, capturedScopeKey);
    const nextVars = isPlainObj(next) ? deepClone(next) : {};
    const snapshot = deepClone(nextVars);
    const queued = hasHydratedScope(key) ? enqueueOptimisticOp(opt.scope, key, () => deepClone(snapshot)) : null;
    return runCasReplaceWithRetry(opt, key, updater, nextVars, baseRev, queued, false, capturedEpoch, capturedScopeKey);
  }

  function updateVariablesWith(updater, option) {
    if (typeof updater !== 'function') throw new TypeError('updateVariablesWith requires an updater function');
    const opt = normalizeVarOption(option);
    const { capturedEpoch, capturedScopeKey, capturedBaseRev } = captureWriteContext(opt);
    const key = capturedScopeKey;
    if (hasHydratedScope(key)) {
      const baseSeq = getScopeVersionSeq(key);
      const initialDraft = deepClone(readScopeVisibleVars(key));
      const draft = deepClone(initialDraft);
      const updated = updater(draft);
      if (updated && typeof updated.then === 'function') {
        return finishAsyncUpdate(updater, opt, key, capturedBaseRev, baseSeq, initialDraft, draft, updated, capturedEpoch, capturedScopeKey);
      }
      const next = updated === undefined ? draft : updated;
      const nextVars = isPlainObj(next) ? deepClone(next) : {};
      const snapshot = deepClone(nextVars);
      const queued = enqueueOptimisticOp(opt.scope, key, () => deepClone(snapshot));
      runCasReplaceWithRetry(opt, key, updater, nextVars, capturedBaseRev, queued, true, capturedEpoch, capturedScopeKey);
      return deepClone(readScopeVisibleVars(key));
    }
    const baseOpt = Object.assign({}, opt);
    delete baseOpt.expectedRevision;
    return callHost('getVariables', { option: baseOpt }).then((rawRes) => {
      assertWriteContextStillValid(baseOpt, capturedEpoch, capturedScopeKey);
      const res = unwrapVarRpcResult(rawRes);
      const resolvedKey = res.scopeKey || key;
      applyAuthoritativeScopeData(opt.scope, resolvedKey, res.variables, res.revision, { isSnapshot: false });
      const baseRev = typeof res.revision === 'number' && res.revision > 0 ? res.revision : mirror.getScopeRevision(resolvedKey);
      const baseSeq = getScopeVersionSeq(resolvedKey);
      const initialDraft = deepClone(res.variables || {});
      const draft = deepClone(initialDraft);
      return finishAsyncUpdate(updater, baseOpt, resolvedKey, baseRev, baseSeq, initialDraft, draft, Promise.resolve(updater(draft)), capturedEpoch, capturedScopeKey);
    });
  }

  function flushVariables() {
    return Promise.all(Array.from(inFlightWrites)).then(() => undefined);
  }

  // ---------------- Worldbook v3 & v4 Dual API ----------------
  function getWorldbookNames() {
    if (mirror.worldbooks.hydrated) return mirror.worldbooks.names.slice();
    return callHost('getLorebookNames').then((names) => {
      if (Array.isArray(names)) { mirror.worldbooks.names = names.slice(); mirror.worldbooks.hydrated = true; }
      return Array.isArray(names) ? names.slice() : [];
    });
  }
  function getGlobalWorldbookNames() {
    if (mirror.worldbooks.hydrated) return mirror.worldbooks.globalNames.slice();
    return callHost('getGlobalWorldbookNames').then((names) => {
      if (Array.isArray(names)) mirror.worldbooks.globalNames = names.slice();
      return Array.isArray(names) ? names.slice() : [];
    });
  }
  async function rebindGlobalWorldbooks(names) {
    const list = Array.isArray(names) ? names.map(String) : [];
    const res = await callHost('rebindGlobalWorldbooks', { names: list }, true);
    mirror.worldbooks.globalNames = Array.isArray(res) ? res.slice() : list;
    return mirror.worldbooks.globalNames.slice();
  }
  function getCharWorldbookNames(nameOrCurrent) {
    const target = typeof nameOrCurrent === 'string'
      ? nameOrCurrent
      : (nameOrCurrent && typeof nameOrCurrent === 'object' ? nameOrCurrent.name : 'current');
    if (mirror.worldbooks.hydrated && (!target || target === 'current')) {
      return deepClone(mirror.worldbooks.charBooks);
    }
    return callHost('getCharLorebooks', { options: { name: target && target !== 'current' ? target : undefined } });
  }
  async function rebindCharWorldbooks(nameOrCurrent, charWorldbooks) {
    const epoch = mirror.contextEpoch;
    const target = typeof nameOrCurrent === 'string' && nameOrCurrent !== 'current' ? nameOrCurrent : undefined;
    const payload = charWorldbooks && typeof charWorldbooks === 'object' ? charWorldbooks : { primary: null, additional: [] };
    const res = await callHost('rebindCharWorldbooks', { characterName: target, primary: payload.primary ?? null, additional: payload.additional ?? [] }, true, { contextEpoch: epoch });
    if (!target && mirror.contextEpoch === epoch) mirror.worldbooks.charBooks = deepClone(res || payload);
    return res;
  }
  function getChatWorldbookName() {
    if (mirror.worldbooks.hydrated) return mirror.worldbooks.chatBookName;
    return callHost('getChatWorldbookName');
  }
  async function rebindChatWorldbook(_chatName, worldbookName) {
    const epoch = mirror.contextEpoch;
    const target = arguments.length === 1 ? _chatName : worldbookName;
    const res = await callHost('rebindChatWorldbook', { worldbookName: target ?? null }, true, { contextEpoch: epoch });
    if (mirror.contextEpoch === epoch) mirror.worldbooks.chatBookName = res ?? null;
    return res ?? null;
  }
  async function getOrCreateChatWorldbook(_chatName, preferredName) {
    const epoch = mirror.contextEpoch;
    const name = arguments.length === 1 && _chatName !== 'current' ? _chatName : preferredName;
    const res = await callHost('getOrCreateChatWorldbook', { worldbookName: name ?? null }, true, { contextEpoch: epoch });
    if (mirror.contextEpoch === epoch) {
      mirror.worldbooks.chatBookName = res ?? null;
      if (res && !mirror.worldbooks.names.includes(res)) mirror.worldbooks.names.push(res);
    }
    return res;
  }
  async function createWorldbook(book, entries) {
    const res = await callHost('createWorldbook', { book: String(book), entries: entries || [] }, true);
    if (!mirror.worldbooks.names.includes(String(book))) mirror.worldbooks.names.push(String(book));
    return res;
  }
  async function createOrReplaceWorldbook(book, entries) {
    if (!Array.isArray(entries)) throw new TypeError('replaceWorldbook requires an array of worldbook entries');
    const res = await callHost('createOrReplaceWorldbook', { book: String(book), entries }, true);
    if (!mirror.worldbooks.names.includes(String(book))) mirror.worldbooks.names.push(String(book));
    return res;
  }
  async function deleteWorldbook(book) {
    const res = await callHost('deleteWorldbook', { book: String(book) }, true);
    mirror.worldbooks.names = mirror.worldbooks.names.filter((n) => n !== String(book));
    return Boolean(res && res.deleted);
  }
  const getWorldbook = (book, filter) => callHost('getLorebookEntries', { book: String(book), filter: filter || null });
  function replaceWorldbook(book, entries) {
    if (!Array.isArray(entries)) throw new TypeError('replaceWorldbook requires an array of worldbook entries');
    return callHost('replaceWorldbook', { book: String(book), entries }, true);
  }
  async function updateWorldbookWith(book, updater) {
    if (typeof updater !== 'function') throw new TypeError('updateWorldbookWith requires an updater function');
    const current = await getWorldbook(book);
    const draft = deepClone(current || []);
    const next = await updater(draft);
    return replaceWorldbook(book, next === undefined ? draft : next);
  }
  const createWorldbookEntries = (book, entries) => callHost('createLorebookEntries', { book: String(book), entries: entries || [] }, true);
  async function deleteWorldbookEntries(book, uidsOrPredicate) {
    if (typeof uidsOrPredicate === 'function') {
      const entries = await getWorldbook(book);
      const uids = (entries || []).filter((e) => Boolean(uidsOrPredicate(e))).map((e) => Number(e.uid));
      if (uids.length === 0) return { deleted: 0 };
      return callHost('deleteLorebookEntries', { book: String(book), uids }, true);
    }
    return callHost('deleteLorebookEntries', { book: String(book), uids: Array.isArray(uidsOrPredicate) ? uidsOrPredicate : [] }, true);
  }

`;
