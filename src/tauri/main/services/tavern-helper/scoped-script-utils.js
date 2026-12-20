// @ts-check

import { encodeScriptInstanceKey } from './protocol.js';
import { deriveChatKey } from './mirror-validation.js';

const ESM_SYNTAX_RE = /(?:(?:^|[\r\n;}])\s*(?:import(?:\s*(?:['"*{])|\s+type(?:\s*[{*]|\s+[\p{ID_Start}$_])|\s+[\p{ID_Start}$_][\p{ID_Continue}$_]*\s*(?:,|from\b))|export(?:\s*[{*]|\s+(?:default|const|let|var|function|class|async|type)\b))|(?:^|[^\w$.])import\s*\.\s*meta\b)/u;
const REGEX_PREV_CHAR_RE = /[=(:,!&|?{};[\n\r+\-*%^~<>]/;
const REGEX_PREV_WORD_RE = /\b(?:return|throw|case|in|of|typeof|void|delete|new|yield|await|else|do)$/;

/** Strips comments and string/regex/template contents while preserving quote delimiters and `${...}` expressions. @param {string} source @returns {string} */
function stripCommentsAndStrings(source) {
    const src = String(source ?? '');
    const len = src.length;
    let out = '', i = 0;
    /** @type {number[]} */
    const tplStack = [];
    const scanTemplateChunk = () => {
        while (i < len && src[i] !== '`') {
            if (src[i] === '\\' && i + 1 < len) i += 2;
            else if (src[i] === '$' && src[i + 1] === '{') { tplStack.push(0); out += '${'; i += 2; return; }
            else i += 1;
        }
        if (i < len && src[i] === '`') i += 1;
        out += '`';
    };
    while (i < len) {
        const ch = src[i], next = i + 1 < len ? src[i + 1] : '';
        if (ch === '/' && next === '/') { for (i += 2; i < len && src[i] !== '\n' && src[i] !== '\r'; i += 1); continue; }
        if (ch === '/' && next === '*') {
            let nl = false;
            for (i += 2; i < len && !(src[i] === '*' && src[i + 1] === '/'); i += 1) if (src[i] === '\n' || src[i] === '\r') nl = true;
            if (i < len) i += 2;
            out += nl ? '\n' : ' '; continue;
        }
        if (ch === '"' || ch === "'") {
            for (i += 1; i < len && src[i] !== ch && src[i] !== '\n' && src[i] !== '\r'; i += 1) if (src[i] === '\\' && i + 1 < len) i += 1;
            if (i < len && src[i] === ch) i += 1;
            out += `${ch}${ch}`; continue;
        }
        if (ch === '`') { i += 1; out += '`'; scanTemplateChunk(); continue; }
        if (tplStack.length > 0 && (ch === '{' || ch === '}')) {
            const top = tplStack.length - 1;
            if (ch === '{') { tplStack[top] = (tplStack[top] ?? 0) + 1; out += ch; i += 1; continue; }
            const depth = tplStack[top] ?? 0;
            if (depth > 0) { tplStack[top] = depth - 1; out += ch; i += 1; continue; }
            tplStack.pop(); out += '}'; i += 1; scanTemplateChunk(); continue;
        }
        if (ch === '/') {
            const trimmed = out.trimEnd();
            const prev = trimmed ? trimmed[trimmed.length - 1] : '';
            if (!trimmed || (prev && REGEX_PREV_CHAR_RE.test(prev)) || REGEX_PREV_WORD_RE.test(trimmed)) {
                let j = i + 1, inClass = false, closed = false;
                while (j < len && src[j] !== '\n' && src[j] !== '\r') {
                    if (src[j] === '\\' && j + 1 < len) j += 2;
                    else if (src[j] === '[') { inClass = true; j += 1; }
                    else if (src[j] === ']') { inClass = false; j += 1; }
                    else if (src[j] === '/' && !inClass) { closed = true; j += 1; break; }
                    else j += 1;
                }
                if (closed) { while (j < len && /[a-z]/i.test(src[j] ?? '')) j += 1; out += '/ /'; i = j; continue; }
            }
        }
        out += ch;
        i += 1;
    }
    return out;
}

/** @param {unknown} val @param {number} [depth] @returns {unknown} */
export function sanitizeEventArg(val, depth = 0) {
    if (val == null || typeof val === 'string' || typeof val === 'number' || typeof val === 'boolean') return val;
    if (depth >= 3 || typeof val === 'function' || typeof val === 'symbol') return undefined;
    if (Array.isArray(val)) return val.slice(0, 64).map((x) => sanitizeEventArg(x, depth + 1));
    if (Object.getPrototypeOf(val) !== Object.prototype) return undefined;
    /** @type {Record<string, unknown>} */
    const out = {};
    for (const [k, v] of Object.entries(val)) { const c = sanitizeEventArg(v, depth + 1); if (c !== undefined) out[k] = c; }
    return out;
}

/** @param {string} source @returns {boolean} */
export function detectEsmScript(source) { return ESM_SYNTAX_RE.test(stripCommentsAndStrings(source)); }

/** @param {TauriTavernScriptScopeKind} scopeKind @param {string} ownerId @param {string} id @returns {string} */
export function makeScriptKey(scopeKind, ownerId, id) { return encodeScriptInstanceKey(scopeKind, ownerId, id); }

/** @param {{ id: string; name?: string; content: string }} script @returns {string} */
export function buildHeadlessScriptHtml(script) {
    const safeBody = String(script.content ?? '').replace(/<\/script/gi, '<\\/script');
    const tag = detectEsmScript(script.content)
        ? `<script type="module" data-tt-script-id="${encodeURIComponent(script.id)}">\n${safeBody}\n</script>`
        : `<script data-tt-script-id="${encodeURIComponent(script.id)}">\n${safeBody}\n</script>`;
    return `<!DOCTYPE html><html><head><meta charset="utf-8"></head><body>${tag}</body></html>`;
}

/** @param {TauriTavernScriptRecord} script @returns {boolean} */
export function isScriptEffectivelyEnabled(script) { return Boolean(script && !script.isFolder && script.enabled && script.effectiveEnabled !== false); }

/** @param {TauriTavernScriptRecord} script @returns {boolean} */
export function isScriptApproved(script) { return Boolean(script && !script.isFolder && script.contentSha256 && script.approvedSha256 === script.contentSha256); }

/** @param {TauriTavernHelperChatContext} ctx @returns {string} */
export function resolveChatKey(ctx) { return deriveChatKey(ctx); }

/**
 * Builds the runtime context and fallback snapshot payload at the SillyTavern adapter boundary.
 * Normalizes ST's stringified numeric UI array index (`st.characterId`, e.g. `"0"`) to a numeric
 * index when it resolves into `st.characters`, keeping `characterStorageId` strictly as the storage stem.
 *
 * @param {{ st?: Record<string, any> | null; chatRef?: TauriTavernChatRef; epoch: number }} params
 */
export function buildScopedRuntimeContextAndFallback({ st, chatRef, epoch }) {
    const chars = Array.isArray(st?.characters) ? st.characters : [];
    const rawCharId = st?.characterId;
    const parsedCharIdx = typeof rawCharId === 'number'
        ? (Number.isInteger(rawCharId) && rawCharId >= 0 ? rawCharId : -1)
        : (typeof rawCharId === 'string' && /^\d+$/.test(rawCharId.trim()) ? Number(rawCharId.trim()) : -1);
    const ch = parsedCharIdx >= 0 && parsedCharIdx < chars.length ? chars[parsedCharIdx] : null;
    const characterStorageId = (typeof ch?.avatar === 'string' ? ch.avatar.trim().replace(/\.png$/i, '') : '')
        || (chatRef?.kind === 'character' ? chatRef.characterId : '');
    const normalizedUiCharacterId = ch
        ? parsedCharIdx
        : (typeof rawCharId === 'number' && Number.isInteger(rawCharId) && rawCharId >= 0 ? rawCharId : null);
    const stableChatId = chatRef?.kind === 'group' ? chatRef.chatId : (st?.chatMetadata?.integrity || st?.chatId || '');
    const presetName = st?.chatCompletionSettings?.preset_settings_openai || '';
    const allowedRegex = st?.extensionSettings?.character_allowed_regex;
    const characterRegexesEnabled = Boolean(ch?.avatar && Array.isArray(allowedRegex) && allowedRegex.includes(ch.avatar));
    const chat = Array.isArray(st?.chat) ? st.chat : [];
    const lastMessageId = chat.length - 1;
    const lastMsg = lastMessageId >= 0 ? chat[lastMessageId] : null;
    const latestSwipeId = typeof lastMsg?.swipe_id === 'number' ? lastMsg.swipe_id : 0;
    const latestMessageVariables = lastMsg && Array.isArray(lastMsg.variables) && lastMsg.variables[latestSwipeId] && typeof lastMsg.variables[latestSwipeId] === 'object'
        ? lastMsg.variables[latestSwipeId] : {};
    const ctx = {
        ...(chatRef ? { chatRef } : {}),
        ...(stableChatId ? { stableChatId } : {}),
        ...(characterStorageId ? { characterId: characterStorageId } : {}),
        ...(st?.name2 ? { characterName: st.name2 } : {}),
        ...(st?.name1 ? { userName: st.name1 } : {}),
        ...(presetName ? { presetName } : {}),
        characterRegexesEnabled,
        contextEpoch: epoch,
    };
    const fallback = {
        contextEpoch: epoch,
        chat,
        chatId: st?.chatId ?? stableChatId,
        chatMetadata: st?.chatMetadata && typeof st.chatMetadata === 'object' ? st.chatMetadata : {},
        characterId: normalizedUiCharacterId,
        characterStorageId,
        characters: chars,
        groupId: st?.groupId ?? null,
        name1: st?.name1 ?? '',
        name2: st?.name2 ?? '',
        presetName,
        characterRegexesEnabled,
        lastMessageId,
        latestSwipeId,
        messageVariables: latestMessageVariables,
        latestMessageVariables,
    };
    return { ctx, fallback };
}
