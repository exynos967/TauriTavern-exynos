// @ts-check

import {
    buildScopeContext,
    collectValidationBoxes,
    extractNonEmptyCharBooks,
    isRawSnapshotDtoPayload,
    isScriptIdentityValid,
    isScriptMetaValid,
    normalizeCharBooks,
    normalizeChatRef,
    readConsistentEpochs,
    validateMirrorIdentityAndEpoch,
} from './mirror-validation.js';

/** @param {unknown} v @returns {string} */
const str = (v) => (typeof v === 'string' ? v.trim() : '');
/** @param {unknown} v @returns {string} */
const normChar = (v) => str(v).replace(/\.png$/i, '');
/** @param {string} s @returns {string} */
const stripJsonl = (s) => s.replace(/\.jsonl$/i, '');
/** @param {unknown} v @returns {boolean} */
const isPlainObj = (v) => v !== null && typeof v === 'object' && !Array.isArray(v);

const EPOCH_BOX_KEYS = ['scopeContext', 'identity', 'context', 'snapshot', 'mirror'];

/** @param {Record<string, any>} obj @param {WeakMap<object, Record<string, any>>} [seen] @returns {Record<string, any>} */
function stripBoxEpochs(obj, seen = new WeakMap()) {
    const existing = seen.get(obj);
    if (existing) return existing;
    /** @type {Record<string, any>} */ const copy = { ...obj };
    delete copy.epoch;
    delete copy.contextEpoch;
    seen.set(obj, copy);
    for (const k of EPOCH_BOX_KEYS) {
        if (isPlainObj(copy[k])) copy[k] = stripBoxEpochs(copy[k], seen);
    }
    return copy;
}

/**
 * Recursively strips stale epoch alias fields (`epoch`, `contextEpoch`) across all validator-recognized
 * boxes (top-level, `identity`, `context`, `snapshot`, `mirror`, and nested boxes) and stamps canonical `contextEpoch`.
 *
 * @param {Record<string, unknown> | null | undefined} mirror
 * @param {number} effectiveEpoch
 * @returns {Record<string, unknown> | null}
 */
export function stampMirrorEpoch(mirror, effectiveEpoch) {
    if (!mirror || typeof mirror !== 'object') return null;
    const next = stripBoxEpochs(mirror);
    next.contextEpoch = effectiveEpoch;
    return next;
}

/** @param {number} [contextEpoch] @returns {Record<string, unknown>} */
export function createEmptyResetMirror(contextEpoch) {
    return {
        reset: true,
        ...(typeof contextEpoch === 'number' ? { contextEpoch } : {}),
        revision: 0,
        chat: [],
        chatId: '',
        chatMetadata: {},
        characterId: null,
        characters: [],
        name2: '',
        variables: {},
        messageVariables: {},
        latestMessageVariables: {},
        lastMessageId: -1,
        latestSwipeId: 0,
    };
}

