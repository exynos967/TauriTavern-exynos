// @ts-check

import {
    buildScopeContext,
    deriveCharacterKey,
    deriveChatKey,
    validateMirrorIdentityAndEpoch,
} from './mirror-validation.js';

export { buildScopeContext, deriveCharacterKey, deriveChatKey, validateMirrorIdentityAndEpoch };

/** Physical sandbox attribute for isolated floor iframes (`allow-same-origin` strictly omitted). */
export const TAVERN_HELPER_SANDBOX_ATTR = 'allow-scripts allow-forms allow-modals';

/** Physical sandbox attribute for headless background script iframes (minimal capability). */
export const TAVERN_SCRIPT_SANDBOX_ATTR = 'allow-scripts';

export const TAVERN_TRUSTED_SANDBOX_ATTR = 'allow-scripts allow-same-origin allow-forms allow-modals allow-popups allow-downloads';

/** Legacy TauriTavern internal event constants kept for backward compatibility. */
export const TAVERN_HELPER_EVENTS = Object.freeze({
    MESSAGE_RECEIVED: 'MESSAGE_RECEIVED',
    MESSAGE_UPDATED: 'MESSAGE_UPDATED',
    MESSAGE_DELETED: 'MESSAGE_DELETED',
    MESSAGE_SWIPED: 'MESSAGE_SWIPED',
    CHAT_CHANGED: 'CHAT_CHANGED',
    GENERATION_STARTED: 'GENERATION_STARTED',
    STREAM_TOKEN_RECEIVED: 'STREAM_TOKEN_RECEIVED',
    GENERATION_ENDED: 'GENERATION_ENDED',
    VARIABLES_UPDATED: 'VARIABLES_UPDATED',
    WORLDINFO_UPDATED: 'WORLDINFO_UPDATED',
});

/**
 * Exact community SillyTavern / JS-Slash-Runner `tavern_events` value table.
 */
export const TAVERN_EVENTS = Object.freeze({
    APP_READY: 'app_ready',
    EXTRAS_CONNECTED: 'extras_connected',
    MESSAGE_SWIPED: 'message_swiped',
    MESSAGE_SENT: 'message_sent',
    MESSAGE_RECEIVED: 'message_received',
    MESSAGE_EDITED: 'message_edited',
    MESSAGE_DELETED: 'message_deleted',
    MESSAGE_UPDATED: 'message_updated',
    MESSAGE_FILE_EMBEDDED: 'message_file_embedded',
    IMPERSONATE_READY: 'impersonate_ready',
    CHAT_CHANGED: 'chat_id_changed',
    CHAT_CREATED: 'chat_created',
    CHAT_DELETED: 'chat_deleted',
    GENERATION_AFTER_COMMANDS: 'GENERATION_AFTER_COMMANDS',
    GENERATION_STARTED: 'generation_started',
    GENERATION_STOPPED: 'generation_stopped',
    GENERATION_ENDED: 'generation_ended',
    GENERATE_AFTER_COMBINE_PROMPTS: 'generate_after_combine_prompts',
    GENERATE_AFTER_DATA: 'generate_after_data',
    EXTENSIONS_FIRST_LOAD: 'extensions_first_load',
    EXTENSION_SETTINGS_LOADED: 'extension_settings_loaded',
    SETTINGS_LOADED: 'settings_loaded',
    SETTINGS_UPDATED: 'settings_updated',
    SETTINGS_LOADED_BEFORE: 'settings_loaded_before',
    SETTINGS_LOADED_AFTER: 'settings_loaded_after',
    GROUP_UPDATED: 'group_updated',
    GROUP_CHAT_CREATED: 'group_chat_created',
    GROUP_MEMBER_DRAFTED: 'group_member_drafted',
    MOVABLE_PANELS_RESET: 'movable_panels_reset',
    CHATCOMPLETION_SOURCE_CHANGED: 'chatcompletion_source_changed',
    CHATCOMPLETION_MODEL_CHANGED: 'chatcompletion_model_changed',
    PRESET_CHANGED: 'preset_changed',
    OAI_PRESET_CHANGED_BEFORE: 'oai_preset_changed_before',
    OAI_PRESET_CHANGED_AFTER: 'oai_preset_changed_after',
    OAI_PRESET_EXPORT_READY: 'oai_preset_export_ready',
    OAI_PRESET_IMPORT_READY: 'oai_preset_import_ready',
    WORLDINFO_SETTINGS_UPDATED: 'worldinfo_settings_updated',
    WORLDINFO_UPDATED: 'worldinfo_updated',
    WORLDINFO_ENTRIES_LOADED: 'worldinfo_entries_loaded',
    CHARACTER_EDITED: 'character_edited',
    CHARACTER_DELETED: 'characterDeleted',
    CHARACTER_DUPLICATED: 'character_duplicated',
    CHARACTER_PAGE_LOADED: 'character_page_loaded',
    CHARACTER_FIRST_MESSAGE_SELECTED: 'character_first_message_selected',
    CHARACTER_MESSAGE_RENDERED: 'character_message_rendered',
    USER_MESSAGE_RENDERED: 'user_message_rendered',
    MORE_MESSAGES_LOADED: 'more_messages_loaded',
    MAIN_API_CHANGED: 'main_api_changed',
    ONLINE_STATUS_CHANGED: 'online_status_changed',
    IMAGE_SWIPED: 'image_swiped',
    CONNECTION_PROFILE_LOADED: 'connection_profile_loaded',
    TOOL_CALLS_PERFORMED: 'tool_calls_performed',
    TOOL_CALLS_RENDERED: 'tool_calls_rendered',
    VARIABLES_UPDATED: 'variables_updated',
});

