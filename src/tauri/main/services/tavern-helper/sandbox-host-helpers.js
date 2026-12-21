// @ts-check

import { encodeScriptInstanceKey, validateMirrorIdentityAndEpoch } from './protocol.js';
import { stampMirrorEpoch } from './mirror-validation.js';

export const DEFAULT_MIN_HEIGHT_PX = 120;

const CONTEXT_BOUND_WRITE_METHODS = new Set([
    'rebindChatWorldbook', 'getOrCreateChatWorldbook', 'rebindCharWorldbooks',
    'setChatMessages', 'createChatMessages', 'deleteChatMessages',
    'replaceCharacter', 'replacePreset', 'replaceTavernRegexes',
    'saveChat', 'saveMetadata', 'triggerSlash',
]);

const VARIABLE_WRITE_METHODS = new Set([
    'replaceVariables', 'insertOrAssignVariables', 'insertVariables', 'deleteVariable',
]);

/** @param {string} method @param {Record<string, any>} params @returns {boolean} */
export function isContextBoundWriteRpc(method, params) {
    if (CONTEXT_BOUND_WRITE_METHODS.has(method)) return true;
    if (VARIABLE_WRITE_METHODS.has(method)) {
        const rawScope = String(params?.option?.scope ?? params?.option?.type ?? 'chat').trim().toLowerCase();
        return rawScope !== 'global' && rawScope !== 'script' && rawScope !== 'extension';
    }
    return false;
}

/** @param {TauriTavernHelperChatContext} liveCtx @returns {string | null} */
export function getOwnScriptScopeKey(liveCtx) {
    const ownKind = typeof liveCtx.scriptScopeKind === 'string' ? liveCtx.scriptScopeKind.trim() : '';
    const ownId = typeof liveCtx.scriptId === 'string' ? liveCtx.scriptId.trim() : '';
    if (!ownKind || !ownId) return null;
    const ownOwner = ownKind === 'global' ? '' : String(liveCtx.scriptOwnerId ?? '').trim();
    return `script:${encodeScriptInstanceKey(ownKind, ownOwner, ownId)}`;
}

/** @param {TauriTavernHelperChatContext} liveCtx @param {unknown} rawScope @param {unknown} rawScopeKey @returns {boolean} */
export function isForeignScriptScope(liveCtx, rawScope, rawScopeKey) {
    const scope = String(rawScope ?? '').trim().toLowerCase();
    const scopeKey = typeof rawScopeKey === 'string' ? rawScopeKey : '';
    if (scope !== 'script' && !scopeKey.startsWith('script:')) return false;
    const ownKey = getOwnScriptScopeKey(liveCtx);
    return !(ownKey && scopeKey === ownKey);
}

/**
 * Creates the sandboxed iframe element with strict referrer policy and sizing attributes.
 * @param {{ iframeClassName: string; sandboxAttr: string; headless: boolean; minHeight: number }} opts
 */
export function createSandboxIframe({ iframeClassName, sandboxAttr, headless, minHeight }) {
    const iframe = document.createElement('iframe');
    iframe.className = iframeClassName;
    iframe.referrerPolicy = 'no-referrer';
    iframe.setAttribute('sandbox', sandboxAttr);
    iframe.title = headless ? 'TavernHelper background script sandbox' : 'TavernHelper sandboxed card';
    if (headless) {
        iframe.style.cssText = 'position:absolute;width:0;height:0;border:0;opacity:0;pointer-events:none;';
        iframe.setAttribute('aria-hidden', 'true');
        iframe.tabIndex = -1;
    } else {
        iframe.style.cssText = `width:100%;border:0;height:${Math.max(DEFAULT_MIN_HEIGHT_PX, minHeight)}px;`;
    }
    return iframe;
}

/**
 * Ensures and updates the visible violation banner for non-headless sandbox frames.
 * @param {HTMLElement} container
 * @param {HTMLElement | null} existingBanner
 * @param {{ code: string; message: string }} violation
 * @returns {HTMLElement}
 */
export function renderViolationBanner(container, existingBanner, violation) {
    let bannerEl = existingBanner;
    if (!bannerEl) {
        bannerEl = document.createElement('div');
        bannerEl.className = 'tt-th-violation-banner';
        bannerEl.setAttribute('role', 'alert');
        bannerEl.style.cssText = 'padding:8px 12px;margin-bottom:6px;border-radius:6px;'
            + 'background:rgba(180,35,24,0.16);border:1px solid rgba(240,68,56,0.45);'
            + 'color:var(--SmartThemeBodyColor,#fff);font-size:12px;line-height:1.4;';
        container.prepend(bannerEl);
    }
    bannerEl.textContent = `[${violation.code}] ${violation.message}`;
    return bannerEl;
}

/**
 * Captures the immutable script identity bound at sandbox mount time.
 * @param {Record<string, unknown>} scopeCtx
 * @param {Record<string, unknown> | null | undefined} initialMirror
 * @returns {Readonly<{ scriptScopeKind: string; scriptOwnerId: string; scriptId: string }>}
 */