/** @param {Record<string, any>} obj @returns {{ ok: boolean; chatKey: string; chatId: string; chatRefVal: unknown; chatRef: ReturnType<typeof normalizeChatRef>; presetDefined: boolean; preset: string; charId: string; groupId: string; kind: string }} */
function inspectDeclaredIdentity(obj) {
    const bad = { ok: false, chatKey: '', chatId: '', chatRefVal: undefined, chatRef: null, presetDefined: false, preset: '', charId: '', groupId: '', kind: '' };
    const boxes = collectValidationBoxes(obj);
    /** @type {Set<string>} */ const chatKeys = new Set();
    /** @type {Set<string>} */ const chatIds = new Set();
    /** @type {Set<string>} */ const presets = new Set();
    /** @type {Set<string>} */ const charIds = new Set();
    /** @type {Set<string>} */ const groupIds = new Set();
    /** @type {Set<string>} */ const kinds = new Set();
    let presetDefined = false;
    let chatRefVal = undefined;
    /** @type {ReturnType<typeof normalizeChatRef>} */ let chatRef = null;
    for (const b of boxes) {
        for (const k of ['chatKey', 'stableChatId', 'stable_chat_id']) {
            const v = str(b[k]);
            if (!v) continue;
            chatKeys.add(v);
            if (v.startsWith('char:')) {
                kinds.add('character');
                const idx = v.indexOf(':', 5);
                if (idx !== -1) { const cn = normChar(v.slice(5, idx)); if (cn) charIds.add(cn); }
            } else if (v.startsWith('group:')) {
                kinds.add('group');
                const gid = v.slice(6).trim();
                if (gid) groupIds.add(gid);
            }
        }
        for (const k of ['chatId', 'chat_id']) { const v = str(b[k]); if (v) chatIds.add(v); }
        for (const k of ['groupId', 'group_id']) { const v = str(b[k]); if (v) { groupIds.add(v); kinds.add('group'); } }
        const hasCamelRef = Object.prototype.hasOwnProperty.call(b, 'chatRef') && b.chatRef !== undefined;
        const hasSnakeRef = Object.prototype.hasOwnProperty.call(b, 'chat_ref') && b.chat_ref !== undefined;
        if (hasCamelRef && hasSnakeRef && ((b.chatRef === null) !== (b.chat_ref === null))) return bad;
        for (const rk of ['chatRef', 'chat_ref']) {
            if (b[rk] !== undefined && b[rk] !== null) {
                const nr = normalizeChatRef(b[rk]);
                if (!nr || !nr.valid || (chatRef && chatRef.chatKey !== nr.chatKey)) return bad;
                chatRef = nr;
                chatRefVal = b[rk];
                if (nr.kind === 'character') {
                    kinds.add('character');
                    const cn = normChar(nr.characterId);
                    if (cn) charIds.add(cn);
                } else if (nr.kind === 'group') {
                    kinds.add('group');
                    if (nr.chatId) { groupIds.add(nr.chatId); chatIds.add(nr.chatId); }
                }
            }
        }
        for (const k of ['presetName', 'preset_name']) { if (typeof b[k] === 'string') { presetDefined = true; presets.add(b[k].trim()); } }
        for (const k of ['characterStorageId', 'character_storage_id', 'characterId', 'character_id']) { const cn = normChar(b[k]); if (cn) charIds.add(cn); }
    }
    if (chatKeys.size > 1 || presets.size > 1 || charIds.size > 1 || groupIds.size > 1 || kinds.size > 1) return bad;
    const chatKey = chatKeys.size === 1 ? (Array.from(chatKeys)[0] ?? '') : '';
    const groupId = groupIds.size === 1 ? (Array.from(groupIds)[0] ?? '') : '';
    let chatId = '';
    if (chatIds.size > 0) {
        const list = Array.from(chatIds);
        chatId = list[0] ?? '';
        const stem0 = stripJsonl(chatId);
        for (const candidate of list.slice(1)) if (candidate !== chatId && stripJsonl(candidate) !== stem0) return bad;
    }
    if (chatKey && chatId && !chatRef) {
        const allowed = new Set([chatKey, stripJsonl(chatKey)]);
        if (chatKey.startsWith('char:')) {
            const idx = chatKey.indexOf(':', 5);
            if (idx !== -1) { allowed.add(chatKey.slice(idx + 1)); allowed.add(stripJsonl(chatKey.slice(idx + 1))); }
        } else if (chatKey.startsWith('group:')) {
            allowed.add(chatKey.slice(6));
            allowed.add(stripJsonl(chatKey.slice(6)));
        }
        if (!allowed.has(chatId) && !allowed.has(stripJsonl(chatId))) return bad;
    }
    if (chatRef && chatKey && (chatKey.startsWith('group:') || chatKey.startsWith('char:')) && chatRef.chatKey !== chatKey) return bad;
    if (chatRef && chatId && chatId !== chatRef.chatId && stripJsonl(chatId) !== stripJsonl(chatRef.chatId) && chatId !== chatKey) return bad;
    if (groupId && chatRef && (chatRef.kind !== 'group' || groupId !== chatRef.chatId)) return bad;
    return {
        ok: true, chatKey, chatId, chatRefVal, chatRef, presetDefined, groupId,
        preset: presets.size === 1 ? (Array.from(presets)[0] ?? '') : '',
        charId: charIds.size === 1 ? (Array.from(charIds)[0] ?? '') : '',
        kind: kinds.size === 1 ? (Array.from(kinds)[0] ?? '') : '',
    };
}