/**
 * Exact community JS-Slash-Runner `iframe_events` value table.
 */
export const IFRAME_EVENTS = Object.freeze({
    MESSAGE_IFRAME_RENDER_STARTED: 'message_iframe_render_started',
    MESSAGE_IFRAME_RENDER_ENDED: 'message_iframe_render_ended',
    GENERATION_STARTED: 'js_generation_started',
    STREAM_TOKEN_RECEIVED_FULLY: 'js_stream_token_received_fully',
    STREAM_TOKEN_RECEIVED_INCREMENTALLY: 'js_stream_token_received_incrementally',
    GENERATION_ENDED: 'js_generation_ended',
});

/**
 * Maps legacy uppercase TauriTavern event names to canonical `tavern_events` / `iframe_events`
 * aliases so listeners using either convention receive each event without duplication.
 */
export const EVENT_ALIAS_MAP = Object.freeze({
    [TAVERN_HELPER_EVENTS.MESSAGE_RECEIVED]: [TAVERN_EVENTS.MESSAGE_RECEIVED],
    [TAVERN_HELPER_EVENTS.MESSAGE_UPDATED]: [TAVERN_EVENTS.MESSAGE_UPDATED],
    [TAVERN_HELPER_EVENTS.MESSAGE_DELETED]: [TAVERN_EVENTS.MESSAGE_DELETED],
    [TAVERN_HELPER_EVENTS.MESSAGE_SWIPED]: [TAVERN_EVENTS.MESSAGE_SWIPED],
    [TAVERN_HELPER_EVENTS.CHAT_CHANGED]: [TAVERN_EVENTS.CHAT_CHANGED],
    [TAVERN_HELPER_EVENTS.GENERATION_STARTED]: [TAVERN_EVENTS.GENERATION_STARTED, IFRAME_EVENTS.GENERATION_STARTED],
    [TAVERN_HELPER_EVENTS.GENERATION_ENDED]: [TAVERN_EVENTS.GENERATION_ENDED, IFRAME_EVENTS.GENERATION_ENDED],
    [TAVERN_HELPER_EVENTS.VARIABLES_UPDATED]: [TAVERN_EVENTS.VARIABLES_UPDATED],
    [TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED]: [TAVERN_EVENTS.WORLDINFO_UPDATED],
    [TAVERN_EVENTS.MESSAGE_RECEIVED]: [TAVERN_HELPER_EVENTS.MESSAGE_RECEIVED],
    [TAVERN_EVENTS.MESSAGE_UPDATED]: [TAVERN_HELPER_EVENTS.MESSAGE_UPDATED],
    [TAVERN_EVENTS.MESSAGE_DELETED]: [TAVERN_HELPER_EVENTS.MESSAGE_DELETED],
    [TAVERN_EVENTS.MESSAGE_SWIPED]: [TAVERN_HELPER_EVENTS.MESSAGE_SWIPED],
    [TAVERN_EVENTS.CHAT_CHANGED]: [TAVERN_HELPER_EVENTS.CHAT_CHANGED],
    [TAVERN_EVENTS.GENERATION_STARTED]: [TAVERN_HELPER_EVENTS.GENERATION_STARTED],
    [TAVERN_EVENTS.GENERATION_ENDED]: [TAVERN_HELPER_EVENTS.GENERATION_ENDED],
    [TAVERN_EVENTS.VARIABLES_UPDATED]: [TAVERN_HELPER_EVENTS.VARIABLES_UPDATED],
    [TAVERN_EVENTS.WORLDINFO_UPDATED]: [TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED],
});