export function captureBoundScriptIdentity(scopeCtx, initialMirror) {
    const sm = initialMirror && typeof initialMirror === 'object' && initialMirror.scriptMeta && typeof initialMirror.scriptMeta === 'object'
        ? /** @type {Record<string, unknown>} */ (initialMirror.scriptMeta) : {};
    const pick = (/** @type {unknown} */ a, /** @type {unknown} */ b) => (typeof a === 'string' && a.trim() ? a.trim() : (typeof b === 'string' && b.trim() ? b.trim() : ''));
    return Object.freeze({
        scriptScopeKind: pick(scopeCtx?.scriptScopeKind, sm.scriptScopeKind),
        scriptOwnerId: typeof scopeCtx?.scriptOwnerId === 'string' ? scopeCtx.scriptOwnerId.trim() : (typeof sm.scriptOwnerId === 'string' ? sm.scriptOwnerId.trim() : ''),
        scriptId: pick(scopeCtx?.scriptId, sm.scriptId),
    });
}

/**
 * Preserves immutable bound script identity fields on a context object when omitted.
 * @param {TauriTavernHelperChatContext} ctx
 * @param {Readonly<{ scriptScopeKind: string; scriptOwnerId: string; scriptId: string }>} bound
 * @returns {TauriTavernHelperChatContext}
 */
export function applyBoundScriptIdentity(ctx, bound) {
    /** @type {Record<string, any>} */ const out = { ...ctx };
    if (bound.scriptScopeKind && !out.scriptScopeKind) out.scriptScopeKind = bound.scriptScopeKind;
    if (bound.scriptScopeKind && out.scriptOwnerId === undefined) out.scriptOwnerId = bound.scriptOwnerId;
    if (bound.scriptId && !out.scriptId) out.scriptId = bound.scriptId;
    return /** @type {TauriTavernHelperChatContext} */ (out);
}

/**
 * Restamps a pre-handshake queued sync entry to `nextEpoch` on same-identity epoch advances.
 * @template {{ mirror: Record<string, unknown>; contextEpoch: number }} T
 * @param {T | null} entry
 * @param {number} nextEpoch
 * @returns {T | null}
 */
export function restampQueuedSyncEntry(entry, nextEpoch) {
    if (!entry) return null;
    return {
        ...entry,
        mirror: stampMirrorEpoch(entry.mirror, nextEpoch) || entry.mirror,
        contextEpoch: nextEpoch,
    };
}

/**
 * Consumes matched granular pending scope flags (`presetVars`, `characterVars`, `charBooks`).
 * @param {{ presetVars: boolean; characterVars: boolean; charBooks: boolean }} pending
 * @param {{ presetVars?: boolean; characterVars?: boolean; charBooks?: boolean }} matches
 */
export function consumeGranularPendingScopes(pending, matches) {
    if (matches.presetVars) pending.presetVars = false;
    if (matches.characterVars) pending.characterVars = false;
    if (matches.charBooks) pending.charBooks = false;
}

/**
 * Validates and orders pre-handshake queued data/scriptMeta entries for handshake flush.
 * @param {{ queuedMirror: any; queuedScriptMeta: any; liveScopeCtx: Record<string, unknown>; needIdentity: boolean; needChatReset: boolean; idSyncEpoch: number; controllerContextEpoch: number }} p
 */
export function selectHandshakeFlushQueue({ queuedMirror, queuedScriptMeta, liveScopeCtx, needIdentity, needChatReset, idSyncEpoch, controllerContextEpoch }) {
    const curChatKey = String(liveScopeCtx.chatKey ?? ''), curPreset = String(liveScopeCtx.presetName ?? ''), curChar = String(liveScopeCtx.characterId ?? '');
    const check = (/** @type {any} */ q) => Boolean(
        q && q.chatKey === curChatKey && q.presetName === curPreset && q.characterId === curChar
        && (needIdentity ? (q.contextEpoch >= idSyncEpoch && q.contextEpoch <= controllerContextEpoch) : q.contextEpoch <= controllerContextEpoch)
        && validateMirrorIdentityAndEpoch({ type: 'mirror_sync', contextEpoch: q.contextEpoch, mirror: q.mirror }, liveScopeCtx, needIdentity ? idSyncEpoch : q.contextEpoch).ok,
    );
    const validQueuedMirror = check(queuedMirror) ? queuedMirror : null;
    const validQueuedMeta = check(queuedScriptMeta) ? queuedScriptMeta : null;
    const flushList = /** @type {Array<{ kind: 'data' | 'meta'; queuedSeq: number }>} */ ([
        ...(validQueuedMirror ? [{ kind: /** @type {const} */ ('data'), queuedSeq: validQueuedMirror.queuedSeq }] : []),
        ...(validQueuedMeta ? [{ kind: /** @type {const} */ ('meta'), queuedSeq: validQueuedMeta.queuedSeq }] : []),
    ]).sort((a, b) => a.queuedSeq - b.queuedSeq);
    const snapshotNeedsReset = (needChatReset || Boolean(queuedMirror && queuedMirror.chatKey !== curChatKey)) && !validQueuedMirror;
    return { validQueuedMirror, validQueuedMeta, flushList, snapshotNeedsReset };
}
