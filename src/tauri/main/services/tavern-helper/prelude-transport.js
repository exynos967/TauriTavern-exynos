// @ts-check

export const PRELUDE_TRANSPORT_BODY = `
  // ---------------- Event Bus (Ordered + Aliased) ----------------
  function getListenerList(type) {
    let list = listeners.get(type);
    if (!list) { list = []; listeners.set(type, list); }
    return list;
  }

  function registerListener(type, fn, once, placement) {
    if (typeof fn !== 'function') throw new TypeError('TavernHelper event listener must be a function');
    const list = getListenerList(type);
    const existingIdx = list.findIndex((e) => e.fn === fn);
    if (existingIdx !== -1) {
      const existing = list[existingIdx];
      if (placement === 'first') { list.splice(existingIdx, 1); list.unshift(existing); }
      else if (placement === 'last') { list.splice(existingIdx, 1); list.push(existing); }
      const stop = () => {
        const idx = list.indexOf(existing);
        if (idx !== -1) list.splice(idx, 1);
      };
      return Object.assign(stop, { stop });
    }
    const entry = { fn, once: Boolean(once) };
    if (placement === 'first') list.unshift(entry);
    else list.push(entry);
    const stop = () => {
      const idx = list.indexOf(entry);
      if (idx !== -1) list.splice(idx, 1);
    };
    return Object.assign(stop, { stop });
  }

  function expandEventTypes(type) {
    const aliases = CFG.eventAliases && CFG.eventAliases[type];
    return Array.isArray(aliases) ? [type, ...aliases] : [type];
  }

  function dispatchLocalEventSync(type, args) {
    const invoked = new Set();
    const promises = [];
    for (const evtType of expandEventTypes(type)) {
      const list = listeners.get(evtType);
      if (!list || list.length === 0) continue;
      for (const entry of list.slice()) {
        if (invoked.has(entry.fn)) continue;
        invoked.add(entry.fn);
        if (entry.once) {
          const idx = list.indexOf(entry);
          if (idx !== -1) list.splice(idx, 1);
        }
        try {
          const ret = entry.fn.apply(null, args);
          if (ret && typeof ret.then === 'function') promises.push(ret);
        } catch (err) {
          console.error('[TavernHelper] event listener error:', err);
        }
      }
    }
    return promises;
  }

  const eventOn = (type, fn) => registerListener(type, fn, false, 'normal');
  const eventOnce = (type, fn) => registerListener(type, fn, true, 'normal');
  const eventMakeFirst = (type, fn) => registerListener(type, fn, false, 'first');
  const eventMakeLast = (type, fn) => registerListener(type, fn, false, 'last');
  function eventRemoveListener(type, fn) {
    const list = listeners.get(type);
    if (!list) return;
    for (let i = list.length - 1; i >= 0; i -= 1) {
      if (list[i].fn === fn) list.splice(i, 1);
    }
  }
  function eventClearEvent(type) { listeners.delete(type); }
  function eventClearListener(fn) {
    for (const list of listeners.values()) {
      for (let i = list.length - 1; i >= 0; i -= 1) if (list[i].fn === fn) list.splice(i, 1);
    }
  }
  function eventClearAll() { listeners.clear(); }
  async function eventEmit(type, ...args) {
    const localPromises = dispatchLocalEventSync(type, args);
    const hostPromise = callHost('eventEmit', { type, args }, true);
    if (localPromises.length > 0) await Promise.all(localPromises);
    return hostPromise;
  }
  const eventEmitAndWait = eventEmit;

  function applyThemeVars(vars) {
    if (!vars || typeof vars !== 'object') return;
    if (typeof document === 'undefined' || !document.documentElement) return;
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
        dispatchLocalEventSync(msg.eventType, Array.isArray(msg.args) ? msg.args : []);
        return;
      }
      if (msg.type === 'mirrorSync' || msg.type === 'variable_sync') {
        const v = validateMirrorIdentityAndEpoch(msg, currentExpectedScopeCtx(), mirror.contextEpoch);
        if (!v.ok) return;
        mirror.applyAuthoritativeScopeUpdate(msg);
        return;
      }
      const idPayload = msg.scopeContext || msg.identity;
      if (msg.type === 'context_identity_sync' && idPayload && typeof idPayload === 'object') {
        const ep = readConsistentEpochs(collectValidationBoxes(msg), mirror.contextEpoch);
        if (!ep.ok) return;
        const expScope = currentExpectedScopeCtx();
        if (!isEnvelopeScriptIdentityValid(msg, expScope, false)) return;
        if (ep.epoch !== undefined && ep.epoch > mirror.contextEpoch) {
          mirror.contextEpoch = ep.epoch;
          lastContextTransportSeq = 0;
          lastMirrorTransportSeq = 0;
        }
        replaceScopeIdentity(idPayload, { reset: Boolean(msg.reset) });
        return;
      }
      if (msg.type === 'stream_chunk') {
        const handler = streamHandlers.get(msg.generationId);
        if (typeof handler === 'function') {
          try { handler(msg.token, msg.fullText, msg.generationId); }
          catch (err) { console.error('[TavernHelper] stream callback error:', err); }
        }
        dispatchLocalEventSync(CFG.events.STREAM_TOKEN_RECEIVED, [msg.fullText, msg.generationId, msg.token]);
        dispatchLocalEventSync(CFG.iframeEvents.STREAM_TOKEN_RECEIVED_FULLY, [msg.fullText, msg.generationId]);
        dispatchLocalEventSync(CFG.iframeEvents.STREAM_TOKEN_RECEIVED_INCREMENTALLY, [msg.token, msg.generationId]);
        return;
      }
      if (msg.type === 'theme') {
        applyThemeVars(msg.vars);
        return;
      }
      if (msg.type === 'mirror_sync' && msg.mirror && typeof msg.mirror === 'object') {
        const v = validateMirrorIdentityAndEpoch(msg, currentExpectedScopeCtx(), mirror.contextEpoch);
        if (!v.ok) return;
        const epochAdvances = v.epoch !== undefined && v.epoch > mirror.contextEpoch;
        const seq = typeof msg.transportSeq === 'number' ? msg.transportSeq : undefined;
        if (!epochAdvances && seq !== undefined && seq < lastMirrorTransportSeq) return;
        const dataRev = typeof msg.dataRevision === 'number'
          ? msg.dataRevision
          : (typeof msg.revision === 'number' ? msg.revision : undefined);
        const applied = applyMirrorPayload(msg.mirror, dataRev, {
          isSnapshot: true,
          reset: Boolean(msg.reset),
          contextEpoch: v.epoch,
          validated: true,
        });
        if (!applied) return;
        if (epochAdvances) {
          lastContextTransportSeq = 0;
          lastMirrorTransportSeq = 0;
        }
        if (seq !== undefined) lastMirrorTransportSeq = seq;
        return;
      }
      if (msg.type === 'context_sync' && msg.snapshot && typeof msg.snapshot === 'object') {
        const v = validateMirrorIdentityAndEpoch(msg, currentExpectedScopeCtx(), mirror.contextEpoch);
        if (!v.ok) return;
        const epochAdvances = v.epoch !== undefined && v.epoch > mirror.contextEpoch;
        const seq = typeof msg.transportSeq === 'number'
          ? msg.transportSeq
          : (typeof msg.revision === 'number' ? msg.revision : undefined);
        if (!epochAdvances && seq !== undefined && seq < lastContextTransportSeq) return;
        const applied = applyFrozenSnapshot(msg.snapshot, {
          reset: Boolean(msg.reset),
          contextEpoch: v.epoch,
          validated: true,
        });
        if (!applied) return;
        if (epochAdvances) {
          lastContextTransportSeq = 0;
          lastMirrorTransportSeq = 0;
        }
        if (seq !== undefined) lastContextTransportSeq = seq;
      }
    };
    if (typeof port.start === 'function') port.start();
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
  if (window.parent && typeof window.parent.postMessage === 'function') {
    window.parent.postMessage({ type: CFG.readyType, nonce: CFG.nonce }, '*');
  }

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

`;