export const HANDSHAKE_READY_TYPE = 'tt-th:ready';
export const HANDSHAKE_PORT_TYPE = 'tt-th:port';

/** Fail-fast error raised when a sandboxed card attempts unauthorized host DOM access. */
export class TavernHelperSandboxViolationError extends Error {
    /**
     * @param {string} message
     * @param {{ detail?: string; operation?: string }} [meta]
     */
    constructor(message, meta = {}) {
        super(message);
        this.name = 'TavernHelperSandboxViolationError';
        this.code = 'TAVERN_HELPER_SANDBOX_VIOLATION';
        this.detail = meta.detail ?? '';
        this.operation = meta.operation ?? '';
    }
}

/** Fail-fast error raised when a card reads an unsupported member from thin `SillyTavern.getContext()`. */
export class UnsupportedContextMemberError extends Error {
    /** @param {string} member */
    constructor(member) {
        super(
            `SillyTavern.getContext().${member} is not supported in TauriTavern's isolated TavernHelper sandbox. `
            + 'Direct host DOM, jQuery, and removed legacy extension APIs are intentionally blocked.',
        );
        this.name = 'UnsupportedContextMemberError';
        this.code = 'UNSUPPORTED_CONTEXT_MEMBER';
        this.member = member;
    }
}

/** Generates a one-time cryptographic handshake nonce for a single iframe instance. */
export function createSessionNonce() {
    const bytes = new Uint8Array(16);
    globalThis.crypto.getRandomValues(bytes);
    return Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
}

/** @param {Element | null} [root] @returns {Record<string, string>} */
export function collectSmartThemeCssVars(root = globalThis.document?.documentElement ?? null) {
    /** @type {Record<string, string>} */
    const vars = {};
    if (!root || typeof globalThis.getComputedStyle !== 'function') return vars;
    const computed = globalThis.getComputedStyle(root);
    for (let i = 0; i < computed.length; i += 1) {
        const name = computed[i];
        if (typeof name === 'string' && name.startsWith('--SmartTheme')) {
            const value = computed.getPropertyValue(name).trim();
            if (value) vars[name] = value;
        }
    }
    return vars;
}

/** Strict allowlist of toast severity levels accepted from sandboxed frames. */
export const ALLOWED_TOAST_LEVELS = Object.freeze(/** @type {const} */ (['info', 'success', 'warning', 'error']));

/** Strict allowlist of toastr position classes accepted from sandboxed frames. */
export const ALLOWED_TOAST_POSITIONS = Object.freeze([
    'toast-top-right',
    'toast-bottom-right',
    'toast-bottom-left',
    'toast-top-left',
    'toast-top-full-width',
    'toast-bottom-full-width',
    'toast-top-center',
    'toast-bottom-center',
]);