/** @param {ReturnType<typeof inspectDeclaredIdentity>} cand @param {ReturnType<typeof inspectDeclaredIdentity>} canon @returns {boolean} */
function chatIdentityMatchesCanonical(cand, canon) {
    /** @type {Set<string>} */ const allowedIds = new Set();
    /** @type {Set<string>} */ const allowedStems = new Set();
    const addAllowed = (/** @type {string} */ raw) => {
        if (!raw) return;
        allowedIds.add(raw);
        const st = stripJsonl(raw);
        if (st) allowedStems.add(st);
    };
    addAllowed(canon.chatKey);
    addAllowed(canon.chatId);
    if (canon.chatRef && canon.chatRef.valid) { addAllowed(canon.chatRef.chatKey); addAllowed(canon.chatRef.chatId); }
    if (canon.chatKey.startsWith('char:')) {
        const idx = canon.chatKey.indexOf(':', 5);
        if (idx !== -1) addAllowed(canon.chatKey.slice(idx + 1));
    } else if (canon.chatKey.startsWith('group:')) {
        addAllowed(canon.chatKey.slice(6));
    }
    const canonKey = canon.chatKey || (canon.chatRef && canon.chatRef.valid ? canon.chatRef.chatKey : '');
    if (cand.chatKey) {
        if (canonKey && cand.chatKey !== canonKey) return false;
        if (!canonKey && !allowedIds.has(cand.chatKey) && !allowedStems.has(stripJsonl(cand.chatKey))) return false;
    }
    if (cand.chatId && !allowedIds.has(cand.chatId) && !allowedStems.has(stripJsonl(cand.chatId))) return false;
    if (cand.chatRef && cand.chatRef.valid) {
        if (canon.chatRef && canon.chatRef.valid) {
            if (cand.chatRef.kind !== canon.chatRef.kind) return false;
            if (cand.chatRef.kind === 'group' && cand.chatRef.chatId !== canon.chatRef.chatId) return false;
            if (cand.chatRef.kind === 'character' && (normChar(cand.chatRef.characterId) !== normChar(canon.chatRef.characterId)
                || (cand.chatRef.chatId !== canon.chatRef.chatId && stripJsonl(cand.chatRef.chatId) !== stripJsonl(canon.chatRef.chatId)))) return false;
        } else {
            const refKeyOk = Boolean(canonKey && cand.chatRef.chatKey === canonKey);
            const refIdOk = allowedIds.has(cand.chatRef.chatId) || allowedStems.has(stripJsonl(cand.chatRef.chatId));
            if (canon.chatKey && (canon.chatKey.startsWith('group:') || canon.chatKey.startsWith('char:'))) { if (!refKeyOk) return false; }
            else if (!refKeyOk && !refIdOk) return false;
            if (cand.chatRef.kind === 'character' && canon.charId && normChar(cand.chatRef.characterId) !== canon.charId) return false;
        }
    }
    return true;
}

/** @param {Record<string, any>} snap @param {Record<string, any>} fb @param {Record<string, any> | null} targetContext @returns {boolean} */
function isRawSnapshotConsistent(snap, fb, targetContext) {
    const epochBoxes = collectValidationBoxes(snap, targetContext ? [fb, targetContext] : fb);
    if (!readConsistentEpochs(epochBoxes, 0).ok) return false;
    const targetScope = targetContext && typeof targetContext === 'object' ? buildScopeContext(targetContext) : {};
    const isBoot = !(targetContext && typeof targetContext === 'object');
    for (const o of collectValidationBoxes(snap, fb)) {
        if (!isScriptMetaValid(o.scriptMeta, targetScope, isBoot) || !isScriptIdentityValid(o, targetScope, isBoot)) return false;
    }
    const snapInfo = inspectDeclaredIdentity(snap);
    const fbInfo = inspectDeclaredIdentity(fb);
    if (!snapInfo.ok || !fbInfo.ok) return false;
    const targetInfo = targetContext && typeof targetContext === 'object' ? inspectDeclaredIdentity(targetContext) : null;
    if (targetInfo && !targetInfo.ok) return false;

    if (fbInfo.presetDefined && snapInfo.preset && snapInfo.preset !== fbInfo.preset) return false;
    if (snapInfo.presetDefined && fbInfo.preset && fbInfo.preset !== snapInfo.preset) return false;
    if (snapInfo.charId && fbInfo.charId && snapInfo.charId !== fbInfo.charId) return false;
    if (snapInfo.groupId && fbInfo.groupId && snapInfo.groupId !== fbInfo.groupId) return false;
    if (snapInfo.kind && fbInfo.kind && snapInfo.kind !== fbInfo.kind) return false;
    if (targetInfo) {
        if (targetInfo.presetDefined && snapInfo.preset && snapInfo.preset !== targetInfo.preset) return false;
        if (targetInfo.presetDefined && fbInfo.preset && fbInfo.preset !== targetInfo.preset) return false;
        if (targetInfo.charId && snapInfo.charId && snapInfo.charId !== targetInfo.charId) return false;
        if (targetInfo.charId && fbInfo.charId && fbInfo.charId !== targetInfo.charId) return false;
        if (targetInfo.groupId && snapInfo.groupId && snapInfo.groupId !== targetInfo.groupId) return false;
        if (targetInfo.groupId && fbInfo.groupId && fbInfo.groupId !== targetInfo.groupId) return false;
        if (targetInfo.kind && snapInfo.kind && snapInfo.kind !== targetInfo.kind) return false;
        if (targetInfo.kind && fbInfo.kind && fbInfo.kind !== targetInfo.kind) return false;
    }

    const hasChat = (/** @type {ReturnType<typeof inspectDeclaredIdentity> | null} */ i) => Boolean(i && (i.chatKey || i.chatId || i.chatRef));
    if (targetInfo && hasChat(targetInfo)) {
        if (!chatIdentityMatchesCanonical(snapInfo, targetInfo) || !chatIdentityMatchesCanonical(fbInfo, targetInfo)) return false;
        if (snapInfo.chatKey && fbInfo.chatKey && snapInfo.chatKey !== fbInfo.chatKey) return false;
        if (snapInfo.chatRef && fbInfo.chatRef && snapInfo.chatRef.chatKey !== fbInfo.chatRef.chatKey) return false;
    } else {
        if (hasChat(fbInfo) && !chatIdentityMatchesCanonical(snapInfo, fbInfo)) return false;
        if (hasChat(snapInfo) && !chatIdentityMatchesCanonical(fbInfo, snapInfo)) return false;
    }

    if (targetContext && typeof targetContext === 'object') {
        const targetEpoch = readConsistentEpochs(collectValidationBoxes(targetContext), 0).epoch ?? 0;
        if (!validateMirrorIdentityAndEpoch(snap, targetScope, targetEpoch, fb).ok) return false;
        if (!validateMirrorIdentityAndEpoch(fb, targetScope, targetEpoch, targetContext).ok) return false;
    }
    return true;
}

