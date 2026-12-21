// @ts-check

/**
 * Single source of truth for Host & Prelude mirror/snapshot identity, epoch, chatRef,
 * scriptMeta, script identity, and revision validation helpers.
 */

export {
    buildSameRevPendingPushMirror,
    createEmptyResetMirror,
    mergeSameRevPendingScopeMirror,
    projectSnapshotToMirror,
    pruneLatestMirrorForSameChatSwitch,
    refreshScopedRuntimeWithSnapshot,
    stampMirrorEpoch,
    syncScopedRuntimeWithSnapshot,
} from './mirror-projection.js';

/**
 * Self-contained pure validation core with ZERO external closure references.
 * Executed directly on Host and serialized via `.toString()` into the sandbox Prelude
 * so Host and Prelude validation logic can NEVER drift (including under production minification).
 */
export function createMirrorValidationCore() {
    const FORBIDDEN_SCRIPT_META_KEYS = Object.freeze([
        'chatKey', 'stableChatId', 'stable_chat_id', 'chatId', 'chat_id',
        'chatRef', 'chat_ref', 'presetName', 'preset_name',
        'characterStorageId', 'character_storage_id', 'characterId', 'character_id',
        'characterName', 'name2', 'groupId', 'group_id',
        'epoch', 'contextEpoch', 'identity', 'context', 'snapshot', 'mirror',
        'extensionId', 'messageId', 'lastMessageId', 'swipeId', 'latestSwipeId',
        'messages', 'chat',
    ]);
    const FORBIDDEN_SCRIPT_META_KEY_SET = new Set(FORBIDDEN_SCRIPT_META_KEYS);
    const MIRROR_DATA_KEYS = [
        'chat', 'messages', 'characters', 'worldbooks', 'worldbookNames', 'globalWorldbookNames',
        'charWorldbooks', 'characterWorldbooks', 'charBooks', 'chatWorldbookName',
        'chatSummary', 'chatMetadata', 'lastMessageId', 'latestSwipeId', 'characterRegexesEnabled',
        'globalVariables', 'presetVariables', 'characterVariables', 'chatVariables',
        'messageVariables', 'latestMessageVariables', 'scriptVariables', 'extensionVariables',
    ];

    /** @param {unknown} v @returns {string} */
    function trimStr(v) { return typeof v === 'string' ? v.trim() : ''; }
    /** @param {unknown} v @returns {string} */
    function normChar(v) { return trimStr(v).replace(/\.png$/i, ''); }
    /** @param {string} s @returns {string} */
    function stripJsonl(s) { return s.replace(/\.jsonl$/i, ''); }
    /** @param {unknown} v @returns {boolean} */
    function isPlainObj(v) { return v !== null && typeof v === 'object' && !Array.isArray(v); }

    /** Reads a required string field supporting camelCase/snake_case aliases strictly. @param {Record<string, unknown>} obj @param {string} camelKey @param {string} snakeKey @returns {{ ok: boolean; value: string }} */
    function readStrictAliasString(obj, camelKey, snakeKey) {
        const hasC = Object.prototype.hasOwnProperty.call(obj, camelKey) && obj[camelKey] !== undefined;
        const hasS = Object.prototype.hasOwnProperty.call(obj, snakeKey) && obj[snakeKey] !== undefined;
        if (!hasC && !hasS) return { ok: false, value: '' };
        const a = hasC ? (typeof obj[camelKey] === 'string' ? obj[camelKey].trim() : '') : '';
        const b = hasS ? (typeof obj[snakeKey] === 'string' ? obj[snakeKey].trim() : '') : '';
        if (hasC && !a) return { ok: false, value: '' };
        if (hasS && !b) return { ok: false, value: '' };
        if (hasC && hasS && a !== b) return { ok: false, value: '' };
        return { ok: true, value: hasC ? a : b };
    }

    /** @param {unknown} ref @returns {{ kind: string; chatId: string; chatKey: string; characterId: string; valid: boolean } | null} */
    function normalizeChatRef(ref) {
        if (!ref || typeof ref !== 'object' || Array.isArray(ref)) return null;
        const r = /** @type {Record<string, unknown>} */ (ref);
        const kind = trimStr(r.kind);
        if (kind === 'group') {
            const idRes = readStrictAliasString(r, 'chatId', 'chat_id');
            return { kind: 'group', chatId: idRes.ok ? idRes.value : '', chatKey: idRes.ok ? 'group:' + idRes.value : '', characterId: '', valid: idRes.ok };
        }
        if (kind === 'character') {
            const charRes = readStrictAliasString(r, 'characterId', 'character_id');
            const fileRes = readStrictAliasString(r, 'fileName', 'file_name');
            const valid = Boolean(charRes.ok && fileRes.ok);
            return { kind: 'character', chatId: valid ? fileRes.value : '', chatKey: valid ? 'char:' + charRes.value + ':' + fileRes.value : '', characterId: valid ? charRes.value : '', valid };
        }
        return { kind: kind || 'invalid', chatId: '', chatKey: '', characterId: '', valid: false };
    }

    /** @param {Record<string, any> | null | undefined} src @returns {string} */
    function deriveDirectChatKey(src) {
        if (!src || typeof src !== 'object') return '';
        for (const k of ['chatKey', 'stableChatId', 'stable_chat_id']) {
            const v = trimStr(src[k]);
            if (v) return v;
        }
        const id = src.identity;
        return id && typeof id === 'object' ? trimStr(id.chatKey) : '';
    }

    /** @param {Record<string, any> | null | undefined} src @returns {string} */
    function deriveExplicitChatKey(src) {
        if (!src || typeof src !== 'object') return '';
        const direct = deriveDirectChatKey(src);
        if (direct) return direct;
        const rawRef = src.chatRef !== undefined && src.chatRef !== null ? src.chatRef : src.chat_ref;
        const normRef = normalizeChatRef(rawRef);
        if (normRef && normRef.valid) return normRef.chatKey;
        return '';
    }

    /** @param {Record<string, any> | null | undefined} src @returns {string} */
    function deriveChatKey(src) {
        const explicit = deriveExplicitChatKey(src);
        if (explicit) return explicit;
        return src && typeof src === 'object' ? trimStr(src.chatId) : '';
    }

    /** @param {Record<string, any> | null | undefined} src @returns {string} */
    function deriveCharacterKey(src) {
        if (!src || typeof src !== 'object') return '';
        const rawRef = src.chatRef !== undefined && src.chatRef !== null ? src.chatRef : src.chat_ref;
        const normRef = normalizeChatRef(rawRef);
        const refCharId = normRef && normRef.valid && normRef.kind === 'character' ? normRef.characterId : '';
        const candidates = [src.characterStorageId, src.characterId, refCharId, src.characterName, src.name2];
        for (let i = 0; i < candidates.length; i += 1) {
            const v = trimStr(candidates[i]);
            if (v) return v;
        }
        return '';
    }

    /** @param {Record<string, any> | null | undefined} prevScopeCtx @param {Record<string, any> | null | undefined} nextScopeCtx @returns {boolean} */
    function isRealChatSwitch(prevScopeCtx, nextScopeCtx) {
        const prev = prevScopeCtx && typeof prevScopeCtx === 'object' ? prevScopeCtx : {};
        const next = nextScopeCtx && typeof nextScopeCtx === 'object' ? nextScopeCtx : {};
        if (deriveChatKey(prev) !== deriveChatKey(next)) return true;
        const pRef = normalizeChatRef(prev.chatRef !== undefined && prev.chatRef !== null ? prev.chatRef : prev.chat_ref);
        const nRef = normalizeChatRef(next.chatRef !== undefined && next.chatRef !== null ? next.chatRef : next.chat_ref);
        if (pRef && pRef.valid && nRef && nRef.valid) {
            if (pRef.kind !== nRef.kind) return true;
            if (pRef.kind === 'group') return pRef.chatId !== nRef.chatId;
            if (pRef.kind === 'character') {
                return normChar(pRef.characterId) !== normChar(nRef.characterId)
                    || (pRef.chatId !== nRef.chatId && stripJsonl(pRef.chatId) !== stripJsonl(nRef.chatId));
            }
            return pRef.chatKey !== nRef.chatKey;
        }
        return false;
    }

    /** @param {Array<Record<string, any> | null | undefined>} boxes @param {number} currentEpoch @returns {{ ok: boolean; epoch: number | undefined }} */
    function readConsistentEpochs(boxes, currentEpoch) {
        const base = typeof currentEpoch === 'number' && Number.isFinite(currentEpoch) ? currentEpoch : 0;
        let minE = Infinity;
        let maxE = -Infinity;
        let cnt = 0;
        for (const o of boxes) {
            if (!o || typeof o !== 'object') continue;
            for (const k of ['contextEpoch', 'epoch']) {
                const v = o[k];
                if (typeof v === 'number' && Number.isFinite(v)) {
                    if (v < minE) minE = v;
                    if (v > maxE) maxE = v;
                    cnt += 1;
                }
            }
        }
        if (cnt > 0 && (minE < base || minE !== maxE)) return { ok: false, epoch: undefined };
        return { ok: true, epoch: cnt > 0 ? maxE : undefined };
    }

    /** @param {unknown} obj @param {Record<string, any>} exp @param {boolean} isBoot @returns {boolean} */
    function isScriptIdentityValid(obj, exp, isBoot) {
        if (!obj || typeof obj !== 'object' || isBoot) return true;
        const rec = /** @type {Record<string, unknown>} */ (obj);
        /** @type {Array<[string[], string]>} */ const checks = [
            [['scriptId', 'script_id'], trimStr(exp.scriptId !== undefined ? exp.scriptId : exp.script_id)],
            [['scriptScopeKind', 'script_scope_kind'], trimStr(exp.scriptScopeKind !== undefined ? exp.scriptScopeKind : exp.script_scope_kind)],
            [['scriptOwnerId', 'script_owner_id'], trimStr(typeof exp.scriptOwnerId === 'string' ? exp.scriptOwnerId : exp.script_owner_id)],
        ];
        for (const [keys, expected] of checks) {
            for (const k of keys) {
                const val = rec[k];
                if (val === undefined || val === null) continue;
                if (typeof val !== 'string' || val.trim() !== expected) return false;
            }
        }
        return true;
    }

    /** @param {unknown} sm @param {Record<string, any>} exp @param {boolean} isBoot @returns {boolean} */
    function isScriptMetaValid(sm, exp, isBoot) {
        if (sm === undefined || sm === null) return true;
        if (!isPlainObj(sm)) return false;
        const rec = /** @type {Record<string, unknown>} */ (sm);
        for (const k of Object.keys(rec)) {
            if (FORBIDDEN_SCRIPT_META_KEY_SET.has(k) && rec[k] !== undefined && rec[k] !== null) return false;
        }
        return isScriptIdentityValid(rec, exp, isBoot);
    }

    /** @param {unknown} rawRef @param {string} expChat @param {ReturnType<typeof normalizeChatRef>} expRef @param {Set<string>} expChars @returns {boolean} */
    function isIncomingChatRefValid(rawRef, expChat, expRef, expChars) {
        const ref = normalizeChatRef(rawRef);
        if (!ref || !ref.valid) return false;
        if (ref.kind === 'group') {
            if (expRef) return expRef.kind === 'group' && ref.chatId === expRef.chatId;
            if (!expChat || expChat.startsWith('char:')) return false;
            return ref.chatKey === expChat;
        }
        if (ref.kind === 'character') {
            if (!expChars.has(normChar(ref.characterId))) return false;
            if (expRef) {
                if (expRef.kind !== 'character') return false;
                if (normChar(ref.characterId) !== normChar(expRef.characterId)) return false;
                return ref.chatId === expRef.chatId || stripJsonl(ref.chatId) === stripJsonl(expRef.chatId);
            }
            if (!expChat || !expChat.startsWith('char:')) return false;
            const idx = expChat.indexOf(':', 5);
            if (idx === -1) return false;
            const expRefChar = expChat.slice(5, idx);
            const expRefFile = expChat.slice(idx + 1);
            return normChar(ref.characterId) === normChar(expRefChar)
                && (ref.chatId === expRefFile || stripJsonl(ref.chatId) === stripJsonl(expRefFile));
        }
        return false;
    }

    const BOX_KEYS = ['scopeContext', 'identity', 'context', 'snapshot', 'mirror', 'scriptMeta'];

    /** @param {unknown} root @param {unknown} [extra] @returns {Record<string, any>[]} */
    function collectValidationBoxes(root, extra) {
        /** @type {Record<string, any>[]} */ const boxes = [];
        const seen = new WeakSet();
        const visit = (/** @type {unknown} */ node) => {
            if (!node || typeof node !== 'object' || Array.isArray(node) || seen.has(node)) return;
            seen.add(node);
            const r = /** @type {Record<string, any>} */ (node);
            boxes.push(r);
            for (const k of BOX_KEYS) visit(r[k]);
        };
        visit(root);
        if (Array.isArray(extra)) { for (let i = 0; i < extra.length; i += 1) visit(extra[i]); }
        else visit(extra);
        return boxes;
    }

    /** @param {Record<string, any> | null | undefined} envelopeOrPatch @param {Record<string, any> | null | undefined} expectedScopeCtx @param {number} currentEpoch @param {Record<string, any> | null | undefined} [extraOpts] @returns {{ ok: boolean; epoch: number | undefined }} */
    function validateMirrorIdentityAndEpoch(envelopeOrPatch, expectedScopeCtx, currentEpoch, extraOpts) {
        const reject = { ok: false, epoch: undefined };
        if (!envelopeOrPatch || typeof envelopeOrPatch !== 'object') return reject;
        const idBoxes = collectValidationBoxes(envelopeOrPatch);
        const epBoxes = extraOpts && typeof extraOpts === 'object' ? collectValidationBoxes(envelopeOrPatch, extraOpts) : idBoxes;
        const ep = readConsistentEpochs(epBoxes, currentEpoch);
        if (!ep.ok) return reject;
        const isBoot = Boolean(extraOpts && extraOpts.isBoot);
        const exp = expectedScopeCtx && typeof expectedScopeCtx === 'object' ? expectedScopeCtx : {};
        for (const o of idBoxes) {
            if (!isScriptMetaValid(o.scriptMeta, exp, isBoot) || !isScriptIdentityValid(o, exp, isBoot)) return reject;
        }
        if (isBoot) return ep;
        const expChat = deriveChatKey(exp);
        const expPreset = trimStr(exp.presetName !== undefined && exp.presetName !== null ? exp.presetName : exp.preset_name);
        const expRef = normalizeChatRef(exp.chatRef !== undefined && exp.chatRef !== null ? exp.chatRef : exp.chat_ref);
        /** @type {Set<string>} */ const chatIds = new Set();
        /** @type {Set<string>} */ const chatStems = new Set();
        /** @type {Set<string>} */ const expChars = new Set();
        const addChat = (/** @type {unknown} */ raw) => {
            const s = trimStr(raw);
            if (!s) return;
            chatIds.add(s);
            const st = stripJsonl(s);
            if (st) chatStems.add(st);
        };
        addChat(expChat);
        addChat(exp.chatId);
        if (expRef && expRef.valid) addChat(expRef.chatId);
        if (expChat.startsWith('char:')) {
            const idx = expChat.indexOf(':', 5);
            if (idx !== -1) addChat(expChat.slice(idx + 1));
        } else if (expChat.startsWith('group:')) {
            addChat(expChat.slice(6));
        }
        const rawExpChars = [exp.characterStorageId, exp.characterId, exp.character_storage_id, exp.character_id];
        for (let i = 0; i < rawExpChars.length; i += 1) { const n = normChar(rawExpChars[i]); if (n) expChars.add(n); }
        if (expChars.size === 0 && expRef && expRef.valid && expRef.kind === 'character') { const n = normChar(expRef.characterId); if (n) expChars.add(n); }
        if (expChars.size === 0) { const n = normChar(exp.characterName !== undefined && exp.characterName !== null ? exp.characterName : exp.name2); if (n) expChars.add(n); }
        for (const o of idBoxes) {
            for (const k of ['chatKey', 'stableChatId', 'stable_chat_id']) { const v = trimStr(o[k]); if (v && v !== expChat) return reject; }
            for (const k of ['chatId', 'chat_id']) {
                const cid = trimStr(o[k]);
                if (cid) { const st = stripJsonl(cid); if (!chatIds.has(cid) && (!st || !chatStems.has(st))) return reject; }
            }
            const hasCamelRef = Object.prototype.hasOwnProperty.call(o, 'chatRef') && o.chatRef !== undefined;
            const hasSnakeRef = Object.prototype.hasOwnProperty.call(o, 'chat_ref') && o.chat_ref !== undefined;
            if (hasCamelRef && hasSnakeRef && ((o.chatRef === null) !== (o.chat_ref === null))) return reject;
            for (const rk of ['chatRef', 'chat_ref']) {
                const rv = o[rk];
                if (rv !== undefined && rv !== null && !isIncomingChatRefValid(rv, expChat, expRef && expRef.valid ? expRef : null, expChars)) return reject;
            }
            for (const k of ['groupId', 'group_id']) {
                const gid = trimStr(o[k]);
                if (!gid) continue;
                if (expRef && expRef.valid && (expRef.kind !== 'group' || gid !== expRef.chatId)) return reject;
                if (expChat.startsWith('char:') || (expChat.startsWith('group:') && gid !== expChat.slice(6))) return reject;
            }
            for (const k of ['presetName', 'preset_name']) { const v = trimStr(o[k]); if (v && v !== expPreset) return reject; }
            for (const k of ['characterStorageId', 'characterId', 'character_storage_id', 'character_id']) { const raw = trimStr(o[k]); if (raw && !expChars.has(normChar(raw))) return reject; }
        }
        return ep;
    }

    /** @param {unknown} obj @param {Record<string, any>} exp @param {boolean} isBoot @returns {boolean} */
    function isEnvelopeScriptIdentityValid(obj, exp, isBoot) {
        if (!obj || typeof obj !== 'object' || isBoot) return true;
        for (const b of collectValidationBoxes(obj)) {
            if (!isScriptMetaValid(b.scriptMeta, exp, false) || !isScriptIdentityValid(b, exp, false)) return false;
        }
        return true;
    }

    /** @param {Record<string, any> | null | undefined} payload @param {boolean} [explicitFlag] @returns {boolean} */
    function isRawSnapshotDtoPayload(payload, explicitFlag) {
        if (explicitFlag === true) return true;
        if (!payload || typeof payload !== 'object') return false;
        if (payload.presetVariables !== undefined || payload.characterVariables !== undefined
            || payload.globalVariables !== undefined || payload.chatVariables !== undefined
            || payload.scriptVariables !== undefined || payload.extensionVariables !== undefined
            || payload.charWorldbooks !== undefined || payload.characterWorldbooks !== undefined
            || payload.worldbookNames !== undefined || payload.globalWorldbookNames !== undefined
            || payload.chatWorldbookName !== undefined) return true;
        if (payload.messageVariables !== undefined && !isPlainObj(payload.worldbooks)
            && !(isPlainObj(payload.variables) && isPlainObj(payload.variables.message))) return true;
        return false;
    }

    /** @param {unknown} raw @returns {{ primary: string | null; additional: string[] } | null} */
    function normalizeCharBooks(raw) {
        if (Array.isArray(raw)) {
            const list = raw.map((x) => trimStr(x)).filter(Boolean);
            return { primary: list[0] ?? null, additional: list.slice(1) };
        }
        if (isPlainObj(raw)) {
            const rec = /** @type {Record<string, unknown>} */ (raw);
            const primary = trimStr(rec.primary) || null;
            const additional = Array.isArray(rec.additional) ? rec.additional.map((x) => trimStr(x)).filter(Boolean) : [];
            return { primary, additional };
        }
        return null;
    }

    /** @param {Record<string, any> | null | undefined} payload @param {boolean} isRaw @returns {{ primary: string | null; additional: string[] } | null} */
    function extractNonEmptyCharBooks(payload, isRaw) {
        if (!payload || typeof payload !== 'object') return null;
        const cands = isRaw
            ? [payload.charWorldbooks, payload.characterWorldbooks, payload.charBooks]
            : [isPlainObj(payload.worldbooks) ? payload.worldbooks.charBooks : undefined, payload.charWorldbooks, payload.characterWorldbooks, payload.charBooks];
        for (let i = 0; i < cands.length; i += 1) {
            const cb = normalizeCharBooks(cands[i]);
            if (cb && (cb.primary || cb.additional.length > 0)) return cb;
        }
        return null;
    }

    /** @param {Record<string, any> | null | undefined} payload @returns {boolean} */
    function hasMirrorChatData(payload) {
        if (!payload || typeof payload !== 'object') return false;
        const vars = payload.variables;
        if (isPlainObj(vars)) {
            if (isRawSnapshotDtoPayload(payload, false)) return true;
            if (vars.chat || vars.global || vars.preset || vars.character || vars.message || vars.latestMessage || vars.messageById || vars.byScopeKey || vars.extension || vars.script) return true;
        }
        for (const k of MIRROR_DATA_KEYS) if (payload[k] !== undefined) return true;
        return false;
    }

    /** @param {Record<string, any> | null | undefined} payload @returns {boolean} */
    function isScriptMetaOnlyPayload(payload) {
        if (!payload || !isPlainObj(payload) || !isPlainObj(payload.scriptMeta) || payload.reset || payload.variables !== undefined) return false;
        for (const k of MIRROR_DATA_KEYS) if (payload[k] !== undefined) return false;
        return true;
    }

    /** @param {Record<string, any> | null | undefined} payload @param {{ presetVars?: boolean; characterVars?: boolean; charBooks?: boolean; preset?: boolean; character?: boolean } | null | undefined} pendingScopes @param {Record<string, any> | null | undefined} [expectedScopeCtx] @param {{ isRawSnapshot?: boolean } | null} [matchOpts] @returns {{ presetVars: boolean; characterVars: boolean; charBooks: boolean; any: boolean }} */
    function getPendingScopeMatches(payload, pendingScopes, expectedScopeCtx, matchOpts) {
        const res = { presetVars: false, characterVars: false, charBooks: false, any: false };
        if (!payload || typeof payload !== 'object' || !pendingScopes || typeof pendingScopes !== 'object') return res;
        const isRaw = isRawSnapshotDtoPayload(payload, Boolean(matchOpts && matchOpts.isRawSnapshot));
        const vars = !isRaw && isPlainObj(payload.variables) ? payload.variables : null;
        const byScope = vars && isPlainObj(vars.byScopeKey) ? vars.byScopeKey : null;
        const exp = expectedScopeCtx && typeof expectedScopeCtx === 'object' ? expectedScopeCtx : {};
        const wantPreset = Boolean(pendingScopes.presetVars || pendingScopes.preset);
        const wantCharVars = Boolean(pendingScopes.characterVars || pendingScopes.character);
        const wantCharBooks = Boolean(pendingScopes.charBooks || pendingScopes.character);
        if (wantPreset) {
            if (isRaw) { if (isPlainObj(payload.presetVariables)) res.presetVars = true; }
            else {
                const expPreset = trimStr(exp.presetName !== undefined && exp.presetName !== null ? exp.presetName : exp.preset_name);
                const hasByScope = Boolean(byScope && expPreset && isPlainObj(byScope['preset:' + expPreset]));
                if ((vars && isPlainObj(vars.preset)) || hasByScope) res.presetVars = true;
            }
        }
        if (wantCharVars) {
            if (isRaw) { if (isPlainObj(payload.characterVariables)) res.characterVars = true; }
            else {
                const expChar = deriveCharacterKey(exp);
                const hasByScope = Boolean(byScope && expChar && isPlainObj(byScope['character:' + expChar]));
                if ((vars && isPlainObj(vars.character)) || hasByScope) res.characterVars = true;
            }
        }
        if (wantCharBooks && extractNonEmptyCharBooks(payload, isRaw)) res.charBooks = true;
        res.any = res.presetVars || res.characterVars || res.charBooks;
        return res;
    }

    /** @param {Record<string, any> | null | undefined} scopeCtx @param {Record<string, any> | null | undefined} initialMirror @param {Record<string, any> | null | undefined} initialContext @returns {{ presetVars: boolean; characterVars: boolean; charBooks: boolean }} */
    function computeInitialPendingScopes(scopeCtx, initialMirror, initialContext) {
        const exp = scopeCtx && typeof scopeCtx === 'object' ? scopeCtx : {};
        const hasPreset = Boolean(trimStr(exp.presetName !== undefined && exp.presetName !== null ? exp.presetName : exp.preset_name));
        const hasChar = Boolean(deriveCharacterKey(exp));
        const allPending = { presetVars: hasPreset, characterVars: hasChar, charBooks: hasChar };
        const m1 = getPendingScopeMatches(initialMirror, allPending, exp, { isRawSnapshot: false });
        const m2 = getPendingScopeMatches(initialContext, allPending, exp, { isRawSnapshot: true });
        return {
            presetVars: hasPreset && !m1.presetVars && !m2.presetVars,
            characterVars: hasChar && !m1.characterVars && !m2.characterVars,
            charBooks: hasChar && !m1.charBooks && !m2.charBooks,
        };
    }

    /** @param {Record<string, any> | null | undefined} payload @param {number | undefined} revision @param {number} baseRevision @param {boolean} isReset @param {{ pendingScopes?: { presetVars?: boolean; characterVars?: boolean; charBooks?: boolean; preset?: boolean; character?: boolean } | null; epochAdvances?: boolean; expectedScopeCtx?: Record<string, any> | null; isRawSnapshot?: boolean } | null} [staleOpts] @returns {boolean} */
    function isStaleMirrorSnapshot(payload, revision, baseRevision, isReset, staleOpts) {
        if (isReset || !(baseRevision > 0) || isScriptMetaOnlyPayload(payload)) return false;
        if (typeof revision !== 'number') return hasMirrorChatData(payload);
        if (revision < baseRevision) return true;
        if (revision > baseRevision) return false;
        if (staleOpts && typeof staleOpts === 'object' && staleOpts.pendingScopes && !staleOpts.epochAdvances) {
            if (getPendingScopeMatches(payload, staleOpts.pendingScopes, staleOpts.expectedScopeCtx, { isRawSnapshot: Boolean(staleOpts.isRawSnapshot) }).any) return false;
        }
        return true;
    }

    /** @param {Record<string, any> | null | undefined} payload @param {number | undefined} [explicitRevision] @returns {number} */
    function readChatDataRevision(payload, explicitRevision) {
        if (!payload || typeof payload !== 'object') return 0;
        const rev = typeof explicitRevision === 'number'
            ? explicitRevision
            : (typeof payload.revision === 'number' ? payload.revision : undefined);
        if (typeof rev !== 'number' || rev <= 0) return 0;
        if (isPlainObj(payload.variables) || hasMirrorChatData(payload)) return rev;
        return 0;
    }

    return {
        FORBIDDEN_SCRIPT_META_KEYS, normalizeChatRef, deriveDirectChatKey, deriveExplicitChatKey,
        deriveChatKey, deriveCharacterKey, isRealChatSwitch, collectValidationBoxes,
        readConsistentEpochs, isScriptIdentityValid, isScriptMetaValid, isEnvelopeScriptIdentityValid,
        isIncomingChatRefValid, validateMirrorIdentityAndEpoch, isRawSnapshotDtoPayload,
        normalizeCharBooks, extractNonEmptyCharBooks, hasMirrorChatData, isScriptMetaOnlyPayload,
        getPendingScopeMatches, computeInitialPendingScopes, isStaleMirrorSnapshot, readChatDataRevision,
    };
}