const ALLOWED_TOAST_LEVEL_SET = new Set(/** @type {readonly string[]} */ (ALLOWED_TOAST_LEVELS));
const ALLOWED_TOAST_POSITION_SET = new Set(ALLOWED_TOAST_POSITIONS);
const MAX_TOAST_MESSAGE_LEN = 2000;
const MAX_TOAST_TITLE_LEN = 200;
const MAX_TOAST_TIMEOUT_MS = 60000;

/** @param {unknown} raw @returns {import('./sandbox-host-controller.js').TavernHelperToastRequest} */
export function sanitizeToastRequest(raw) {
    const src = raw && typeof raw === 'object' ? /** @type {Record<string, unknown>} */ (raw) : {};
    if (src.level === 'clear') return { level: 'clear' };
    const rawLevel = typeof src.level === 'string' ? src.level : 'info';
    const level = /** @type {'info' | 'success' | 'warning' | 'error'} */ (
        ALLOWED_TOAST_LEVEL_SET.has(rawLevel) ? rawLevel : 'info'
    );
    const message = String(src.message ?? '').slice(0, MAX_TOAST_MESSAGE_LEN);
    const title = src.title === undefined || src.title === null ? '' : String(src.title).slice(0, MAX_TOAST_TITLE_LEN);
    const rawOpts = src.options && typeof src.options === 'object' && !Array.isArray(src.options)
        ? /** @type {Record<string, unknown>} */ (src.options) : {};
    /** @type {Record<string, unknown>} */
    const safeOptions = {};
    if (typeof rawOpts.timeOut === 'number' && Number.isFinite(rawOpts.timeOut)) safeOptions.timeOut = Math.min(MAX_TOAST_TIMEOUT_MS, Math.max(0, Math.round(rawOpts.timeOut)));
    if (typeof rawOpts.extendedTimeOut === 'number' && Number.isFinite(rawOpts.extendedTimeOut)) safeOptions.extendedTimeOut = Math.min(MAX_TOAST_TIMEOUT_MS, Math.max(0, Math.round(rawOpts.extendedTimeOut)));
    if (typeof rawOpts.preventDuplicates === 'boolean') safeOptions.preventDuplicates = rawOpts.preventDuplicates;
    if (typeof rawOpts.progressBar === 'boolean') safeOptions.progressBar = rawOpts.progressBar;
    if (typeof rawOpts.closeButton === 'boolean') safeOptions.closeButton = rawOpts.closeButton;
    if (typeof rawOpts.newestOnTop === 'boolean') safeOptions.newestOnTop = rawOpts.newestOnTop;
    if (typeof rawOpts.positionClass === 'string' && ALLOWED_TOAST_POSITION_SET.has(rawOpts.positionClass)) safeOptions.positionClass = rawOpts.positionClass;
    safeOptions.escapeHtml = true; // Hardcoded last to block host HTML/XSS injection.
    return { level, message, title, options: safeOptions };
}

/** @param {unknown} rawReq @param {((req: import('./sandbox-host-controller.js').TavernHelperToastRequest) => unknown) | undefined} [onToast] @returns {unknown} */
export function dispatchHostToast(rawReq, onToast) {
    const safeReq = sanitizeToastRequest(rawReq);
    if (typeof onToast === 'function') return onToast(safeReq);
    const hostToastr = /** @type {any} */ (globalThis.window)?.toastr;
    if (!hostToastr) return undefined;
    const msg = safeReq.message ?? '', title = safeReq.title ?? '', opts = safeReq.options ?? { escapeHtml: true };
    switch (safeReq.level) {
        case 'clear': return typeof hostToastr.clear === 'function' ? hostToastr.clear() : undefined;
        case 'success': return typeof hostToastr.success === 'function' ? hostToastr.success(msg, title, opts) : undefined;
        case 'warning': return typeof hostToastr.warning === 'function' ? hostToastr.warning(msg, title, opts) : undefined;
        case 'error': return typeof hostToastr.error === 'function' ? hostToastr.error(msg, title, opts) : undefined;
        default: return typeof hostToastr.info === 'function' ? hostToastr.info(msg, title, opts) : undefined;
    }
}

