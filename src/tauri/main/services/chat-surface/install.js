// @ts-check

import libs from '../../../../lib.js';
import { createChatDomAdapter } from '../../adapters/chat-surface/chat-dom-adapter.js';
import { createChatScrollAdapter } from '../../adapters/chat-surface/chat-scroll-adapter.js';
import { createTanStackVirtualAdapter } from '../../adapters/chat-surface/tanstack-virtual-adapter.js';
import { DYNAMIC_THEME_CHANGED_EVENT } from '../dynamic-theme/constants.js';
import { createBoundedChatSurface } from './bounded-chat-surface.js';
import { createChatSurfaceController } from './chat-surface-controller.js';
import { isChatVirtualizationEnabled } from './chat-virtualization-state.js';
import { captureBatchSources, createContentPreparation } from './content-preparation.js';
import {
    getChatSurfaceParticipantRegistry,
    installChatSurfaceController,
} from './runtime.js';

export const CHAT_LAYOUT_CHANGED_EVENT = 'sillytavern:chat-layout-changed';

/**
 * Concrete ChatSurface composition root for the SillyTavern frontend.
 *
 * @param {{
 *   root: HTMLElement;
 *   getMessages: () => any[];
 *   getMessageDepth?: (messageId: number) => number | undefined;
 *   prepareMaterializeOptions: (input: { messages: any[]; messageIds: number[]; detailIds?: number[]; isCurrent: () => boolean }) => Promise<Map<number, any>>;
 *   materializeMessage: (input: any) => any;
 *   formatMessageContent: (message: any, messageId: number) => string;
 *   refreshMessageDetails: (element: HTMLElement, materializeOptions: any) => void;
 *   prepareContentTransaction: (element: HTMLElement, html: string) => { content: HTMLElement; commit: () => unknown };
 *   canReuseMessageDisplay?: (live: HTMLElement, next: HTMLElement, participants: readonly any[]) => boolean;
 *   emitEvent: (event: string, messageId: number, ...args: any[]) => Promise<void>;
 *   syncMountedViewState: (messageIds: readonly number[]) => void;
 *   onFault: (error: Error) => void;
 * }} deps
 */