/** @param {Record<string, any> | null} snap @param {Record<string, any> | null} [fallback] @param {Record<string, any> | null} [targetContext] @returns {Record<string, unknown> | null} */
export function projectSnapshotToMirror(snap, fallback = null, targetContext = null) {
    if (!snap || typeof snap !== 'object') return null;
    const fb = fallback && typeof fallback === 'object' ? fallback : {};
    if (!isRawSnapshotConsistent(snap, fb, targetContext)) return null;
    const pObj = (/** @type {string} */ k) => (snap[k] && typeof snap[k] === 'object' ? snap[k] : (fb[k] && typeof fb[k] === 'object' ? fb[k] : undefined));
    const pStr = (/** @type {string} */ k) => (typeof snap[k] === 'string' ? snap[k] : (typeof fb[k] === 'string' ? fb[k] : undefined));
    const pNum = (/** @type {string} */ k) => (typeof snap[k] === 'number' ? snap[k] : (typeof fb[k] === 'number' ? fb[k] : undefined));
    const chat = Array.isArray(snap.chat) ? snap.chat : (Array.isArray(fb.chat) ? fb.chat : undefined);
    const characters = Array.isArray(snap.characters) ? snap.characters : (Array.isArray(fb.characters) ? fb.characters : undefined);
    const lastMessageId = typeof snap.lastMessageId === 'number' ? snap.lastMessageId : (chat ? chat.length - 1 : (typeof fb.lastMessageId === 'number' ? fb.lastMessageId : undefined));
    const snapEpoch = typeof snap.epoch === 'number' && Number.isFinite(snap.epoch) ? snap.epoch : undefined;
    const contextEpoch = typeof snap.contextEpoch === 'number' && Number.isFinite(snap.contextEpoch)
        ? snap.contextEpoch : (snapEpoch !== undefined ? snapEpoch : (typeof fb.contextEpoch === 'number' && Number.isFinite(fb.contextEpoch) ? fb.contextEpoch : undefined));
    const messageVariables = pObj('messageVariables'), latestMessageVariables = pObj('latestMessageVariables'), chatMetadata = pObj('chatMetadata');
    const chatId = snap.chatId !== undefined ? snap.chatId : fb.chatId;
    const characterId = snap.characterId !== undefined ? snap.characterId : fb.characterId;
    const groupId = snap.groupId !== undefined ? snap.groupId : fb.groupId;
    const characterStorageId = (typeof snap.characterStorageId === 'string' && snap.characterStorageId) || (typeof fb.characterStorageId === 'string' && fb.characterStorageId) || undefined;
    const name1 = pStr('name1'), name2 = pStr('name2'), presetName = pStr('presetName'), latestSwipeId = pNum('latestSwipeId');
    const characterRegexesEnabled = typeof snap.characterRegexesEnabled === 'boolean' ? snap.characterRegexesEnabled : (typeof fb.characterRegexesEnabled === 'boolean' ? fb.characterRegexesEnabled : undefined);
    /** @type {Record<string, unknown>} */ const preserved = {};
    for (const k of ['chatKey', 'stableChatId', 'stable_chat_id', 'chat_id', 'chatRef', 'chat_ref', 'preset_name', 'character_id', 'character_storage_id', 'characterName', 'identity', 'context', 'scriptMeta', 'scriptId', 'script_id', 'scriptScopeKind', 'script_scope_kind', 'scriptOwnerId', 'script_owner_id']) {
        if (snap[k] !== undefined) preserved[k] = snap[k];
    }
    return {
        ...preserved,
        revision: typeof snap.revision === 'number' ? snap.revision : 0,
        ...(snapEpoch !== undefined ? { epoch: snapEpoch } : {}),
        ...(contextEpoch !== undefined ? { contextEpoch } : {}),
        ...(chat ? { chat } : {}), ...(chatId !== undefined ? { chatId } : {}), ...(chatMetadata ? { chatMetadata } : {}),
        ...(characterId !== undefined ? { characterId } : {}), ...(characterStorageId ? { characterStorageId } : {}), ...(characters ? { characters } : {}), ...(groupId !== undefined ? { groupId } : {}),
        ...(name1 !== undefined ? { name1 } : {}), ...(name2 !== undefined ? { name2 } : {}), ...(presetName !== undefined ? { presetName } : {}), ...(characterRegexesEnabled !== undefined ? { characterRegexesEnabled } : {}),
        ...(typeof lastMessageId === 'number' ? { lastMessageId } : {}), ...(typeof snap.swipeId === 'number' ? { swipeId: snap.swipeId } : {}), ...(latestSwipeId !== undefined ? { latestSwipeId } : {}),
        ...(messageVariables ? { messageVariables } : {}), ...(latestMessageVariables ? { latestMessageVariables } : {}),
        variables: { global: snap.globalVariables || {}, preset: snap.presetVariables || {}, character: snap.characterVariables || {}, chat: snap.variables || {}, message: messageVariables || {}, latestMessage: latestMessageVariables || {} },
        worldbooks: { names: snap.worldbookNames || [], globalNames: snap.globalWorldbookNames || [], charBooks: normalizeCharBooks(snap.charWorldbooks ?? snap.characterWorldbooks ?? snap.charBooks) || { primary: null, additional: [] }, chatBookName: snap.chatWorldbookName ?? null },
    };
}