/** @param {string | null | undefined} scopeKind @param {string | null | undefined} ownerId @param {string | null | undefined} id @returns {string} */
export function encodeScriptInstanceKey(scopeKind, ownerId, id) {
    return JSON.stringify([String(scopeKind || ''), String(ownerId || ''), String(id || '')]);
}

/**
 * Normalizes a variable option object into canonical camelCase fields matching Rust `TavernVariableOptionDto`
 * with zero duplicate snake_case or `type` aliases (prevents Serde duplicate-field deserialization errors).
 *
 * @param {Record<string, any> | null | undefined} option
 * @returns {Record<string, any>}
 */
export function normalizeVariableOptionForIpc(option) {
    if (!option || typeof option !== 'object') return {};
    /** @type {Record<string, any>} */
    const out = {};
    const rawScope = option.scope !== undefined ? option.scope : option.type;
    if (typeof rawScope === 'string' && rawScope.trim()) out.scope = rawScope.trim().toLowerCase();
    const rawMsgId = option.messageId !== undefined ? option.messageId : option.message_id;
    if (rawMsgId !== undefined && rawMsgId !== null) out.messageId = rawMsgId;
    const rawSwipeId = option.swipeId !== undefined ? option.swipeId : option.swipe_id;
    if (rawSwipeId !== undefined && rawSwipeId !== null) out.swipeId = rawSwipeId;
    const rawScriptScope = option.scriptScopeKind !== undefined ? option.scriptScopeKind : option.script_scope_kind;
    if (typeof rawScriptScope === 'string' && rawScriptScope.trim()) out.scriptScopeKind = rawScriptScope.trim().toLowerCase();
    const rawScriptOwner = option.scriptOwnerId !== undefined ? option.scriptOwnerId : option.script_owner_id;
    if (typeof rawScriptOwner === 'string') out.scriptOwnerId = rawScriptOwner.trim();
    const rawScriptId = option.scriptId !== undefined ? option.scriptId : option.script_id;
    if (typeof rawScriptId === 'string' && rawScriptId.trim()) out.scriptId = rawScriptId.trim();
    const rawExtId = option.extensionId !== undefined ? option.extensionId : option.extension_id;
    if (typeof rawExtId === 'string' && rawExtId.trim()) out.extensionId = rawExtId.trim();
    const rawExpectedRev = option.expectedRevision !== undefined ? option.expectedRevision : option.expected_revision;
    if (rawExpectedRev !== undefined && rawExpectedRev !== null) out.expectedRevision = rawExpectedRev;
    return out;
}

const VALID_CANONICAL_SCOPES = new Set(['global', 'preset', 'character', 'chat', 'message', 'script', 'extension']);
const STRICT_INT_RE = /^-?\d+$/;

/**
 * Strictly parses a safe integer (accepts safe integer numbers or canonical `/^-?\d+$/` strings;
 * rejects whitespace, empty strings, decimals, NaN, Infinity, booleans, and objects).
 * @param {unknown} raw @returns {number}
 */
export function parseStrictInt(raw) {
    if (typeof raw === 'number') return Number.isSafeInteger(raw) ? raw : NaN;
    if (typeof raw === 'string' && STRICT_INT_RE.test(raw)) {
        const n = Number(raw);
        return Number.isSafeInteger(n) ? n : NaN;
    }
    return NaN;
}

/** @param {unknown} chat @param {number} idx @returns {number | undefined} */
function readChatMessageSwipeId(chat, idx) {
    if (!Array.isArray(chat) || idx < 0 || idx >= chat.length) return undefined;
    const msg = chat[idx];
    if (!msg || typeof msg !== 'object') return undefined;
    const raw = msg.swipeId !== undefined ? msg.swipeId : msg.swipe_id;
    return typeof raw === 'number' && Number.isInteger(raw) && raw >= 0 ? raw : undefined;
}

