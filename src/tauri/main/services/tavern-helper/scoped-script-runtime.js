// @ts-check

import { TAVERN_TRUSTED_SANDBOX_ATTR, buildScopeContext, validateMirrorIdentityAndEpoch } from './protocol.js';
import {
    buildSameRevPendingPushMirror, createEmptyResetMirror, getPendingScopeMatches, hasMirrorChatData,
    isRawSnapshotDtoPayload, isRealChatSwitch, isScriptMetaOnlyPayload, isStaleMirrorSnapshot,
    mergeSameRevPendingScopeMirror, projectSnapshotToMirror, pruneLatestMirrorForSameChatSwitch,
    readChatDataRevision, readConsistentEpochs, stampMirrorEpoch,
} from './mirror-validation.js';
import { mergeProjectedVariables, normalizeMirrorToProjectedShape } from './mirror-projection.js';
import {
    buildHeadlessScriptHtml, detectEsmScript, isScriptApproved,
    isScriptEffectivelyEnabled, makeScriptKey, sanitizeEventArg,
} from './scoped-script-utils.js';
import { mountTavernHelperSandbox } from './sandbox-host-controller.js';
import { createRetryableTeardown, throwTeardownErrors } from './sandbox-host-helpers.js';

export {
    buildHeadlessScriptHtml, createEmptyResetMirror, detectEsmScript, isScriptApproved,
    isScriptEffectivelyEnabled, makeScriptKey, projectSnapshotToMirror, sanitizeEventArg,
};

/**
 * @typedef {{ scriptKey: string; scopeKind: TauriTavernScriptScopeKind; ownerId: string; scriptId: string; scriptName: string; name: string }} ScopedScriptVisibleButton
 * @typedef {{ scriptKey: string; scopeKind: TauriTavernScriptScopeKind; ownerId: string; scriptId: string; scriptName: string; code: string; message: string; operation: string }} ScopedScriptViolation
 * @typedef {{ activeScripts: TauriTavernScriptRecord[]; pendingApprovals: TauriTavernScriptRecord[]; visibleButtons: ScopedScriptVisibleButton[]; violations: ScopedScriptViolation[] }} ScopedScriptRuntimeSnapshot
 * @typedef {Omit<ReturnType<typeof mountTavernHelperSandbox>, 'updateContext' | 'syncMirror' | 'getLifecycleState'> & { getLifecycleState?: () => import('./sandbox-mount-lifecycle.js').SandboxLifecycleState; updateContext?: (nextCtx: TauriTavernHelperChatContext, opts?: { contextEpoch?: number }) => number | boolean | void; syncMirror: (mirrorPatch: Record<string, unknown>, opts?: number | { revision?: number; dataRevision?: number; reset?: boolean; contextEpoch?: number }) => void; sendEvent?: (eventType: string, args?: unknown[]) => void }} ScopedSandboxHandle
 * @typedef {import('./sandbox-host-controller.js').MountTavernHelperSandboxOptions & { getContext?: () => TauriTavernHelperChatContext; contextEpoch?: number }} ScopedMountSandboxOptions
 */

const SCOPES = /** @type {const} */ (['global', 'preset', 'character']);
const SNAPSHOT_CTX_KEYS = /** @type {const} */ (['chat', 'characters', 'characterId', 'groupId', 'name1', 'name2', 'chatId', 'chatMetadata', 'presetName', 'characterRegexesEnabled']);

/** @param {ScopedSandboxHandle} handle @param {Record<string, unknown>} patch @param {number | { revision?: number; dataRevision?: number; reset?: boolean; contextEpoch?: number }} [opts] */
function pushMirrorToHandle(handle, patch, opts) { if (opts !== undefined) handle.syncMirror(patch, opts); else handle.syncMirror(patch); }
/** @param {ScopedSandboxHandle} handle */
function safeDisposeFailedHandle(handle) { try { handle.dispose(); } catch { /* best-effort cleanup of failed handle */ } }

/**
 * Headless Sandboxed Iframe `Scoped Script Runtime` (`global` -> `preset` -> `character`).
 * @param {{ container: HTMLElement; bridge: TauriTavernHelperApi; mountSandbox?: (opts: ScopedMountSandboxOptions) => ScopedSandboxHandle; subscribeScopeChanges?: boolean; onStateChange?: (snapshot: ScopedScriptRuntimeSnapshot) => void; onViolation?: (violation: ScopedScriptViolation) => void; onToast?: (req: import('./sandbox-host-controller.js').TavernHelperToastRequest) => void }} options
 */