/** @param {Record<string, unknown> | null | undefined} mirror @param {Record<string, any>} [scopeCtx] @returns {Record<string, unknown> | null} */
export function normalizeMirrorToProjectedShape(mirror, scopeCtx) {
    if (!mirror || typeof mirror !== 'object') return null;
    if (!isRawSnapshotDtoPayload(mirror, false)) return { ...mirror };
    /** @type {Record<string, any>} */ const out = { ...mirror };
    /** @type {Record<string, any>} */ const vars = {};
    if (isPlainObj(out.chatVariables)) vars.chat = out.chatVariables;
    else if (isPlainObj(out.variables)) vars.chat = out.variables;
    /** @type {Array<[string, string]>} */ const rawFields = [['globalVariables', 'global'], ['presetVariables', 'preset'], ['characterVariables', 'character'], ['messageVariables', 'message'], ['latestMessageVariables', 'latestMessage'], ['scriptVariables', 'script'], ['extensionVariables', 'extension']];
    for (const [s, d] of rawFields) {
        if (isPlainObj(out[s])) vars[d] = out[s];
        delete out[s];
    }
    delete out.chatVariables;
    out.variables = vars;
    const cb = extractNonEmptyCharBooks(mirror, true);
    if (cb || Array.isArray(out.worldbookNames) || Array.isArray(out.globalWorldbookNames) || out.chatWorldbookName !== undefined) {
        out.worldbooks = { names: Array.isArray(out.worldbookNames) ? out.worldbookNames.slice() : [], globalNames: Array.isArray(out.globalWorldbookNames) ? out.globalWorldbookNames.slice() : [], charBooks: cb || { primary: null, additional: [] }, chatBookName: out.chatWorldbookName ?? null };
    }
    for (const k of ['charWorldbooks', 'characterWorldbooks', 'charBooks', 'worldbookNames', 'globalWorldbookNames', 'chatWorldbookName']) delete out[k];
    void scopeCtx;
    return out;
}