export function installChatSurfaceRuntime({
    root,
    getMessages,
    getMessageDepth,
    prepareMaterializeOptions,
    materializeMessage,
    formatMessageContent,
    refreshMessageDetails,
    prepareContentTransaction,
    canReuseMessageDisplay = () => false,
    emitEvent,
    syncMountedViewState,
    onFault,
}) {
    if (!(root instanceof HTMLElement) || typeof prepareMaterializeOptions !== 'function') {
        throw new TypeError('ChatSurface install requires a root element and materialization preparer');
    }

    /** @type {ReturnType<typeof createChatSurfaceController> | null} */
    let controller = null;
    const contentPreparation = createContentPreparation({
        getMessages,
        formatMessage: formatMessageContent,
        commit(messageId, html) {
            const element = activeController.getMessageElement(messageId);
            if (element) {
                const transaction = prepareContentTransaction(element, html);
                transaction.content.removeAttribute('aria-busy');
                activeController.commitContent(element, transaction);
            }
        },
        refresh: refreshContent,
        onFault: error => activeController.fault(error),
    });
    const domAdapter = createChatDomAdapter({
        root,
        guardUnauthorizedMutations: false,
        onUnauthorizedMutation: error => controller?.fault(error),
        onExternalRemoval: elements => controller?.reconcileExternalRemovals(elements),
    });
    const scrollAdapter = createChatScrollAdapter(root, {
        animateTop(top, duration) {
            const host = /** @type {any} */ (globalThis);
            const jquery = host.jQuery ?? host.$;
            if (typeof jquery !== 'function') {
                throw new Error('ChatSurface animated scroll requires jQuery');
            }
            jquery(root).animate({ scrollTop: top }, duration);
        },
    });
    controller = createChatSurfaceController({
        getMessages,
        materializeMessage,
        domAdapter,
        scrollAdapter,
        participantRegistry: getChatSurfaceParticipantRegistry(),
        contentPreparation,
    });
    installChatSurfaceController(controller, contentPreparation);
    const activeController = controller;
    const bounded = createBoundedChatSurface({
        controller: activeController,
        domAdapter,
        getMessages,
        createVirtualAdapter: options => createTanStackVirtualAdapter({ ...options, virtualCore: libs }),
        onProjectionCommitted: syncMountedViewState,
        onFault,
    });

    /** @param {number} messageId */
    function updateContent(messageId) {
        const element = activeController.getMessageElement(messageId);
        if (element) {
            const html = formatMessageContent(getMessages()[messageId], messageId);
            activeController.updateContent(element, prepareContentTransaction(element, html));
        }
    }

    /** @param {any} message @param {HTMLElement | null} element @returns {element is HTMLElement} */
    function canRefresh(message, element) {
        return element !== null && !contentPreparation.isTransient(message)
            && !element.querySelector('.reasoning_edit_textarea');
    }

    function refreshContent() {
        return refreshRows(activeController.getMountedMessageIds());
    }

    /** @param {number[]} ids */
    async function refreshRows(ids) {
        const isCurrent = activeController.captureEpoch();
        const messages = getMessages();
        const entries = ids.map(messageId => ({ messageId, message: messages[messageId] }))
            .filter(({ messageId, message }) => canRefresh(message, activeController.getMessageElement(messageId)));
        const messageIds = entries.map(entry => entry.messageId);
        const discardChanged = captureBatchSources(messages, messageIds, getMessageDepth);
        const contents = await prepareMaterializeOptions({ messages, messageIds, isCurrent });
        if (!isCurrent()) return;
        discardChanged(contents);
        for (const { messageId, message } of entries) {
            const element = activeController.getMessageElement(messageId);
            // A display refresh never replaces an editor or a superseded message.
            if (getMessages()[messageId] !== message || !canRefresh(message, element)) continue;
            const options = contents.get(messageId);
            const html = options?.messageHtml ?? formatMessageContent(message, messageId);
            activeController.updateContent(element, prepareContentTransaction(element, html), { canReuse: canReuseMessageDisplay });
            refreshMessageDetails(element, options);
        }
        await contentPreparation.ready(messageIds);
    }

    /** @param {number} messageId @param {string | null} [event] @param {...any} args */
    async function finishContent(messageId, event = null, ...args) {
        const message = getMessages()[messageId];
        if (contentPreparation.isTransient(message)) {
            contentPreparation.setTransient(message, false);
            updateContent(messageId);
        }
        await contentPreparation.ready([messageId]);
        if (event && getMessages()[messageId] === message) await emitEvent(event, messageId, ...args);
    }

    let lastLayoutWidth = root.clientWidth;
    let layoutFrame = 0;
    const scheduleLayoutRefresh = () => {
        if (layoutFrame) {
            return;
        }
        layoutFrame = requestAnimationFrame(() => {
            layoutFrame = 0;
            lastLayoutWidth = root.clientWidth;
            const { state } = bounded.snapshot();
            if (state === 'settled' || state === 'gesture-scrolling') {
                bounded.refreshLayoutMetrics();
            }
        });
    };
    window.addEventListener(CHAT_LAYOUT_CHANGED_EVENT, scheduleLayoutRefresh);
    window.addEventListener(DYNAMIC_THEME_CHANGED_EVENT, scheduleLayoutRefresh);
    window.addEventListener('resize', () => {
        if (root.clientWidth !== lastLayoutWidth) {
            scheduleLayoutRefresh();
        }
    }, { passive: true });
    document.fonts?.addEventListener?.('loadingdone', scheduleLayoutRefresh);

    function isBoundedView() {
        return isChatVirtualizationEnabled()
            && root.querySelector(':scope > .welcomePanel') === null;
    }

    /** @param {boolean} managed */
    function prepareRuntimeAdmission(managed) {
        if (activeController.getMountedMessageIds().length === 0) {
            activeController.configureRuntimeAdmission({ mode: managed ? 'managed' : 'eager' });
        }
    }

    /**
     * @param {{ messages?: any[]; startIndex?: number }} [options]
     */
    async function render({
        messages = getMessages(),
        startIndex = 0,
    } = {}) {
        const isCurrent = activeController.captureEpoch();
        const managed = isBoundedView();
        const mounted = activeController.getMountedMessageIds();
        const opening = !managed && mounted.length === 0;
        const length = messages.length;
        const initialRange = () => Array.from({ length: Math.max(0, messages.length - startIndex) }, (_, index) => startIndex + index);
        const requested = opening ? initialRange() : mounted.filter(id => id >= startIndex && id < length);
        const messageIds = managed
            ? [...new Set([...requested, ...bounded.materializationCandidates(messages.length)])]
            : requested;
        const discardChanged = captureBatchSources(messages, messageIds, getMessageDepth);
        // Bounded geometry can discard speculative tail candidates. Only prepare details for known replacements.
        const materializeOptionsByMessageId = await prepareMaterializeOptions({ messages, messageIds, detailIds: requested, isCurrent });
        if (!isCurrent()) return null;
        const stale = discardChanged(materializeOptionsByMessageId);

        // A send, deletion or Show More may already have committed a newer projection.
        // Keep its rows and replace only those included in this redraw.
        const current = activeController.getMountedMessageIds().filter(id => id < messages.length);
        let indices = current;
        let replaceMessageIds;
        if (opening) {
            const tail = length === messages.length ? requested : initialRange();
            indices = current.length ? [...current.filter(id => id < startIndex), ...tail] : tail;
            replaceMessageIds = current.length ? tail.filter(id => !activeController.getMessageElement(id)) : tail;
        } else {
            replaceMessageIds = requested.filter(id => id < messages.length && activeController.getMessageElement(id));
        }

        prepareRuntimeAdmission(managed);
        if (!managed) {
            activeController.reconcile({ indices, messages, replaceMessageIds, materializeOptionsByMessageId });
            if (opening && current.length) {
                // Show More can mount a row before its thought translation arrives. Apply the
                // prepared details independently, without replacing an unchanged body or its leases.
                const outdated = [];
                for (const id of current) {
                    if (id >= length) continue;
                    if (stale.has(id) || (id < startIndex && (stale.size || length !== messages.length))) {
                        outdated.push(id);
                        continue;
                    }
                    const element = activeController.getMessageElement(id);
                    if (canRefresh(messages[id], element)) {
                        refreshMessageDetails(element, materializeOptionsByMessageId.get(id));
                        if (!isCurrent()) return null;
                    }
                }
                if (outdated.length) await refreshRows(outdated);
                if (!isCurrent()) return null;
            }
        } else if (bounded.snapshot().state === 'inactive') {
            bounded.open({ messages, materializeOptionsByMessageId });
        } else {
            bounded.reconcile({ messages, replaceMessageIds, materializeOptionsByMessageId });
        }
        await contentPreparation.ready(activeController.getMountedMessageIds());
        if (!isCurrent()) return null;
        return Object.freeze(managed
            ? { bounded: true, mountedCount: activeController.getMountedMessageIds().length, replaceMessageIds }
            : { bounded: false, replaceMessageIds });
    }

    function reconcileMounted(options = {}) {
        const managed = isBoundedView();
        prepareRuntimeAdmission(managed);
        return managed ? bounded.reconcile(options) : activeController.reconcileMounted(options);
    }

    /** @param {{ includeAuxiliary?: boolean }} [options] */
    function resetEpoch({ includeAuxiliary = false } = {}) {
        return isChatVirtualizationEnabled()
            ? bounded.resetEpoch({ includeAuxiliary })
            : activeController.resetEpoch({ includeAuxiliary });
    }

    /** @param {number} messageId */
    function rerenderMessage(messageId) {
        if (!activeController.getMessageElement(messageId)) {
            return null;
        }
        if (isBoundedView()) {
            bounded.reconcile({ replaceMessageIds: [messageId] });
        } else {
            activeController.remountMessage(messageId);
        }
        return activeController.getMessageElement(messageId);
    }

    /** @param {number} messageId */
    function jumpToMessage(messageId) {
        if (!isBoundedView()) {
            throw new Error('Bounded ChatSurface is not active');
        }
        return bounded.jumpToMessage(messageId);
    }

    /** @param {boolean} held */
    function setProjectionHeld(held) {
        if (isBoundedView() && bounded.snapshot().state !== 'inactive') {
            bounded.setProjectionHeld(held);
        }
    }

    /** @param {boolean} suspended */
    function setRuntimeAdmissionSuspended(suspended) {
        if (isChatVirtualizationEnabled()) {
            bounded.setRuntimeAdmissionSuspended(suspended);
        }
    }

    return Object.freeze({
        enableMutationGuard: () => activeController.setMutationGuardEnabled(true),
        captureEpoch: activeController.captureEpoch,
        getMessageElement: activeController.getMessageElement,
        getMountedMessageIds: activeController.getMountedMessageIds,
        isBoundedView,
        finishContent,
        refreshContent,
        jumpToMessage,
        reconcileMounted,
        render,
        rerenderMessage,
        resetEpoch,
        resumeTailFollow: () => {
            if (isBoundedView() && bounded.snapshot().state !== 'inactive') {
                bounded.resumeTailFollow();
            }
        },
        scroll: activeController.scroll,
        setProjectionHeld,
        setRuntimeAdmissionSuspended,
    });
}