/**
 * Resolves floor index, active swipe, and target swipe with strict OOB rejection.
 * @param {Record<string, any>} c @param {Record<string, any>} o @param {Record<string, any>} r
 */
function resolveFloorTarget(c, o, r) {
    const hasEmptyArr = (Array.isArray(c.messages) && c.messages.length === 0) || (Array.isArray(c.chat) && c.chat.length === 0);
    const chatArr = hasEmptyArr ? [] : (Array.isArray(c.chat) ? c.chat : (Array.isArray(c.messages) ? c.messages : null));
    const rawLast = typeof r.lastMessageId === 'number' && Number.isInteger(r.lastMessageId)
        ? r.lastMessageId
        : (typeof c.lastMessageId === 'number' && Number.isInteger(c.lastMessageId) ? c.lastMessageId : undefined);
    const isConfirmedEmpty = hasEmptyArr || (rawLast !== undefined && rawLast < 0);
    const hasLastId = isConfirmedEmpty || rawLast !== undefined || chatArr !== null;
    const lastMessageId = isConfirmedEmpty ? -1 : (rawLast !== undefined ? rawLast : (chatArr ? chatArr.length - 1 : -1));
    const ctxMsgId = typeof c.messageId === 'number' && Number.isInteger(c.messageId) ? c.messageId : -1;
    const rawOptMsg = o.message_id !== undefined ? o.message_id : o.messageId;
    /** @type {number | string} */
    let resolvedMsgId;
    if (typeof r.resolvedMessageId === 'number' && Number.isInteger(r.resolvedMessageId) && r.resolvedMessageId >= 0) {
        resolvedMsgId = r.resolvedMessageId;
    } else if (rawOptMsg === undefined || rawOptMsg === null) {
        resolvedMsgId = !isConfirmedEmpty && ctxMsgId >= 0 ? ctxMsgId : (hasLastId && lastMessageId >= 0 ? lastMessageId : 'latest');
    } else if (rawOptMsg === 'latest') {
        resolvedMsgId = hasLastId && lastMessageId >= 0 ? lastMessageId : 'latest';
    } else {
        const n = parseStrictInt(rawOptMsg);
        if (!Number.isInteger(n) || isConfirmedEmpty) throw new RangeError(`Message index out of bounds: ${rawOptMsg}`);
        if (hasLastId) {
            const computed = n < 0 ? lastMessageId + 1 + n : n;
            if (computed < 0 || computed > lastMessageId) throw new RangeError(`Message index out of bounds: ${rawOptMsg}`);
            resolvedMsgId = computed;
        } else {
            resolvedMsgId = n;
        }
    }

    const msg = typeof resolvedMsgId === 'number' && chatArr && resolvedMsgId >= 0 && resolvedMsgId < chatArr.length ? chatArr[resolvedMsgId] : null;
    const msgSwipe = typeof resolvedMsgId === 'number' ? readChatMessageSwipeId(chatArr, resolvedMsgId) : undefined;
    const activeSwipe = msgSwipe !== undefined
        ? msgSwipe
        : (((hasLastId && resolvedMsgId === lastMessageId) || resolvedMsgId === 'latest') && typeof c.latestSwipeId === 'number' && Number.isInteger(c.latestSwipeId) && c.latestSwipeId >= 0
            ? c.latestSwipeId : 0);
    const validSwipes = msg && Array.isArray(msg.swipes) && msg.swipes.length > 0 ? Math.max(msg.swipes.length, activeSwipe + 1) : (activeSwipe + 1);
    const rawOptSwipe = o.swipe_id !== undefined ? o.swipe_id : o.swipeId;
    const hasExplicitSwipe = rawOptSwipe !== undefined && rawOptSwipe !== null;
    let resolvedSwipeId;
    if (typeof r.resolvedSwipeId === 'number' && Number.isInteger(r.resolvedSwipeId) && r.resolvedSwipeId >= 0) {
        resolvedSwipeId = r.resolvedSwipeId;
    } else if (hasExplicitSwipe) {
        const sw = parseStrictInt(rawOptSwipe);
        if (!Number.isInteger(sw) || sw < 0 || isConfirmedEmpty || (msg && sw >= validSwipes)) throw new RangeError(`Swipe index out of bounds: ${rawOptSwipe}`);
        resolvedSwipeId = sw;
    } else if (!isConfirmedEmpty && ctxMsgId >= 0 && resolvedMsgId === ctxMsgId && typeof c.swipeId === 'number' && Number.isInteger(c.swipeId) && c.swipeId >= 0) {
        resolvedSwipeId = c.swipeId;
    } else {
        resolvedSwipeId = activeSwipe;
    }
    return { lastMessageId, hasLastId, resolvedMsgId, resolvedSwipeId, activeSwipe };
}