const CORE = createMirrorValidationCore();

export const {
    FORBIDDEN_SCRIPT_META_KEYS, normalizeChatRef, deriveChatKey, deriveCharacterKey,
    isRealChatSwitch, collectValidationBoxes, readConsistentEpochs, isScriptIdentityValid,
    isScriptMetaValid, isEnvelopeScriptIdentityValid, validateMirrorIdentityAndEpoch,
    isRawSnapshotDtoPayload, normalizeCharBooks, extractNonEmptyCharBooks, hasMirrorChatData,
    isScriptMetaOnlyPayload, getPendingScopeMatches, computeInitialPendingScopes,
    isStaleMirrorSnapshot, readChatDataRevision,
} = CORE;

/** @param {Record<string, any> | null | undefined} ctx @returns {Record<string, unknown>} */
export function buildScopeContext(ctx) {
    const src = ctx && typeof ctx === 'object' ? ctx : {};
    const chatKey = deriveChatKey(src);
    const characterId = deriveCharacterKey(src);
    const rawRef = src.chatRef !== undefined && src.chatRef !== null ? src.chatRef : src.chat_ref;
    const normRef = normalizeChatRef(rawRef);
    /** @type {Record<string, unknown>} */ const out = { chatKey };
    const rawChatId = typeof src.chatId === 'string' && src.chatId.trim() ? src.chatId.trim() : (normRef?.valid ? normRef.chatId : '');
    if (rawChatId) out.chatId = rawChatId;
    if (normRef?.valid) {
        out.chatRef = normRef.kind === 'group'
            ? { kind: 'group', chatId: normRef.chatId }
            : { kind: 'character', characterId: normRef.characterId, fileName: normRef.chatId };
    }
    if (typeof src.presetName === 'string') out.presetName = src.presetName;
    if (characterId) out.characterId = characterId;
    if (typeof src.characterName === 'string') out.characterName = src.characterName;
    if (typeof src.messageId === 'number' && Number.isInteger(src.messageId)) out.messageId = src.messageId;
    if (typeof src.swipeId === 'number' && Number.isInteger(src.swipeId) && src.swipeId >= 0) out.swipeId = src.swipeId;
    const emptyChat = (Array.isArray(src.messages) && src.messages.length === 0) || (Array.isArray(src.chat) && src.chat.length === 0);
    if (emptyChat) out.lastMessageId = -1;
    else if (typeof src.lastMessageId === 'number' && Number.isInteger(src.lastMessageId)) out.lastMessageId = src.lastMessageId;
    if (typeof src.latestSwipeId === 'number' && Number.isInteger(src.latestSwipeId) && src.latestSwipeId >= 0) out.latestSwipeId = src.latestSwipeId;
    for (const k of ['scriptScopeKind', 'scriptOwnerId', 'scriptId', 'extensionId']) if (typeof src[k] === 'string') out[k] = src[k];
    return out;
}
