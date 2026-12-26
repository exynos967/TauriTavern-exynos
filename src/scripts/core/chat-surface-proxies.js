// @ts-check

import { resetMessageStyleRegistry } from '../tauri/message/style-dedup.js';
import { getScriptRuntime } from './script-runtime.js';

/** @type {{ firstMessage: any; firstMessageMounted: boolean } | null} */
let stylePinProjectionState = null;
let chatSurfaceStructureMutationDepth = 0;
let chatSurfaceRuntimeSuspensionDepth = 0;

export function updateViewMessageIds() {
    const rt = getScriptRuntime();
    rt.invalidateMessageDepths();
    reconcileMountedChatSurface();
    rt.updateEditArrowClasses();
}

/** @param {readonly number[]} messageIds */
export function syncMountedDeleteState(messageIds) {
    const rt = getScriptRuntime();
    for (const messageId of messageIds) {
        const element = rt.chatSurface.getMessageElement(messageId);
        const checkbox = element?.querySelector(':scope > .del_checkbox');
        const placeholder = element?.querySelector(':scope > .for_checkbox');
        if (!(element instanceof HTMLElement) || !(checkbox instanceof HTMLInputElement) || !(placeholder instanceof HTMLElement)) {
            throw new Error(`Message ${messageId} is missing delete-mode controls`);
        }

        const isDeleteMode = rt.is_delete_mode;
        const selected = isDeleteMode && rt.this_del_mes >= 0 && messageId >= rt.this_del_mes;
        element.classList.toggle('selected', selected);
        checkbox.checked = selected;
        checkbox.style.display = isDeleteMode ? 'grid' : 'none';
        placeholder.style.display = isDeleteMode ? 'none' : 'block';
    }
}

/** @param {readonly number[]} messageIds */
function syncStylePinsOnProjectionEdge(messageIds) {
    const rt = getScriptRuntime();
    const nextState = {
        firstMessage: rt.chat[0] ?? null,
        firstMessageMounted: messageIds.includes(0),
    };
    if (
        stylePinProjectionState?.firstMessage === nextState.firstMessage
        && stylePinProjectionState?.firstMessageMounted === nextState.firstMessageMounted
    ) {
        return;
    }
    stylePinProjectionState = nextState;
    rt.applyStylePins();
}

/**
 * Replays core UI state that is intentionally not owned by message materialization.
 * @param {readonly number[]} messageIds Complete committed projection.
 */
export function syncMountedChatViewState(messageIds) {
    const rt = getScriptRuntime();
    if (messageIds.length > 0) {
        rt.applyCharacterTagsToMessageDivs({ mesIds: messageIds });
    }
    syncMountedDeleteState(messageIds);
    rt.refreshActiveSwipeButtons(messageIds);
    syncStylePinsOnProjectionEdge(messageIds);
    rt.syncLastInContextMessageMarker();
    rt.updateEditArrowClasses();
}

/** @returns {boolean} */
export function shouldUseBoundedChatSurface() {
    return getScriptRuntime().chatSurface.isBoundedView();
}

/**
 * @param {Record<string, any>} [options={}]
 */
export function reconcileMountedChatSurface(options = {}) {
    return getScriptRuntime().chatSurface.reconcileMounted(options);
}

/**
 * @param {{ includeAuxiliary?: boolean }} [options]
 */
export function resetChatSurfaceView({ includeAuxiliary = false } = {}) {
    const rt = getScriptRuntime();
    rt.stopOpeningLayoutFollow();
    rt.cancelChatBottomFrame();
    rt.invalidateMessageDepths();
    stylePinProjectionState = null;
    rt.swipeableMessageId = null;
    rt.invalidateMessageFormattingCache();
    resetMessageStyleRegistry();
    return rt.chatSurface.resetEpoch({ includeAuxiliary });
}

/**
 * @param {number} messageId
 */
export function rerenderChatMessage(messageId) {
    const rt = getScriptRuntime();
    const target = rt.chat[messageId];
    if (target && typeof target === 'object') {
        rt.formattedMessageHtmlCache.delete(target);
    }
    return rt.chatSurface.rerenderMessage(messageId);
}

/** @returns {boolean} */
export function isBoundedChatSurfaceView() {
    return shouldUseBoundedChatSurface();
}

/**
 * @param {number} messageId
 */
export function jumpBoundedChatSurfaceToMessage(messageId) {
    return getScriptRuntime().chatSurface.jumpToMessage(messageId);
}

export function syncChatSurfaceProjectionHold() {
    const rt = getScriptRuntime();
    rt.chatSurface.setProjectionHeld(
        chatSurfaceStructureMutationDepth > 0
        || Number.isInteger(rt.this_edit_mes_id)
        || document.querySelector('.reasoning_edit_textarea') !== null,
    );
}

/**
 * Keeps geometry projection out of an upstream event-before-render structure write.
 * The callback must reconcile the final chat structure before it returns.
 * @template T
 * @param {() => Promise<T>} callback
 * @returns {Promise<T>}
 */
export async function withChatSurfaceStructureMutation(callback) {
    if (typeof callback !== 'function') {
        throw new TypeError('ChatSurface structure mutation requires a callback');
    }
    chatSurfaceStructureMutationDepth++;
    syncChatSurfaceProjectionHold();
    try {
        return await callback();
    } catch (error) {
        reconcileMountedChatSurface();
        throw error;
    } finally {
        chatSurfaceStructureMutationDepth--;
        syncChatSurfaceProjectionHold();
    }
}

/**
 * Defers managed ChatSurface runtime activation across a chat-open lifecycle so
 * `CHAT_CHANGED` and `CHAT_LOADED` run before message runtimes mount.
 * @template T
 * @param {() => Promise<T>} callback
 * @returns {Promise<T>}
 */
export async function withChatSurfaceRuntimeAdmissionSuspended(callback) {
    if (typeof callback !== 'function') {
        throw new TypeError('ChatSurface runtime admission suspension requires a callback');
    }
    const rt = getScriptRuntime();
    chatSurfaceRuntimeSuspensionDepth++;
    rt.chatSurface.setRuntimeAdmissionSuspended(true);
    try {
        return await callback();
    } finally {
        chatSurfaceRuntimeSuspensionDepth = Math.max(0, chatSurfaceRuntimeSuspensionDepth - 1);
        rt.chatSurface.setRuntimeAdmissionSuspended(chatSurfaceRuntimeSuspensionDepth > 0);
    }
}

/** @returns {number} */
export function getChatScrollTop() {
    return getScriptRuntime().chatSurface.scroll.top();
}

/** @returns {number} */
export function getChatScrollHeight() {
    return getScriptRuntime().chatSurface.scroll.height();
}

/** @param {number} top */
export function setChatScrollTop(top) {
    getScriptRuntime().chatSurface.scroll.setTop(top);
}

/** @param {number} offset */
export function offsetChatScrollTop(offset) {
    getScriptRuntime().chatSurface.scroll.offsetTop(offset);
}

/** @param {any} options */
export function scrollChatSurfaceTo(options) {
    getScriptRuntime().chatSurface.scroll.scrollTo(options);
}

/**
 * @param {number} top
 * @param {number} duration
 */
export function animateChatScrollTop(top, duration) {
    getScriptRuntime().chatSurface.scroll.animateTop(top, duration);
}

/** @returns {number} */
export function getFirstDisplayedMessageId() {
    const allIds = Array.from(document.querySelectorAll('#chat > .mes[mesid]')).map(el => Number(el.getAttribute('mesid'))).filter(x => !isNaN(x));
    const minId = Math.min(...allIds);
    return minId;
}