/** @param {Record<string, any> | null} prevVars @param {Record<string, any> | null} nextVars @param {Record<string, any>} [scopeCtx] @returns {Record<string, any>} */
export function mergeProjectedVariables(prevVars, nextVars, scopeCtx) {
    /** @type {Record<string, any>} */ const pv = prevVars && isPlainObj(prevVars) ? prevVars : {};
    /** @type {Record<string, any>} */ const nv = nextVars && isPlainObj(nextVars) ? nextVars : {};
    /** @type {Record<string, any>} */ const out = { ...pv, ...nv };
    const prevBS = isPlainObj(pv.byScopeKey) ? pv.byScopeKey : null;
    const nextBS = isPlainObj(nv.byScopeKey) ? nv.byScopeKey : null;
    if (prevBS || nextBS) {
        /** @type {Record<string, any>} */ const bs = { ...(prevBS || {}), ...(nextBS || {}) };
        const chatKey = str(scopeCtx?.chatKey);
        const presetName = str(scopeCtx?.presetName ?? scopeCtx?.preset_name);
        const charId = str(scopeCtx?.characterId ?? scopeCtx?.characterStorageId ?? scopeCtx?.characterName);
        /** @type {Array<[string, string]>} */ const aliases = [
            ['global', 'global'],
            ...(chatKey ? [/** @type {[string, string]} */ (['chat', `chat:${chatKey}`])] : []),
            ...(presetName ? [/** @type {[string, string]} */ (['preset', `preset:${presetName}`])] : []),
            ...(charId ? [/** @type {[string, string]} */ (['character', `character:${charId}`])] : []),
        ];
        for (const [field, sk] of aliases) {
            const hasNextBS = Boolean(nextBS && isPlainObj(nextBS[sk]));
            const hasNextDirect = isPlainObj(nv[field]);
            if (hasNextBS) out[field] = nextBS?.[sk];
            else if (hasNextDirect && sk in bs) bs[sk] = nv[field];
        }
        out.byScopeKey = bs;
    }
    return out;
}

/** @param {Record<string, unknown> | null} prevMirror @param {{ presetChanged: boolean; charChanged: boolean; floorChanged: boolean; effectiveEpoch: number; nextContext?: Record<string, any> }} opts @returns {Record<string, unknown> | null} */
export function pruneLatestMirrorForSameChatSwitch(prevMirror, opts) {
    if (!prevMirror || typeof prevMirror !== 'object') return null;
    const base = normalizeMirrorToProjectedShape(prevMirror, opts.nextContext) || prevMirror;
    /** @type {Record<string, any>} */ const next = { ...base, contextEpoch: opts.effectiveEpoch };
    delete next.reset; delete next.epoch; delete next.identity; delete next.context; delete next.snapshot; delete next.mirror;
    if (isPlainObj(next.variables)) {
        /** @type {Record<string, any>} */ const nextVars = { ...next.variables };
        if (opts.presetChanged) delete nextVars.preset;
        if (opts.charChanged) delete nextVars.character;
        if (opts.floorChanged) delete nextVars.message;
        if (isPlainObj(nextVars.byScopeKey)) {
            /** @type {Record<string, unknown>} */ const filtered = {};
            for (const [k, v] of Object.entries(nextVars.byScopeKey)) {
                if (opts.presetChanged && k.startsWith('preset:')) continue;
                if (opts.charChanged && k.startsWith('character:')) continue;
                filtered[k] = v;
            }
            nextVars.byScopeKey = filtered;
        }
        next.variables = nextVars;
    }
    if (opts.presetChanged) { delete next.presetName; delete next.preset_name; delete next.presetVariables; }
    if (opts.charChanged) {
        for (const k of ['characterId', 'character_id', 'characterStorageId', 'character_storage_id', 'characterName', 'name2', 'characterRegexesEnabled', 'characterVariables', 'charWorldbooks', 'characterWorldbooks', 'charBooks']) delete next[k];
        if (isPlainObj(next.worldbooks)) next.worldbooks = { ...next.worldbooks, charBooks: { primary: null, additional: [] } };
        for (const rk of ['chatRef', 'chat_ref']) {
            if (normalizeChatRef(next[rk])?.kind === 'character') delete next[rk];
        }
    }
    if (opts.floorChanged) {
        delete next.messageId; delete next.swipeId; delete next.messageVariables;
        if (typeof opts.nextContext?.messageId === 'number') next.messageId = opts.nextContext.messageId;
        if (typeof opts.nextContext?.swipeId === 'number') next.swipeId = opts.nextContext.swipeId;
    }
    return next;
}