/** @param {Record<string, any> | null | undefined} ctx @param {Record<string, any> | null | undefined} [option] @param {Record<string, any> | null | undefined} [resolved] @returns {string} */
export function resolveCanonicalScopeKey(ctx, option = {}, resolved = {}) {
    const c = ctx && typeof ctx === 'object' ? ctx : {};
    const o = option && typeof option === 'object' ? option : {};
    const r = resolved && typeof resolved === 'object' ? resolved : {};
    const rawScope = String(r.scope ?? o.type ?? o.scope ?? 'chat').trim().toLowerCase();
    const scope = VALID_CANONICAL_SCOPES.has(rawScope) ? rawScope : 'chat';
    switch (scope) {
        case 'global': return 'global';
        case 'preset': return `preset:${String(c.presetName ?? '').trim()}`;
        case 'character': return `character:${deriveCharacterKey(c)}`;
        case 'chat': {
            const chatKey = deriveChatKey(c);
            const rawOptMsg = o.message_id !== undefined ? o.message_id : o.messageId;
            const hasExplicitMsg = rawOptMsg !== undefined && rawOptMsg !== null;
            const hasExplicitSwipe = (o.swipe_id !== undefined && o.swipe_id !== null) || (o.swipeId !== undefined && o.swipeId !== null);
            const hasHistoricalCtx = typeof c.messageId === 'number' && Number.isInteger(c.messageId) && c.messageId >= 0;
            const hasResolvedMsg = typeof r.resolvedMessageId === 'number' && Number.isInteger(r.resolvedMessageId) && r.resolvedMessageId >= 0;
            if (hasExplicitMsg || hasExplicitSwipe || hasHistoricalCtx || hasResolvedMsg) {
                const { lastMessageId, hasLastId, resolvedMsgId, resolvedSwipeId, activeSwipe } = resolveFloorTarget(c, o, r);
                const isLiveTail = hasLastId
                    ? (typeof resolvedMsgId === 'number' && resolvedMsgId === lastMessageId && resolvedSwipeId === activeSwipe)
                    : ((!hasExplicitMsg || rawOptMsg === 'latest') && resolvedSwipeId === activeSwipe);
                if (!isLiveTail) return `chat:${chatKey}:floor:${resolvedMsgId}:${resolvedSwipeId}`;
            }
            return `chat:${chatKey}`;
        }
        case 'message': {
            const { resolvedMsgId, resolvedSwipeId } = resolveFloorTarget(c, o, r);
            return `message:${deriveChatKey(c)}:${resolvedMsgId}:${resolvedSwipeId}`;
        }
        case 'script': {
            const kind = String(o.script_scope_kind ?? o.scriptScopeKind ?? c.scriptScopeKind ?? '').trim();
            const owner = String(o.script_owner_id ?? o.scriptOwnerId ?? c.scriptOwnerId ?? '').trim();
            const id = String(o.script_id ?? o.scriptId ?? c.scriptId ?? '').trim();
            return `script:${encodeScriptInstanceKey(kind, owner, id)}`;
        }
        case 'extension':
            return `extension:${String(o.extension_id ?? o.extensionId ?? c.extensionId ?? '').trim()}`;
        default:
            return `chat:${deriveChatKey(c)}`;
    }
}