export function createScopedScriptRuntime(options) {
    const { container, bridge, mountSandbox = /** @type {(opts: ScopedMountSandboxOptions) => ScopedSandboxHandle} */ (mountTavernHelperSandbox), subscribeScopeChanges = true, onStateChange, onViolation, onToast } = options;

    /** @type {Record<TauriTavernScriptScopeKind, Map<string, { script: TauriTavernScriptRecord; handle: ScopedSandboxHandle }>>} */
    const mountedByScope = { global: new Map(), preset: new Map(), character: new Map() };
    /** @type {Record<TauriTavernScriptScopeKind, TauriTavernScriptRecord[]>} */
    const recordsByScope = { global: [], preset: [], character: [] };
    /** @type {Record<TauriTavernScriptScopeKind, string>} */
    const scopeOwnerId = { global: '', preset: '', character: '' };
    /** @type {Record<TauriTavernScriptScopeKind, number>} */
    const scopeVersion = { global: 0, preset: 0, character: 0 };
    /** @type {Map<string, number>} */ const revokedScriptVersions = new Map();
    /** @type {Map<string, number>} */ const inFlightRevokes = new Map();
    /** @type {Set<(snapshot: ScopedScriptRuntimeSnapshot) => void>} */ const stateListeners = new Set();
    let syncSeq = 0, lastAppliedEpoch = 0, committedChatDataRevision = 0, disposed = false;
    const teardown = createRetryableTeardown('TauriTavern: ScopedScriptRuntime teardown failed');
    const pendingScopeHydration = { presetVars: false, characterVars: false, charBooks: false };
    /** @param {{ presetVars?: boolean; characterVars?: boolean; charBooks?: boolean }} m */
    const consumePending = (m) => { if (m.presetVars) pendingScopeHydration.presetVars = false; if (m.characterVars) pendingScopeHydration.characterVars = false; if (m.charBooks) pendingScopeHydration.charBooks = false; };
    /** @type {TauriTavernHelperChatContext} */ let currentContext = {};
    /** @type {Record<string, unknown> | null} */ let latestMirror = null;
    /** @type {ScopedScriptViolation[]} */ let violations = [];

    /** @param {TauriTavernScriptRecord} rec @returns {TauriTavernHelperChatContext} */
    const buildScriptContext = (rec) => {
        const ctx = { ...currentContext, scriptScopeKind: rec.scopeKind, scriptOwnerId: rec.ownerId, scriptId: rec.id };
        if (ctx.contextEpoch !== undefined) ctx.contextEpoch = lastAppliedEpoch;
        return ctx;
    };
    /** @param {TauriTavernScriptScopeKind} scope @param {string} ownerId @param {string} id */
    const findAuthoritativeRecord = (scope, ownerId, id) => recordsByScope[scope].find((r) => r.scopeKind === scope && r.ownerId === ownerId && r.id === id) ?? null;

    /** @param {TauriTavernScriptKey | string} target @returns {TauriTavernScriptKey | null} */
    function resolveScriptKey(target) {
        if (target && typeof target === 'object') return { scope: target.scope, ownerId: target.ownerId ?? '', id: target.id };
        const raw = String(target ?? '');
        for (const match of [(/** @type {TauriTavernScriptRecord} */ r) => makeScriptKey(r.scopeKind, r.ownerId, r.id) === raw, (/** @type {TauriTavernScriptRecord} */ r) => r.id === raw]) {
            for (const scope of SCOPES) {
                const hit = recordsByScope[scope].find(match);
                if (hit) return { scope: hit.scopeKind, ownerId: hit.ownerId, id: hit.id };
            }
        }
        return null;
    }

    /** @returns {Record<string, Array<{ name: string; visible: boolean }>>} */
    function buildAllEnabledButtonsMap() {
        /** @type {Record<string, Array<{ name: string; visible: boolean }>>} */ const out = {};
        /** @type {Map<string, number>} */ const idCounts = new Map();
        /** @type {Array<{ id: string; buttons: Array<{ name: string; visible: boolean }> }>} */ const withButtons = [];
        for (const scope of SCOPES) {
            for (const rec of recordsByScope[scope]) {
                if (!isScriptEffectivelyEnabled(rec) || !isScriptApproved(rec)) continue;
                idCounts.set(rec.id, (idCounts.get(rec.id) ?? 0) + 1);
                if (!rec.buttonEnabled) continue;
                const vis = (rec.buttons || []).filter((b) => b && b.name && b.visible !== false).map((b) => ({ name: b.name, visible: true }));
                if (vis.length === 0) continue;
                out[makeScriptKey(rec.scopeKind, rec.ownerId, rec.id)] = vis;
                withButtons.push({ id: rec.id, buttons: vis });
            }
        }
        for (const item of withButtons) if (idCounts.get(item.id) === 1 && !Object.prototype.hasOwnProperty.call(out, item.id)) out[item.id] = item.buttons;
        return out;
    }

    /** @returns {ScopedScriptRuntimeSnapshot} */
    function getSnapshot() {
        const activeScripts = [...recordsByScope.global, ...recordsByScope.preset, ...recordsByScope.character];
        const pendingApprovals = activeScripts.filter((s) => isScriptEffectivelyEnabled(s) && !isScriptApproved(s));
        /** @type {ScopedScriptVisibleButton[]} */ const visibleButtons = [];
        for (const s of activeScripts) {
            if (!isScriptEffectivelyEnabled(s) || !s.buttonEnabled || !isScriptApproved(s)) continue;
            const scriptKey = makeScriptKey(s.scopeKind, s.ownerId, s.id);
            for (const btn of s.buttons || []) if (btn && btn.name && btn.visible !== false) visibleButtons.push({ scriptKey, scopeKind: s.scopeKind, ownerId: s.ownerId, scriptId: s.id, scriptName: s.name || s.id, name: btn.name });
        }
        return { activeScripts, pendingApprovals, visibleButtons, violations: violations.slice() };
    }
    function notifyState() { if (disposed) return; const snap = getSnapshot(); onStateChange?.(snap); for (const fn of Array.from(stateListeners)) fn(snap); }
    /** @param {TauriTavernScriptScopeKind} scope @param {unknown[]} [collectErrors] */
    function disposeScope(scope, collectErrors) {
        const b = mountedByScope[scope], errors = collectErrors ?? [];
        for (const [key, entry] of Array.from(b.entries())) { try { entry.handle.dispose(); b.delete(key); } catch (err) { errors.push(err); } }
        recordsByScope[scope] = b.size === 0 ? [] : recordsByScope[scope].filter((r) => b.has(makeScriptKey(r.scopeKind, r.ownerId, r.id)));
        if (!collectErrors) throwTeardownErrors(errors, `TauriTavern: Failed to dispose script scope "${scope}"`);
    }

    /** @param {TauriTavernScriptRecord} rec @param {Record<string, Array<{ name: string; visible: boolean }>>} allEnabledButtons @returns {Record<string, unknown>} */
    function projectMirrorForScript(rec, allEnabledButtons) {
        const stamped = stampMirrorEpoch(latestMirror && typeof latestMirror === 'object' ? latestMirror : {}, lastAppliedEpoch) || {};
        const normalized = normalizeMirrorToProjectedShape(stamped, currentContext) || stamped;
        const baseVars = normalized.variables && typeof normalized.variables === 'object' ? /** @type {Record<string, any>} */ (normalized.variables) : {};
        return {
            ...(typeof currentContext.presetName === 'string' ? { presetName: currentContext.presetName } : {}),
            ...(typeof currentContext.userName === 'string' ? { name1: currentContext.userName } : {}),
            ...(typeof currentContext.characterName === 'string' ? { name2: currentContext.characterName } : {}),
            ...(typeof currentContext.characterRegexesEnabled === 'boolean' ? { characterRegexesEnabled: currentContext.characterRegexesEnabled } : {}),
            ...normalized,
            contextEpoch: lastAppliedEpoch,
            variables: { ...baseVars, script: { ...(baseVars.script && typeof baseVars.script === 'object' ? baseVars.script : {}), [rec.id]: rec.data || {} } },
            scriptMeta: { scriptId: rec.id, scriptName: rec.name || rec.id, buttons: rec.buttons || [], allEnabledButtons },
        };
    }

    /** @param {Record<string, unknown>} mirror */
    function extractInitialContext(mirror) {
        /** @type {Record<string, unknown>} */ const out = {};
        for (const k of SNAPSHOT_CTX_KEYS) if (Object.prototype.hasOwnProperty.call(mirror, k) && mirror[k] !== undefined) out[k] = mirror[k];
        return out;
    }

    function broadcastButtonsMirror() {
        const allEnabledButtons = buildAllEnabledButtonsMap();
        for (const scope of SCOPES) {
            for (const { script, handle } of mountedByScope[scope].values()) {
                handle.syncMirror({ contextEpoch: lastAppliedEpoch, scriptMeta: { scriptId: script.id, scriptName: script.name || script.id, buttons: script.buttons || [], allEnabledButtons } }, { reset: false, contextEpoch: lastAppliedEpoch });
            }
        }
    }

    /** @param {TauriTavernScriptScopeKind} scope @param {string} key @param {ScopedSandboxHandle} handle */
    function evictFailedHandle(scope, key, handle) {
        const cur = mountedByScope[scope].get(key);
        if (!cur || cur.handle !== handle) return;
        mountedByScope[scope].delete(key); safeDisposeFailedHandle(handle); notifyState();
    }

    /** @param {TauriTavernScriptScopeKind} scope @param {TauriTavernScriptRecord[]} nextRecords @param {number} [readScopeVer] */
    function applyScopeRecords(scope, nextRecords, readScopeVer) {
        recordsByScope[scope] = nextRecords.slice();
        const bucket = mountedByScope[scope];
        /** @type {Map<string, TauriTavernScriptRecord>} */ const nextRunnable = new Map();
        for (const rec of nextRecords) {
            const ck = makeScriptKey(rec.scopeKind, rec.ownerId, rec.id);
            const blockedByRevoke = inFlightRevokes.has(ck) || (readScopeVer !== undefined && (revokedScriptVersions.get(ck) ?? 0) >= readScopeVer);
            if (!blockedByRevoke && isScriptEffectivelyEnabled(rec) && isScriptApproved(rec)) nextRunnable.set(ck, rec);
        }
        for (const [key, mounted] of Array.from(bucket.entries())) {
            const candidate = nextRunnable.get(key);
            const isFailed = mounted.handle.getLifecycleState?.() === 'failed';
            if (!candidate || candidate.contentSha256 !== mounted.script.contentSha256 || isFailed) {
                if (isFailed) safeDisposeFailedHandle(mounted.handle); else mounted.handle.dispose();
                bucket.delete(key);
            }
        }
        const allEnabledButtons = buildAllEnabledButtonsMap();
        for (const [compositeKey, rec] of nextRunnable.entries()) {
            const existing = bucket.get(compositeKey);
            if (existing && existing.handle.getLifecycleState?.() !== 'failed') {
                existing.script = rec;
                existing.handle.updateContext?.(buildScriptContext(rec), { contextEpoch: lastAppliedEpoch });
                existing.handle.syncMirror({
                    contextEpoch: lastAppliedEpoch,
                    scriptMeta: { scriptId: rec.id, scriptName: rec.name || rec.id, buttons: rec.buttons || [], allEnabledButtons },
                }, { reset: false, contextEpoch: lastAppliedEpoch });
                continue;
            }
            if (existing) { safeDisposeFailedHandle(existing.handle); bucket.delete(compositeKey); }
            const scriptMirror = projectMirrorForScript(rec, allEnabledButtons);
            const { scopeKind: targetScope, ownerId: targetOwnerId, id: targetId } = rec;
            /** @type {ScopedSandboxHandle | null} */ let mountedHandle = null;
            const handle = mountSandbox({
                container, html: buildHeadlessScriptHtml(rec), context: buildScriptContext(rec), bridge,
                getContext: () => buildScriptContext(findAuthoritativeRecord(targetScope, targetOwnerId, targetId) ?? rec),
                initialContext: extractInitialContext(scriptMirror), initialMirror: scriptMirror, contextEpoch: lastAppliedEpoch,
                trustTier: 'trusted', sandboxAttr: TAVERN_TRUSTED_SANDBOX_ATTR, iframeName: `tt-script-${compositeKey}`, headless: true,
                ...(onToast ? { onToast } : {}),
                onMountFailed: () => { if (!disposed && mountedHandle) evictFailedHandle(scope, compositeKey, mountedHandle); },
                onViolation: (v) => {
                    if (disposed) return;
                    const live = findAuthoritativeRecord(targetScope, targetOwnerId, targetId) ?? rec;
                    const item = { scriptKey: compositeKey, scopeKind: targetScope, ownerId: targetOwnerId, scriptId: targetId, scriptName: live.name || targetId, code: v.code, message: v.message, operation: v.operation };
                    violations = [...violations.slice(-19), item]; onViolation?.(item); notifyState();
                },
                onReplaceScriptButtons: async (_scriptId, buttons) => {
                    const normalized = Array.isArray(buttons) ? buttons.filter((b) => b && typeof b.name === 'string' && b.name.trim()).map((b) => ({ name: String(b.name), visible: b.visible !== false })) : [];
                    const currentBefore = findAuthoritativeRecord(targetScope, targetOwnerId, targetId);
                    if (disposed || !currentBefore || !mountedByScope[scope].has(compositeKey)) return normalized;
                    if (typeof bridge.updateScriptButtons === 'function') await bridge.updateScriptButtons({ scope: currentBefore.scopeKind, ownerId: currentBefore.ownerId, id: currentBefore.id, buttons: normalized });
                    const currentAfter = findAuthoritativeRecord(targetScope, targetOwnerId, targetId), mountedAfter = mountedByScope[scope].get(compositeKey);
                    if (disposed || !currentAfter || !mountedAfter) return normalized;
                    currentAfter.buttons = normalized; mountedAfter.script = currentAfter; broadcastButtonsMirror(); notifyState();
                    return normalized;
                },
            });
            mountedHandle = handle;
            if (handle.getLifecycleState?.() === 'failed') { safeDisposeFailedHandle(handle); continue; }
            bucket.set(compositeKey, { script: rec, handle });
        }
    }

    /** @param {TauriTavernScriptScopeKind} scope @param {string} [ownerId] */
    async function reconcileScope(scope, ownerId) {
        if (disposed || !SCOPES.includes(scope) || typeof bridge.listScopeScripts !== 'function') return getSnapshot();
        const activeOwner = scope === 'global' ? '' : scopeOwnerId[scope], targetOwner = ownerId !== undefined ? String(ownerId ?? '').trim() : activeOwner;
        if (scope !== 'global' && targetOwner !== activeOwner) return getSnapshot();
        const myScopeVer = ++scopeVersion[scope], myEpoch = lastAppliedEpoch;
        const nextRecords = scope === 'global' || activeOwner ? await bridge.listScopeScripts(scope, activeOwner) : [];
        if (disposed || myScopeVer !== scopeVersion[scope] || myEpoch !== lastAppliedEpoch || (scope !== 'global' && scopeOwnerId[scope] !== activeOwner)) return getSnapshot();
        applyScopeRecords(scope, nextRecords, myScopeVer); broadcastButtonsMirror(); notifyState();
        return getSnapshot();
    }

    /** @param {TauriTavernHelperChatContext} nextContext @param {Record<string, unknown> | null} [mirrorSnapshot] @param {{ epoch?: number; contextEpoch?: number; resetOnSwitch?: boolean; mirror?: Record<string, unknown> | null }} [syncOptions] */
    async function syncContext(nextContext, mirrorSnapshot = null, syncOptions = {}) {
        if (disposed) return getSnapshot();
        const outerCheck = readConsistentEpochs([syncOptions, nextContext], lastAppliedEpoch);
        if (!outerCheck.ok) return getSnapshot();
        const epoch = outerCheck.epoch;
        const prevScopeCtx = buildScopeContext(currentContext), prevScopeSig = JSON.stringify(prevScopeCtx);
        const prevPreset = scopeOwnerId.preset, prevCharOwner = scopeOwnerId.character;
        const prevFloorSig = `${currentContext.messageId ?? ''}:${currentContext.swipeId ?? ''}`;
        const nextCtx = nextContext && typeof nextContext === 'object' ? { ...nextContext } : {};
        const nextScopeCtx = buildScopeContext(nextCtx), nextScopeSig = JSON.stringify(nextScopeCtx);
        const nextPreset = String(nextCtx.presetName ?? '').trim();
        const nextCharOwner = String(nextCtx.characterId ?? nextCtx.characterName ?? '').trim();
        const nextFloorSig = `${nextCtx.messageId ?? ''}:${nextCtx.swipeId ?? ''}`;
        const realChatChanged = syncSeq > 0 && isRealChatSwitch(prevScopeCtx, nextScopeCtx);
        const presetOwnerChanged = prevPreset !== nextPreset, charOwnerChanged = prevCharOwner !== nextCharOwner;
        const charLifecycleChanged = charOwnerChanged || (realChatChanged && Boolean(prevCharOwner || nextCharOwner));
        const floorChanged = syncSeq > 0 && nextFloorSig !== prevFloorSig;
        const scopeSigChanged = syncSeq > 0 && nextScopeSig !== prevScopeSig;
        const identityChanged = syncSeq > 0 && (realChatChanged || presetOwnerChanged || charOwnerChanged || charLifecycleChanged || scopeSigChanged);
        const prospectiveEpoch = identityChanged ? Math.max(lastAppliedEpoch + 1, epoch ?? 0) : (epoch !== undefined && epoch > lastAppliedEpoch ? epoch : lastAppliedEpoch);
        const nextPending = {
            presetVars: realChatChanged || syncSeq === 0 ? Boolean(nextPreset) : (presetOwnerChanged ? Boolean(nextPreset) : pendingScopeHydration.presetVars),
            characterVars: realChatChanged || syncSeq === 0 ? Boolean(nextCharOwner) : (charOwnerChanged ? Boolean(nextCharOwner) : pendingScopeHydration.characterVars),
            charBooks: realChatChanged || syncSeq === 0 ? Boolean(nextCharOwner) : (charOwnerChanged ? Boolean(nextCharOwner) : pendingScopeHydration.charBooks),
        };
        const rawCandidate = mirrorSnapshot && typeof mirrorSnapshot === 'object' ? /** @type {Record<string, unknown>} */ (mirrorSnapshot)
            : (syncOptions?.mirror && typeof syncOptions.mirror === 'object' ? /** @type {Record<string, unknown>} */ (syncOptions.mirror) : null);
        /** @type {Record<string, unknown> | null} */ let validMirror = null;
        let validSameRevPending = false, validIsRaw = false, validEpoch = prospectiveEpoch, candidateRejected = false;
        /** @type {number | undefined} */ let validRev = undefined;
        let validMatches = { presetVars: false, characterVars: false, charBooks: false, any: false };
        if (rawCandidate) {
            const mirrorExtraOpts = epoch !== undefined && epoch >= prospectiveEpoch ? { epoch } : undefined;
            const check = validateMirrorIdentityAndEpoch(rawCandidate, nextScopeCtx, prospectiveEpoch, mirrorExtraOpts);
            const outerConflict = epoch !== undefined && epoch < prospectiveEpoch && check.epoch !== undefined && check.epoch !== epoch;
            const candRev = typeof rawCandidate.revision === 'number' ? rawCandidate.revision : undefined;
            const candIsRaw = isRawSnapshotDtoPayload(rawCandidate, false);
            const candEpochAdvances = check.epoch !== undefined && check.epoch > (identityChanged ? prospectiveEpoch : lastAppliedEpoch);
            const currentBaseRev = realChatChanged ? 0 : Math.max(committedChatDataRevision, readChatDataRevision(latestMirror));
            const candMatches = getPendingScopeMatches(rawCandidate, nextPending, nextScopeCtx, { isRawSnapshot: candIsRaw });
            const candEmptyReset = Boolean(!realChatChanged && rawCandidate.reset && !hasMirrorChatData(rawCandidate) && !isScriptMetaOnlyPayload(rawCandidate));
            const candStale = candEmptyReset || isStaleMirrorSnapshot(rawCandidate, candRev, currentBaseRev, realChatChanged, {
                pendingScopes: nextPending, epochAdvances: candEpochAdvances, expectedScopeCtx: nextScopeCtx, isRawSnapshot: candIsRaw,
            });
            if (check.ok && !outerConflict && !candStale) {
                validMirror = rawCandidate; validIsRaw = candIsRaw; validRev = candRev; validMatches = candMatches;
                if (check.epoch !== undefined && check.epoch > validEpoch) validEpoch = check.epoch;
                validSameRevPending = Boolean(!realChatChanged && currentBaseRev > 0 && typeof candRev === 'number' && candRev === currentBaseRev && candMatches.any);
            } else { candidateRejected = true; }
        }
        let effectiveEpoch = !candidateRejected ? validEpoch : (identityChanged ? lastAppliedEpoch + 1 : lastAppliedEpoch);
        if (effectiveEpoch > lastAppliedEpoch) lastAppliedEpoch = effectiveEpoch;
        const mySeq = ++syncSeq;
        if (identityChanged || !candidateRejected) currentContext = nextCtx;
        if (realChatChanged) committedChatDataRevision = 0;
        pendingScopeHydration.presetVars = nextPending.presetVars;
        pendingScopeHydration.characterVars = nextPending.characterVars;
        pendingScopeHydration.charBooks = nextPending.charBooks;
        const shouldReset = Boolean(realChatChanged && syncOptions?.resetOnSwitch !== false);
        const validScriptMetaOnly = Boolean(validMirror && isScriptMetaOnlyPayload(validMirror) && !shouldReset);
        /** @type {Record<string, unknown> | null} */ let mirrorToPush = null;
        if (validScriptMetaOnly && validMirror) {
            if (identityChanged && latestMirror) latestMirror = pruneLatestMirrorForSameChatSwitch(latestMirror, { presetChanged: presetOwnerChanged, charChanged: charOwnerChanged, floorChanged, effectiveEpoch, nextContext: nextCtx });
            latestMirror = stampMirrorEpoch({ ...(latestMirror || {}), scriptMeta: validMirror.scriptMeta }, effectiveEpoch);
            mirrorToPush = stampMirrorEpoch(validMirror, effectiveEpoch);
        } else if (validMirror && validSameRevPending && !shouldReset) {
            if (identityChanged && latestMirror) latestMirror = pruneLatestMirrorForSameChatSwitch(latestMirror, { presetChanged: presetOwnerChanged, charChanged: charOwnerChanged, floorChanged, effectiveEpoch, nextContext: nextCtx });
            latestMirror = mergeSameRevPendingScopeMirror(latestMirror, validMirror, validMatches, effectiveEpoch, nextScopeCtx, { isRawSnapshot: validIsRaw });
            consumePending(validMatches);
            mirrorToPush = buildSameRevPendingPushMirror(validMirror, validMatches, effectiveEpoch, nextScopeCtx, validRev, { isRawSnapshot: validIsRaw });
        } else if (validMirror || shouldReset) {
            const raw = validMirror ?? createEmptyResetMirror(effectiveEpoch);
            const stamped = stampMirrorEpoch(raw, effectiveEpoch) || { contextEpoch: effectiveEpoch };
            delete stamped.reset;
            const stored = validMirror ? (normalizeMirrorToProjectedShape(stamped, nextScopeCtx) || stamped) : stamped;
            const nextChatRev = readChatDataRevision(raw);
            if (shouldReset) committedChatDataRevision = nextChatRev;
            else if (nextChatRev > committedChatDataRevision) committedChatDataRevision = nextChatRev;
            if (nextChatRev > 0) stored.revision = nextChatRev;
            latestMirror = stored;
            consumePending(getPendingScopeMatches(raw, pendingScopeHydration, nextScopeCtx, { isRawSnapshot: validIsRaw }));
            mirrorToPush = shouldReset ? { ...stored, reset: true } : stored;
        } else if (realChatChanged) {
            latestMirror = null;
        } else if (identityChanged && latestMirror) {
            latestMirror = pruneLatestMirrorForSameChatSwitch(latestMirror, { presetChanged: presetOwnerChanged, charChanged: charOwnerChanged, floorChanged, effectiveEpoch, nextContext: nextCtx });
        } else if (latestMirror) {
            latestMirror = stampMirrorEpoch(latestMirror, effectiveEpoch);
        }
        if (presetOwnerChanged) { disposeScope('preset'); scopeOwnerId.preset = nextPreset; }
        if (charLifecycleChanged) { disposeScope('character'); scopeOwnerId.character = nextCharOwner; }

        const capturedScopeVersions = { global: ++scopeVersion.global, preset: ++scopeVersion.preset, character: ++scopeVersion.character };
        for (const scope of SCOPES) {
            for (const entry of mountedByScope[scope].values()) {
                const updatedEpoch = entry.handle.updateContext?.(buildScriptContext(entry.script), { contextEpoch: effectiveEpoch });
                if (typeof updatedEpoch === 'number' && Number.isFinite(updatedEpoch) && updatedEpoch > effectiveEpoch) {
                    effectiveEpoch = updatedEpoch; lastAppliedEpoch = updatedEpoch;
                    if (latestMirror) latestMirror = stampMirrorEpoch(latestMirror, effectiveEpoch);
                    if (mirrorToPush) mirrorToPush = stampMirrorEpoch(mirrorToPush, effectiveEpoch);
                }
                if (mirrorToPush) pushMirrorToHandle(entry.handle, mirrorToPush, { reset: shouldReset, contextEpoch: effectiveEpoch });
            }
        }
        if (typeof bridge.listScopeScripts !== 'function') { notifyState(); return getSnapshot(); }

        const [globalScripts, presetScripts, charScripts] = await Promise.all([
            bridge.listScopeScripts('global', ''),
            nextPreset ? bridge.listScopeScripts('preset', nextPreset) : Promise.resolve([]),
            nextCharOwner ? bridge.listScopeScripts('character', nextCharOwner) : Promise.resolve([]),
        ]);
        if (disposed || mySeq !== syncSeq || effectiveEpoch < lastAppliedEpoch) return getSnapshot();

        /** @type {Record<TauriTavernScriptScopeKind, TauriTavernScriptRecord[]>} */ const fetchedByScope = { global: globalScripts, preset: presetScripts, character: charScripts };
        /** @type {Record<TauriTavernScriptScopeKind, boolean>} */ const ownerChangedByScope = { global: false, preset: presetOwnerChanged, character: charLifecycleChanged };
        /** @type {TauriTavernScriptScopeKind[]} */ const staleChangedScopes = [];
        for (const s of SCOPES) {
            if (scopeVersion[s] === capturedScopeVersions[s]) recordsByScope[s] = fetchedByScope[s].slice();
            else if (ownerChangedByScope[s]) staleChangedScopes.push(s);
        }
        let appliedCount = 0;
        for (const s of SCOPES) if (scopeVersion[s] === capturedScopeVersions[s]) { applyScopeRecords(s, fetchedByScope[s], capturedScopeVersions[s]); appliedCount += 1; }
        if (appliedCount > 0 && appliedCount < SCOPES.length) broadcastButtonsMirror();
        notifyState();
        for (const s of staleChangedScopes) void reconcileScope(s, scopeOwnerId[s]);
        return getSnapshot();
    }

    /** @param {Record<string, unknown> | null} mirrorPatch @param {number | { epoch?: number; contextEpoch?: number; reset?: boolean; revision?: number; dataRevision?: number }} [syncOpts] */
    function applyMirrorPatch(mirrorPatch, syncOpts) {
        if (disposed || !mirrorPatch || typeof mirrorPatch !== 'object') return false;
        const optsObj = typeof syncOpts === 'object' && syncOpts !== null ? syncOpts : null;
        const curScope = buildScopeContext(currentContext);
        const validation = validateMirrorIdentityAndEpoch(mirrorPatch, curScope, lastAppliedEpoch, optsObj);
        if (!validation.ok) return false;
        const requestedReset = Boolean(mirrorPatch.reset || optsObj?.reset);
        const explicitRev = typeof syncOpts === 'number'
            ? syncOpts : (typeof optsObj?.dataRevision === 'number' ? optsObj.dataRevision : (typeof optsObj?.revision === 'number' ? optsObj.revision : undefined));
        const patchRev = explicitRev !== undefined ? explicitRev : (typeof mirrorPatch.revision === 'number' ? mirrorPatch.revision : undefined);
        const currentBaseRev = Math.max(committedChatDataRevision, readChatDataRevision(latestMirror));
        const epochAdvances = validation.epoch !== undefined && validation.epoch > lastAppliedEpoch;
        const scriptMetaOnly = isScriptMetaOnlyPayload(mirrorPatch) && !requestedReset;
        if (requestedReset && !hasMirrorChatData(mirrorPatch) && !scriptMetaOnly) return false;
        const isRaw = isRawSnapshotDtoPayload(mirrorPatch, false);
        const patchMatches = getPendingScopeMatches(mirrorPatch, pendingScopeHydration, curScope, { isRawSnapshot: isRaw });
        if (isStaleMirrorSnapshot(mirrorPatch, patchRev, currentBaseRev, false, {
            pendingScopes: pendingScopeHydration, epochAdvances, expectedScopeCtx: curScope, isRawSnapshot: isRaw,
        })) return false;
        const effectiveEpoch = validation.epoch !== undefined ? validation.epoch : lastAppliedEpoch;
        if (effectiveEpoch > lastAppliedEpoch) lastAppliedEpoch = effectiveEpoch;
        const isSameRevPending = Boolean(!scriptMetaOnly && currentBaseRev > 0 && typeof patchRev === 'number' && patchRev === currentBaseRev && patchMatches.any);
        const nextChatRev = readChatDataRevision(mirrorPatch, patchRev);
        const stored = stampMirrorEpoch(mirrorPatch, effectiveEpoch) || { contextEpoch: effectiveEpoch };
        delete stored.reset;
        if (!scriptMetaOnly && !isSameRevPending && nextChatRev > 0) {
            if (nextChatRev > committedChatDataRevision) committedChatDataRevision = nextChatRev;
            stored.revision = nextChatRev;
        }
        /** @type {Record<string, unknown>} */ let pushMirror = stored;
        if (isSameRevPending) {
            latestMirror = mergeSameRevPendingScopeMirror(latestMirror, mirrorPatch, patchMatches, effectiveEpoch, curScope, { isRawSnapshot: isRaw });
            pushMirror = buildSameRevPendingPushMirror(mirrorPatch, patchMatches, effectiveEpoch, curScope, patchRev, { isRawSnapshot: isRaw });
        } else if (scriptMetaOnly) {
            latestMirror = stampMirrorEpoch({ ...(latestMirror || {}), scriptMeta: mirrorPatch.scriptMeta }, effectiveEpoch);
        } else {
            const prevNorm = normalizeMirrorToProjectedShape(latestMirror, curScope);
            const nextNorm = normalizeMirrorToProjectedShape(stored, curScope) || stored;
            const prevVars = prevNorm && typeof prevNorm.variables === 'object' && prevNorm.variables ? /** @type {Record<string, any>} */ (prevNorm.variables) : null;
            const nextVars = nextNorm.variables && typeof nextNorm.variables === 'object' ? /** @type {Record<string, any>} */ (nextNorm.variables) : null;
            latestMirror = { ...(prevNorm || {}), ...nextNorm, ...(prevVars && nextVars ? { variables: mergeProjectedVariables(prevVars, nextVars, curScope) } : {}) };
            pushMirror = nextNorm;
        }
        consumePending(patchMatches);
        const pushArg = scriptMetaOnly
            ? { reset: false, contextEpoch: effectiveEpoch }
            : (typeof syncOpts === 'number'
                ? { revision: syncOpts, reset: false, contextEpoch: effectiveEpoch }
                : { ...(typeof optsObj?.revision === 'number' ? { revision: optsObj.revision } : {}), ...(typeof optsObj?.dataRevision === 'number' ? { dataRevision: optsObj.dataRevision } : {}), reset: false, contextEpoch: effectiveEpoch });
        for (const scope of SCOPES) for (const { handle } of mountedByScope[scope].values()) pushMirrorToHandle(handle, pushMirror, pushArg);
        return true;
    }

    const unsubscribeScopeChanged = subscribeScopeChanges && typeof bridge.onScriptScopeChanged === 'function'
        ? bridge.onScriptScopeChanged(({ scope, ownerId }) => { void reconcileScope(scope, ownerId); }) : () => {};

    return {
        syncContext, reconcileScope, getSnapshot,
        /** @param {Record<string, unknown> | null} nextMirror @param {number} [epoch] */
        refreshMirror(nextMirror, epoch) { return applyMirrorPatch(nextMirror, epoch !== undefined ? { epoch } : undefined); },
        /** @param {Record<string, unknown>} mirrorPatch @param {number | { epoch?: number; contextEpoch?: number; reset?: boolean; revision?: number; dataRevision?: number }} [syncOpts] */
        syncMirror(mirrorPatch, syncOpts) { applyMirrorPatch(mirrorPatch, syncOpts); },
        /** @param {(snapshot: ScopedScriptRuntimeSnapshot) => void} listener */
        subscribe(listener) { if (disposed) return () => {}; stateListeners.add(listener); return () => { stateListeners.delete(listener); }; },
        /** @param {(TauriTavernScriptKey & { expectedSha256: string }) | string} target @param {string} [legacySha] */
        async approveScript(target, legacySha) {
            if (disposed || typeof bridge.approveScript !== 'function') return getSnapshot();
            const key = typeof target === 'object' && target ? { scope: target.scope, ownerId: target.ownerId ?? '', id: target.id } : resolveScriptKey(target);
            const expectedSha256 = typeof target === 'object' && target ? target.expectedSha256 : String(legacySha ?? '');
            if (!key) return getSnapshot();
            scopeVersion[key.scope] += 1;
            revokedScriptVersions.delete(makeScriptKey(key.scope, key.ownerId, key.id));
            await bridge.approveScript({ ...key, expectedSha256 });
            return disposed ? getSnapshot() : reconcileScope(key.scope, key.ownerId);
        },
        /** @param {TauriTavernScriptKey | string} target */
        async revokeScriptApproval(target) {
            if (disposed || typeof bridge.revokeScriptApproval !== 'function') return getSnapshot();
            const key = resolveScriptKey(target);
            if (!key) return getSnapshot();
            const ck = makeScriptKey(key.scope, key.ownerId, key.id);
            revokedScriptVersions.set(ck, ++scopeVersion[key.scope]);
            inFlightRevokes.set(ck, (inFlightRevokes.get(ck) ?? 0) + 1);
            const mounted = mountedByScope[key.scope].get(ck);
            if (mounted) { mounted.handle.dispose(); mountedByScope[key.scope].delete(ck); }
            const cached = findAuthoritativeRecord(key.scope, key.ownerId, key.id);
            if (cached) cached.approvedSha256 = null;
            broadcastButtonsMirror(); notifyState();
            try { await bridge.revokeScriptApproval(key); } finally {
                const rem = (inFlightRevokes.get(ck) ?? 1) - 1;
                if (rem <= 0) inFlightRevokes.delete(ck); else inFlightRevokes.set(ck, rem);
            }
            if (disposed) return getSnapshot();
            revokedScriptVersions.set(ck, ++scopeVersion[key.scope]);
            const mountedAfter = mountedByScope[key.scope].get(ck);
            if (mountedAfter) { mountedAfter.handle.dispose(); mountedByScope[key.scope].delete(ck); }
            return reconcileScope(key.scope, key.ownerId);
        },
        /** @param {TauriTavernScriptKey | string} target @param {string} buttonName */
        triggerButton(target, buttonName) {
            if (disposed) return false;
            const resolved = resolveScriptKey(target);
            if (!resolved) return false;
            const ck = makeScriptKey(resolved.scope, resolved.ownerId, resolved.id);
            const entry = mountedByScope[resolved.scope].get(ck);
            if (!entry) return false;
            if (entry.handle.getLifecycleState?.() === 'failed') { evictFailedHandle(resolved.scope, ck, entry.handle); return false; }
            const eventName = `script_button:${entry.script.id}:${buttonName}`;
            if (typeof entry.handle.sendEvent === 'function') entry.handle.sendEvent(eventName, [buttonName]); else entry.handle.emitEvent(eventName, [buttonName]);
            return true;
        },
        clearViolations() { if (disposed) return; violations = []; notifyState(); },
        dispose() {
            if (teardown.isCompleted()) return;
            if (!disposed) {
                disposed = true; committedChatDataRevision = 0; stateListeners.clear(); violations = [];
                pendingScopeHydration.presetVars = false; pendingScopeHydration.characterVars = false; pendingScopeHydration.charBooks = false;
            }
            teardown.run((step, errors) => {
                step('unsubScope', () => unsubscribeScopeChanged());
                for (const s of ['character', 'preset', 'global']) disposeScope(/** @type {TauriTavernScriptScopeKind} */ (s), errors);
            });
        },
    };
}