/** @param {Record<string, unknown> | null} prevMirror @param {Record<string, any>} incoming @param {{ presetVars?: boolean; characterVars?: boolean; charBooks?: boolean; preset?: boolean; character?: boolean }} matches @param {number} effectiveEpoch @param {Record<string, any>} [expectedScopeCtx] @param {{ isRawSnapshot?: boolean }} [opts] @returns {Record<string, unknown>} */
export function mergeSameRevPendingScopeMirror(prevMirror, incoming, matches, effectiveEpoch, expectedScopeCtx, opts) {
    /** @type {Record<string, any>} */
    const next = stampMirrorEpoch(prevMirror || {}, effectiveEpoch) || { contextEpoch: effectiveEpoch };
    const prevIsRaw = isRawSnapshotDtoPayload(next, false);
    const incIsRaw = isRawSnapshotDtoPayload(incoming, Boolean(opts?.isRawSnapshot));
    const incVars = !incIsRaw && isPlainObj(incoming?.variables) ? /** @type {Record<string, any>} */ (incoming.variables) : null;
    const expPreset = str(expectedScopeCtx?.presetName ?? expectedScopeCtx?.preset_name);
    const expChar = str(expectedScopeCtx?.characterId ?? expectedScopeCtx?.characterStorageId ?? expectedScopeCtx?.characterName);
    const presetKey = expPreset ? `preset:${expPreset}` : '';
    const charKey = expChar ? `character:${expChar}` : '';
    const incPreset = incIsRaw
        ? (isPlainObj(incoming?.presetVariables) ? incoming.presetVariables : null)
        : ((incVars && isPlainObj(incVars.preset)) ? incVars.preset : ((incVars && isPlainObj(incVars.byScopeKey) && presetKey && isPlainObj(incVars.byScopeKey[presetKey])) ? incVars.byScopeKey[presetKey] : null));
    const incChar = incIsRaw
        ? (isPlainObj(incoming?.characterVariables) ? incoming.characterVariables : null)
        : ((incVars && isPlainObj(incVars.character)) ? incVars.character : ((incVars && isPlainObj(incVars.byScopeKey) && charKey && isPlainObj(incVars.byScopeKey[charKey])) ? incVars.byScopeKey[charKey] : null));
    if (prevIsRaw) {
        if (matches.presetVars || matches.preset) {
            if (incPreset) next.presetVariables = incPreset;
            if (typeof incoming?.presetName === 'string') next.presetName = incoming.presetName;
        }
        if (matches.characterVars || matches.character) {
            if (incChar) next.characterVariables = incChar;
            if (typeof incoming?.characterRegexesEnabled === 'boolean') next.characterRegexesEnabled = incoming.characterRegexesEnabled;
        }
        if (matches.charBooks || matches.character) {
            const cb = extractNonEmptyCharBooks(incoming, incIsRaw);
            if (cb) next.charWorldbooks = cb;
        }
        return next;
    }
    const nextVars = isPlainObj(next.variables) ? { .../** @type {Record<string, any>} */ (next.variables) } : {};
    if (matches.presetVars || matches.preset) {
        if (incPreset) {
            nextVars.preset = incPreset;
            if (isPlainObj(nextVars.byScopeKey) && presetKey && presetKey in nextVars.byScopeKey) nextVars.byScopeKey = { ...nextVars.byScopeKey, [presetKey]: incPreset };
        }
        if (!incIsRaw && incVars && isPlainObj(incVars.byScopeKey) && presetKey && isPlainObj(incVars.byScopeKey[presetKey])) {
            nextVars.byScopeKey = { ...(isPlainObj(nextVars.byScopeKey) ? nextVars.byScopeKey : {}), [presetKey]: incVars.byScopeKey[presetKey] };
        }
        if (typeof incoming?.presetName === 'string') next.presetName = incoming.presetName;
    }
    if (matches.characterVars || matches.character) {
        if (incChar) {
            nextVars.character = incChar;
            if (isPlainObj(nextVars.byScopeKey) && charKey && charKey in nextVars.byScopeKey) nextVars.byScopeKey = { ...nextVars.byScopeKey, [charKey]: incChar };
        }
        if (!incIsRaw && incVars && isPlainObj(incVars.byScopeKey) && charKey && isPlainObj(incVars.byScopeKey[charKey])) {
            nextVars.byScopeKey = { ...(isPlainObj(nextVars.byScopeKey) ? nextVars.byScopeKey : {}), [charKey]: incVars.byScopeKey[charKey] };
        }
        if (typeof incoming?.characterRegexesEnabled === 'boolean') next.characterRegexesEnabled = incoming.characterRegexesEnabled;
    }
    if (matches.charBooks || matches.character) {
        const cb = extractNonEmptyCharBooks(incoming, incIsRaw);
        if (cb) {
            const prevWb = isPlainObj(next.worldbooks) ? next.worldbooks : { names: [], globalNames: [], charBooks: { primary: null, additional: [] }, chatBookName: null };
            next.worldbooks = { ...prevWb, charBooks: cb };
        }
    }
    next.variables = nextVars;
    return next;
}

/**
 * Builds a clean, normalized, strictly whitelisted same-revision pending-scope hydration mirror
 * for pushing to handles/Prelude (never leaks raw DTO `variables.preset`, `chat` overwrites, or `scriptMeta`).
 *
 * @param {Record<string, any>} incoming
 * @param {{ presetVars?: boolean; characterVars?: boolean; charBooks?: boolean }} matches
 * @param {number} effectiveEpoch
 * @param {Record<string, any>} [expectedScopeCtx]
 * @param {number} [revision]
 * @param {{ isRawSnapshot?: boolean }} [opts]
 * @returns {Record<string, unknown>}
 */
export function buildSameRevPendingPushMirror(incoming, matches, effectiveEpoch, expectedScopeCtx, revision, opts) {
    /** @type {Record<string, unknown>} */ const seed = {};
    if (typeof revision === 'number') seed.revision = revision;
    if (typeof expectedScopeCtx?.chatKey === 'string' && expectedScopeCtx.chatKey) seed.chatKey = expectedScopeCtx.chatKey;
    if (typeof expectedScopeCtx?.presetName === 'string' && expectedScopeCtx.presetName) seed.presetName = expectedScopeCtx.presetName;
    if (typeof expectedScopeCtx?.characterId === 'string' && expectedScopeCtx.characterId) seed.characterId = expectedScopeCtx.characterId;
    return mergeSameRevPendingScopeMirror(seed, incoming, matches, effectiveEpoch, expectedScopeCtx, opts);
}

/**
 * Formal host entry helper for `bootstrap.js`: fetches context snapshot and syncs runtime.
 * Never fabricates `createEmptyResetMirror` when snapshot fetch fails/returns null; Runtime
 * resets only when the active chat identity actually changed.
 *
 * @param {{ bridge: { getContextSnapshot?: (ctx: any) => Promise<any> }; runtime: { syncContext: (ctx: any, mirror: any, opts: any) => Promise<any> }; ctx: Record<string, any>; fallback: Record<string, any>; epoch: number; isStale?: () => boolean }} params
 */
export async function syncScopedRuntimeWithSnapshot({ bridge, runtime, ctx, fallback, epoch, isStale }) {
    const snap = typeof bridge?.getContextSnapshot === 'function' ? await bridge.getContextSnapshot(ctx).catch(() => null) : null;
    if (isStale?.()) return null;
    const projected = projectSnapshotToMirror(snap, fallback, ctx);
    return runtime.syncContext(ctx, projected, { epoch, resetOnSwitch: true });
}

/**
 * Formal host entry helper for `bootstrap.js`: fetches context snapshot and refreshes runtime mirror.
 *
 * @param {{ bridge: { getContextSnapshot?: (ctx: any) => Promise<any> }; runtime: { refreshMirror: (mirror: any, epoch: number) => boolean }; ctx: Record<string, any>; fallback: Record<string, any>; epoch: number; isStale?: () => boolean }} params
 */
export async function refreshScopedRuntimeWithSnapshot({ bridge, runtime, ctx, fallback, epoch, isStale }) {
    if (typeof bridge?.getContextSnapshot !== 'function') return false;
    const snap = await bridge.getContextSnapshot(ctx).catch(() => null);
    if (isStale?.()) return false;
    const projected = projectSnapshotToMirror(snap, fallback, ctx);
    return projected ? runtime.refreshMirror(projected, epoch) : false;
}
